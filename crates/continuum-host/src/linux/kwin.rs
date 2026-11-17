//! KDE virtual display: a KWin output created at exactly the viewer's size
//! through the privileged `zkde_screencast_unstable_v1` protocol (the same
//! thing KRdp uses). It exists independently of the physical monitors, so
//! streaming keeps working while they're asleep or switched off, and the
//! picture maps 1:1 onto the viewer's window.
//!
//! KWin only exposes that protocol (and `org_kde_kwin_fake_input`, used to
//! put the pointer on the virtual output) to executables listed in a
//! `.desktop` file with `X-KDE-Wayland-Interfaces`; see
//! [`install_desktop_file`].
//!
//! KWin's virtual output follows the size its PipeWire stream negotiates, so
//! the capture stream offers exactly the viewer's size and a window resize
//! is a stream renegotiation: the output is resized in place and windows on
//! it stay put. KWin gives such outputs a 60 Hz mode and its output config
//! picks the scale, so the refresh rate and scale are then set through
//! KScreen (`kscreen-doctor`) when it's installed.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use continuum_core::wire::{DisplayInfo, ViewerSize};
use pipewire as pw;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_stream_unstable_v1::{
  self, ZkdeScreencastStreamUnstableV1
};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;

use super::portal::PwCmd;
use crate::capture::{DisplayRegistry, FrameSlot, VIRTUAL_DISPLAY_ID, VirtualDisplay};

/// KWin calls the output "Virtual-<name>".
const OUTPUT_NAME: &str = "Continuum";
const DISPLAY_NAME: &str = "Fit to window";
/// zkde_screencast pointer mode: cursor as PipeWire metadata.
const POINTER_METADATA: u32 = 4;
/// Keep the output this long after the viewer leaves, so a reconnect (or a
/// network hiccup) doesn't shuffle windows around.
const GRACE: Duration = Duration::from_secs(10);
/// Window resizes arrive as a burst; only act on the size it settles at.
const DEBOUNCE: Duration = Duration::from_millis(250);

const DESKTOP_FILE: &str = "dev.continuum.host.desktop";

/// Press and release Enter through KWin's fake input (this binary is
/// granted it by the `.desktop` file). For answering a dialog on a host whose
/// monitors are off, e.g. the portal's "Remote Control Requested".
pub fn press_enter() -> Result<()> {
  let conn = Connection::connect_to_env().context("no Wayland session")?;
  let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
  let qh = queue.handle();
  let fake = globals
    .bind::<OrgKdeKwinFakeInput, _, _>(&qh, 4..=5, ())
    .context("KWin didn't grant org_kde_kwin_fake_input (run --install-desktop-file)")?;
  fake.authenticate("Continuum".into(), "Answer a dialog".into());
  const KEY_ENTER: u32 = 28;
  fake.keyboard_key(KEY_ENTER, 1);
  fake.keyboard_key(KEY_ENTER, 0);
  let mut state = State {
    xdg_manager: None,
    outputs: HashMap::new(),
    events: Vec::new()
  };
  queue.roundtrip(&mut state)?;
  Ok(())
}

