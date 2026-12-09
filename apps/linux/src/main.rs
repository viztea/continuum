//! Continuum for Linux: view remote hosts and host this PC, with the same
//! ergonomics as the Mac app.
//!
//! - A home window lists hosts found on the network and recent ones.
//! - Each stream opens in its own Wayland window (see `stream`).
//! - Settings has the Mac app's groups, including Hosting.
//! - Hosting runs `continuum-host` as a child process (`host_service`), with a
//!   tray item while it's on (`tray`).
//!
//! `continuum [host[:port]]` connects straight away; `--background` starts
//! in the tray when hosting is on (for the autostart entry).

mod desktop;
mod discovery;
mod host_service;
mod lan;
mod settings;
mod settings_ui;
mod stream;
mod tray;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use ksni::blocking::TrayMethods;
use slint::{CloseRequestResponse, ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::discovery::Discovery;
use crate::host_service::HostService;
use crate::stream::{Event, Stream};
use crate::tray::{Action, AppTray, HostSection, StreamSection};

slint::include_modules!();

thread_local! {
  static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// Run `f` with the app on the UI thread, from any thread.
fn post(f: impl FnOnce(&Rc<App>) + Send + 'static) {
  let _ = slint::invoke_from_event_loop(move || {
    let app = APP.with(|a| a.borrow().clone());
    if let Some(app) = app {
      f(&app);
    }
  });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
  Home,
  Connecting,
  Streaming
}

struct App {
  home: HomeWindow,
  settings: SettingsWindow,
  log: LogWindow,
  host: HostService,
  discovery: Discovery,
  hosts: Rc<VecModel<HostRow>>,
  rows: Rc<VecModel<SettingRow>>,
  log_lines: Rc<VecModel<SharedString>>,
  stream: Arc<Mutex<Option<Stream>>>,
  phase: Cell<Phase>,
  /// Identifies the current stream's events.
  generation: Cell<u64>,
  /// (name, address as asked for) of the stream being opened.
  target: RefCell<Option<(String, String)>>,
  tray: RefCell<Option<ksni::blocking::Handle<AppTray>>>,
  /// The open stream, for the tray's Stream menu.
  stream_view: RefCell<StreamSection>,
  host_serial: Cell<u64>,
  discovered: RefCell<Vec<discovery::Host>>
}

impl App {
  // MARK: home

  fn refresh_hosts(&self) {
    let found = self.discovery.hosts();
    let s = settings::get();
    let mut rows = Vec::new();
    if !found.is_empty() {
      rows.push(HostRow {
        header: true,
        name: "On this network".into(),
        ..Default::default()
      });
      for h in &found {
        rows.push(HostRow {
          header: false,
          name: h.name.as_str().into(),
          detail: match (&h.fingerprint, h.dial()) {
            (Some(fp), Some(a)) => format!("{a} · {fp}"),
            (None, Some(a)) => a,
            _ => String::new()
          }
          .into(),
          address: h.dial().unwrap_or_default().into(),
          recent: false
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
      rows.push(HostRow {
        header: true,
        name: "Recent".into(),
        ..Default::default()
      });
      for r in recents {
        rows.push(HostRow {
          header: false,
          name: r.name.as_str().into(),
          detail: r.address.as_str().into(),
          address: r.address.as_str().into(),
          recent: true
        });
      }
    }
    self.home.set_subtitle(
      match found.len() {
        0 => "Looking for hosts on this network".into(),
        1 => "1 host on this network".into(),
        n => format!("{n} hosts on this network")
      }
      .into()
    );
    if self.hosts.iter().ne(rows.iter().cloned()) {
      self.hosts.set_vec(rows);
    }
    *self.discovered.borrow_mut() = found;
  }

  fn show_home(&self) {
    let _ = self.home.show();
  }

  // MARK: streams

  fn connect(self: &Rc<Self>, address: &str, name: Option<&str>) {
    let address = lan::normalize(address);
    if address.is_empty() || self.phase.get() != Phase::Home {
      return;
    }
    let name = name.map_or_else(|| address.clone(), str::to_string);
    log::info!("connecting to {name} ({address})");
    self.home.set_error("".into());
    self.home.set_asking_address(false);
    self
      .home
      .set_status(format!("Connecting to {name}…").into());
    self.phase.set(Phase::Connecting);
    let generation = self.generation.get() + 1;
    self.generation.set(generation);
    *self.target.borrow_mut() = Some((name.clone(), address.clone()));
    *self.stream_view.borrow_mut() = StreamSection {
      host: name.clone(),
      connecting: true,
      ..Default::default()
    };
    self.update_tray();

    let discovered = self.discovered.borrow().clone();
    std::thread::spawn(move || {
      let dial = if settings::get().prefer_lan {
        lan::choose(&address, &discovered)
      } else {
        address.clone()
      };
      let events: stream::Events =
        Arc::new(move |e| post(move |app| app.stream_event(generation, e)));
      match Stream::open(&dial, &name, events) {
        // Kept only if it's still wanted (not cancelled meanwhile); its
        // Connected event may already have been handled.
        Ok(s) => post(move |app| {
          if app.generation.get() != generation {
            std::thread::spawn(move || s.close());
            return;
          }
          if app.phase.get() == Phase::Streaming {
            s.connected();
          }
          *app.stream.lock().unwrap() = Some(s);
        }),
        Err(e) => {
          let msg = stream::friendly(&name, &format!("{e:#}"));
          post(move |app| {
            if app.generation.get() == generation {
              app.end_stream(Some(msg));
            }
          });
        }
      }
    });
  }

  fn stream_event(self: &Rc<Self>, generation: u64, e: Event) {
    if generation != self.generation.get() {
      return;
    }
    match e {
      Event::Connected(fp) => {
        log::info!("connected; host fingerprint {fp}");
        self.phase.set(Phase::Streaming);
        self.home.set_status("".into());
        if let Some((name, address)) = self.target.borrow().clone() {
          settings::remember(&name, &address);
        }
        if let Some(s) = self.stream.lock().unwrap().as_ref() {
          s.connected();
        }
        self.stream_view.borrow_mut().connecting = false;
        self.update_tray();
        self.refresh_hosts();
      }
      Event::Displays(list, active) => {
        let names: Vec<_> = list.iter().map(|d| d.name.as_str()).collect();
        log::info!("host displays {names:?}, streaming {active}");
        {
          let mut v = self.stream_view.borrow_mut();
          v.displays = list.iter().map(|d| (d.id, d.name.clone())).collect();
          v.active = active;
        }
        self.update_tray();
      }
      Event::View { fullscreen, stats, pointer_locked } => {
        {
          let mut v = self.stream_view.borrow_mut();
          v.fullscreen = fullscreen;
          v.stats = stats;
          v.pointer_locked = pointer_locked;
        }
        self.update_tray();
      }
      Event::Ended(why) => self.end_stream(why),
      Event::Disconnect => self.end_stream(None),
      Event::Quit => {
        self.end_stream(None);
        let _ = slint::quit_event_loop();
      }
    }
  }

  fn end_stream(&self, error: Option<String>) {
    self.generation.set(self.generation.get() + 1);
    self.phase.set(Phase::Home);
    self.home.set_status("".into());
    if let Some(e) = &error {
      log::warn!("{e}");
    }
    self.home.set_error(error.unwrap_or_default().into());
    let slot = self.stream.clone();
    std::thread::spawn(move || {
      let s = slot.lock().unwrap().take();
      if let Some(s) = s {
        s.close();
      }
    });
    *self.stream_view.borrow_mut() = StreamSection::default();
    self.update_tray();
    self.show_home();
  }

  // MARK: hosting

  /// Poll the host status (its log can be chatty): Settings, tray, home.
  fn refresh_host(&self, force: bool) {
    let st = self.host.status();
    if !force && st.serial == self.host_serial.get() {
      return;
    }
    self.host_serial.set(st.serial);
    let s = settings::get();
    self.refresh_settings_rows();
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
    self.home.set_hosting(hosting.into());
    self.home.set_hosting_state(state);
    // Only called when the status changed (serial): the log may have too,
    // even at its 2000-line cap.
    if self.log.window().is_visible() {
      self
        .log_lines
        .set_vec(st.log.iter().map(SharedString::from).collect::<Vec<_>>());
    }
    self.update_tray();
  }

  /// The tray item: shown while hosting or streaming.
  fn update_tray(&self) {
    let s = settings::get();
    let host = s.host.enabled.then(|| HostSection {
      status: self.host.status(),
      accept_new: s.host.accept_new,
      address: HostService::address()
    });
    let stream = (self.phase.get() != Phase::Home).then(|| StreamSection {
      muted: s.audio_muted,
      clipboard_sync: s.clipboard_sync,
      ..self.stream_view.borrow().clone()
    });
    let mut tray = self.tray.borrow_mut();
    if host.is_none() && stream.is_none() {
      if let Some(t) = tray.take() {
        t.shutdown().wait();
      }
      return;
    }
    if let Some(t) = tray.as_ref() {
      t.update(move |t| {
        t.host = host;
        t.stream = stream;
      });
      return;
    }
    let item = AppTray {
      host,
      stream,
      on_action: Arc::new(|a| post(move |app| app.tray_action(a)))
    };
    // Registers whenever a tray host is there: at login Continuum may start
    // before Plasma's panel.
    match item.assume_sni_available(true).spawn() {
      Ok(h) => *tray = Some(h),
      Err(e) => log::warn!("tray item: {e}")
    }
  }

  fn tray_action(self: &Rc<Self>, a: Action) {
    match a {
      Action::OpenMain => self.show_home(),
      Action::HostingSettings => self.open_settings(Some("Hosting")),
      Action::HostLog => self.open_log(),
      Action::SetAcceptNew(on) => settings::update(|s| s.host.accept_new = on),
      Action::Copy(text) => copy(text),
      Action::StopHosting => settings::update(|s| s.host.enabled = false),
      Action::Quit => {
        let _ = slint::quit_event_loop();
      }
      Action::SetMuted(on) => settings::update(|s| s.audio_muted = on),
      Action::SetClipboardSync(on) => settings::update(|s| s.clipboard_sync = on),
      Action::Disconnect => self.end_stream(None),
      a => {
        let stream = self.stream.lock().unwrap();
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

  fn open_log(&self) {
    let st = self.host.status();
    self
      .log_lines
      .set_vec(st.log.iter().map(SharedString::from).collect::<Vec<_>>());
    let _ = self.log.show();
  }

  // MARK: settings

  fn open_settings(&self, page: Option<&str>) {
    if let Some(p) = page &&
      let Some(i) = settings_ui::GROUPS.iter().position(|g| *g == p)
    {
      self.settings.set_group(i as i32);
      self.settings.set_search("".into());
    }
    self.refresh_settings_rows();
    let _ = self.settings.show();
  }

  fn refresh_settings_rows(&self) {
    let group = self.settings.get_group().max(0) as usize;
    let search = self.settings.get_search();
    let rows = settings_ui::rows(group, &search, &settings::get(), &self.host.status());
    self
      .settings
      .set_about(search.is_empty() && settings_ui::GROUPS[group] == "About");
    settings_ui::apply(&self.rows, rows);
  }

  fn settings_action(self: &Rc<Self>, key: &str) {
    if let Some(text) = key.strip_prefix("copy:") {
      copy(text.to_string());
    } else if let Some(fp) = key.strip_prefix("forget:") {
      self.host.forget(fp);
    } else if key == "host.log" {
      self.open_log();
    } else if key == "desktop" {
      if let Err(e) = desktop::install() {
        self
          .home
          .set_error(format!("Adding Continuum to the launcher: {e:#}").into());
      }
      self.refresh_settings_rows();
    } else if key == "accept" {
      settings::update(|s| s.host.accept_new = true);
    } else if key == "host.desktop_file" {
      match HostService::install_desktop_file() {
        Ok(()) => {
          log::info!("the host may now create virtual displays");
          // The host reads the permission at start.
          self.host.restart_when_idle();
        }
        Err(e) => self
          .home
          .set_error(format!("Allowing the virtual display: {e}").into())
      }
      self.refresh_settings_rows();
    }
  }

  fn settings_changed(self: &Rc<Self>) {
    let s = settings::get();
    if let Some(st) = self.stream.lock().unwrap().as_ref() {
      st.apply(&s);
    }
    host_service::set_open_at_login(s.host.open_at_login);
    self.refresh_hosts();
    self.refresh_host(true);
  }
}

fn copy(text: String) {
  std::thread::spawn(move || {
    if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
      log::warn!("copying: {e}");
    }
  });
}

fn save_snapshot(win: &slint::Window, path: &std::path::Path) {
  let r = win
    .take_snapshot()
    .map_err(anyhow::Error::from)
    .and_then(|img| {
      let file = std::fs::File::create(path)?;
      let mut enc = png::Encoder::new(file, img.width(), img.height());
      enc.set_color(png::ColorType::Rgba);
      enc.set_depth(png::BitDepth::Eight);
      enc.write_header()?.write_image_data(img.as_bytes())?;
      Ok(())
    });
  match r {
    Ok(()) => log::info!("saved {}", path.display()),
    Err(e) => log::warn!("snapshot {}: {e:#}", path.display())
  }
}

/// SIGINT/SIGTERM quit like the Quit button (the host is stopped, the
/// stream closed). Blocked here, so every thread inherits the mask, and
/// waited for on one thread. Child processes start with a clean mask.
fn quit_on_signals() {
  // SAFETY: plain signal-mask calls on initialized sets.
  unsafe {
    let mut set: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut set);
    libc::sigaddset(&mut set, libc::SIGINT);
    libc::sigaddset(&mut set, libc::SIGTERM);
    libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    let _ = std::thread::Builder::new()
      .name("signals".into())
      .spawn(move || {
        let mut sig = 0;
        libc::sigwait(&set, &mut sig);
        log::info!("signal {sig}: quitting");
        let _ = slint::invoke_from_event_loop(|| {
          let _ = slint::quit_event_loop();
        });
      });
  }
}

/// One app per user: a second one would start a second host on the same
/// port. Returns the lock to hold.
fn single_instance() -> Option<std::fs::File> {
  use std::os::fd::AsRawFd;
  let dir = settings::config_dir();
  let _ = std::fs::create_dir_all(&dir);
  let f = std::fs::File::create(dir.join("linux-app.lock")).ok()?;
  // SAFETY: flock on a file we own.
  let ok = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
  ok.then_some(f)
}

fn main() {
  env_logger::Builder::from_env(
    env_logger::Env::default().default_filter_or("info,zbus=warn,tracing=warn")
  )
  .init();
  let args: Vec<String> = std::env::args().skip(1).collect();
  if args.iter().any(|a| a == "--install-desktop-file") {
    match desktop::install() {
      Ok(p) => println!("installed {}", p.display()),
      Err(e) => {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
      }
    }
    return;
  }
  let background = args.iter().any(|a| a == "--background");
  let address = args.iter().find(|a| !a.starts_with('-')).cloned();

  let Some(_lock) = single_instance() else {
    eprintln!("Continuum is already running (look for it in the tray).");
    std::process::exit(1);
  };

  quit_on_signals();
  if let Err(e) = run(background, address) {
    eprintln!("Error: {e:#}");
    std::process::exit(1);
  }
}

fn run(background: bool, address: Option<String>) -> anyhow::Result<()> {
  // Before any window: KDE matches windows to the launcher entry by it.
  // Needs the platform up first.
  slint::BackendSelector::new().select()?;
  slint::set_xdg_app_id(desktop::APP_ID)?;
  let home = HomeWindow::new()?;
  let settings_win = SettingsWindow::new()?;
  let log_win = LogWindow::new()?;
  let hosts = Rc::new(VecModel::default());
  let rows = Rc::new(VecModel::default());
  let log_lines = Rc::new(VecModel::default());
  home.set_hosts(ModelRc::from(hosts.clone()));
  settings_win.set_rows(ModelRc::from(rows.clone()));
  settings_win.set_groups(ModelRc::new(VecModel::from(
    settings_ui::GROUPS
      .iter()
      .map(|g| SharedString::from(*g))
      .collect::<Vec<_>>()
  )));
  log_win.set_lines(ModelRc::from(log_lines.clone()));

  let app = Rc::new(App {
    home,
    settings: settings_win,
    log: log_win,
    host: HostService::start(|| {}),
    discovery: Discovery::start(|| {}),
    hosts,
    rows,
    log_lines,
    stream: Arc::new(Mutex::new(None)),
    phase: Cell::new(Phase::Home),
    generation: Cell::new(0),
    target: RefCell::new(None),
    tray: RefCell::new(None),
    stream_view: RefCell::new(StreamSection::default()),
    host_serial: Cell::new(u64::MAX),
    discovered: RefCell::new(Vec::new())
  });
  APP.with(|a| *a.borrow_mut() = Some(app.clone()));
  settings::subscribe(|_| post(|app| app.settings_changed()));

  // Home window.
  let w = Rc::downgrade(&app);
  app.home.on_connect_address(move |a| {
    if let Some(app) = w.upgrade() {
      app.connect(&a, None);
    }
  });
  let w = Rc::downgrade(&app);
  app.home.on_connect_host(move |row| {
    if let Some(app) = w.upgrade() {
      app.connect(&row.address, Some(&row.name));
    }
  });
  app.home.on_forget(|address| {
    settings::update(|s| s.recents.retain(|r| r.address != address.as_str()));
  });
  let w = Rc::downgrade(&app);
  app.home.on_refresh(move || {
    if let Some(app) = w.upgrade() {
      app.refresh_hosts();
    }
  });
  let w = Rc::downgrade(&app);
  app.home.on_open_settings(move || {
    if let Some(app) = w.upgrade() {
      app.open_settings(None);
    }
  });
  app.home.on_quit(|| {
    let _ = slint::quit_event_loop();
  });
  let w = Rc::downgrade(&app);
  app.home.on_dismiss_error(move || {
    if let Some(app) = w.upgrade() {
      app.home.set_error("".into());
    }
  });
  // Closing the home window: keep running while hosting (in the tray) or
  // streaming; otherwise quit.
  let w = Rc::downgrade(&app);
  app.home.window().on_close_requested(move || {
    if let Some(app) = w.upgrade() &&
      !settings::get().host.enabled &&
      app.phase.get() == Phase::Home
    {
      let _ = slint::quit_event_loop();
    }
    CloseRequestResponse::HideWindow
  });

  // Settings.
  let w = Rc::downgrade(&app);
  app.settings.on_group_selected(move |i| {
    if let Some(app) = w.upgrade() {
      app.settings.set_search("".into());
      app.settings.set_group(i);
      app.refresh_settings_rows();
    }
  });
  let w = Rc::downgrade(&app);
  app.settings.on_search_edited(move |_| {
    if let Some(app) = w.upgrade() {
      app.refresh_settings_rows();
    }
  });
  app.settings.on_toggled(|k, v| settings_ui::toggled(&k, v));
  app
    .settings
    .on_chosen(|k, i| settings_ui::chosen(&k, i.max(0) as usize));
  app.settings.on_edited(|k, t| settings_ui::edited(&k, &t));
  app.settings.on_slid(|k, v| settings_ui::slid(&k, v));
  let w = Rc::downgrade(&app);
  app.settings.on_action(move |k, _| {
    if let Some(app) = w.upgrade() {
      app.settings_action(&k);
    }
  });
  let w = Rc::downgrade(&app);
  app.log.on_copy_all(move || {
    if let Some(app) = w.upgrade() {
      copy(app.host.status().log.join("\n"));
    }
  });

  // Discovery and the host status change on other threads: poll.
  let w = Rc::downgrade(&app);
  let poll = slint::Timer::default();
  poll.start(
    slint::TimerMode::Repeated,
    std::time::Duration::from_millis(300),
    move || {
      if let Some(app) = w.upgrade() {
        app.refresh_hosts();
        app.refresh_host(false);
      }
    }
  );

  app.refresh_hosts();
  app.refresh_host(true);
  host_service::set_open_at_login(settings::get().host.open_at_login);
  if !(background && settings::get().host.enabled) {
    app.show_home();
  }
  if std::env::var_os("CONTINUUM_OPEN_SETTINGS").is_some() {
    let page = std::env::var("CONTINUUM_SETTINGS_PAGE").ok();
    app.open_settings(page.as_deref());
  }
  if let Some(a) = address {
    app.connect(&a, None);
  }
  // CONTINUUM_DEBUG_SNAPSHOT=<dir>: save the open windows as PNGs after a
  // moment (for checking the UI without a screenshot of the desktop).
  let snapshot = slint::Timer::default();
  if let Some(dir) = std::env::var_os("CONTINUUM_DEBUG_SNAPSHOT") {
    let w = Rc::downgrade(&app);
    let after = std::env::var("CONTINUUM_DEBUG_SNAPSHOT_AFTER")
      .ok()
      .and_then(|ms| ms.parse().ok())
      .unwrap_or(1500);
    snapshot.start(
      slint::TimerMode::SingleShot,
      std::time::Duration::from_millis(after),
      move || {
        if let Some(app) = w.upgrade() {
          let dir = std::path::PathBuf::from(&dir);
          let windows = [
            ("home", app.home.window()),
            ("settings", app.settings.window()),
            ("log", app.log.window())
          ];
          for (name, win) in windows {
            if win.is_visible() {
              save_snapshot(win, &dir.join(format!("{name}.png")));
            }
          }
        }
      }
    );
  }

  slint::run_event_loop_until_quit()?;

  // Quitting: disconnect, stop the host, remove the tray item.
  if let Some(s) = app.stream.lock().unwrap().take() {
    s.close();
  }
  app.host.stop_and_wait();
  if let Some(t) = app.tray.borrow_mut().take() {
    t.shutdown().wait();
  }
  APP.with(|a| a.borrow_mut().take());
  Ok(())
}
