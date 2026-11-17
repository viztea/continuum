//! Wayland capture + input through xdg-desktop-portal.
//!
//! One RemoteDesktop session with a ScreenCast source attached gives us both a
//! PipeWire video stream and the right to inject keyboard/pointer events
//! (GNOME, KDE). The restore token is persisted so reconnects don't re-prompt.
//!
//! Capture prefers DMA-BUF (zero-copy into NVENC, see [`super::gpu`]) and
//! falls back to shared memory copied into the frame slot. TODO: zero-copy
//! for AMD/Intel via DRM_PRIME → VAAPI.

use std::cell::RefCell;
use std::os::fd::{OwnedFd, RawFd};
use std::rc::Rc;

use anyhow::{Context, Result, anyhow, bail};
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
use continuum_core::wire::DisplayInfo;
use pipewire as pw;
use pw::spa;
use pw::spa::buffer::DataType;
use pw::spa::buffer::meta::MetaCursor;
use pw::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use pw::spa::param::video::{VideoFlags, VideoFormat, VideoInfoRaw};
use pw::spa::pod::{ChoiceValue, Pod, Property, PropertyFlags, Value};
use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle};

use crate::capture::cursor::{CursorFeed, CursorPos, to_bgra};
use crate::capture::{Frame, FrameSlot, PixelLayout, Source};
use crate::input::keymap::{button_to_evdev, hid_to_evdev};
use crate::input::{Held, InputSink, WheelAccumulator};
use crate::linux::gpu::{DmaBuf, NvImporter};

struct PortalStream {
  node_id: u32,
  name: String,
  position: (i32, i32),
  size: (i32, i32)
}

struct Portal {
  remote: RemoteDesktop,
  session: Session<RemoteDesktop>,
  streams: Vec<PortalStream>,
  fd: OwnedFd,
  cursor_metadata: bool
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

  // Metadata mode keeps the cursor out of the frames; the viewer draws it
  // locally (instant pointer feedback). CONTINUUM_CURSOR=embedded opts out.
  let want_metadata = std::env::var("CONTINUUM_CURSOR").map_or(true, |v| v != "embedded");
  let cursor = match screencast.available_cursor_modes().await {
    Ok(m) if want_metadata && m.contains(CursorMode::METADATA) => CursorMode::METADATA,
    Ok(m) if m.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
    _ => CursorMode::HIDDEN
  };
  log::info!("cursor mode {cursor:?}");
  screencast
    .select_sources(
      &session,
      SelectSourcesOptions::default()
        .set_cursor_mode(cursor)
        .set_sources(SourceType::MONITOR)
        // Each monitor picked in the dialog becomes a switchable display.
        .set_multiple(true)
    )
    .await?
    .response()?;

  let started = remote
    .start(&session, None, StartOptions::default())
    .await?
    .response()?;
  let streams: Vec<PortalStream> = started
    .streams()
    .iter()
    .enumerate()
    .map(|(i, st)| PortalStream {
      node_id: st.pipe_wire_node_id(),
      name: st
        .id()
        .filter(|id| !id.is_empty() && id.parse::<u64>().is_err())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Display {}", i + 1)),
      position: st.position().unwrap_or((0, 0)),
      size: st.size().unwrap_or((0, 0))
    })
    .collect();
  if streams.is_empty() {
    bail!("portal returned no streams");
  }
  let token = started.restore_token().map(str::to_owned);
  let fd = screencast
    .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
    .await?;
  for (i, st) in streams.iter().enumerate() {
    log::info!(
      "display {i} \"{}\": node {}, logical {}x{} at {},{}",
      st.name,
      st.node_id,
      st.size.0,
      st.size.1,
      st.position.0,
      st.position.1
    );
  }
  log::info!("input devices {:?}", started.devices());
  if !started
    .devices()
    .contains(DeviceType::KEYBOARD | DeviceType::POINTER)
  {
    log::warn!("input control was not granted in the portal dialog; viewer input will be ignored");
  }
  let cursor_metadata = cursor == CursorMode::METADATA;
  Ok((
    Portal { remote, session, streams, fd, cursor_metadata },
    token
  ))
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

  let displays: Vec<DisplayInfo> = portal
    .streams
    .iter()
    .enumerate()
    .map(|(i, st)| DisplayInfo {
      id: i as u32,
      name: st.name.clone(),
      x: st.position.0,
      y: st.position.1,
      width: st.size.0.max(0) as u32,
      height: st.size.1.max(0) as u32
    })
    .collect();
  let slot = FrameSlot::new(0);
  let producer = slot.clone();
  let nodes: Vec<u32> = portal.streams.iter().map(|s| s.node_id).collect();
  let fd = portal.fd;
  let cursor = portal.cursor_metadata.then(CursorFeed::default);
  {
    let nodes = nodes.clone();
    let cursor = cursor.clone();
    std::thread::Builder::new()
      .name("pipewire".into())
      .spawn(move || {
        if let Err(e) = pipewire_loop(fd, &nodes, fps, producer.clone(), zero_copy, cursor) {
          log::error!("pipewire: {e:#}");
        }
        producer.close();
      })?;
  }

