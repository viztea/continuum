//! Wayland capture + input through xdg-desktop-portal.
//!
//! One RemoteDesktop session with a ScreenCast source attached gives us both a
//! PipeWire video stream and the right to inject keyboard/pointer events
//! (GNOME, KDE). The restore token is persisted so reconnects don't re-prompt.
//!
//! Capture prefers DMA-BUF (zero-copy into NVENC, see [`super::gpu`]) and
//! falls back to shared memory copied into the frame slot. TODO: zero-copy
//! for AMD/Intel via DRM_PRIME → VAAPI.

use std::os::fd::{OwnedFd, RawFd};

use anyhow::{Context, Result, anyhow};
use ashpd::desktop::remote_desktop::{
  Axis, DeviceType, KeyState, NotifyPointerAxisOptions, RemoteDesktop, SelectDevicesOptions,
  StartOptions
};
use ashpd::desktop::screencast::{
  CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType
};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session};
use continuum_core::input::InputEvent;
use continuum_core::now_us;
use pipewire as pw;
use pw::spa;
use pw::spa::buffer::DataType;
use pw::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use pw::spa::param::video::{VideoFlags, VideoFormat, VideoInfoRaw};
use pw::spa::pod::{ChoiceValue, Pod, Property, PropertyFlags, Value};
use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle};

use crate::capture::{Frame, FrameSlot, PixelLayout, Source};
use crate::input::keymap::{button_to_evdev, hid_to_evdev};
use crate::input::{Held, InputSink, WheelAccumulator};
use crate::linux::gpu::{DmaBuf, NvImporter};

struct Portal {
  remote: RemoteDesktop,
  session: Session<RemoteDesktop>,
  node_id: u32,
  size: (i32, i32),
  fd: OwnedFd
}

async fn open_portal(restore_token: Option<String>) -> Result<(Portal, Option<String>)> {
  let remote = RemoteDesktop::new()
    .await
    .context("RemoteDesktop portal unavailable")?;
  let screencast = Screencast::new()
    .await
    .context("ScreenCast portal unavailable")?;
  let session = remote
    .create_session(CreateSessionOptions::default())
    .await?;

  remote
    .select_devices(
      &session,
      SelectDevicesOptions::default()
        .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(restore_token.as_deref())
    )
    .await?
    .response()?;

  let cursor = match screencast.available_cursor_modes().await {
    Ok(m) if m.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
    _ => CursorMode::HIDDEN
  };
  screencast
    .select_sources(
      &session,
      SelectSourcesOptions::default()
        .set_cursor_mode(cursor)
        .set_sources(SourceType::MONITOR)
        .set_multiple(false)
    )
    .await?
    .response()?;

  let started = remote
    .start(&session, None, StartOptions::default())
    .await?
    .response()?;
  let stream = started
    .streams()
    .first()
    .ok_or_else(|| anyhow!("portal returned no streams"))?;
  let node_id = stream.pipe_wire_node_id();
  let size = stream.size().unwrap_or((0, 0));
  let token = started.restore_token().map(str::to_owned);
  let fd = screencast
    .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
    .await?;
  log::info!(
    "portal stream node {node_id}, logical size {}x{}, input devices {:?}",
    size.0,
    size.1,
    started.devices()
  );
  if !started
    .devices()
    .contains(DeviceType::KEYBOARD | DeviceType::POINTER)
  {
    log::warn!("input control was not granted in the portal dialog; viewer input will be ignored");
  }
  Ok((Portal { remote, session, node_id, size, fd }, token))
}

pub fn start(fps: u32, zero_copy: bool) -> Result<(Source, Box<dyn InputSink>)> {
  let rt = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()?;
  let token_path = crate::config_dir().join("portal-restore-token");
  let token = std::fs::read_to_string(&token_path)
    .ok()
    .map(|s| s.trim().to_owned());

  let (portal, new_token) = rt.block_on(open_portal(token))?;
  if let Some(t) = new_token {
    let _ = std::fs::create_dir_all(crate::config_dir());
    if let Err(e) = std::fs::write(&token_path, t) {
      log::warn!("saving portal restore token: {e}");
    }
  }

  let slot = FrameSlot::default();
  let producer = slot.clone();
  let node_id = portal.node_id;
  let fd = portal.fd;
  std::thread::Builder::new()
    .name("pipewire".into())
    .spawn(move || {
      if let Err(e) = pipewire_loop(fd, node_id, fps, producer.clone(), zero_copy) {
        log::error!("pipewire: {e:#}");
      }
      producer.close();
    })?;

  let sink = PortalInput {
    rt,
    remote: portal.remote,
    session: portal.session,
    node_id,
    size: (portal.size.0 as f64, portal.size.1 as f64),
    held: Held::default(),
    wheel: WheelAccumulator::default()
  };
  Ok((
    Source {
      slot,
      description: format!("portal node {node_id}")
    },
    Box::new(sink)
  ))
}