/// Write the `.desktop` file that grants this executable the privileged KWin
/// protocols. KWin matches its `Exec` against the client's executable path,
/// so it must name this exact binary.
pub fn install_desktop_file() -> Result<PathBuf> {
  let exe = std::env::current_exe()?.canonicalize()?;
  let dir = dirs::data_dir()
    .context("no XDG data directory")?
    .join("applications");
  std::fs::create_dir_all(&dir)?;
  let path = dir.join(DESKTOP_FILE);
  std::fs::write(
    &path,
    format!(
      "[Desktop Entry]\nType=Application\nName=Continuum Host\nComment=Low-latency remote desktop \
       host\nExec={}\nNoDisplay=true\nX-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1,\
       org_kde_kwin_fake_input,ext_data_control_manager_v1\n",
      exe.display()
    )
  )?;
  // KWin looks the file up through the KService cache.
  let _ = std::process::Command::new("kbuildsycoca6")
    .arg("--noincremental")
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status();
  Ok(path)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Rect {
  x: i32,
  y: i32,
  w: i32,
  h: i32
}

enum Cmd {
  Size(ViewerSize, bool),
  Left
}

/// Handle shared with the server (size reports) and the input sink
/// (pointer placement).
pub struct KwinVirtual {
  tx: mpsc::Sender<Cmd>,
  conn: Connection,
  fake: Option<OrgKdeKwinFakeInput>,
  /// Logical (compositor) rectangle of the live virtual output.
  geometry: Arc<Mutex<Option<Rect>>>
}

impl VirtualDisplay for KwinVirtual {
  fn viewer_size(&self, size: ViewerSize, first: bool) {
    let _ = self.tx.send(Cmd::Size(size, first));
  }

  fn viewer_left(&self) {
    let _ = self.tx.send(Cmd::Left);
  }
}

impl KwinVirtual {
  /// Connect to KWin and start the manager thread. `None` (with a log
  /// message) when not on KDE or not allowed to use the protocol.
  /// `move_windows`: put the desktop's windows on the virtual display while
  /// it's streamed, and back afterwards.
  pub fn start(
    pw_tx: pw::channel::Sender<PwCmd>, registry: DisplayRegistry, slot: FrameSlot, fps: u32,
    move_windows: bool
  ) -> Option<Arc<KwinVirtual>> {
    match Self::try_start(pw_tx, registry, slot, fps, move_windows) {
      Ok(k) => Some(Arc::new(k)),
      Err(e) => {
        log::info!("virtual display unavailable: {e:#}");
        None
      }
    }
  }

  fn try_start(
    pw_tx: pw::channel::Sender<PwCmd>, registry: DisplayRegistry, slot: FrameSlot, fps: u32,
    move_windows: bool
  ) -> Result<KwinVirtual> {
    let conn = Connection::connect_to_env().context("no Wayland session")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let kde = globals
      .contents()
      .with_list(|l| l.iter().any(|g| g.interface.starts_with("org_kde_")));
    if !kde {
      bail!("not a KWin session");
    }
    let screencast = globals
      .bind::<ZkdeScreencastUnstableV1, _, _>(&qh, 2..=4, ())
      .map_err(|_| {
        anyhow::anyhow!(
          "KWin didn't grant zkde_screencast_unstable_v1 to this executable; run `continuum-host \
           --install-desktop-file` once, then restart the host"
        )
      })?;
    let fake = match globals.bind::<OrgKdeKwinFakeInput, _, _>(&qh, 3..=5, ()) {
      Ok(f) => {
        f.authenticate("Continuum".into(), "Remote desktop pointer".into());
        Some(f)
      }
      Err(_) => {
        log::warn!(
          "KWin didn't grant org_kde_kwin_fake_input; the pointer can't be placed on the virtual \
           display"
        );
        None
      }
    };
    let xdg_manager = globals
      .bind::<ZxdgOutputManagerV1, _, _>(&qh, 2..=3, ())
      .ok();
    let mut state = State {
      xdg_manager,
      outputs: HashMap::new(),
      events: Vec::new()
    };
    let existing: Vec<(u32, u32)> = globals.contents().with_list(|l| {
      l.iter()
        .filter(|g| g.interface == "wl_output")
        .map(|g| (g.name, g.version))
        .collect()
    });
    for (name, version) in existing {
      state.add_output(globals.registry(), name, version, &qh);
    }
    queue.roundtrip(&mut state)?;
    let kscreen = in_path("kscreen-doctor");
    log::info!(
      "virtual display available (zkde_screencast v{}, fake input {}, {})",
      screencast.version(),
      if fake.is_some() { "yes" } else { "no" },
      if kscreen {
        "refresh and scale via kscreen-doctor"
      } else {
        "no kscreen-doctor: 60 Hz, scale chosen by KWin"
      }
    );

    // Listed from the start (size 0 until it exists), so a viewer knows to
    // keep its own window size instead of fitting a physical monitor first.
    registry.upsert(placeholder());
    let geometry = Arc::new(Mutex::new(None));
    let (tx, rx) = mpsc::channel();
    let windows_moved = Arc::new(AtomicBool::new(false));
    {
      let moved = windows_moved.clone();
      crate::shutdown::on_exit(move || {
        if moved.swap(false, Ordering::Relaxed) {
          restore_windows();
        }
      });
    }
    let mut manager = Manager {
      conn: conn.clone(),
      screencast,
      qh,
      pw: pw_tx,
      registry,
      slot,
      geometry: geometry.clone(),
      refresh_hz: fps.clamp(30, 240),
      kscreen: in_path("kscreen-doctor"),
      move_windows,
      windows_moved: windows_moved.clone(),
      current: None,
      generation: 0
    };
    if move_windows {
      // A host that died mid-stream may have left its script loaded.
      unload_window_script();
    }
    std::thread::Builder::new()
      .name("kwin".into())
      .spawn(move || {
        if let Err(e) = manager.run(&mut queue, &mut state, &rx) {
          log::error!("virtual display: {e:#}");
        }
        manager.close_current();
      })?;
    Ok(KwinVirtual { tx, conn, fake, geometry })
  }

  /// Put the pointer at a normalized position on the virtual output.
  pub fn move_abs(&self, nx: f32, ny: f32) {
    let (Some(fake), Some(g)) = (&self.fake, *self.geometry.lock().unwrap()) else {
      return;
    };
    // Stay inside the output: its right/bottom edge belongs to the next one.
    let x = g.x as f64 + (nx as f64 * g.w as f64).clamp(0.0, g.w as f64 - 0.5);
    let y = g.y as f64 + (ny as f64 * g.h as f64).clamp(0.0, g.h as f64 - 0.5);
    fake.pointer_motion_absolute(x, y);
    let _ = self.conn.flush();
  }
}

// ---------------------------------------------------------------- Wayland
// state

struct Output {
  wl: wl_output::WlOutput,
  xdg: Option<ZxdgOutputV1>,
  name: String,
  /// Logical (compositor) rectangle.
  rect: Rect,
  /// Current mode: pixel width, height, refresh (mHz).
  mode: (i32, i32, i32),
  appeared: Instant
}

enum StreamEvent {
  Created(u32),
  Failed(String),
  Closed
}

struct State {
  xdg_manager: Option<ZxdgOutputManagerV1>,
  /// By registry name.
  outputs: HashMap<u32, Output>,
  /// (stream generation, event)
  events: Vec<(u64, StreamEvent)>
}

impl State {
  fn add_output(
    &mut self, registry: &wl_registry::WlRegistry, name: u32, version: u32, qh: &QueueHandle<State>
  ) {
    let wl: wl_output::WlOutput = registry.bind(name, version.min(4), qh, name);
    let xdg = self
      .xdg_manager
      .as_ref()
      .map(|m| m.get_xdg_output(&wl, qh, name));
    self.outputs.insert(
      name,
      Output {
        wl,
        xdg,
        name: String::new(),
        rect: Rect::default(),
        mode: (0, 0, 0),
        appeared: Instant::now()
      }
    );
  }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
  fn event(
    state: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event,
    _: &GlobalListContents, _: &Connection, qh: &QueueHandle<Self>
  ) {
    match event {
      wl_registry::Event::Global { name, interface, version } if interface == "wl_output" => {
        state.add_output(registry, name, version, qh);
      }
      wl_registry::Event::GlobalRemove { name } => {
        if let Some(o) = state.outputs.remove(&name) {
          if let Some(x) = o.xdg {
            x.destroy();
          }
          if o.wl.version() >= 3 {
            o.wl.release();
          }
        }
      }
      _ => {}
    }
  }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
  fn event(
    state: &mut Self, _: &wl_output::WlOutput, event: wl_output::Event, id: &u32, _: &Connection,
    _: &QueueHandle<Self>
  ) {
    let Some(o) = state.outputs.get_mut(id) else {
      return;
    };
    match event {
      wl_output::Event::Name { name } => o.name = name,
      wl_output::Event::Mode { flags: WEnum::Value(flags), width, height, refresh }
        if flags.contains(wl_output::Mode::Current) =>
      {
        o.mode = (width, height, refresh);
      }
      _ => {}
    }
  }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
  fn event(
    state: &mut Self, _: &ZxdgOutputV1, event: zxdg_output_v1::Event, id: &u32, _: &Connection,
    _: &QueueHandle<Self>
  ) {
    let Some(o) = state.outputs.get_mut(id) else {
      return;
    };
    match event {
      zxdg_output_v1::Event::LogicalPosition { x, y } => {
        o.rect.x = x;
        o.rect.y = y;
      }
      zxdg_output_v1::Event::LogicalSize { width, height } => {
        o.rect.w = width;
        o.rect.h = height;
      }
      zxdg_output_v1::Event::Name { name } if o.name.is_empty() => o.name = name,
      _ => {}
    }
  }
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, u64> for State {
  fn event(
    state: &mut Self, _: &ZkdeScreencastStreamUnstableV1,
    event: zkde_screencast_stream_unstable_v1::Event, generation: &u64, _: &Connection,
    _: &QueueHandle<Self>
  ) {
    let ev = match event {
      zkde_screencast_stream_unstable_v1::Event::Created { node } => StreamEvent::Created(node),
      zkde_screencast_stream_unstable_v1::Event::Failed { error } => StreamEvent::Failed(error),
      zkde_screencast_stream_unstable_v1::Event::Closed => StreamEvent::Closed,
      _ => return
    };
    state.events.push((*generation, ev));
  }
}

delegate_noop!(State: ignore ZxdgOutputManagerV1);
delegate_noop!(State: ignore ZkdeScreencastUnstableV1);
delegate_noop!(State: ignore OrgKdeKwinFakeInput);

// ---------------------------------------------------------------- manager

/// What the viewer asked for, in KWin's terms.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Target {
  /// Logical size (pixels / scale).
  logical: (i32, i32),
  scale: f64,
  /// Output refresh rate: the viewer screen's, so frames land evenly on its
  /// refreshes (no 144-on-120 Hz judder).
  refresh_hz: u32
}

impl Target {
  /// `default_hz` when the viewer doesn't report its refresh rate.
  fn from_viewer(v: ViewerSize, default_hz: u32) -> Target {
    let scale = if v.scale.is_finite() {
      (v.scale as f64).clamp(1.0, 4.0)
    } else {
      1.0
    };
    // Pixel width a multiple of 8 (KScreen's CVT custom modes round widths
    // to 8, so other widths never get their refresh rate set) and height
    // even (4:2:0 chroma). Viewers letterbox the few pixels of difference.
    let dim = |px: u32, align: u32| {
      let px = px.clamp(320, 8192);
      let mut l = (px as f64 / scale).floor() as i32;
      while l > 1 && ((l as f64 * scale).round() as u32) % align != 0 {
        l -= 1;
      }
      l
    };
    Target {
      logical: (dim(v.width, 8), dim(v.height, 2)),
      scale,
      refresh_hz: match v.refresh_hz {
        24..=360 => v.refresh_hz as u32,
        _ => default_hz
      }
    }
  }

  fn pixels(&self) -> (u32, u32) {
    (
      (self.logical.0 as f64 * self.scale).round() as u32,
      (self.logical.1 as f64 * self.scale).round() as u32
    )
  }
}

struct Stream {
  proxy: ZkdeScreencastStreamUnstableV1,
  generation: u64,
  target: Target,
  node: Option<u32>,
  requested: Instant,
  /// Refresh/scale application through KScreen: attempts since the output
  /// last matched `target`, and when to try next.
  apply_attempts: u32,
  next_apply: Instant,
  /// Stale custom modes were removed for `target`.
  cleaned: bool
}

struct Manager {
  conn: Connection,
  screencast: ZkdeScreencastUnstableV1,
  qh: QueueHandle<State>,
  pw: pw::channel::Sender<PwCmd>,
  registry: DisplayRegistry,
  slot: FrameSlot,
  geometry: Arc<Mutex<Option<Rect>>>,
  /// Output refresh rate when the viewer doesn't report one (Hz).
  refresh_hz: u32,
  /// `kscreen-doctor` is available to set refresh rate and scale.
  kscreen: bool,
  /// Move windows onto the virtual display while streaming, and back.
  move_windows: bool,
  /// Shared with the exit hook, which puts windows back on SIGTERM.
  windows_moved: Arc<AtomicBool>,
  current: Option<Stream>,
  generation: u64
}

impl Manager {
  fn run(
    &mut self, queue: &mut EventQueue<State>, state: &mut State, rx: &mpsc::Receiver<Cmd>
  ) -> Result<()> {
    let mut wanted: Option<(Target, Instant)> = None;
    let mut select_when_live = false;
    let mut close_at: Option<Instant> = None;
    loop {
      // Wait for compositor events, or 50 ms so commands are picked up.
      self.conn.flush()?;
      if let Some(guard) = queue.prepare_read() {
        let mut pfd = libc::pollfd {
          fd: guard.connection_fd().as_fd().as_raw_fd(),
          events: libc::POLLIN,
          revents: 0
        };
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut pfd, 1, 50) } > 0 {
          match guard.read() {
            Ok(_) => {}
            Err(wayland_client::backend::WaylandError::Io(e))
              if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into())
          }
        }
      }
      queue.dispatch_pending(state)?;
      let now = Instant::now();

      loop {
        match rx.try_recv() {
          Ok(Cmd::Size(size, first)) => {
            close_at = None;
            select_when_live |= first;
            wanted = Some((Target::from_viewer(size, self.refresh_hz), now + DEBOUNCE));
          }
          Ok(Cmd::Left) => {
            close_at = Some(now + GRACE);
            wanted = None;
            select_when_live = false;
          }
          Err(mpsc::TryRecvError::Empty) => break,
          Err(mpsc::TryRecvError::Disconnected) => return Ok(())
        }
      }

      if let Some((target, at)) = wanted &&
        now >= at
      {
        wanted = None;
        match self.current.as_mut() {
          Some(c) if c.target == target => {}
          // Resize in place by renegotiating the stream.
          Some(c) => {
            let (w, h) = target.pixels();
            let resized = c.target.pixels() != (w, h);
            log::info!(
              "virtual display now {w}x{h} at scale {}, {} Hz",
              target.scale,
              target.refresh_hz
            );
            c.target = target;
            c.apply_attempts = 0;
            c.cleaned = false;
            // Let the stream renegotiation land first.
            c.next_apply = now + Duration::from_millis(300);
            if resized && c.node.is_some() {
              let _ = self
                .pw
                .send(PwCmd::Resize { display: VIRTUAL_DISPLAY_ID, size: (w, h) });
            }
          }
          None => self.create(target)
        }
        if select_when_live && self.live() {
          self.select();
          select_when_live = false;
        }
      }

      for (generation, ev) in std::mem::take(&mut state.events) {
        let is_current = self
          .current
          .as_ref()
          .is_some_and(|c| c.generation == generation);
        match ev {
          StreamEvent::Created(node) if is_current => {
            let c = self.current.as_mut().unwrap();
            c.node = Some(node);
            log::info!("virtual display ready on PipeWire node {node}");
            let _ = self.pw.send(PwCmd::Add {
              display: VIRTUAL_DISPLAY_ID,
              node,
              size: Some(c.target.pixels())
            });
            self.publish(state, now);
            if select_when_live {
              self.select();
              select_when_live = false;
            }
          }
          StreamEvent::Failed(e) => {
            log::error!("KWin refused the virtual display: {e}");
            if is_current {
              self.current = None;
              self.drop_display();
            }
          }
          StreamEvent::Closed if is_current => {
            log::info!("KWin closed the virtual display");
            self.current = None;
            self.drop_display();
          }
          _ => {}
        }
      }

      if close_at.is_some_and(|t| now >= t) {
        close_at = None;
        log::info!("viewer gone; removing the virtual display");
        self.close_current();
      }

      self.publish(state, now);
    }
  }

  fn live(&self) -> bool {
    self.current.as_ref().is_some_and(|c| c.node.is_some())
  }

  fn create(&mut self, target: Target) {
    self.generation += 1;
    // The size given here is only the initial mode; the stream negotiation
    // sets the real one.
    let (w, h) = target.pixels();
    let (w, h) = (w as i32, h as i32);
    let proxy = if self.screencast.version() >= 4 {
      self.screencast.stream_virtual_output_with_description(
        OUTPUT_NAME.into(),
        "Continuum viewer".into(),
        w,
        h,
        target.scale,
        POINTER_METADATA,
        &self.qh,
        self.generation
      )
    } else {
      self.screencast.stream_virtual_output(
        OUTPUT_NAME.into(),
        w,
        h,
        target.scale,
        POINTER_METADATA,
        &self.qh,
        self.generation
      )
    };
    log::info!(
      "creating virtual display {w}x{h} at scale {}, {} Hz",
      target.scale,
      target.refresh_hz
    );
    let now = Instant::now();
    self.current = Some(Stream {
      proxy,
      generation: self.generation,
      target,
      node: None,
      requested: now,
      apply_attempts: 0,
      next_apply: now + Duration::from_millis(300),
      cleaned: false
    });
  }

  fn select(&self) {
    self.slot.select(VIRTUAL_DISPLAY_ID);
  }

  /// Track the virtual output's position (input mapping), set its refresh
  /// rate and scale, and keep its display-list entry current.
  fn publish(&mut self, state: &State, now: Instant) {
    let Some(c) = self.current.as_ref().filter(|c| c.node.is_some()) else {
      return;
    };
    let named = state
      .outputs
      .values()
      .find(|o| o.name.contains(OUTPUT_NAME) && o.rect.w > 0);
    // Older KWin may not name it; fall back to the output that appeared
    // after we asked for it.
    let output = named.or_else(|| {
      state
        .outputs
        .values()
        .filter(|o| o.appeared >= c.requested && o.rect.w > 0)
        .max_by_key(|o| o.appeared)
    });
    let rect = output.map(|o| o.rect);
    {
      let mut g = self.geometry.lock().unwrap();
      if *g != rect {
        if let (Some(r), Some(o)) = (rect, output) {
          log::info!(
            "virtual display is output \"{}\" at {},{}: {}x{} logical, mode {}x{}@{:.2}",
            o.name,
            r.x,
            r.y,
            r.w,
            r.h,
            o.mode.0,
            o.mode.1,
            o.mode.2 as f64 / 1000.0
          );
        }
        *g = rect;
      }
    }
    let target = c.target;
    let (w, h) = target.pixels();
    let r = rect.unwrap_or_default();
    self.registry.upsert(DisplayInfo {
      id: VIRTUAL_DISPLAY_ID,
      name: DISPLAY_NAME.into(),
      x: r.x,
      y: r.y,
      width: w,
      height: h,
      is_virtual: true
    });

    // KWin sizes the output from the stream but gives it a 60 Hz mode, its
    // output config picks the scale, and it re-applies its saved mode
    // whenever outputs change. Set mode (at the stream rate) and scale
    // through KScreen, which also updates that saved config, and re-apply
    // until the output matches.
    let Some(o) = output else { return };
    let hz = target.refresh_hz;
    let done = (o.mode.0 as u32, o.mode.1 as u32) == (w, h) &&
      (o.mode.2 - hz as i32 * 1000).abs() < 1000 &&
      (r.w, r.h) == target.logical;
    let name = o.name.clone();
    let kscreen = self.kscreen;
    let c = self.current.as_mut().unwrap();
    if done {
      c.apply_attempts = 0;
      if kscreen && !c.cleaned {
        c.cleaned = true;
        remove_stale_modes(&name, (w, h), hz);
      }
      // Once the output has its final size, bring the desktop onto it.
      if self.move_windows && !self.windows_moved.load(Ordering::Relaxed) {
        self
          .windows_moved
          .store(move_windows_to(&name), Ordering::Relaxed);
      }
      return;
    }
    if !kscreen || now < c.next_apply || c.apply_attempts >= 6 {
      return;
    }
    c.apply_attempts += 1;
    c.next_apply = now + Duration::from_millis(1500);
    let attempt = c.apply_attempts;
    self.apply_mode(&name, target, attempt);
  }

  fn apply_mode(&self, output: &str, t: Target, attempt: u32) {
    let (w, h) = t.pixels();
    let hz = t.refresh_hz;
    log::info!(
      "setting {output} to {w}x{h}@{hz} scale {}{}",
      t.scale,
      if attempt > 1 {
        format!(" (attempt {attempt})")
      } else {
        String::new()
      }
    );
    // A custom mode can only be selected once it exists, so add it in a
    // separate call.
    let exists = stored_custom_modes(output)
      .iter()
      .any(|&m| same_mode(m, (w, h), hz));
    if !exists {
      kscreen_doctor(&[format!(
        "output.{output}.addCustomMode.{w}.{h}.{}.full",
        hz * 1000
      )]);
    }
    kscreen_doctor(&[
      format!("output.{output}.mode.{w}x{h}@{hz}"),
      format!("output.{output}.scale.{}", t.scale)
    ]);
  }

  fn close_current(&mut self) {
    // Put windows back on their monitors before the output disappears
    // (KWin would otherwise pile them onto one).
    if self.windows_moved.swap(false, Ordering::Relaxed) {
      restore_windows();
    }
    if let Some(s) = self.current.take() {
      s.proxy.close();
    }
    let _ = self.conn.flush();
    self.drop_display();
  }

  fn drop_display(&self) {
    let _ = self.pw.send(PwCmd::Remove { display: VIRTUAL_DISPLAY_ID });
    *self.geometry.lock().unwrap() = None;
    self.registry.upsert(placeholder());
    if self.slot.active() == VIRTUAL_DISPLAY_ID &&
      let Some(id) = self.registry.first_physical()
    {
      self.slot.select(id);
    }
  }
}