  let sink = PortalInput {
    rt,
    remote: portal.remote,
    session: portal.session,
    targets: portal
      .streams
      .iter()
      .map(|s| (s.node_id, s.size.0 as f64, s.size.1 as f64))
      .collect(),
    slot: slot.clone(),
    held: Held::default(),
    wheel: WheelAccumulator::default()
  };
  Ok((
    Source {
      slot,
      description: format!("portal, {} display(s)", displays.len()),
      displays,
      cursor
    },
    Box::new(sink)
  ))
}

// ---------------------------------------------------------------- PipeWire

struct StreamData {
  display: u32,
  info: VideoInfoRaw,
  layout: Option<PixelLayout>,
  dmabuf: bool,
  fps: u32,
  slot: FrameSlot,
  /// Shared by every display's stream (same PipeWire thread).
  importer: Rc<RefCell<Option<NvImporter>>>,
  /// Already asked the compositor to switch this stream to shared memory.
  renegotiated: bool,
  last_publish_us: u64,
  imported: u64,
  import_failures: u32,
  /// Cursor metadata goes here (metadata cursor mode only).
  cursor: Option<CursorFeed>,
  /// The current cursor has an image (an empty bitmap means hidden).
  cursor_has_image: bool,
  /// KWin reports chunk sizes for DMA-BUF frames, so size 0 means
  /// "cursor-only update, no new picture".
  dmabuf_sizes_reported: bool,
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
/// Ask for cursor metadata (position + bitmap up to 256×256) on each buffer.
fn cursor_meta_object() -> spa::pod::Object {
  use spa::sys::*;
  let size = |w: i32, h: i32| {
    (std::mem::size_of::<spa_meta_cursor>() + std::mem::size_of::<spa_meta_bitmap>()) as i32 +
      w * h * 4
  };
  spa::pod::Object {
    type_: SPA_TYPE_OBJECT_ParamMeta,
    id: SPA_PARAM_Meta,
    properties: vec![
      prop(SPA_PARAM_META_type, Value::Id(Id(SPA_META_Cursor))),
      prop(
        SPA_PARAM_META_size,
        Value::Choice(ChoiceValue::Int(choice(ChoiceEnum::Range {
          default: size(64, 64),
          min: size(1, 1),
          max: size(256, 256)
        })))
      ),
    ]
  }
}

/// Pull cursor position/shape from a buffer's metadata into the feed.
fn read_cursor(buffer: &pw::buffer::Buffer<'_>, ud: &mut StreamData) {
  let Some(feed) = &ud.cursor else { return };
  let Some(c) = buffer.find_meta::<MetaCursor>() else {
    return;
  };
  if !c.is_valid() {
    return; // id 0: no new cursor information in this buffer
  }
  if let Some(b) = c.bitmap() &&
    b.format().as_raw() != 0
  {
    // A bitmap with no pixels means the cursor is hidden.
    match b.bitmap_data() {
      Some(data) => {
        let order = match b.format() {
          VideoFormat::BGRA => Some([0, 1, 2, 3]),
          VideoFormat::RGBA => Some([2, 1, 0, 3]),
          VideoFormat::ARGB => Some([3, 2, 1, 0]),
          VideoFormat::ABGR => Some([1, 2, 3, 0]),
          _ => None
        };
        let size = b.size();
        if let Some(order) = order &&
          size.width > 0 &&
          size.height > 0
        {
          let hot = c.hotspot();
          feed.set_shape(
            size.width as u16,
            size.height as u16,
            hot.x.max(0) as u16,
            hot.y.max(0) as u16,
            to_bgra(
              data,
              size.width as usize,
              size.height as usize,
              b.stride().unsigned_abs() as usize,
              order
            )
          );
          ud.cursor_has_image = true;
        }
      }
      None => ud.cursor_has_image = false
    }
  }
  let (w, h) = (ud.info.size().width.max(1), ud.info.size().height.max(1));
  let p = c.position();
  let inside = p.x >= 0 && p.y >= 0 && (p.x as u32) < w && (p.y as u32) < h;
  feed.set_pos(CursorPos {
    visible: inside && ud.cursor_has_image,
    x: p.x as f32 / w as f32,
    y: p.y as f32 / h as f32
  });
}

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
  fd: OwnedFd, nodes: &[u32], fps: u32, slot: FrameSlot, zero_copy: bool,
  cursor: Option<CursorFeed>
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

  let importer = Rc::new(RefCell::new(importer));
  let mut offers = Vec::new();
  if let Some(m) = &modifiers {
    offers.push(serialize(format_object(fps, Some(m)))?);
  }
  offers.push(serialize(format_object(fps, None))?);

  // One stream per display; all run, inactive ones only refresh a standby
  // frame.
  let mut streams = Vec::new();
  for (display, &node_id) in nodes.iter().enumerate() {
    let stream = pw::stream::StreamBox::new(
      &core,
      &format!("continuum-capture-{display}"),
      pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
      }
    )?;

