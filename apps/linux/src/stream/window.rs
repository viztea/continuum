//! The stream window: a plain Wayland toplevel (its own connection and
//! thread) that Vulkan presents into, and the input it forwards to the host.
//!
//! - Keys: evdev codes (what `wl_keyboard` reports) → HID usages. The host
//!   repeats keys itself, so repeats aren't sent. Ctrl+Alt+Shift+key are local
//!   shortcuts (see [`hotkey`]).
//! - Pointer: absolute positions normalized to the video; relative motion while
//!   the pointer is locked (pointer-constraints + relative-pointer).
//! - Shortcuts like Alt+Tab go to the host while the window is focused when
//!   "Send system shortcuts to the host" is on (keyboard-shortcuts-inhibit).
//! - The host's cursor is drawn by the compositor as our cursor surface, so it
//!   moves without a network round trip.
//! - Fractional scaling: the swapchain is sized in real pixels, mapped back to
//!   the window's logical size with a viewport.

use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use continuum_core::input::InputEvent;
use continuum_core::input::evdev::{evdev_to_button, evdev_to_hid};
use continuum_viewer::client::Client;
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop::channel::{self, Sender};
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::{EventLoop, LoopSignal};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::globals::{GlobalList, registry_queue_init};
use smithay_client_toolkit::reexports::client::protocol::{
  wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface
};
use smithay_client_toolkit::reexports::client::{Connection, Dispatch, Proxy, QueueHandle};
use smithay_client_toolkit::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
  Shape, WpCursorShapeDeviceV1
};
use smithay_client_toolkit::reexports::protocols::wp::fractional_scale::v1::client::{
  wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
  wp_fractional_scale_v1::{self, WpFractionalScaleV1}
};
use smithay_client_toolkit::reexports::protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
  zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
  zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1
};
use smithay_client_toolkit::reexports::protocols::wp::pointer_constraints::zv1::client::{
  zwp_confined_pointer_v1, zwp_locked_pointer_v1, zwp_pointer_constraints_v1
};
use smithay_client_toolkit::reexports::protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1;
use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::{
  wp_viewport::WpViewport, wp_viewporter::WpViewporter
};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers};
use smithay_client_toolkit::seat::pointer::cursor_shape::CursorShapeManager;
use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::seat::pointer_constraints::{
  PointerConstraintsHandler, PointerConstraintsState
};
use smithay_client_toolkit::seat::relative_pointer::{
  RelativeMotionEvent, RelativePointerHandler, RelativePointerState
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
  Window, WindowConfigure, WindowDecorations, WindowHandler
};
use smithay_client_toolkit::reexports::csd_frame::WindowState;
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
  delegate_compositor, delegate_keyboard, delegate_output, delegate_pointer,
  delegate_pointer_constraints, delegate_registry, delegate_relative_pointer, delegate_seat,
  delegate_shm, delegate_xdg_shell, delegate_xdg_window, registry_handlers
};

use super::render::{self, SurfaceHandles, fit_rect};
use super::{Display, Event, Events, Stats};
use crate::settings;

/// Commands for the window thread.
pub enum WinCmd {
  Client(Arc<Client>),
  VideoSize(u32, u32),
  CursorShape {
    width: u32,
    height: u32,
    hot: (u32, u32),
    bgra: Vec<u8>
  },
  CursorVisible(bool),
  Displays(Vec<Display>, u32),
  RequestKeyframe,
  DecodeTime(u64),
  ToggleFullscreen,
  ToggleStats,
  TogglePointerLock,
  Close
}

pub struct WindowThread {
  pub tx: Sender<WinCmd>,
  pub thread: JoinHandle<()>
}

pub fn spawn(
  title: String, shared: Arc<render::Shared>, stats: Arc<Stats>, events: Events
) -> Result<WindowThread> {
  let (tx, rx) = channel::channel::<WinCmd>();
  let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
  let thread = std::thread::Builder::new()
    .name("stream-window".into())
    .spawn(move || {
      if let Err(e) = run(title, shared, stats, events.clone(), rx, &ready_tx) {
        log::error!("stream window: {e:#}");
        let _ = ready_tx.send(Err(e));
        events(Event::Ended(Some("The stream window couldn't open".into())));
      }
    })?;
  ready_rx
    .recv()
    .context("the stream window thread exited")??;
  Ok(WindowThread { tx, thread })
}

