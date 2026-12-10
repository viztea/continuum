//! The app's windows, with GPUI (through gpui-kit's components): the home
//! window, Settings and the host log. Stream windows aren't GPUI windows:
//! they're plain Wayland surfaces Vulkan presents into (see `stream`).
//!
//! State lives in two places: [`Core`], a GPUI global with the app's logic
//! (streams, hosting, the tray, the windows), and [`Model`], an entity with
//! what the windows show, which they observe. Other threads (streams, the
//! tray, settings changes, signals) [`post`] messages to a foreground task.

pub mod home;
mod icons;
pub mod log;
pub mod prefs;
mod theme;

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui_kit::*;
use ksni::blocking::TrayMethods;

use crate::discovery::Discovery;
use crate::host_service::{self, HostService};
use crate::stream::{self, Event, Stream};
use crate::tray::{Action, AppTray, HostSection, StreamSection};
use crate::{desktop, lan, settings};

/// Messages from other threads to the UI thread.
pub enum Msg {
  Stream(u64, Event),
  /// A stream finished opening (or failed to).
  Opened(u64, Result<Stream, String>),
  Tray(Action),
  SettingsChanged,
  Quit
}

static TX: OnceLock<UnboundedSender<Msg>> = OnceLock::new();

/// Send a message to the UI thread (from any thread).
pub fn post(msg: Msg) {
  if let Some(tx) = TX.get() {
    let _ = tx.unbounded_send(msg);
  }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
  Home,
  Connecting,
  Streaming
}

#[derive(Clone, Debug, PartialEq)]
pub struct HostRow {
  /// A section title ("On this network", "Recent") rather than a host.
  pub header: bool,
  pub name: String,
  pub detail: String,
  pub address: String,
  pub recent: bool,
  /// This PC's own host (listed last; connecting streams this screen).
  pub this_pc: bool
}

/// What the windows show.
#[derive(Default)]
pub struct Model {
  pub hosts: Vec<HostRow>,
  pub subtitle: String,
  pub error: String,
  /// "Connecting to …" while a stream starts.
  pub status: String,
  /// Hosting line on the home window (empty: off), and its state:
  /// 0 waiting, 1 streaming, 2 starting, 3 stopped.
  pub hosting: String,
  pub hosting_state: u8,
  pub host: host_service::Status
}

/// The app's logic and long-lived parts.
pub struct Core {
  pub model: Entity<Model>,
  pub host: HostService,
  discovery: Discovery,
  stream: Arc<Mutex<Option<Stream>>>,
  pub phase: Phase,
  /// Identifies the current stream's events.
  generation: u64,
  /// (name, address as asked for) of the stream being opened.
  target: Option<(String, String)>,
  /// Reconnecting after a lost connection: attempts made so far.
  reconnect: Option<u32>,
  /// Viewers of this PC (addresses) and the last refusal already seen, for
  /// notifications; None until the first host status.
  seen_viewers: Option<Vec<String>>,
  seen_refusal: Option<std::time::Instant>,
  /// Quitting: nothing may bring the tray item back meanwhile.
  quitting: bool,
  tray: Option<ksni::blocking::Handle<AppTray>>,
  /// The open stream, for the tray's Stream menu.
  stream_view: StreamSection,
  host_serial: u64,
  discovered: Vec<crate::discovery::Host>,
  home: Option<AnyWindowHandle>,
  settings_window: Option<AnyWindowHandle>,
  /// The open Settings window's page selection.
  pub settings_state: Option<WeakEntity<gpui_kit::component::setting::SettingsState>>,
  log_window: Option<AnyWindowHandle>
}

impl Global for Core {}

pub fn core(cx: &App) -> &Core {
  cx.global::<Core>()
}

gpui_kit::actions!(
  continuum,
  [
    QuitApp,
    OpenSettings,
    RefreshHosts,
    CloseWindow,
    /// The home window's address field.
    AskAddress,
    /// The home window's host list.
    SelectNext,
    SelectPrevious,
    ConnectSelected
  ]
);

/// The app's own windows' shortcuts (the Shortcuts page lists them).
pub const APP_SHORTCUTS: [(&str, &str); 6] = [
  ("↑ ↓ Enter", "Choose a host and connect"),
  ("Ctrl+L", "Connect to a name or address"),
  ("F5", "Refresh the host list"),
  ("Ctrl+,", "Settings"),
  ("Ctrl+W", "Close the window"),
  ("Ctrl+Q", "Quit Continuum")
];