    let data = StreamData {
      display: display as u32,
      info: VideoInfoRaw::default(),
      layout: None,
      dmabuf: false,
      fps,
      slot: slot.clone(),
      importer: importer.clone(),
      renegotiated: false,
      last_publish_us: 0,
      imported: 0,
      import_failures: 0,
      window: (0, 0, 0),
      cursor: cursor.clone(),
      cursor_has_image: true,
      dmabuf_sizes_reported: false
    };
    let listener = stream
      .add_local_listener_with_user_data(data)
      .state_changed(|_, ud, old, new| {
        log::info!("display {} stream {old:?} → {new:?}", ud.display)
      })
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
        ud.dmabuf =
          ud.importer.borrow().is_some() && ud.info.flags().contains(VideoFlags::MODIFIER);
        let s = ud.info.size();
        log::info!(
          "display {} format {:?} {}x{} {}",
          ud.display,
          ud.info.format(),
          s.width,
          s.height,
          if ud.dmabuf {
            format!("DMA-BUF modifier {:#x}", ud.info.modifier())
          } else {
            "shared memory".into()
          }
        );
        let mut params = vec![buffers_object(ud.dmabuf)];
        if ud.cursor.is_some() {
          params.push(cursor_meta_object());
        }
        update(stream, params);
      })
      .process(|stream, ud| {
        let Some(mut buffer) = stream.dequeue_buffer() else {
          return;
        };
        if ud.cursor.is_some() && ud.slot.active() == ud.display {
          read_cursor(&buffer, ud);
        }
        let Some(layout) = ud.layout else { return };
        // Inactive displays only refresh their standby frame now and then.
        let now = now_us();
        if !ud.slot.wants(ud.display, ud.last_publish_us, now) {
          return;
        }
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
        // Cursor-only update (no new picture): nothing to encode.
        if d.type_() == DataType::DmaBuf {
          if size > 0 {
            ud.dmabuf_sizes_reported = true;
          } else if ud.dmabuf_sizes_reported {
            return;
          }
        }
        let stride = if stride > 0 {
          stride as usize
        } else {
          w as usize * 4
        };

        if d.type_() == DataType::DmaBuf {
          let mut shared = ud.importer.borrow_mut();
          let Some(importer) = shared.as_mut() else {
            // Zero-copy was disabled (by another display's failures).
            if !ud.renegotiated {
              ud.renegotiated = true;
              update(stream, vec![format_object(ud.fps, None)]);
            }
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
                  "display {} capture {:.1} fps (zero-copy), GPU import avg {:.2} ms",
                  ud.display,
                  n as f64 / ((t0 - start) as f64 / 1e6),
                  sum as f64 / n as f64 / 1000.0
                );
                ud.window = (0, 0, t0);
              }
              ud.last_publish_us = now;
              ud.slot.publish(
                ud.display,
                Frame {
                  width: w,
                  height: h,
                  stride,
                  layout,
                  capture_us: t0,
                  data: Vec::new(),
                  gpu: Some(frame)
                }
              );
            }
            Err(e) => {
              ud.import_failures += 1;
              log::error!("zero-copy import failed: {e:#}");
              if ud.imported == 0 && ud.import_failures >= 5 {
                // Never worked: renegotiate shared memory instead.
                log::warn!("falling back to shared-memory capture");
                *shared = None;
                ud.renegotiated = true;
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
        ud.last_publish_us = now;
        ud.slot.publish(
          ud.display,
          Frame {
            width: w,
            height: h,
            stride,
            layout,
            capture_us: now,
            data: buf,
            gpu: None
          }
        );
      })
      .register()?;

    let mut params: Vec<&Pod> = offers.iter().filter_map(|b| Pod::from_bytes(b)).collect();
    stream.connect(
      spa::utils::Direction::Input,
      Some(node_id),
      pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
      &mut params
    )?;
    streams.push((stream, listener));
  }
  mainloop.run();
  drop(streams);
  Ok(())
}

// ---------------------------------------------------------------- input

/// Injects input via RemoteDesktop D-Bus calls. TODO: switch to libei
/// (`ConnectToEIS` + `reis`) to skip a D-Bus round trip per event.
struct PortalInput {
  rt: tokio::runtime::Runtime,
  remote: RemoteDesktop,
  session: Session<RemoteDesktop>,
  /// Per display: PipeWire node (the portal's stream id) and logical size.
  targets: Vec<(u32, f64, f64)>,
  slot: FrameSlot,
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
        // Normalized to the display being viewed.
        let Some(&(node, w, h)) = self.targets.get(self.slot.active() as usize) else {
          return Ok(());
        };
        let x = (x as f64).clamp(0.0, 1.0) * w;
        let y = (y as f64).clamp(0.0, 1.0) * h;
        r.notify_pointer_motion_absolute(s, node, x, y, Default::default())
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