fn run(
  title: String, shared: Arc<render::Shared>, stats: Arc<Stats>, events: Events,
  rx: channel::Channel<WinCmd>, ready: &std::sync::mpsc::Sender<Result<()>>
) -> Result<()> {
  let conn = Connection::connect_to_env().context("connecting to Wayland")?;
  let (globals, queue) = registry_queue_init(&conn)?;
  let qh = queue.handle();
  let mut event_loop: EventLoop<State> = EventLoop::try_new()?;
  WaylandSource::new(conn.clone(), queue)
    .insert(event_loop.handle())
    .map_err(|e| anyhow::anyhow!("{e}"))?;

  let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor")?;
  let xdg = XdgShell::bind(&globals, &qh).context("xdg_wm_base")?;
  let shm = Shm::bind(&globals, &qh).context("wl_shm")?;
  let surface = compositor.create_surface(&qh);
  let window = xdg.create_window(surface.clone(), WindowDecorations::ServerDefault, &qh);
  window.set_title(&title);
  window.set_app_id("dev.continuum.Continuum");
  window.set_min_size(Some((320, 200)));
  if settings::get().start_fullscreen || std::env::var_os("CONTINUUM_FULLSCREEN").is_some() {
    window.set_fullscreen(None);
  }
  window.commit();

  let viewporter = bind::<WpViewporter>(&globals, &qh);
  let fractional = bind::<WpFractionalScaleManagerV1>(&globals, &qh);
  let viewport = viewporter
    .as_ref()
    .map(|v| v.get_viewport(&surface, &qh, ()));
  let fractional_scale = fractional
    .as_ref()
    .filter(|_| viewport.is_some())
    .map(|f| f.get_fractional_scale(&surface, &qh, ()));
  let cursor_surface = compositor.create_surface(&qh);
  let cursor_viewport = viewporter
    .as_ref()
    .map(|v| v.get_viewport(&cursor_surface, &qh, ()));

  let mut state = State {
    registry: RegistryState::new(&globals),
    seat: SeatState::new(&globals, &qh),
    outputs: OutputState::new(&globals, &qh),
    qh: qh.clone(),
    _compositor: compositor,
    shm,
    relative: RelativePointerState::bind(&globals, &qh),
    constraints: PointerConstraintsState::bind(&globals, &qh),
    cursor_shapes: CursorShapeManager::bind(&globals, &qh).ok(),
    inhibit_manager: bind::<ZwpKeyboardShortcutsInhibitManagerV1>(&globals, &qh),
    _xdg: xdg,
    window,
    surface,
    viewport,
    _fractional_scale: fractional_scale,
    cursor_surface,
    cursor_viewport,
    cursor_pool: None,
    conn: conn.clone(),
    title,
    shared,
    stats,
    events,
    client: None,
    render: None,
    configured: false,
    logical: (1280, 800),
    scale120: 120,
    int_scale: 1,
    fullscreen: false,
    output: None,
    video: (0, 0),
    displays: Vec::new(),
    active_display: 0,
    keyboard: None,
    pointer: None,
    relative_pointer: None,
    locked: None,
    shape_device: None,
    inhibitor: None,
    seat_handle: None,
    mods: Modifiers::default(),
    swallowed: Vec::new(),
    enter_serial: 0,
    pointer_inside: false,
    remote_cursor: None,
    remote_visible: true,
    // CONTINUUM_DEBUG_HUD: stats on from the start (debugging aid).
    show_stats: std::env::var_os("CONTINUUM_DEBUG_HUD").is_some(),
    reported_view: (false, false, false),
    reported_size: None,
    size_changed_at: None,
    exit: None
  };
  state.exit = Some(event_loop.get_signal());

  event_loop
    .handle()
    .insert_source(rx, |event, _, state: &mut State| {
      if let channel::Event::Msg(cmd) = event {
        state.command(cmd);
      }
    })
    .map_err(|e| anyhow::anyhow!("{e}"))?;
  event_loop
    .handle()
    .insert_source(
      Timer::from_duration(Duration::from_millis(250)),
      |_, _, state: &mut State| {
        state.tick();
        TimeoutAction::ToDuration(Duration::from_millis(250))
      }
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
  let _ = ready.send(Ok(()));

  let signal = state.exit.clone().unwrap();
  let mut closing = false;
  while !closing {
    event_loop.dispatch(Duration::from_millis(100), &mut state)?;
    closing = state.exit.is_none();
  }
  drop(signal);
  state.shutdown();
  Ok(())
}

fn bind<I>(globals: &GlobalList, qh: &QueueHandle<State>) -> Option<I>
where
  I: Proxy + 'static,
  State: Dispatch<I, ()>
{
  globals.bind::<I, State, ()>(qh, 1..=1, ()).ok()
}

struct RemoteCursor {
  width: u32,
  height: u32,
  hot: (u32, u32),
  buffer: Buffer
}

struct State {
  registry: RegistryState,
  seat: SeatState,
  outputs: OutputState,
  _compositor: CompositorState,
  qh: QueueHandle<State>,
  shm: Shm,
  relative: RelativePointerState,
  constraints: PointerConstraintsState,
  cursor_shapes: Option<CursorShapeManager>,
  inhibit_manager: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
  _xdg: XdgShell,
  window: Window,
  surface: wl_surface::WlSurface,
  viewport: Option<WpViewport>,
  _fractional_scale: Option<WpFractionalScaleV1>,
  cursor_surface: wl_surface::WlSurface,
  cursor_viewport: Option<WpViewport>,
  cursor_pool: Option<SlotPool>,
  conn: Connection,
  title: String,
  shared: Arc<render::Shared>,
  stats: Arc<Stats>,
  events: Events,
  client: Option<Arc<Client>>,
  render: Option<JoinHandle<()>>,
  configured: bool,
  /// Window size in logical (surface) units.
  logical: (u32, u32),
  /// Fractional scale ×120 (wp-fractional-scale), or 120 × `int_scale`.
  scale120: u32,
  int_scale: i32,
  fullscreen: bool,
  output: Option<wl_output::WlOutput>,
  /// Stream size in host pixels.
  video: (u32, u32),
  displays: Vec<Display>,
  active_display: u32,
  keyboard: Option<wl_keyboard::WlKeyboard>,
  pointer: Option<wl_pointer::WlPointer>,
  relative_pointer: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
  locked: Option<zwp_locked_pointer_v1::ZwpLockedPointerV1>,
  shape_device: Option<WpCursorShapeDeviceV1>,
  inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1>,
  seat_handle: Option<wl_seat::WlSeat>,
  mods: Modifiers,
  /// Keys pressed as local shortcuts: their releases stay local too.
  swallowed: Vec<u32>,
  enter_serial: u32,
  pointer_inside: bool,
  remote_cursor: Option<RemoteCursor>,
  remote_visible: bool,
  show_stats: bool,
  /// (full screen, stats, pointer locked) as last reported to the app.
  reported_view: (bool, bool, bool),
  /// Last size sent with `viewer_size`, and when the window last changed.
  reported_size: Option<(u32, u32, u16)>,
  size_changed_at: Option<Instant>,
  /// Cleared to leave the loop.
  exit: Option<LoopSignal>
}

impl State {
  fn scale(&self) -> f64 {
    self.scale120 as f64 / 120.0
  }

  /// The surface's size in real pixels.
  fn physical(&self) -> (u32, u32) {
    let s = self.scale();
    (
      (self.logical.0 as f64 * s).round() as u32,
      (self.logical.1 as f64 * s).round() as u32
    )
  }

  fn apply_size(&mut self) {
    if let Some(vp) = &self.viewport {
      vp.set_destination(self.logical.0 as i32, self.logical.1 as i32);
    } else {
      self.surface.set_buffer_scale(self.int_scale);
    }
    let size = self.physical();
    self.size_changed_at = Some(Instant::now());
    if self.render.is_none() {
      let handles = SurfaceHandles {
        display: self.conn.backend().display_ptr().cast(),
        surface: self.surface.id().as_ptr().cast()
      };
      let shared = self.shared.clone();
      let smooth = settings::get().smooth_present;
      self.render = std::thread::Builder::new()
        .name("stream-render".into())
        .spawn(move || render::run(shared, handles, size, smooth))
        .ok();
    } else {
      self.shared.update(|p| p.size = Some(size));
    }
    self.update_cursor();
  }

  fn command(&mut self, cmd: WinCmd) {
    match cmd {
      WinCmd::Client(c) => {
        self.client = Some(c);
        self.reported_size = None;
        self.size_changed_at = Some(Instant::now() - Duration::from_secs(1));
      }
      WinCmd::VideoSize(w, h) => {
        self.video = (w, h);
        self.update_cursor();
      }
      WinCmd::CursorShape { width, height, hot, bgra } => {
        self.set_remote_cursor(width, height, hot, &bgra)
      }
      WinCmd::CursorVisible(v) => {
        if v != self.remote_visible {
          self.remote_visible = v;
          self.update_cursor();
        }
      }
      WinCmd::Displays(list, active) => {
        self.displays = list;
        self.active_display = active;
        self.update_title();
      }
      WinCmd::RequestKeyframe => {
        if let Some(c) = &self.client {
          c.request_keyframe();
        }
      }
      WinCmd::DecodeTime(us) => {
        if let Some(c) = &self.client {
          c.report_decode_time(us);
        }
      }
      WinCmd::ToggleFullscreen => self.toggle_fullscreen(),
      WinCmd::ToggleStats => self.toggle_stats(),
      WinCmd::TogglePointerLock => self.set_pointer_lock(self.locked.is_none()),
      WinCmd::Close => self.exit = None
    }
  }

  /// Every 250 ms: report the window size to the host (debounced), stats in
  /// the title, and Vulkan failures.
  fn tick(&mut self) {
    if self
      .shared
      .failed
      .load(std::sync::atomic::Ordering::Relaxed)
    {
      self
        .shared
        .failed
        .store(false, std::sync::atomic::Ordering::Relaxed);
      (self.events)(Event::Ended(Some(
        "Presenting with Vulkan failed; see the log".into()
      )));
    }
    if let Some(c) = &self.client &&
      self.configured &&
      self
        .size_changed_at
        .is_some_and(|t| t.elapsed() > Duration::from_millis(300))
    {
      let (w, h) = self.physical();
      let hz = self.refresh_hz();
      if self.reported_size != Some((w, h, hz)) {
        c.viewer_size(w, h, self.scale() as f32, hz);
        self.reported_size = Some((w, h, hz));
      }
      self.size_changed_at = None;
    }
    if self.show_stats || self.stats.log {
      self.stats.tick(self.client.as_deref(), &self.shared);
      if self.show_stats {
        self.show_overlay();
      }
    }
  }

  fn refresh_hz(&self) -> u16 {
    let out = self
      .output
      .clone()
      .or_else(|| self.outputs.outputs().next());
    out
      .and_then(|o| self.outputs.info(&o))
      .and_then(|i| i.modes.iter().find(|m| m.current).map(|m| m.refresh_rate))
      .map_or(0, |mhz| ((mhz + 500) / 1000) as u16)
  }

  fn update_title(&self) {
    let display = self
      .displays
      .iter()
      .find(|d| d.id == self.active_display)
      .filter(|_| self.displays.len() > 1)
      .map(|d| format!(" · {}", d.name))
      .unwrap_or_default();
    self.window.set_title(format!("{}{display}", self.title));
  }

  fn shutdown(&mut self) {
    if let Some(l) = self.locked.take() {
      l.destroy();
    }
    self.shared.update(|p| p.stop = true);
    if let Some(r) = self.render.take() {
      let _ = r.join();
    }
    if let Some(c) = &self.client {
      c.send_input(InputEvent::ReleaseAll);
    }
  }

  fn send(&self, ev: InputEvent) {
    if let Some(c) = &self.client {
      c.send_input(ev);
    }
  }

  // MARK: pointer

  /// The video's rectangle in logical units.
  fn video_rect(&self) -> Option<(f64, f64, f64, f64)> {
    if self.video.0 == 0 {
      return None;
    }
    // Fit in pixels (as the renderer does), then back to logical units.
    let s = self.scale();
    let (x, y, w, h) = fit_rect(self.video, self.physical());
    Some((x as f64 / s, y as f64 / s, w as f64 / s, h as f64 / s))
  }

  fn motion(&self, pos: (f64, f64)) {
    let Some((x, y, w, h)) = self.video_rect() else {
      return;
    };
    if w <= 0.0 || h <= 0.0 {
      return;
    }
    let nx = ((pos.0 - x) / w).clamp(0.0, 1.0) as f32;
    let ny = ((pos.1 - y) / h).clamp(0.0, 1.0) as f32;
    self.send(InputEvent::MoveAbs { x: nx, y: ny });
  }

  fn set_remote_cursor(&mut self, width: u32, height: u32, hot: (u32, u32), bgra: &[u8]) {
    if width == 0 || height == 0 || bgra.len() < (width * height * 4) as usize {
      return;
    }
    if self.cursor_pool.is_none() {
      self.cursor_pool = SlotPool::new(256 * 256 * 4, &self.shm).ok();
    }
    let Some(pool) = &mut self.cursor_pool else {
      return;
    };
    // Premultiplied BGRA, little-endian: wl_shm ARGB8888 exactly.
    let Ok((buffer, canvas)) = pool.create_buffer(
      width as i32,
      height as i32,
      width as i32 * 4,
      wl_shm::Format::Argb8888
    ) else {
      return;
    };
    canvas[..bgra.len()].copy_from_slice(&bgra[..(width * height * 4) as usize]);
    self.remote_cursor = Some(RemoteCursor { width, height, hot, buffer });
    self.update_cursor();
  }

  /// Cursor over the stream: hidden while locked or when the host hides
  /// it; the host's shape (scaled like the video) when it sends one; the
  /// default arrow otherwise.
  fn update_cursor(&mut self) {
    let Some(pointer) = &self.pointer else { return };
    if !self.pointer_inside {
      return;
    }
    let serial = self.enter_serial;
    if self.locked.is_some() || (self.remote_cursor.is_some() && !self.remote_visible) {
      pointer.set_cursor(serial, None, 0, 0);
      return;
    }
    if let Some(rc) = &self.remote_cursor {
      // Host pixels → logical units at the video's scale.
      let k = self
        .video_rect()
        .map_or(1.0, |r| r.2 / self.video.0.max(1) as f64);
      if rc.buffer.attach_to(&self.cursor_surface).is_err() {
        return;
      }
      let (hx, hy) = if let Some(vp) = &self.cursor_viewport {
        vp.set_destination(
          ((rc.width as f64 * k).round() as i32).max(1),
          ((rc.height as f64 * k).round() as i32).max(1)
        );
        (
          (rc.hot.0 as f64 * k).round() as i32,
          (rc.hot.1 as f64 * k).round() as i32
        )
      } else {
        (rc.hot.0 as i32, rc.hot.1 as i32)
      };
      self
        .cursor_surface
        .damage_buffer(0, 0, rc.width as i32, rc.height as i32);
      self.cursor_surface.commit();
      pointer.set_cursor(serial, Some(&self.cursor_surface), hx, hy);
    } else if let Some(dev) = &self.shape_device {
      dev.set_shape(serial, Shape::Default);
    }
  }

  fn toggle_fullscreen(&mut self) {
    if self.fullscreen {
      self.window.unset_fullscreen();
    } else {
      self.window.set_fullscreen(None);
    }
  }

  fn toggle_stats(&mut self) {
    self.show_stats = !self.show_stats;
    if self.show_stats {
      self.show_overlay();
    } else {
      self.shared.update(|p| p.overlay = Some(None));
    }
    self.report_view();
  }

  /// The stats overlay, at this window's scale.
  fn show_overlay(&self) {
    let mut text = self.stats.text();
    if text.is_empty() {
      text = "Measuring…".into();
    }
    let scale = self.scale() as f32;
    self
      .shared
      .update(|p| p.overlay = Some(Some((text, scale))));
  }

  /// Tell the app (for the tray's Stream menu) when full screen, stats or
  /// pointer lock change.
  fn report_view(&mut self) {
    let view = (self.fullscreen, self.show_stats, self.locked.is_some());
    if view != self.reported_view {
      self.reported_view = view;
      (self.events)(Event::View {
        fullscreen: view.0,
        stats: view.1,
        pointer_locked: view.2
      });
    }
  }

  fn set_pointer_lock(&mut self, on: bool) {
    if on == self.locked.is_some() {
      return;
    }
    if let Some(l) = self.locked.take() {
      l.destroy();
    } else if let Some(p) = &self.pointer {
      self.locked = self
        .constraints
        .lock_pointer(
          &self.surface,
          p,
          None,
          zwp_pointer_constraints_v1::Lifetime::Persistent,
          &self.qh
        )
        .ok();
    }
    self.update_cursor();
    self.report_view();
  }

  fn update_inhibitor(&mut self) {
    let want = settings::get().capture_system_shortcuts;
    match (&self.inhibitor, want) {
      (None, true) => {
        if let (Some(m), Some(seat)) = (&self.inhibit_manager, &self.seat_handle) {
          self.inhibitor = Some(m.inhibit_shortcuts(&self.surface, seat, &self.qh, ()));
        }
      }
      (Some(_), false) => {
        if let Some(i) = self.inhibitor.take() {
          i.destroy();
        }
      }
      _ => {}
    }
  }

  // MARK: shortcuts

  /// Ctrl+Alt+Shift + key: F full screen, 1–9 display, S stats, L pointer
  /// lock, A mute host audio, C clipboard sync, 0 reset host zoom, D
  /// disconnect, Q quit. True if handled.
  fn hotkey(&mut self, code: u32) -> bool {
    if !(self.mods.ctrl && self.mods.alt && self.mods.shift) {
      return false;
    }
    match code {
      // 1..9 (evdev 2..10)
      2..=10 => {
        let index = (code - 2) as usize;
        if let Some(d) = self.displays.get(index) &&
          let Some(c) = &self.client
        {
          c.select_display(d.id);
        }
      }
      33 => self.toggle_fullscreen(),
      31 => self.toggle_stats(),
      38 => self.set_pointer_lock(self.locked.is_none()),
      30 => settings::update(|s| s.audio_muted = !s.audio_muted),
      46 => settings::update(|s| s.clipboard_sync = !s.clipboard_sync),
      11 => {
        if let Some(c) = &self.client {
          c.reset_zoom();
        }
      }
      32 => (self.events)(Event::Disconnect),
      16 => (self.events)(Event::Quit),
      _ => return false
    }
    true
  }
}

impl CompositorHandler for State {
  fn scale_factor_changed(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, factor: i32
  ) {
    // Integer scale: only without fractional scaling.
    if self._fractional_scale.is_none() && factor != self.int_scale {
      self.int_scale = factor.max(1);
      self.scale120 = 120 * self.int_scale as u32;
      if self.configured {
        self.apply_size();
      }
    }
  }

  fn transform_changed(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface,
    _: wl_output::Transform
  ) {
  }

  fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}

  fn surface_enter(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface,
    output: &wl_output::WlOutput
  ) {
    self.output = Some(output.clone());
    self.size_changed_at = Some(Instant::now());
  }

  fn surface_leave(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface,
    _: &wl_output::WlOutput
  ) {
  }
}