// ---------------------------------------------------------------- PipeWire

struct StreamData {
  info: VideoInfoRaw,
  layout: Option<PixelLayout>,
  dmabuf: bool,
  fps: u32,
  slot: FrameSlot,
  importer: Option<NvImporter>,
  imported: u64,
  import_failures: u32,
  /// (frames, import time sum us, window start us) for periodic stats.
  window: (u64, u64, u64)
}

fn serialize(obj: spa::pod::Object) -> Result<Vec<u8>> {
  Ok(
    spa::pod::serialize::PodSerializer::serialize(
      std::io::Cursor::new(Vec::new()),
      &spa::pod::Value::Object(obj)
    )
    .map_err(|e| anyhow!("serializing pod: {e:?}"))?
    .0
    .into_inner()
  )
}

fn prop(key: u32, value: Value) -> Property {
  Property { key, flags: PropertyFlags::empty(), value }
}

fn choice<T: spa::pod::CanonicalFixedSizedPod>(e: ChoiceEnum<T>) -> Choice<T> {
  Choice(ChoiceFlags::empty(), e)
}

/// EnumFormat offer. With `modifiers`, this is the DMA-BUF variant: the
/// compositor must allocate buffers with one of these modifiers (it fixates).
fn format_object(fps: u32, modifiers: Option<&[u64]>) -> spa::pod::Object {
  let formats: &[VideoFormat] = if modifiers.is_some() {
    &[VideoFormat::BGRx, VideoFormat::BGRA]
  } else {
    &[
      VideoFormat::BGRx,
      VideoFormat::BGRA,
      VideoFormat::RGBx,
      VideoFormat::RGBA
    ]
  };
  let ids: Vec<Id> = formats.iter().map(|f| Id(f.as_raw())).collect();
  let mut properties = vec![
    prop(
      FormatProperties::MediaType.as_raw(),
      Value::Id(Id(MediaType::Video.as_raw()))
    ),
    prop(
      FormatProperties::MediaSubtype.as_raw(),
      Value::Id(Id(MediaSubtype::Raw.as_raw()))
    ),
    prop(
      FormatProperties::VideoFormat.as_raw(),
      Value::Choice(ChoiceValue::Id(choice(ChoiceEnum::Enum {
        default: ids[0],
        alternatives: ids
      })))
    ),
    prop(
      FormatProperties::VideoSize.as_raw(),
      Value::Choice(ChoiceValue::Rectangle(choice(ChoiceEnum::Range {
        default: Rectangle { width: 1920, height: 1080 },
        min: Rectangle { width: 1, height: 1 },
        max: Rectangle { width: 8192, height: 8192 }
      })))
    ),
    prop(
      FormatProperties::VideoFramerate.as_raw(),
      Value::Choice(ChoiceValue::Fraction(choice(ChoiceEnum::Range {
        default: Fraction { num: fps, denom: 1 },
        min: Fraction { num: 0, denom: 1 },
        max: Fraction { num: 1000, denom: 1 }
      })))
    ),
  ];
  if let Some(mods) = modifiers {
    let mods: Vec<i64> = mods.iter().map(|&m| m as i64).collect();
    properties.push(Property {
      key: FormatProperties::VideoModifier.as_raw(),
      flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
      value: Value::Choice(ChoiceValue::Long(choice(ChoiceEnum::Enum {
        default: mods[0],
        alternatives: mods
      })))
    });
  }
  spa::pod::Object {
    type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
    id: spa::param::ParamType::EnumFormat.as_raw(),
    properties
  }
}

/// Buffers param telling the compositor which memory types we accept.
fn buffers_object(dmabuf: bool) -> spa::pod::Object {
  use spa::sys::*;
  let mask = if dmabuf {
    1 << SPA_DATA_DmaBuf
  } else {
    (1 << SPA_DATA_MemFd) | (1 << SPA_DATA_MemPtr)
  };
  spa::pod::Object {
    type_: SPA_TYPE_OBJECT_ParamBuffers,
    id: SPA_PARAM_Buffers,
    properties: vec![prop(SPA_PARAM_BUFFERS_dataType, Value::Int(mask as i32))]
  }
}

