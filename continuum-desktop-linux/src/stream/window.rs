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
use smithay_client_toolkit::reexports::protocols::wp::presentation_time::client::{
  wp_presentation::{self, WpPresentation},
  wp_presentation_feedback::{self, WpPresentationFeedback}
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

use super::overlay::{self, HudButton};
use super::render::{self, LayerImage, SurfaceHandles, fit_rect};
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
  /// A message over the video (reconnecting), or none.
  Notice(Option<String>),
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
      // Input goes to the host from this thread.
      let _rt = continuum_core::sched::promote("stream window");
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
  let fullscreen_env = std::env::var("CONTINUUM_FULLSCREEN").ok();
  if fullscreen_env
    .as_deref()
    .map_or(settings::get().start_fullscreen, |v| v != "0")
  {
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
    presentation: bind::<WpPresentation>(&globals, &qh),
    tearing: false,
    presentation_clock: libc::CLOCK_MONOTONIC as u32,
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
    buttons_down: Vec::new(),
    stats_drawn: None,
    sans: None,
    hud: Hud::default(),
    over_hud: false,
    notice: None,
    proposed: (0, 0),
    pointer_pos: (0.0, 0.0),
    enter_serial: 0,
    pointer_inside: false,
    remote_cursor: None,
    remote_visible: true,
    // CONTINUUM_DEBUG_HUD: stats on from the start (debugging aid).
    show_stats: std::env::var_os("CONTINUUM_DEBUG_HUD").is_some(),
    reported_view: (false, false, false),
    client_since: None,
    constrained: false,
    fitted_for: None,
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
  let mut result = Ok(());
  while !closing {
    if let Err(e) = event_loop.dispatch(Duration::from_millis(100), &mut state) {
      result = Err(e.into());
      break;
    }
    closing = state.exit.is_none();
  }
  drop(signal);
  // Always: the render thread must stop before the connection goes.
  state.shutdown();
  result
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
  presentation: Option<WpPresentation>,
  /// Presenting IMMEDIATE (full screen): the Vulkan driver then asks the
  /// compositor for tearing flips itself (wp_tearing_control: creating our
  /// own for the surface is a protocol error, the driver has one).
  tearing: bool,
  /// The clock presentation times are in (CLOCK_MONOTONIC if 1).
  presentation_clock: u32,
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
  /// Buttons whose press went to the host (only their releases do).
  buttons_down: Vec<u32>,
  /// Fonts for the overlays: monospace (stats), the UI font (HUD); loaded
  /// on first use, `None` inside if they can't be.
  /// What the stats panel was last drawn from (see `show_overlay`).
  stats_drawn: Option<(u64, u64, i32, u64)>,
  sans: Option<Option<overlay::Text>>,
  hud: Hud,
  /// The pointer is over the HUD: input stays local.
  over_hud: bool,
  /// The message shown over the video (reconnecting).
  notice: Option<String>,
  /// The compositor's last proposed size (before keeping the shape).
  proposed: (u32, u32),
  pointer_pos: (f64, f64),
  enter_serial: u32,
  pointer_inside: bool,
  remote_cursor: Option<RemoteCursor>,
  remote_visible: bool,
  show_stats: bool,
  client_since: Option<Instant>,
  /// Full screen, maximized or tiled: the compositor sets the size.
  constrained: bool,
  /// The display the window was last fitted to.
  fitted_for: Option<u32>,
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
      // Presentation feedback, requested by the render thread right before
      // each new picture's present (proxies may be used from any thread;
      // the events come back here).
      log::debug!("presentation feedback: {}", self.presentation.is_some());
      let on_present: Option<render::OnPresent> = self.presentation.clone().map(|p| {
        let (surface, qh) = (self.surface.clone(), self.qh.clone());
        Box::new(move |capture: u64, decoded: u64| {
          p.feedback(&surface, &qh, (capture, decoded));
        }) as render::OnPresent
      });
      self.render = std::thread::Builder::new()
        .name("stream-render".into())
        .spawn(move || {
          let _rt = continuum_core::sched::promote("render");
          render::run(shared, handles, size, smooth, on_present)
        })
        .ok();
    } else {
      self.shared.update(|p| p.size = Some(size));
    }
    self.update_cursor();
    // Overlays are laid out in pixels: redo them at the new size.
    self.update_hud(true);
    if self.notice.is_some() {
      self.show_notice();
    }
    if self.show_stats {
      self.show_overlay();
    }
  }

  fn command(&mut self, cmd: WinCmd) {
    match cmd {
      WinCmd::Client(c) => {
        self.client = Some(c);
        self.client_since = Some(Instant::now());
        // CONTINUUM_DEBUG_HUD: controls up from the start (with stats).
        if std::env::var_os("CONTINUUM_DEBUG_HUD").is_some() {
          self.show_hud(true);
        }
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
        self.fit_to_display();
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
      WinCmd::Notice(text) => {
        self.notice = text;
        self.show_notice();
      }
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
    // Wait (a little) for the output, so the refresh rate is the right one.
    let placed = self.output.is_some() ||
      self
        .client_since
        .is_some_and(|t| t.elapsed() > Duration::from_secs(2));
    if let Some(c) = &self.client &&
      self.configured &&
      placed &&
      self
        .size_changed_at
        .is_some_and(|t| t.elapsed() > Duration::from_millis(300))
    {
      let (w, h) = self.physical();
      let hz = self.refresh_hz();
      if self.reported_size != Some((w, h, hz)) {
        c.viewer_size(w, h, self.scale() as f32, hz);
        log::info!("viewer size {w}x{h} at {hz} Hz");
        self.reported_size = Some((w, h, hz));
      }
      self.size_changed_at = None;
    }
    if self.hud.hide_at.is_some_and(|t| Instant::now() >= t) {
      self.hide_hud();
    } else if self.hud.visible {
      // State the HUD shows may have changed elsewhere (tray, settings).
      self.update_hud(false);
    }
    self.update_tearing();
    self.report_frame_timing();
    if self.show_stats || self.stats.log {
      self.stats.tick(self.client.as_deref(), &self.shared);
      if self.show_stats {
        self.show_overlay();
      }
    }
  }

  /// "Align frames to this display" (experimental): a few times a second,
  /// tell the host this display's refresh period, its next refresh, and
  /// how long frames take from capture to ready (90th percentile), as the
  /// Mac app does. The refreshes come from presentation feedback.
  fn report_frame_timing(&self) {
    let Some(c) = &self.client else { return };
    if !settings::get().frame_timing {
      return;
    }
    let Some((last, period)) = *self.shared.vsync.lock().unwrap() else {
      log::debug!("frame timing: no refresh from presentation feedback yet");
      return;
    };
    if !(2_000..100_000).contains(&period) {
      return;
    }
    let mut ready = self.shared.ready.lock().unwrap().clone();
    if ready.len() < 10 {
      return;
    }
    ready.sort_unstable();
    let p90 = ready[ready.len() * 9 / 10];
    let now = continuum_core::now_us();
    let periods = now.saturating_sub(last) / period as u64 + 1;
    let next = last + periods * period as u64;
    log::debug!("frame timing: period {period} µs, next {next}, ready {p90} µs");
    c.display_timing(period, next, p90.min(u32::MAX as u64) as u32);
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
    if self.over_hud && self.locked.is_none() {
      if let Some(dev) = &self.shape_device {
        dev.set_shape(serial, Shape::Default);
      }
      return;
    }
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

  /// Full screen with "Lowest latency in full screen" on: IMMEDIATE
  /// presents (the driver gives them the async tearing hint), so KWin can
  /// flip each frame at once. Otherwise vsync. `CONTINUUM_TEARING=0|1`
  /// overrides.
  fn update_tearing(&mut self) {
    let allowed = match std::env::var("CONTINUUM_TEARING").as_deref() {
      Ok("0") => false,
      Ok("1") => true,
      _ => settings::get().fullscreen_tearing
    };
    let on = self.fullscreen && allowed;
    if on == self.tearing {
      return;
    }
    self.tearing = on;
    self.shared.update(|p| p.tearing = Some(on));
    log::info!("tearing presentation {}", if on { "on" } else { "off" });
  }

  /// Size the window to the streamed display's shape (a physical display;
  /// a virtual one follows the window instead): as large as fits in 85% of
  /// this output, but not past one host pixel per pixel. Once per display,
  /// and never over full screen, maximized or tiled.
  fn fit_to_display(&mut self) {
    let Some(d) = self.displays.iter().find(|d| d.id == self.active_display) else {
      return;
    };
    if d.is_virtual ||
      d.width == 0 ||
      d.height == 0 ||
      self.constrained ||
      !self.configured ||
      self.fitted_for == Some(d.id)
    {
      return;
    }
    let Some((ow, oh)) = self
      .output
      .clone()
      .or_else(|| self.outputs.outputs().next())
      .and_then(|o| self.outputs.info(&o))
      .and_then(|i| i.logical_size)
    else {
      return;
    };
    let scale = self.scale();
    let (dw, dh) = (d.width as f64, d.height as f64);
    let k = (ow as f64 * 0.85 / dw)
      .min(oh as f64 * 0.85 / dh)
      .min(1.0 / scale);
    let size = ((dw * k).round() as u32, (dh * k).round() as u32);
    let name = d.name.clone();
    self.fitted_for = Some(d.id);
    if size.0 >= 320 && size.1 >= 200 && size != self.logical {
      log::info!("window fitted to {name}: {}x{}", size.0, size.1);
      self.logical = size;
      self.apply_size();
    }
  }

  /// The shape to keep the window at (width / height): a physical
  /// display's, while "Keep the window's shape" is on.
  fn locked_aspect(&self) -> Option<f64> {
    let d = self.displays.iter().find(|d| d.id == self.active_display)?;
    if d.is_virtual || !settings::get().keep_aspect {
      return None;
    }
    let (w, h) = if self.video.0 > 0 && self.video.1 > 0 {
      self.video
    } else {
      (d.width, d.height)
    };
    (w > 0 && h > 0).then_some(w as f64 / h as f64)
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
    self.stats_drawn = None;
    if self.show_stats {
      self.show_overlay();
    } else {
      self.shared.update(|p| p.layers.push((STATS_LAYER, None)));
    }
    self.report_view();
  }

  /// The stats panel, at this window's scale: drawn again for a new
  /// second of stats, a move out from under the HUD, a new scale or look.
  fn show_overlay(&mut self) {
    let (look, look_generation) = crate::look::current();
    if !Self::font(&mut self.sans, &look.font) {
      return;
    }
    let (snap, generation) = self.stats.snapshot();
    let scale = self.scale();
    let margin = (12.0 * scale).round();
    // Below the HUD bar when they'd overlap.
    let (hx, hy, hw, hh) = self.hud.rect;
    let overlaps = hw > 0.0 && hx * scale < margin + overlay::STATS_WIDTH as f64 * scale;
    let y = if overlaps {
      ((hy + hh) * scale + 8.0 * scale).round()
    } else {
      margin
    };
    let key = (generation, look_generation, y as i32, scale.to_bits());
    if self.stats_drawn == Some(key) {
      return;
    }
    self.stats_drawn = Some(key);
    let font = self.sans.as_ref().unwrap().as_ref().unwrap();
    let style = overlay::Style::new(&look);
    let c = match &snap {
      Some(snap) => overlay::stats_panel(font, snap, &style, scale as f32),
      None => overlay::stats(font, "Measuring…", &style, scale as f32)
    };
    let image = LayerImage {
      w: c.w as u32,
      h: c.h as u32,
      rgba: c.rgba,
      x: margin as i32,
      y: y as i32
    };
    self
      .shared
      .update(|p| p.layers.push((STATS_LAYER, Some(image))));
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
    if on {
      self.hide_hud();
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

  /// Ctrl+Alt+Shift + key: F full screen, 1–9 display, S stats, M controls
  /// (the HUD), L pointer lock, A mute host audio, C clipboard sync, 0 reset
  /// host zoom, D disconnect, Q quit. True if handled.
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
      50 => {
        if self.hud.visible {
          self.hide_hud();
        } else {
          self.show_hud(true);
        }
      }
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

/// Buttons, hovered one, title, size: the HUD as last drawn.
type HudDrawn = (
  Vec<HudButton>,
  Option<usize>,
  String,
  String,
  (u32, u32),
  u64
);

/// The HUD bar at the top of the stream window (the Mac app's controls):
/// shown when the pointer touches the top edge or with Ctrl+Alt+Shift+M.
#[derive(Default)]
struct Hud {
  visible: bool,
  /// Shown from the keyboard: stays until toggled off.
  pinned: bool,
  hover: Option<usize>,
  /// What's drawn (to redraw only on change).
  drawn: Option<HudDrawn>,
  /// The bar and its buttons, in logical window coordinates.
  rect: (f64, f64, f64, f64),
  buttons: Vec<((f64, f64, f64, f64), HudAction)>,
  /// Hide once this passes (the pointer moved away).
  hide_at: Option<Instant>
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum HudAction {
  NextDisplay,
  Fullscreen,
  Stats,
  PointerLock,
  Mute,
  Clipboard,
  Disconnect
}

const HUD_LAYER: usize = 1;
const STATS_LAYER: usize = 0;
const NOTICE_LAYER: usize = 2;

/// `proposed` (a compositor's resize) reshaped to `aspect`, following the
/// side that changed most since its previous proposal, `last`.
fn aspect_size(proposed: (u32, u32), last: (u32, u32), aspect: f64) -> (u32, u32) {
  let change = |p: u32, c: u32| (p as f64 - c as f64).abs() / c.max(1) as f64;
  let (w, h) = if change(proposed.0, last.0) >= change(proposed.1, last.1) {
    (proposed.0 as f64, proposed.0 as f64 / aspect)
  } else {
    (proposed.1 as f64 * aspect, proposed.1 as f64)
  };
  ((w.round() as u32).max(320), (h.round() as u32).max(180))
}

fn contains(r: (f64, f64, f64, f64), p: (f64, f64)) -> bool {
  p.0 >= r.0 && p.1 >= r.1 && p.0 < r.0 + r.2 && p.1 < r.1 + r.3
}

impl State {
  /// Load the font fontconfig names for `pattern` (a family, or
  /// "sans-serif"/"monospace") into `slot`, once.
  fn font(slot: &mut Option<Option<overlay::Text>>, pattern: &str) -> bool {
    if slot.is_none() {
      *slot = Some(
        overlay::Text::load(pattern)
          .map_err(|e| log::warn!("overlay font ({pattern}): {e:#}"))
          .ok()
      );
    }
    slot.as_ref().is_some_and(Option::is_some)
  }

  /// The HUD's buttons for the current state.
  fn hud_items(&self) -> Vec<(HudButton, HudAction)> {
    let s = settings::get();
    let b = |icon: &[&'static str], tooltip: &str, on: bool| HudButton {
      icon: icon.to_vec(),
      text: None,
      tooltip: tooltip.into(),
      on,
      danger: false
    };
    let mut items = Vec::new();
    if self.displays.len() > 1 {
      let name = self
        .displays
        .iter()
        .find(|d| d.id == self.active_display)
        .map_or("Display", |d| d.name.as_str());
      items.push((
        HudButton {
          text: Some(name.to_string()),
          ..b(
            &["video-display", "monitor"],
            "Next display (Ctrl+Alt+Shift+1–9 picks one)",
            false
          )
        },
        HudAction::NextDisplay
      ));
    }
    items.push((
      if self.fullscreen {
        b(
          &["view-restore", "view-fullscreen"],
          "Exit full screen (Ctrl+Alt+Shift+F)",
          false
        )
      } else {
        b(
          &["view-fullscreen"],
          "Full screen (Ctrl+Alt+Shift+F)",
          false
        )
      },
      HudAction::Fullscreen
    ));
    items.push((
      b(
        &[
          "view-statistics",
          "office-chart-line",
          "utilities-system-monitor"
        ],
        "Stats (Ctrl+Alt+Shift+S)",
        self.show_stats
      ),
      HudAction::Stats
    ));
    items.push((
      b(
        &["input-mouse", "object-locked"],
        "Lock the pointer, for games (Ctrl+Alt+Shift+L)",
        false
      ),
      HudAction::PointerLock
    ));
    items.push((
      if s.audio_muted {
        b(
          &["audio-volume-muted", "player-volume-muted"],
          "Unmute the host (Ctrl+Alt+Shift+A)",
          true
        )
      } else {
        b(
          &["audio-volume-high", "player-volume"],
          "Mute the host (Ctrl+Alt+Shift+A)",
          false
        )
      },
      HudAction::Mute
    ));
    items.push((
      b(
        &["edit-paste", "klipper", "edit-copy"],
        if s.clipboard_sync {
          "Clipboard sync is on (Ctrl+Alt+Shift+C)"
        } else {
          "Clipboard sync is off (Ctrl+Alt+Shift+C)"
        },
        s.clipboard_sync
      ),
      HudAction::Clipboard
    ));
    items.push((
      HudButton {
        danger: true,
        ..b(
          &["window-close", "dialog-close", "network-disconnect"],
          "Disconnect (Ctrl+Alt+Shift+D)",
          false
        )
      },
      HudAction::Disconnect
    ));
    items
  }

  /// The line under the host's name: the display and the stream's size.
  fn hud_subtitle(&self) -> String {
    let display = self
      .displays
      .iter()
      .find(|d| d.id == self.active_display)
      .map(|d| d.name.clone());
    let size = (self.video.0 > 0).then(|| format!("{}×{}", self.video.0, self.video.1));
    [display, size]
      .into_iter()
      .flatten()
      .collect::<Vec<_>>()
      .join(" · ")
  }

  /// Draw the HUD if it changed (or `force`), or hide it.
  fn update_hud(&mut self, force: bool) {
    if !self.hud.visible || self.locked.is_some() {
      if self.hud.drawn.take().is_some() {
        self.shared.update(|p| p.layers.push((HUD_LAYER, None)));
        self.hud.rect = (0.0, 0.0, 0.0, 0.0);
        if self.show_stats {
          self.show_overlay();
        }
      }
      self.hud.buttons.clear();
      self.hud.rect = (0.0, 0.0, 0.0, 0.0);
      return;
    }
    let (look, generation) = crate::look::current();
    if !Self::font(&mut self.sans, &look.font) {
      return;
    }
    let items = self.hud_items();
    let buttons: Vec<HudButton> = items.iter().map(|i| i.0.clone()).collect();
    let subtitle = self.hud_subtitle();
    let physical = self.physical();
    let key = (
      buttons.clone(),
      self.hud.hover,
      self.title.clone(),
      subtitle.clone(),
      physical,
      generation
    );
    if !force && self.hud.drawn.as_ref() == Some(&key) {
      return;
    }
    let scale = self.scale();
    let font = self.sans.as_ref().unwrap().as_ref().unwrap();
    let style = overlay::Style::new(&look);
    let overlay::HudImage { canvas, bar_h, buttons: rects } = overlay::hud(
      font,
      &self.title,
      &subtitle,
      &buttons,
      self.hud.hover,
      &style,
      scale as f32
    );
    // Centred at the top, 8 points down.
    let x = ((physical.0 as f64 - canvas.w as f64) / 2.0)
      .max(0.0)
      .round();
    let y = (8.0 * scale).round();
    // The bar: a tooltip hanging below it isn't part of it.
    self.hud.rect = (
      x / scale,
      y / scale,
      canvas.w as f64 / scale,
      bar_h as f64 / scale
    );
    self.hud.buttons = rects
      .iter()
      .zip(&items)
      .map(|(r, i)| {
        (
          (
            (x + r.0 as f64) / scale,
            (y + r.1 as f64) / scale,
            r.2 as f64 / scale,
            r.3 as f64 / scale
          ),
          i.1
        )
      })
      .collect();
    let image = LayerImage {
      w: canvas.w as u32,
      h: canvas.h as u32,
      rgba: canvas.rgba,
      x: x as i32,
      y: y as i32
    };
    self
      .shared
      .update(|p| p.layers.push((HUD_LAYER, Some(image))));
    self.hud.drawn = Some(key);
    // The stats move out from under the bar.
    if self.show_stats {
      self.show_overlay();
    }
  }

  /// The notice panel, centred, or hidden.
  fn show_notice(&mut self) {
    let Some(text) = self.notice.clone() else {
      self.shared.update(|p| p.layers.push((NOTICE_LAYER, None)));
      return;
    };
    let (look, _) = crate::look::current();
    if !Self::font(&mut self.sans, &look.font) {
      return;
    }
    let scale = self.scale();
    let font = self.sans.as_ref().unwrap().as_ref().unwrap();
    let icon: &[&str] = if text.starts_with("Connecting") {
      &["network-connect", "network-wired"]
    } else if text.contains("lost") {
      &["network-disconnect", "dialog-warning"]
    } else {
      &["dialog-information", "help-about"]
    };
    let c = overlay::notice(font, icon, &text, &overlay::Style::new(&look), scale as f32);
    let (pw, ph) = self.physical();
    let image = LayerImage {
      x: ((pw as i32 - c.w as i32) / 2).max(0),
      y: ((ph as i32 - c.h as i32) / 2).max(0),
      w: c.w as u32,
      h: c.h as u32,
      rgba: c.rgba
    };
    self
      .shared
      .update(|p| p.layers.push((NOTICE_LAYER, Some(image))));
  }

  fn show_hud(&mut self, pinned: bool) {
    if self.locked.is_some() {
      return;
    }
    self.hud.visible = true;
    self.hud.pinned |= pinned;
    self.hud.hide_at = None;
    self.update_hud(false);
  }

  fn hide_hud(&mut self) {
    self.hud.visible = false;
    self.hud.pinned = false;
    self.hud.hover = None;
    self.hud.hide_at = None;
    self.update_hud(false);
    self.set_over_hud(false);
  }

  fn set_over_hud(&mut self, over: bool) {
    if over != self.over_hud {
      self.over_hud = over;
      self.update_cursor();
    }
  }

  /// Pointer moved (logical position): show the HUD at the top edge,
  /// track hover, schedule hiding once the pointer has moved away. True
  /// if the pointer is over the HUD (the event stays local).
  fn hud_motion(&mut self, pos: (f64, f64)) -> bool {
    self.pointer_pos = pos;
    if self.locked.is_some() {
      return false;
    }
    if pos.1 <= 2.0 && !self.hud.visible {
      self.show_hud(false);
    }
    if !self.hud.visible {
      return false;
    }
    let over = contains(self.hud.rect, pos);
    let hover = self.hud.buttons.iter().position(|(r, _)| contains(*r, pos));
    if hover != self.hud.hover {
      self.hud.hover = hover;
      self.update_hud(false);
    }
    let below = pos.1 > self.hud.rect.1 + self.hud.rect.3 + 24.0;
    if self.hud.pinned || over || !below {
      self.hud.hide_at = None;
    } else if self.hud.hide_at.is_none() {
      self.hud.hide_at = Some(Instant::now() + Duration::from_millis(600));
    }
    self.set_over_hud(over);
    over
  }

  fn hud_click(&mut self) {
    let Some(action) = self
      .hud
      .hover
      .and_then(|i| self.hud.buttons.get(i))
      .map(|b| b.1)
    else {
      return;
    };
    match action {
      HudAction::NextDisplay => {
        if let Some(i) = self
          .displays
          .iter()
          .position(|d| d.id == self.active_display) &&
          let Some(c) = &self.client
        {
          let next = &self.displays[(i + 1) % self.displays.len()];
          c.select_display(next.id);
        }
      }
      HudAction::Fullscreen => self.toggle_fullscreen(),
      HudAction::Stats => self.toggle_stats(),
      HudAction::PointerLock => {
        self.hide_hud();
        self.set_pointer_lock(true);
      }
      HudAction::Mute => settings::update(|s| s.audio_muted = !s.audio_muted),
      HudAction::Clipboard => settings::update(|s| s.clipboard_sync = !s.clipboard_sync),
      HudAction::Disconnect => (self.events)(Event::Disconnect)
    }
    self.update_hud(false);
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
    &mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface,
    output: &wl_output::WlOutput
  ) {
    // The cursor surface enters outputs too.
    if surface != &self.surface {
      return;
    }
    log::debug!(
      "window on {:?}",
      self.outputs.info(output).and_then(|i| i.name)
    );
    let first = self.output.is_none();
    self.output = Some(output.clone());
    self.size_changed_at = Some(Instant::now());
    if first {
      // Fitted before the output was known: fit again for this one.
      self.fitted_for = None;
      self.fit_to_display();
    }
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
    // Sized by the compositor or the user: don't fit over that.
    self.constrained = self.fullscreen ||
      configure.state.intersects(
        WindowState::MAXIMIZED |
          WindowState::TILED_LEFT |
          WindowState::TILED_RIGHT |
          WindowState::TILED_TOP |
          WindowState::TILED_BOTTOM
      );
    self.update_tearing();
    self.report_view();
    // "Keep the window's shape": Wayland has no aspect hint, but a client
    // picks its own size; answer the proposed one with the video's shape.
    // Which side leads comes from the compositor's own proposals: KWin
    // bases each one on the size when the drag began, so the side that
    // isn't dragged never changes in them.
    let proposed = size;
    let size = match self.locked_aspect() {
      Some(_) if self.configured && !self.constrained && proposed == self.proposed => self.logical,
      Some(aspect) if self.configured && !self.constrained => {
        aspect_size(proposed, self.proposed, aspect)
      }
      _ => size
    };
    self.proposed = proposed;
    if !self.configured || size != self.logical {
      self.logical = size;
      self.configured = true;
      self.apply_size();
    }
    self.fit_to_display();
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
          if !self.hud_motion(e.position) && self.locked.is_none() {
            self.motion(e.position);
          }
        }
        PointerEventKind::Leave { .. } => {
          self.pointer_inside = false;
          self.set_over_hud(false);
          if self.hud.visible && !self.hud.pinned {
            self.hud.hide_at = Some(Instant::now() + Duration::from_millis(600));
          }
        }
        PointerEventKind::Motion { .. } => {
          if !self.hud_motion(e.position) && self.locked.is_none() {
            self.motion(e.position);
          }
        }
        PointerEventKind::Press { button, .. } => {
          if self.over_hud {
            if button == 0x110 {
              self.hud_click();
            }
            continue;
          }
          if let Some(b) = evdev_to_button(button) {
            if self.locked.is_none() {
              self.motion(e.position);
            }
            self.buttons_down.push(button);
            self.send(InputEvent::Button { button: b, down: true });
          }
        }
        PointerEventKind::Release { button, .. } => {
          // Pressed over the HUD: the host never saw it.
          let Some(i) = self.buttons_down.iter().position(|&b| b == button) else {
            continue;
          };
          self.buttons_down.swap_remove(i);
          if let Some(b) = evdev_to_button(button) {
            self.send(InputEvent::Button { button: b, down: false });
          }
        }
        PointerEventKind::Axis { .. } if self.over_hud => {}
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

impl Dispatch<WpPresentation, ()> for State {
  fn event(
    state: &mut Self, _: &WpPresentation, event: wp_presentation::Event, _: &(), _: &Connection,
    _: &QueueHandle<Self>
  ) {
    if let wp_presentation::Event::ClockId { clk_id } = event {
      log::debug!("presentation clock {clk_id}");
      state.presentation_clock = clk_id;
    }
  }
}

/// CLOCK_MONOTONIC now, in microseconds.
fn monotonic_us() -> u64 {
  let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
  // SAFETY: valid timespec out-pointer.
  unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
  ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
}

impl Dispatch<WpPresentationFeedback, (u64, u64)> for State {
  fn event(
    state: &mut Self, _: &WpPresentationFeedback, event: wp_presentation_feedback::Event,
    &(capture, decoded): &(u64, u64), _: &Connection, _: &QueueHandle<Self>
  ) {
    let wp_presentation_feedback::Event::Presented {
      tv_sec_hi, tv_sec_lo, tv_nsec, refresh, ..
    } = event
    else {
      log::trace!("presentation feedback: {event:?}");
      return;
    };
    log::trace!("presented {tv_sec_lo}.{tv_nsec:09}");
    if state.presentation_clock != libc::CLOCK_MONOTONIC as u32 {
      return;
    }
    // CLOCK_MONOTONIC → the client's clock (both monotonic, different zero).
    let shown_mono =
      (((tv_sec_hi as u64) << 32) | tv_sec_lo as u64) * 1_000_000 + tv_nsec as u64 / 1000;
    let offset = monotonic_us() as i64 - continuum_core::now_us() as i64;
    let shown = shown_mono as i64 - offset;
    if shown <= 0 {
      return;
    }
    let shown = shown as u64;
    if refresh > 0 {
      *state.shared.vsync.lock().unwrap() = Some((shown, refresh / 1000));
    }
    let mut v = state.shared.shown.lock().unwrap();
    v.push((
      if capture > 0 {
        shown.saturating_sub(capture)
      } else {
        0
      },
      shown.saturating_sub(decoded)
    ));
    if v.len() > 1000 {
      v.drain(..500);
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

#[cfg(test)]
mod tests {
  use super::aspect_size;

  #[test]
  fn keeps_the_shape() {
    // Wider by dragging the right edge: height follows.
    assert_eq!(
      aspect_size((1600, 720), (1280, 720), 16.0 / 9.0),
      (1600, 900)
    );
    // Taller by dragging the bottom edge: width follows.
    assert_eq!(
      aspect_size((1280, 900), (1280, 720), 16.0 / 9.0),
      (1600, 900)
    );
    // A corner: the larger change leads.
    assert_eq!(
      aspect_size((1300, 1000), (1280, 720), 16.0 / 9.0),
      (1778, 1000)
    );
  }
}