impl OutputHandler for State {
  fn output_state(&mut self) -> &mut OutputState {
    &mut self.outputs
  }

  fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

  fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
    self.size_changed_at = Some(Instant::now());
  }

  fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for State {
  fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
    (self.events)(Event::Disconnect);
  }

  fn configure(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window, configure: WindowConfigure,
    _: u32
  ) {
    let (w, h) = configure.new_size;
    let size = (
      w.map_or(self.logical.0, |v| v.get()),
      h.map_or(self.logical.1, |v| v.get())
    );
    self.fullscreen = configure.state.contains(WindowState::FULLSCREEN);
    self.report_view();
    if !self.configured || size != self.logical {
      self.logical = size;
      self.configured = true;
      self.apply_size();
    }
  }
}

impl SeatHandler for State {
  fn seat_state(&mut self) -> &mut SeatState {
    &mut self.seat
  }

  fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

  fn new_capability(
    &mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, cap: Capability
  ) {
    self.seat_handle = Some(seat.clone());
    if cap == Capability::Keyboard && self.keyboard.is_none() {
      self.keyboard = self.seat.get_keyboard(qh, &seat, None).ok();
    }
    if cap == Capability::Pointer &&
      self.pointer.is_none() &&
      let Ok(p) = self.seat.get_pointer(qh, &seat)
    {
      self.relative_pointer = self.relative.get_relative_pointer(&p, qh).ok();
      self.shape_device = self
        .cursor_shapes
        .as_ref()
        .map(|m| m.get_shape_device(&p, qh));
      self.pointer = Some(p);
    }
  }