fn update(stream: &pw::stream::Stream, objs: Vec<spa::pod::Object>) {
  let bytes: Vec<Vec<u8>> = match objs.into_iter().map(serialize).collect() {
    Ok(b) => b,
    Err(e) => return log::error!("{e:#}")
  };
  let mut pods: Vec<&Pod> = bytes.iter().filter_map(|b| Pod::from_bytes(b)).collect();
  if let Err(e) = stream.update_params(&mut pods) {
    log::error!("pipewire update_params: {e}");
  }
}

fn pipewire_loop(
  fd: OwnedFd, node_id: u32, fps: u32, slot: FrameSlot, zero_copy: bool
) -> Result<()> {
  pw::init();
  let (importer, modifiers) = if zero_copy {
    match NvImporter::new() {
      Ok(i) => {
        let m = i.modifiers().to_vec();
        log::info!(
          "zero-copy capture enabled ({} DRM modifiers importable)",
          m.len()
        );
        (Some(i), Some(m))
      }
      Err(e) => {
        log::warn!("zero-copy unavailable, using shared memory: {e:#}");
        (None, None)
      }
    }
  } else {
    (None, None)
  };

  let mainloop = pw::main_loop::MainLoopRc::new(None)?;
  let context = pw::context::ContextRc::new(&mainloop, None)?;
  let core = context.connect_fd_rc(fd, None)?;

  let stream = pw::stream::StreamBox::new(
    &core,
    "continuum-capture",
    pw::properties::properties! {
      *pw::keys::MEDIA_TYPE => "Video",
      *pw::keys::MEDIA_CATEGORY => "Capture",
      *pw::keys::MEDIA_ROLE => "Screen",
    }
  )?;

  let data = StreamData {
    info: VideoInfoRaw::default(),
    layout: None,
    dmabuf: false,
    fps,
    slot,
    importer,
    imported: 0,
    import_failures: 0,
    window: (0, 0, 0)
  };
  let _listener = stream
    .add_local_listener_with_user_data(data)
    .state_changed(|_, _, old, new| log::info!("pipewire stream {old:?} → {new:?}"))
    .param_changed(|stream, ud, id, param| {
      let Some(param) = param else { return };
      if id != pw::spa::param::ParamType::Format.as_raw() {
        return;
      }
      if ud.info.parse(param).is_err() {
        return;
      }
      ud.layout = match ud.info.format() {
        VideoFormat::BGRx => Some(PixelLayout::Bgrx),
        VideoFormat::BGRA => Some(PixelLayout::Bgra),
        VideoFormat::RGBx => Some(PixelLayout::Rgbx),
        VideoFormat::RGBA => Some(PixelLayout::Rgba),
        _ => None
      };
      ud.dmabuf = ud.importer.is_some() && ud.info.flags().contains(VideoFlags::MODIFIER);
      let s = ud.info.size();
      log::info!(
        "pipewire format {:?} {}x{} {}",
        ud.info.format(),
        s.width,
        s.height,
        if ud.dmabuf {
          format!("DMA-BUF modifier {:#x}", ud.info.modifier())
        } else {
          "shared memory".into()
        }
      );
      update(stream, vec![buffers_object(ud.dmabuf)]);
    })
    .process(|stream, ud| {
      let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
      };
      let Some(layout) = ud.layout else { return };
      let (w, h) = (ud.info.size().width, ud.info.size().height);
      let datas = buffer.datas_mut();
      let Some(d) = datas.first_mut() else { return };
      let (size, stride, offset, chunk_flags) = {
        let c = d.chunk();
        (
          c.size() as usize,
          c.stride(),
          c.offset() as usize,
          c.as_raw().flags
        )
      };
      if chunk_flags & spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32 != 0 {
        return;
      }
      let stride = if stride > 0 {
        stride as usize
      } else {
        w as usize * 4
      };

      if d.type_() == DataType::DmaBuf {
        let Some(importer) = ud.importer.as_mut() else {
          return;
        };
        let buf = DmaBuf {
          fd: d.as_raw().fd as RawFd,
          offset: offset as u32,
          stride: stride as u32,
          modifier: ud.info.modifier(),
          width: w,
          height: h,
          layout
        };
        let t0 = now_us();
        match importer.import(&buf) {
          Ok(frame) => {
            let took = now_us() - t0;
            ud.imported += 1;
            ud.import_failures = 0;
            ud.window.0 += 1;
            ud.window.1 += took;
            if ud.imported == 1 {
              log::info!("first zero-copy frame imported in {took} us");
              ud.window = (0, 0, t0);
            } else if t0 - ud.window.2 >= 10_000_000 {
              let (n, sum, start) = ud.window;
              log::info!(
                "capture {:.1} fps (zero-copy), GPU import avg {:.2} ms",
                n as f64 / ((t0 - start) as f64 / 1e6),
                sum as f64 / n as f64 / 1000.0
              );
              ud.window = (0, 0, t0);
            }
            ud.slot.publish(Frame {
              width: w,
              height: h,
              stride,
              layout,
              capture_us: t0,
              data: Vec::new(),
              gpu: Some(frame)
            });
          }
          Err(e) => {
            ud.import_failures += 1;
            log::error!("zero-copy import failed: {e:#}");
            if ud.imported == 0 && ud.import_failures >= 5 {
              // Never worked: renegotiate shared memory instead.
              log::warn!("falling back to shared-memory capture");
              ud.importer = None;
              update(stream, vec![format_object(ud.fps, None)]);
            }
          }
        }
        return;
      }

      if size == 0 {
        return; // cursor-only / no damage update
      }
      let Some(src) = d.data() else { return };
      let needed = stride * h as usize;
      if offset + needed > src.len() {
        return;
      }
      let mut buf = ud.slot.buffer();
      buf.clear();
      buf.extend_from_slice(&src[offset..offset + needed]);
      ud.slot.publish(Frame {
        width: w,
        height: h,
        stride,
        layout,
        capture_us: now_us(),
        data: buf,
        gpu: None
      });
    })
    .register()?;

  let mut offers = Vec::new();
  if let Some(m) = &modifiers {
    offers.push(serialize(format_object(fps, Some(m)))?);
  }
  offers.push(serialize(format_object(fps, None))?);
  let mut params: Vec<&Pod> = offers.iter().filter_map(|b| Pod::from_bytes(b)).collect();
  stream.connect(
    spa::utils::Direction::Input,
    Some(node_id),
    pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
    &mut params
  )?;
  mainloop.run();
  Ok(())
}