fn bind_keys(cx: &mut App) {
  cx.bind_keys([
    KeyBinding::new("ctrl-q", QuitApp, None),
    KeyBinding::new("ctrl-,", OpenSettings, None),
    KeyBinding::new("f5", RefreshHosts, None),
    KeyBinding::new("ctrl-r", RefreshHosts, None),
    KeyBinding::new("ctrl-w", CloseWindow, None),
    KeyBinding::new("ctrl-l", AskAddress, None),
    // The address field's own up, down and enter come first while it has
    // focus.
    KeyBinding::new("down", SelectNext, Some("Home")),
    KeyBinding::new("up", SelectPrevious, Some("Home")),
    KeyBinding::new("enter", ConnectSelected, Some("Home"))
  ]);
  cx.on_action(|_: &QuitApp, cx| quit(cx));
  cx.on_action(|_: &OpenSettings, cx| open_settings(None, cx));
  cx.on_action(|_: &RefreshHosts, cx| refresh_hosts(cx));
  cx.on_action(|_: &CloseWindow, cx| {
    let Some(window) = cx.active_window() else {
      return;
    };
    // As its close button does.
    if core(cx).home == Some(window) {
      home_closed(cx);
    }
    // After this dispatch: the window is checked out while its key event
    // is handled, so updating it now fails.
    cx.defer(move |cx| {
      let _ = window.update(cx, |_, window, _| window.remove_window());
    });
  });
}

/// Start the UI: windows, polling, the message loop.
pub fn start(cx: &mut App, background: bool, address: Option<String>) {
  gpui_kit::init(cx);
  let (look, mut seen) = crate::look::current();
  theme::apply(&look, cx);
  // Follow the desktop when its colours or fonts change.
  cx.spawn(async move |cx| {
    loop {
      cx.background_executor()
        .timer(std::time::Duration::from_secs(2))
        .await;
      let (look, generation) = crate::look::current();
      if generation != seen {
        seen = generation;
        cx.update(|cx| theme::apply(&look, cx));
      }
    }
  })
  .detach();
  bind_keys(cx);

  let (tx, mut rx) = unbounded::<Msg>();
  let _ = TX.set(tx);
  let model = cx.new(|_| Model::default());
  cx.set_global(Core {
    model,
    host: HostService::start(|| {}),
    discovery: Discovery::start(|| {}),
    stream: Arc::new(Mutex::new(None)),
    phase: Phase::Home,
    generation: 0,
    target: None,
    reconnect: None,
    seen_viewers: None,
    seen_refusal: None,
    quitting: false,
    tray: None,
    stream_view: StreamSection::default(),
    host_serial: u64::MAX,
    discovered: Vec::new(),
    home: None,
    settings_window: None,
    settings_state: None,
    log_window: None
  });
  settings::subscribe(|_| post(Msg::SettingsChanged));

  cx.spawn(async move |cx| {
    while let Some(msg) = rx.next().await {
      cx.update(|cx| handle(msg, cx));
    }
  })
  .detach();
  // Discovery and the host status change on other threads: poll.
  cx.spawn(async move |cx| {
    loop {
      cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
      cx.update(|cx| {
        refresh_hosts(cx);
        refresh_host(false, cx);
      });
    }
  })
  .detach();

  refresh_hosts(cx);
  refresh_host(true, cx);
  host_service::set_open_at_login(settings::get().host.open_at_login);
  // `continuum <host>` opens just the stream (the home window comes when it
  // ends); `--background` with hosting on starts in the tray.
  if address.is_none() && !(background && settings::get().host.enabled) {
    open_home(cx);
  }
  if std::env::var_os("CONTINUUM_OPEN_SETTINGS").is_some() {
    let page = std::env::var("CONTINUUM_SETTINGS_PAGE").ok();
    open_settings(page.as_deref(), cx);
  }
  if let Some(a) = address {
    connect(&a, None, cx);
  }
}

fn handle(msg: Msg, cx: &mut App) {
  match msg {
    Msg::Stream(generation, e) => stream_event(generation, e, cx),
    Msg::Opened(generation, result) => stream_opened(generation, result, cx),
    Msg::Tray(a) => tray_action(a, cx),
    Msg::SettingsChanged => settings_changed(cx),
    Msg::Quit => quit(cx)
  }
}