  fn remove_capability(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, cap: Capability
  ) {
    if cap == Capability::Keyboard &&
      let Some(k) = self.keyboard.take()
    {
      k.release();
    }
    if cap == Capability::Pointer {
      if let Some(l) = self.locked.take() {
        l.destroy();
      }
      if let Some(r) = self.relative_pointer.take() {
        r.destroy();
      }
      if let Some(d) = self.shape_device.take() {
        d.destroy();
      }
      if let Some(p) = self.pointer.take() {
        p.release();
      }
    }
  }

  fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for State {
  fn enter(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard,
    _: &wl_surface::WlSurface, _: u32, _: &[u32], _: &[Keysym]
  ) {
    self.update_inhibitor();
  }

  fn leave(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard,
    _: &wl_surface::WlSurface, _: u32
  ) {
    // Nothing may stay held on the host while we can't see the release.
    self.send(InputEvent::ReleaseAll);
  }

  fn press_key(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32,
    event: KeyEvent
  ) {
    if self.hotkey(event.raw_code) {
      // Its release mustn't reach the host either.
      self.swallowed.push(event.raw_code);
      return;
    }
    if let Some(usage) = u16::try_from(event.raw_code).ok().and_then(evdev_to_hid) {
      self.send(InputEvent::Key { usage, down: true });
    }
  }

  fn repeat_key(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32,
    _: KeyEvent
  ) {
    // The host repeats keys itself.
  }

  fn release_key(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32,
    event: KeyEvent
  ) {
    if let Some(i) = self.swallowed.iter().position(|&c| c == event.raw_code) {
      self.swallowed.swap_remove(i);
      return;
    }
    if let Some(usage) = u16::try_from(event.raw_code).ok().and_then(evdev_to_hid) {
      self.send(InputEvent::Key { usage, down: false });
    }
  }

  fn update_modifiers(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32,
    mods: Modifiers, _: RawModifiers, _: u32
  ) {
    self.mods = mods;
  }
}

impl PointerHandler for State {
  fn pointer_frame(
    &mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer,
    events: &[PointerEvent]
  ) {
    for e in events {
      if e.surface != self.surface {
        continue;
      }
      match e.kind {
        PointerEventKind::Enter { serial } => {
          self.enter_serial = serial;
          self.pointer_inside = true;
          self.update_cursor();
          if self.locked.is_none() {
            self.motion(e.position);
          }
        }
        PointerEventKind::Leave { .. } => self.pointer_inside = false,
        PointerEventKind::Motion { .. } => {
          if self.locked.is_none() {
            self.motion(e.position);
          }
        }
        PointerEventKind::Press { button, .. } => {
          if let Some(button) = evdev_to_button(button) {
            if self.locked.is_none() {
              self.motion(e.position);
            }
            self.send(InputEvent::Button { button, down: true });
          }
        }
        PointerEventKind::Release { button, .. } => {
          if let Some(button) = evdev_to_button(button) {
            self.send(InputEvent::Button { button, down: false });
          }
        }
        PointerEventKind::Axis { horizontal, vertical, .. } => {
          let s = settings::get();
          let sign = if s.reverse_scroll { -1.0 } else { 1.0 };
          // Wheels: 120 per notch (value120, or discrete steps from older
          // compositors). Touchpads: pixels, positive = down, as the
          // host expects.
          let wheel = |a: &smithay_client_toolkit::seat::pointer::AxisScroll| {
            if a.value120 != 0 {
              Some(a.value120 as f32)
            } else if a.discrete != 0 {
              Some(a.discrete as f32 * 120.0)
            } else {
              None
            }
          };
          match (wheel(&horizontal), wheel(&vertical)) {
            (None, None) => {
              if horizontal.absolute != 0.0 || vertical.absolute != 0.0 {
                let k = sign * s.scroll_speed;
                self.send(InputEvent::Scroll {
                  dx: horizontal.absolute as f32 * k,
                  dy: vertical.absolute as f32 * k,
                  precise: true
                });
              }
            }
            (h, v) => self.send(InputEvent::Scroll {
              dx: h.unwrap_or(0.0) * sign,
              dy: v.unwrap_or(0.0) * sign,
              precise: false
            })
          }
        }
      }
    }
  }
}

impl RelativePointerHandler for State {
  fn relative_pointer_motion(
    &mut self, _: &Connection, _: &QueueHandle<Self>,
    _: &zwp_relative_pointer_v1::ZwpRelativePointerV1, _: &wl_pointer::WlPointer,
    event: RelativeMotionEvent
  ) {
    if self.locked.is_some() {
      // As the Mac app sends them: the compositor's (accelerated) deltas,
      // unscaled, so the feel doesn't change with the window's size.
      self.send(InputEvent::MoveRel { dx: event.delta.0 as f32, dy: event.delta.1 as f32 });
    }
  }
}

impl PointerConstraintsHandler for State {
  fn confined(
    &mut self, _: &Connection, _: &QueueHandle<Self>,
    _: &zwp_confined_pointer_v1::ZwpConfinedPointerV1, _: &wl_surface::WlSurface,
    _: &wl_pointer::WlPointer
  ) {
  }