/// Custom modes KWin saved for `connector` (pixels and refresh in mHz), in
/// the order KScreen indexes them. Read from KWin's output config.
fn stored_custom_modes(connector: &str) -> Vec<(u32, u32, u32)> {
  let Some(path) = dirs::config_dir().map(|d| d.join("kwinoutputconfig.json")) else {
    return Vec::new();
  };
  let Ok(text) = std::fs::read_to_string(path) else {
    return Vec::new();
  };
  let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
    return Vec::new();
  };
  let outputs = json
    .as_array()
    .into_iter()
    .flatten()
    .filter(|sec| sec["name"] == "outputs")
    .filter_map(|sec| sec["data"].as_array())
    .flatten();
  let Some(entry) = outputs.filter(|o| o["connectorName"] == connector).last() else {
    return Vec::new();
  };
  let u = |v: &serde_json::Value| v.as_u64().unwrap_or(0);
  entry["customModes"]
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(|m| {
      if let Some(c) = m.get("cvt") {
        let total = u(&c["htotal"]) * u(&c["vtotal"]);
        let refresh = (u(&c["clock"]) * 1_000_000).checked_div(total)?;
        Some((
          u(&c["hdisplay"]) as u32,
          u(&c["vdisplay"]) as u32,
          refresh as u32
        ))
      } else {
        let b = m.get("basic")?;
        Some((
          u(&b["width"]) as u32,
          u(&b["height"]) as u32,
          u(&b["refreshRate"]) as u32
        ))
      }
    })
    .collect()
}