/// Disconnect, stop the host, remove the tray item, and quit.
pub fn quit(cx: &mut App) {
  let c = cx.global_mut::<Core>();
  if std::mem::replace(&mut c.quitting, true) {
    return;
  }
  if let Some(s) = c.stream.lock().unwrap().take() {
    s.close();
  }
  c.host.stop_and_wait();
  if let Some(t) = c.tray.take() {
    t.shutdown().wait();
  }
  cx.quit();
}

fn set_model(cx: &mut App, f: impl FnOnce(&mut Model)) {
  let model = core(cx).model.clone();
  model.update(cx, |m, cx| {
    f(m);
    cx.notify();
  });
}

// MARK: windows

fn window_options(title: &str, dims: Size<Pixels>, cx: &App) -> WindowOptions {
  WindowOptions {
    titlebar: Some(TitlebarOptions {
      title: Some(title.to_string().into()),
      ..Default::default()
    }),
    window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, dims, cx))),
    app_id: Some(desktop::APP_ID.to_string()),
    window_min_size: Some(size(px(420.), px(340.))),
    ..Default::default()
  }
}

/// Bring a window forward if it's still open.
fn activate(handle: Option<AnyWindowHandle>, cx: &mut App) -> bool {
  handle.is_some_and(|h| {
    h.update(cx, |_, window, _| window.activate_window())
      .is_ok()
  })
}

pub fn open_home(cx: &mut App) {
  if activate(core(cx).home, cx) {
    return;
  }
  let options = window_options("Continuum", size(px(520.), px(580.)), cx);
  let task = gpui_kit::open_window(options, cx, home::HomeView::build);
  cx.spawn(async move |cx| {
    if let Ok((handle, _)) = task.await {
      cx.update(|cx| cx.global_mut::<Core>().home = Some(handle));
      // A viewer is likely: make the Vulkan objects now (~0.35 s) rather
      // than when a host is clicked. GPUI made its one instance for this
      // window, so this can't race it (see `stream::gpu`).
      let _ = std::thread::Builder::new()
        .name("vulkan-setup".into())
        .spawn(stream::init_vulkan);
    }
  })
  .detach();
}

pub fn open_settings(page: Option<&str>, cx: &mut App) {
  let page = page.map(str::to_string);
  if let Some(h) = core(cx).settings_window &&
    h.update(cx, |_, window, cx| {
      window.activate_window();
      if let Some(p) = &page {
        prefs::select_page(p, window, cx);
      }
    })
    .is_ok()
  {
    return;
  }
  let options = window_options("Configure Continuum", size(px(880.), px(600.)), cx);
  let task = gpui_kit::open_window(options, cx, move |window, cx| {
    prefs::SettingsView::build(page.as_deref(), window, cx)
  });
  cx.spawn(async move |cx| {
    if let Ok((handle, _)) = task.await {
      cx.update(|cx| cx.global_mut::<Core>().settings_window = Some(handle));
    }
  })
  .detach();
}

pub fn open_log(cx: &mut App) {
  if activate(core(cx).log_window, cx) {
    return;
  }
  let options = window_options("Host Log", size(px(760.), px(420.)), cx);
  let task = gpui_kit::open_window(options, cx, log::LogView::build);
  cx.spawn(async move |cx| {
    if let Ok((handle, _)) = task.await {
      cx.update(|cx| cx.global_mut::<Core>().log_window = Some(handle));
    }
  })
  .detach();
}

/// Closing the home window: keep running while hosting (in the tray) or
/// streaming; otherwise quit.
pub fn home_closed(cx: &mut App) {
  cx.global_mut::<Core>().home = None;
  if !settings::get().host.enabled && core(cx).phase == Phase::Home {
    quit(cx);
  }
}

// MARK: home