  fn unconfined(
    &mut self, _: &Connection, _: &QueueHandle<Self>,
    _: &zwp_confined_pointer_v1::ZwpConfinedPointerV1, _: &wl_surface::WlSurface,
    _: &wl_pointer::WlPointer
  ) {
  }

  fn locked(
    &mut self, _: &Connection, _: &QueueHandle<Self>,
    _: &zwp_locked_pointer_v1::ZwpLockedPointerV1, _: &wl_surface::WlSurface,
    _: &wl_pointer::WlPointer
  ) {
  }

  fn unlocked(
    &mut self, _: &Connection, _: &QueueHandle<Self>,
    _: &zwp_locked_pointer_v1::ZwpLockedPointerV1, _: &wl_surface::WlSurface,
    _: &wl_pointer::WlPointer
  ) {
  }
}

impl ShmHandler for State {
  fn shm_state(&mut self) -> &mut Shm {
    &mut self.shm
  }
}

impl ProvidesRegistryState for State {
  registry_handlers![OutputState, SeatState];

  fn registry(&mut self) -> &mut RegistryState {
    &mut self.registry
  }
}

impl Dispatch<WpFractionalScaleV1, ()> for State {
  fn event(
    state: &mut Self, _: &WpFractionalScaleV1, event: wp_fractional_scale_v1::Event, _: &(),
    _: &Connection, _: &QueueHandle<Self>
  ) {
    if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event &&
      scale != state.scale120
    {
      state.scale120 = scale;
      if state.configured {
        state.apply_size();
      }
    }
  }
}

macro_rules! no_events {
  ($($t:ty),*) => {$(
    impl Dispatch<$t, ()> for State {
      fn event(
        _: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection,
        _: &QueueHandle<Self>
      ) {
      }
    }
  )*};
}

no_events!(
  WpViewporter,
  WpViewport,
  WpFractionalScaleManagerV1,
  ZwpKeyboardShortcutsInhibitManagerV1,
  ZwpKeyboardShortcutsInhibitorV1
);

delegate_compositor!(State);
delegate_output!(State);
delegate_shm!(State);
delegate_seat!(State);
delegate_keyboard!(State);
delegate_pointer!(State);
delegate_pointer_constraints!(State);
delegate_relative_pointer!(State);
delegate_xdg_shell!(State);
delegate_xdg_window!(State);
delegate_registry!(State);