fn same_mode(m: (u32, u32, u32), size: (u32, u32), hz: u32) -> bool {
  (m.0, m.1) == size && m.2.abs_diff(hz * 1000) < 1000
}

/// Drop custom modes left over from earlier window sizes so KWin's list
/// (and saved config) doesn't grow with every resize.
fn remove_stale_modes(output: &str, size: (u32, u32), hz: u32) {
  let modes = stored_custom_modes(output);
  let stale: Vec<usize> = (0..modes.len())
    .filter(|&i| !same_mode(modes[i], size, hz))
    .collect();
  if stale.is_empty() {
    return;
  }
  log::info!(
    "removing {} stale custom mode(s) from {output}",
    stale.len()
  );
  // Highest index first so the remaining indices stay valid.
  for i in stale.into_iter().rev() {
    kscreen_doctor(&[format!("output.{output}.removeCustomMode.{i}")]);
  }
}

fn kscreen_doctor(args: &[String]) {
  match std::process::Command::new("kscreen-doctor")
    .args(args)
    .output()
  {
    Ok(o) if o.status.success() => {}
    Ok(o) => log::warn!(
      "kscreen-doctor {args:?}: {} {}",
      o.status,
      String::from_utf8_lossy(&o.stderr).trim()
    ),
    Err(e) => log::warn!("running kscreen-doctor: {e}")
  }
}