pub fn refresh_hosts(cx: &mut App) {
  let mut found = core(cx).discovery.hosts();
  let me = core(cx).host.fingerprint();
  let is_me = |h: &crate::discovery::Host| me.is_some() && h.fingerprint == me;
  found.sort_by_key(|h| is_me(h));
  let s = settings::get();
  let mut rows = Vec::new();
  let header = |name: &str| HostRow {
    header: true,
    name: name.into(),
    detail: String::new(),
    address: String::new(),
    recent: false,
    this_pc: false
  };
  if !found.is_empty() {
    rows.push(header("On this network"));
    for h in &found {
      let this_pc = is_me(h);
      rows.push(HostRow {
        header: false,
        name: h.name.clone(),
        detail: match (&h.fingerprint, h.dial()) {
          _ if this_pc => format!("{} · streams this screen", h.dial().unwrap_or_default()),
          (Some(fp), Some(a)) => format!("{a} · {fp}"),
          (None, Some(a)) => a,
          _ => String::new()
        },
        address: h.dial().unwrap_or_default(),
        recent: false,
        this_pc
      });
    }
  }
  // Recents that aren't also on the network right now.
  let recents: Vec<_> = s
    .recents
    .iter()
    .filter(|r| !found.iter().any(|h| h.name == r.name))
    .collect();
  if !recents.is_empty() {
    rows.push(header("Recent"));
    for r in recents {
      rows.push(HostRow {
        header: false,
        name: r.name.clone(),
        detail: r.address.clone(),
        address: r.address.clone(),
        recent: true,
        this_pc: false
      });
    }
  }
  // Other hosts: this PC isn't one to find.
  let subtitle = match found.iter().filter(|h| !is_me(h)).count() {
    0 => "Looking for hosts on this network".to_string(),
    1 => "1 host on this network".into(),
    n => format!("{n} hosts on this network")
  };
  cx.global_mut::<Core>().discovered = found;
  let model = core(cx).model.clone();
  if model.read(cx).hosts != rows || model.read(cx).subtitle != subtitle {
    set_model(cx, |m| {
      m.hosts = rows;
      m.subtitle = subtitle;
    });
  }
}

pub fn dismiss_error(cx: &mut App) {
  set_model(cx, |m| m.error.clear());
}

pub fn forget_recent(address: &str) {
  let address = address.to_string();
  settings::update(|s| s.recents.retain(|r| r.address != address));
}

// MARK: streams

pub fn connect(address: &str, name: Option<&str>, cx: &mut App) {
  let address = lan::normalize(address);
  if address.is_empty() || core(cx).phase != Phase::Home {
    return;
  }
  let name = name.map_or_else(|| address.clone(), str::to_string);
  ::log::info!("connecting to {name} ({address})");
  let status = format!("Connecting to {name}…");
  set_model(cx, |m| {
    m.error.clear();
    m.status = status;
  });
  let c = cx.global_mut::<Core>();
  c.phase = Phase::Connecting;
  c.generation += 1;
  let generation = c.generation;
  c.target = Some((name.clone(), address.clone()));
  c.stream_view = StreamSection {
    host: name.clone(),
    connecting: true,
    ..Default::default()
  };
  let discovered = c.discovered.clone();
  update_tray(cx);
  // The process's Vulkan objects, if the home window hasn't made them yet
  // (or is making them: this waits): see `stream::gpu`.
  let t = std::time::Instant::now();
  stream::init_vulkan();
  if t.elapsed().as_millis() > 5 {
    ::log::info!("Vulkan ready in {} ms", t.elapsed().as_millis());
  }

  std::thread::spawn(move || {
    let dial = if settings::get().prefer_lan {
      lan::choose(&address, &discovered)
    } else {
      address.clone()
    };
    let events: stream::Events = Arc::new(move |e| post(Msg::Stream(generation, e)));
    let result = Stream::open(&dial, &name, events)
      .map_err(|e| stream::friendly(&name, &dial, &format!("{e:#}")));
    post(Msg::Opened(generation, result));
  });
}

fn stream_opened(generation: u64, result: Result<Stream, String>, cx: &mut App) {
  let c = core(cx);
  match result {
    // Kept only if it's still wanted (not cancelled meanwhile); its
    // Connected event may already have been handled.
    Ok(s) if c.generation != generation => {
      std::thread::spawn(move || s.close());
    }
    Ok(s) => {
      if c.phase == Phase::Streaming {
        s.connected();
      }
      *c.stream.lock().unwrap() = Some(s);
    }
    Err(msg) if c.generation == generation => end_stream(Some(msg), cx),
    Err(_) => {}
  }
}