// ---------------------------------------------------------------- input

/// Injects input via RemoteDesktop D-Bus calls. TODO: switch to libei
/// (`ConnectToEIS` + `reis`) to skip a D-Bus round trip per event.
struct PortalInput {
  rt: tokio::runtime::Runtime,
  remote: RemoteDesktop,
  session: Session<RemoteDesktop>,
  node_id: u32,
  size: (f64, f64),
  held: Held,
  wheel: WheelAccumulator
}

fn state(down: bool) -> KeyState {
  if down {
    KeyState::Pressed
  } else {
    KeyState::Released
  }
}

impl PortalInput {
  async fn inject(&self, ev: InputEvent, wheel: (i32, i32)) -> ashpd::Result<()> {
    let (r, s) = (&self.remote, &self.session);
    match ev {
      InputEvent::Key { usage, down } => {
        if let Some(code) = hid_to_evdev(usage) {
          r.notify_keyboard_keycode(s, code as i32, state(down), Default::default())
            .await?;
        }
      }
      InputEvent::Button { button, down } => {
        r.notify_pointer_button(
          s,
          button_to_evdev(button) as i32,
          state(down),
          Default::default()
        )
        .await?;
      }
      InputEvent::MoveAbs { x, y } => {
        let x = (x as f64).clamp(0.0, 1.0) * self.size.0;
        let y = (y as f64).clamp(0.0, 1.0) * self.size.1;
        r.notify_pointer_motion_absolute(s, self.node_id, x, y, Default::default())
          .await?;
      }
      InputEvent::MoveRel { dx, dy } => {
        r.notify_pointer_motion(s, dx as f64, dy as f64, Default::default())
          .await?;
      }
      InputEvent::Scroll { dx, dy, precise: true } => {
        let opts = NotifyPointerAxisOptions::default().set_finish(true);
        r.notify_pointer_axis(s, dx as f64, dy as f64, opts).await?;
      }
      InputEvent::Scroll { precise: false, .. } => {
        let (sx, sy) = wheel;
        if sy != 0 {
          r.notify_pointer_axis_discrete(s, Axis::Vertical, sy, Default::default())
            .await?;
        }
        if sx != 0 {
          r.notify_pointer_axis_discrete(s, Axis::Horizontal, sx, Default::default())
            .await?;
        }
      }
      InputEvent::ReleaseAll => {}
    }
    Ok(())
  }
}

impl InputSink for PortalInput {
  fn handle(&mut self, ev: InputEvent) {
    let events = match ev {
      InputEvent::ReleaseAll => self.held.drain_releases(),
      ev => {
        self.held.track(&ev);
        vec![ev]
      }
    };
    for ev in events {
      let wheel = match ev {
        InputEvent::Scroll { dx, dy, precise: false } => self.wheel.add(dx, dy),
        _ => (0, 0)
      };
      if let Err(e) = self.rt.block_on(self.inject(ev, wheel)) {
        log::warn!("input injection failed for {ev:?}: {e:?}");
      }
    }
  }
}