// ---------------------------------------------------------------- windows

const WINDOW_SCRIPT: &str = "continuum-move-windows";
/// Global shortcut the script registers; invoking it puts windows back.
const RESTORE_SHORTCUT: &str = "Continuum: restore windows";

/// `busctl --user call ...`; stdout on success.
fn busctl(args: &[&str]) -> Option<String> {
  let out = std::process::Command::new("busctl")
    .arg("--user")
    .arg("call")
    .args(args)
    .output()
    .ok()?;
  if !out.status.success() {
    log::warn!(
      "busctl call {}: {}",
      args.join(" "),
      String::from_utf8_lossy(&out.stderr).trim()
    );
    return None;
  }
  Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// KWin script: remember each normal window's monitor, move it to `output`,
/// and register a shortcut that moves the ones we moved back.
fn window_script(output: &str) -> String {
  let target = serde_json::to_string(output).unwrap_or_else(|_| "\"\"".into());
  format!(
    r#"const target = workspace.screens.find(o => o.name === {target});
const orig = {{}};
if (target) {{
  for (const w of workspace.windowList()) {{
    if (!w.normalWindow || w.skipTaskbar || w.output === target) continue;
    orig[String(w.internalId)] = w.output.name;
    workspace.sendClientToScreen(w, target);
  }}
}}
registerShortcut({shortcut}, "Continuum: put windows back after streaming", "", function () {{
  for (const w of workspace.windowList()) {{
    const name = orig[String(w.internalId)];
    if (!name) continue;
    const out = workspace.screens.find(o => o.name === name);
    if (out && w.output !== out) workspace.sendClientToScreen(w, out);
  }}
}});
"#,
    shortcut = serde_json::to_string(RESTORE_SHORTCUT).unwrap()
  )
}

/// Move the desktop's windows onto `output` (the virtual display).
fn move_windows_to(output: &str) -> bool {
  let dir = std::env::var_os("XDG_RUNTIME_DIR")
    .map(PathBuf::from)
    .unwrap_or_else(std::env::temp_dir);
  let path = dir.join(format!("{WINDOW_SCRIPT}.js"));
  if let Err(e) = std::fs::write(&path, window_script(output)) {
    log::warn!("writing {}: {e}", path.display());
    return false;
  }
  unload_window_script();
  let path = path.to_string_lossy();
  let Some(reply) = busctl(&[
    "org.kde.KWin",
    "/Scripting",
    "org.kde.kwin.Scripting",
    "loadScript",
    "ss",
    &path,
    WINDOW_SCRIPT
  ]) else {
    return false;
  };
  // "i <id>"
  let Some(id) = reply
    .split_whitespace()
    .nth(1)
    .and_then(|s| s.parse::<i32>().ok())
    .filter(|&id| id >= 0)
  else {
    log::warn!("KWin didn't load the window script ({})", reply.trim());
    return false;
  };
  let ok = busctl(&[
    "org.kde.KWin",
    &format!("/Scripting/Script{id}"),
    "org.kde.kwin.Script",
    "run"
  ])
  .is_some();
  if ok {
    log::info!("moved the desktop's windows to {output}");
  }
  ok
}

/// Put windows back where they were (and drop the script).
fn restore_windows() {
  busctl(&[
    "org.kde.kglobalaccel",
    "/component/kwin",
    "org.kde.kglobalaccel.Component",
    "invokeShortcut",
    "s",
    RESTORE_SHORTCUT
  ]);
  // The shortcut runs asynchronously inside KWin.
  std::thread::sleep(Duration::from_millis(300));
  unload_window_script();
  log::info!("moved windows back to their monitors");
}

fn unload_window_script() {
  let _ = std::process::Command::new("busctl")
    .args([
      "--user",
      "call",
      "org.kde.KWin",
      "/Scripting",
      "org.kde.kwin.Scripting",
      "unloadScript",
      "s",
      WINDOW_SCRIPT
    ])
    .output();
}

/// The virtual display's list entry while no output exists.
fn placeholder() -> DisplayInfo {
  DisplayInfo {
    id: VIRTUAL_DISPLAY_ID,
    name: DISPLAY_NAME.into(),
    x: 0,
    y: 0,
    width: 0,
    height: 0,
    is_virtual: true
  }
}

fn in_path(bin: &str) -> bool {
  std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn target_aligns_pixels() {
    let t = Target::from_viewer(
      ViewerSize {
        width: 3024,
        height: 1890,
        scale: 2.0,
        refresh_hz: 120
      },
      144
    );
    assert_eq!(t.logical, (1512, 945));
    assert_eq!(t.pixels(), (3024, 1890));
    let t = Target::from_viewer(
      ViewerSize {
        width: 1281,
        height: 721,
        scale: 1.0,
        refresh_hz: 0
      },
      144
    );
    assert_eq!(t.pixels(), (1280, 720));
    let t = Target::from_viewer(
      ViewerSize {
        width: 2253,
        height: 1267,
        scale: 1.0,
        refresh_hz: 60
      },
      144
    );
    assert_eq!(t.pixels(), (2248, 1266));
    assert_eq!(t.refresh_hz, 60, "viewer's rate wins");
    let t = Target::from_viewer(
      ViewerSize { width: 800, height: 600, scale: 1.0, refresh_hz: 0 },
      144
    );
    assert_eq!(t.refresh_hz, 144, "unknown: host default");
  }
}