fn stream_event(generation: u64, e: Event, cx: &mut App) {
  if generation != core(cx).generation {
    return;
  }
  match e {
    Event::Connected(fp) => {
      ::log::info!("connected; host fingerprint {fp}");
      let c = cx.global_mut::<Core>();
      if c.reconnect.take().is_some() {
        ::log::info!("reconnected");
      }
      c.phase = Phase::Streaming;
      if let Some((name, address)) = c.target.clone() {
        settings::remember(&name, &address);
      }
      if let Some(s) = c.stream.lock().unwrap().as_ref() {
        s.connected();
      }
      c.stream_view.connecting = false;
      set_model(cx, |m| m.status.clear());
      update_tray(cx);
      refresh_hosts(cx);
    }
    Event::Displays(list, active) => {
      let names: Vec<_> = list.iter().map(|d| d.name.as_str()).collect();
      ::log::info!("host displays {names:?}, streaming {active}");
      let v = &mut cx.global_mut::<Core>().stream_view;
      v.displays = list.iter().map(|d| (d.id, d.name.clone())).collect();
      v.active = active;
      update_tray(cx);
    }
    Event::View { fullscreen, stats, pointer_locked } => {
      let v = &mut cx.global_mut::<Core>().stream_view;
      v.fullscreen = fullscreen;
      v.stats = stats;
      v.pointer_locked = pointer_locked;
      update_tray(cx);
    }
    Event::Lost(why) => {
      ::log::warn!("{why} Reconnecting.");
      cx.global_mut::<Core>().reconnect = Some(0);
      schedule_reconnect(cx);
    }
    // A reconnection attempt that failed: try again, or give up.
    Event::Ended(why) if core(cx).reconnect.is_some() => {
      ::log::info!("reconnecting: {}", why.as_deref().unwrap_or("closed"));
      schedule_reconnect(cx);
    }
    Event::Ended(why) => end_stream(why, cx),
    Event::Disconnect => end_stream(None, cx),
    Event::Quit => {
      end_stream(None, cx);
      quit(cx);
    }
  }
}

/// Seconds before each reconnection attempt.
const RECONNECT_DELAYS: [u64; 4] = [1, 2, 4, 8];

/// After a lost connection: show it in the window and try again shortly,
/// up to four times, in the same window.
fn schedule_reconnect(cx: &mut App) {
  let c = core(cx);
  let Some(attempt) = c.reconnect else { return };
  let name = c.target.as_ref().map_or_else(String::new, |t| t.0.clone());
  let Some(&delay) = RECONNECT_DELAYS.get(attempt as usize) else {
    end_stream(
      Some(format!(
        "Lost the connection to {name}, and it didn't come back."
      )),
      cx
    );
    return;
  };
  if let Some(s) = c.stream.lock().unwrap().as_ref() {
    s.notice(Some(format!("Connection to {name} lost. Reconnecting…")));
  }
  let generation = c.generation;
  cx.spawn(async move |cx| {
    cx.background_executor()
      .timer(Duration::from_secs(delay))
      .await;
    cx.update(|cx| {
      let c = cx.global_mut::<Core>();
      // Still this stream, still reconnecting (not closed meanwhile).
      if c.generation != generation || c.reconnect.is_none() {
        return;
      }
      c.reconnect = Some(attempt + 1);
      let result = c.stream.lock().unwrap().as_mut().map(Stream::reconnect);
      if let Some(Err(e)) = result {
        ::log::info!("reconnecting: {e:#}");
        schedule_reconnect(cx);
      }
    });
  })
  .detach();
}

pub fn end_stream(error: Option<String>, cx: &mut App) {
  let c = cx.global_mut::<Core>();
  c.reconnect = None;
  c.generation += 1;
  c.phase = Phase::Home;
  c.stream_view = StreamSection::default();
  let slot = c.stream.clone();
  std::thread::spawn(move || {
    let s = slot.lock().unwrap().take();
    if let Some(s) = s {
      s.close();
    }
  });
  if let Some(e) = &error {
    ::log::warn!("{e}");
  }
  set_model(cx, |m| {
    m.status.clear();
    m.error = error.unwrap_or_default();
  });
  update_tray(cx);
  open_home(cx);
}

// MARK: hosting

/// Poll the host status (its log can be chatty): home, Settings, tray.
/// Notify about viewers that connected and refusals since the last status
/// (not about what was already so when the app started).
fn notify_changes(st: &host_service::Status, cx: &mut App) {
  let c = cx.global_mut::<Core>();
  let viewers: Vec<String> = st.viewers.iter().map(|v| v.address.clone()).collect();
  let before = c.seen_viewers.replace(viewers);
  let refusal = st.rejected.as_ref().map(|r| r.1);
  let new_refusal = refusal.is_some() && refusal != c.seen_refusal;
  c.seen_refusal = refusal;
  let Some(before) = before else { return };
  if !settings::get().host.notify {
    return;
  }
  for v in &st.viewers {
    if !before.contains(&v.address) {
      crate::notify::viewer_connected(&v.address, &v.fingerprint);
    }
  }
  if new_refusal && let Some((fp, _)) = &st.rejected {
    crate::notify::viewer_refused(fp, || post(Msg::Tray(Action::SetAcceptNew(true))));
  }
}

pub fn refresh_host(force: bool, cx: &mut App) {
  let st = core(cx).host.status();
  if !force && st.serial == core(cx).host_serial {
    return;
  }
  cx.global_mut::<Core>().host_serial = st.serial;
  notify_changes(&st, cx);
  let s = settings::get();
  use host_service::State as H;
  let n = st.viewers.len();
  let (hosting, state) = if !s.host.enabled {
    (String::new(), 0)
  } else {
    match &st.state {
      H::Failed(why) => (format!("Hosting stopped: {why}"), 3),
      H::Running | H::Service if n == 1 => ("Streaming this PC to 1 viewer".into(), 1),
      H::Running | H::Service if n > 1 => (format!("Streaming this PC to {n} viewers"), 1),
      H::Service => ("Hosting through the continuum-host service".into(), 0),
      H::Running => (
        format!(
          "Hosting · waiting for viewers at {}",
          HostService::address()
        ),
        0
      ),
      _ => ("Hosting · starting…".into(), 2)
    }
  };
  set_model(cx, |m| {
    m.hosting = hosting;
    m.hosting_state = state;
    m.host = st;
  });
  update_tray(cx);
}

/// The tray item: shown while hosting or streaming.
fn update_tray(cx: &mut App) {
  let s = settings::get();
  let c = cx.global_mut::<Core>();
  // A status update while quitting (the host stopping) would spawn the
  // item again after quit removed it.
  if c.quitting {
    return;
  }
  let host = s.host.enabled.then(|| HostSection {
    status: c.host.status(),
    accept_new: s.host.accept_new,
    address: HostService::address()
  });
  let stream = (c.phase != Phase::Home).then(|| StreamSection {
    muted: s.audio_muted,
    clipboard_sync: s.clipboard_sync,
    ..c.stream_view.clone()
  });
  if host.is_none() && stream.is_none() {
    if let Some(t) = c.tray.take() {
      t.shutdown().wait();
    }
    return;
  }
  if let Some(t) = c.tray.as_ref() {
    t.update(move |t| {
      t.host = host;
      t.stream = stream;
    });
    return;
  }
  let item = AppTray {
    host,
    stream,
    on_action: Arc::new(|a| post(Msg::Tray(a)))
  };
  // Registers whenever a tray host is there: at login Continuum may start
  // before Plasma's panel.
  match item.assume_sni_available(true).spawn() {
    Ok(h) => c.tray = Some(h),
    Err(e) => ::log::warn!("tray item: {e}")
  }
}

fn tray_action(a: Action, cx: &mut App) {
  match a {
    Action::OpenMain => open_home(cx),
    Action::HostingSettings => open_settings(Some("Hosting"), cx),
    Action::HostLog => open_log(cx),
    Action::SetAcceptNew(on) => settings::update(|s| s.host.accept_new = on),
    Action::Copy(text) => copy(text),
    Action::StopHosting => settings::update(|s| s.host.enabled = false),
    Action::Quit => quit(cx),
    Action::SetMuted(on) => settings::update(|s| s.audio_muted = on),
    Action::SetClipboardSync(on) => settings::update(|s| s.clipboard_sync = on),
    Action::Disconnect => end_stream(None, cx),
    a => {
      let stream = core(cx).stream.lock().unwrap();
      let Some(st) = stream.as_ref() else { return };
      match a {
        Action::SelectDisplay(id) => st.select_display(id),
        Action::ToggleFullscreen => st.toggle_fullscreen(),
        Action::ToggleStats => st.toggle_stats(),
        Action::TogglePointerLock => st.toggle_pointer_lock(),
        Action::ResetZoom => st.reset_zoom(),
        _ => {}
      }
    }
  }
}

fn settings_changed(cx: &mut App) {
  let s = settings::get();
  if let Some(st) = core(cx).stream.lock().unwrap().as_ref() {
    st.apply(&s);
  }
  host_service::set_open_at_login(s.host.open_at_login);
  refresh_hosts(cx);
  refresh_host(true, cx);
  cx.refresh_windows();
}

/// Show a problem on the home window.
pub fn show_error(message: String, cx: &mut App) {
  set_model(cx, |m| m.error = message);
  open_home(cx);
}

pub fn copy(text: String) {
  std::thread::spawn(move || {
    if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
      ::log::warn!("copying: {e}");
    }
  });
}
