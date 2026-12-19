//! Hosting: this PC can be streamed too. While "Allow connections to this
//! PC" is on, the app runs `continuum-host` as a child process, restarting
//! it if it exits and when its settings change, like the Mac app's
//! `HostService`. The host's log lines drive the status shown in Settings
//! and the tray.
//!
//! The systemd user service (`continuum-host --install-service`) keeps
//! working alongside: while it's active it is the host, and the app doesn't
//! start a second one (it would fail to bind the port).

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::settings::{self, HostSettings};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum State {
  #[default]
  Off,
  Starting,
  Running,
  /// The systemd user service is hosting this PC.
  Service,
  /// Exited unexpectedly; restarting after a delay.
  Failed(String)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Viewer {
  pub fingerprint: String,
  pub address: String
}

#[derive(Clone, Debug, Default)]
pub struct Status {
  pub state: State,
  pub viewers: Vec<Viewer>,
  /// This host's key fingerprint, as viewers see it.
  pub fingerprint: Option<String>,
  /// The last viewer turned away because it isn't paired, and when.
  pub rejected: Option<(String, Instant)>,
  pub log: Vec<String>,
  /// Bumped on every change (cheap "did anything change" for pollers).
  pub serial: u64
}

enum Cmd {
  Settings(HostSettings),
  Line(u64, String),
  Forget(String),
  Restart,
  Stop
}

#[derive(Clone)]
pub struct HostService {
  status: Arc<Mutex<Status>>,
  tx: Sender<Cmd>
}

type Notify = Arc<dyn Fn() + Send + Sync>;

impl HostService {
  /// Start the supervisor; `notify` runs (on its thread) after every status
  /// change.
  pub fn start(notify: impl Fn() + Send + Sync + 'static) -> Self {
    let status = Arc::new(Mutex::new(Status {
      state: State::Off,
      viewers: Vec::new(),
      fingerprint: host_fingerprint(),
      rejected: None,
      log: Vec::new(),
      serial: 0
    }));
    let (tx, rx) = channel();
    let mut sup = Supervisor {
      status: status.clone(),
      notify: Arc::new(notify),
      tx: tx.clone(),
      settings: settings::get().host,
      child: None,
      generation: 0,
      running_args: Vec::new(),
      stopping: false,
      restart_at: None,
      restart_delay: Duration::from_secs(1),
      paired_this_session: false,
      trust_changed: false,
      last_error: None,
      service_checked: None,
      service_active: false,
      journal: None
    };
    std::thread::Builder::new()
      .name("host-service".into())
      .spawn(move || sup.run(rx))
      .expect("spawning the host supervisor");
    let svc = Self { status, tx };
    let tx = svc.tx.clone();
    settings::subscribe(move |s| {
      let _ = tx.send(Cmd::Settings(s.host.clone()));
    });
    svc
  }

  pub fn status(&self) -> Status {
    self.status.lock().unwrap().clone()
  }

  /// Forget a paired viewer; it must pair again to connect.
  /// This PC's host fingerprint (without copying the whole status).
  pub fn fingerprint(&self) -> Option<String> {
    self.status.lock().unwrap().fingerprint.clone()
  }

  pub fn forget(&self, fingerprint: &str) {
    let _ = self.tx.send(Cmd::Forget(fingerprint.to_string()));
  }

  /// Restart the host once no viewer is connected.
  pub fn restart_when_idle(&self) {
    let _ = self.tx.send(Cmd::Restart);
  }

  /// Stop the host and wait briefly (quitting the app).
  pub fn stop_and_wait(&self) {
    let _ = self.tx.send(Cmd::Stop);
    let deadline = Instant::now() + Duration::from_millis(1800);
    while Instant::now() < deadline {
      let st = self.status.lock().unwrap().state.clone();
      if matches!(st, State::Off | State::Service) {
        break;
      }
      std::thread::sleep(Duration::from_millis(20));
    }
  }

  /// The address viewers dial, e.g. "archtea.local:9870".
  pub fn address() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buf is writable for its length.
    let host = if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
      let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
      String::from_utf8_lossy(&buf[..end]).into_owned()
    } else {
      "localhost".into()
    };
    format!("{host}.local:{}", settings::get().host.port)
  }

  /// `~/.config/continuum/viewers`: the host's trust store, one hex public
  /// key per line.
  pub fn trust_file() -> PathBuf {
    settings::config_dir().join("viewers")
  }

  /// Paired viewers' key fingerprints (as the host logs them).
  pub fn paired_viewers() -> Vec<String> {
    std::fs::read_to_string(Self::trust_file())
      .unwrap_or_default()
      .lines()
      .filter_map(fingerprint_of_hex_key)
      .collect()
  }

  /// The host binary: `CONTINUUM_HOST_BIN`, next to this app, or on PATH.
  pub fn executable() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CONTINUUM_HOST_BIN") {
      return Some(PathBuf::from(p));
    }
    let sibling = std::env::current_exe()
      .ok()?
      .parent()?
      .join("continuum-host");
    if sibling.is_file() {
      return Some(sibling);
    }
    std::env::var_os("PATH").and_then(|paths| {
      std::env::split_paths(&paths)
        .map(|d| d.join("continuum-host"))
        .find(|p| p.is_file())
    })
  }

  /// KWin only lets listed programs create virtual outputs: register the
  /// host (`continuum-host --install-desktop-file`).
  pub fn install_desktop_file() -> Result<(), String> {
    let exe = Self::executable().ok_or("continuum-host wasn't found")?;
    let out = Command::new(&exe)
      .arg("--install-desktop-file")
      .output()
      .map_err(|e| e.to_string())?;
    if out.status.success() {
      Ok(())
    } else {
      Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
  }

  pub fn desktop_file_installed() -> bool {
    dirs::data_dir().is_some_and(|d| d.join("applications/dev.continuum.host.desktop").is_file())
  }
}

trait ExitWithParent {
  /// SIGTERM the child when this app exits, however it exits.
  fn exit_with_parent(&mut self) -> &mut Self;
}

impl ExitWithParent for Command {
  fn exit_with_parent(&mut self) -> &mut Self {
    // SAFETY: prctl is async-signal-safe.
    unsafe {
      self.pre_exec(|| {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
        Ok(())
      })
    }
  }
}

/// This PC's host fingerprint, from the host's key (if it has one yet).
fn host_fingerprint() -> Option<String> {
  let path = settings::config_dir().join("host.key");
  path.is_file().then(|| {
    continuum_core::crypto::Identity::load_or_create(&path)
      .ok()
      .map(|id| id.fingerprint())
  })?
}

/// "abcd-ef01-2345-6789" from the first 8 bytes of a 32-byte hex key.
pub fn fingerprint_of_hex_key(hex: &str) -> Option<String> {
  let hex = hex.trim().to_ascii_lowercase();
  if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
    return None;
  }
  Some(
    (0..4)
      .map(|i| &hex[i * 4..i * 4 + 4])
      .collect::<Vec<_>>()
      .join("-")
  )
}

struct Supervisor {
  status: Arc<Mutex<Status>>,
  notify: Notify,
  tx: Sender<Cmd>,
  settings: HostSettings,
  child: Option<Child>,
  /// Identifies the current child's log lines.
  generation: u64,
  running_args: Vec<String>,
  stopping: bool,
  restart_at: Option<Instant>,
  restart_delay: Duration,
  /// A viewer paired: stop accepting new ones once it has gone.
  paired_this_session: bool,
  /// The paired-viewer list (or KWin's permission) changed: restart to
  /// reload it.
  trust_changed: bool,
  last_error: Option<String>,
  service_checked: Option<Instant>,
  service_active: bool,
  /// `journalctl -f` on the service while it's the host: its log drives
  /// the status the same way the child's does.
  journal: Option<Child>
}

impl Supervisor {
  fn run(&mut self, rx: Receiver<Cmd>) {
    loop {
      match rx.recv_timeout(Duration::from_millis(250)) {
        Ok(Cmd::Settings(s)) => self.settings = s,
        Ok(Cmd::Line(generation, line)) if generation == self.generation => {
          let from_service = self.journal.is_some();
          self.handle(&line, from_service)
        }
        Ok(Cmd::Line(..)) => {}
        Ok(Cmd::Forget(fp)) => self.forget(&fp),
        Ok(Cmd::Restart) => self.trust_changed = true,
        Ok(Cmd::Stop) => {
          self.settings.enabled = false;
          self.stop();
          self.wait_exit();
        }
        Err(RecvTimeoutError::Timeout) => {}
        Err(RecvTimeoutError::Disconnected) => return
      }
      self.reap();
      self.apply();
    }
  }

  fn update(&self, f: impl FnOnce(&mut Status)) {
    {
      let mut s = self.status.lock().unwrap();
      f(&mut s);
      s.serial += 1;
    }
    (self.notify)();
  }

  fn append_log(&self, line: String) {
    self.update(|s| {
      s.log.push(line);
      if s.log.len() > 2000 {
        let n = s.log.len() - 2000;
        s.log.drain(..n);
      }
    });
  }

  fn viewers_empty(&self) -> bool {
    self.status.lock().unwrap().viewers.is_empty()
  }

  /// Is the systemd user service hosting this PC? Checked every few
  /// seconds.
  fn service_is_active(&mut self) -> bool {
    if self
      .service_checked
      .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
    {
      self.service_checked = Some(Instant::now());
      self.service_active = Command::new("systemctl")
        .args(["--user", "--quiet", "is-active", "continuum-host.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    }
    self.service_active
  }

  /// Bring the process in line with the settings. A running stream isn't
  /// cut for a settings change: the restart waits until no viewer is
  /// connected (turning hosting off stops at once).
  fn apply(&mut self) {
    if !self.settings.enabled {
      self.stop();
      self.stop_journal();
      if self.child.is_none() {
        self.set_state(State::Off);
      }
      return;
    }
    if self.child.is_none() && self.service_is_active() {
      self.restart_at = None;
      self.set_state(State::Service);
      if self.journal.is_none() {
        self.follow_journal();
      }
      return;
    }
    self.stop_journal();
    let args = self.arguments();
    if self.child.is_some() {
      if !self.stopping && (args != self.running_args || self.trust_changed) && self.viewers_empty()
      {
        self.append_log("settings changed; restarting the host".into());
        self.trust_changed = false;
        self.stop();
        self.restart_at = Some(Instant::now());
      }
      return;
    }
    if self.restart_at.is_none_or(|t| Instant::now() >= t) {
      self.restart_at = None;
      self.start(args);
    }
  }

  fn set_state(&self, state: State) {
    if self.status.lock().unwrap().state != state {
      log::info!("hosting: {state:?}");
      self.update(|s| s.state = state);
    }
  }

  fn follow_journal(&mut self) {
    let spawned = Command::new("journalctl")
      .args([
        "--user",
        "--unit=continuum-host.service",
        "--output=cat",
        "--lines=300",
        "--follow",
        "--no-pager"
      ])
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .stderr(Stdio::null())
      .exit_with_parent()
      .spawn();
    let Ok(mut child) = spawned else { return };
    self.generation += 1;
    self.update(|s| s.viewers.clear());
    if let Some(out) = child.stdout.take() {
      self.read_lines(Box::new(out));
    }
    self.journal = Some(child);
  }

  fn stop_journal(&mut self) {
    if let Some(mut j) = self.journal.take() {
      let _ = j.kill();
      let _ = j.wait();
      self.generation += 1;
      self.update(|s| s.viewers.clear());
    }
  }

  /// Forward lines from `pipe` as `Cmd::Line` of the current generation.
  fn read_lines(&self, pipe: Box<dyn std::io::Read + Send>) {
    let tx = self.tx.clone();
    let generation = self.generation;
    let _ = std::thread::Builder::new()
      .name("host-log".into())
      .spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
          // Also on the app's own stderr, for a terminal it was started
          // from (CONTINUUM_HOST_LOG sets the host's level).
          eprintln!("host: {line}");
          if tx.send(Cmd::Line(generation, line)).is_err() {
            break;
          }
        }
      });
  }

  fn arguments(&self) -> Vec<String> {
    let h = &self.settings;
    let mut a = vec![
      "--bind".to_string(),
      format!("0.0.0.0:{}", h.port),
      "--bitrate-mbps".into(),
      h.bitrate_mbps.to_string(),
      "--fps".into(),
      h.fps.to_string(),
      "--abr".into(),
      h.abr.clone(),
    ];
    let name = h.name.trim();
    if !name.is_empty() {
      a.extend(["--name".into(), name.to_string()]);
    }
    let flags = [
      (!h.advertise, "--no-mdns"),
      (!h.audio, "--no-audio"),
      (!h.clipboard, "--no-clipboard"),
      (h.yuv444, "--yuv444"),
      (!h.virtual_display, "--no-virtual-display"),
      (h.accept_new, "--pair")
    ];
    a.extend(
      flags
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, f)| f.to_string())
    );
    a
  }

  fn start(&mut self, args: Vec<String>) {
    let Some(exe) = HostService::executable() else {
      self.set_state(State::Failed(
        "continuum-host wasn't found (build it, or set CONTINUUM_HOST_BIN)".into()
      ));
      return;
    };
    let log_level = std::env::var("CONTINUUM_HOST_LOG").unwrap_or_else(|_| "info".into());
    let spawned = Command::new(&exe)
      .args(&args)
      // The host exits by itself if this app goes away without stopping it.
      .env("CONTINUUM_EXIT_WITH_PARENT", "1")
      .env("RUST_LOG_STYLE", "never")
      .env("RUST_LOG", log_level)
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .spawn();
    let mut child = match spawned {
      Ok(c) => c,
      Err(e) => {
        self.set_state(State::Failed(format!("Couldn't start the host: {e}")));
        return;
      }
    };
    self.generation += 1;
    for pipe in [
      child
        .stdout
        .take()
        .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
      child
        .stderr
        .take()
        .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>)
    ]
    .into_iter()
    .flatten()
    {
      self.read_lines(pipe);
    }
    self.append_log(format!(
      "started host: {} {}",
      exe.display(),
      args.join(" ")
    ));
    self.child = Some(child);
    self.running_args = args;
    self.stopping = false;
    self.update(|s| {
      s.state = State::Starting;
      s.viewers.clear();
    });
  }

  /// SIGTERM: the host restores what it changed and exits.
  fn stop(&mut self) {
    if let Some(c) = &self.child &&
      !self.stopping
    {
      self.stopping = true;
      // SAFETY: plain kill(2) on our own child.
      unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
    }
  }

  /// Wait up to 1.5 s for a stopping host, then SIGKILL.
  fn wait_exit(&mut self) {
    let deadline = Instant::now() + Duration::from_millis(1500);
    while self.child.is_some() && Instant::now() < deadline {
      self.reap();
      std::thread::sleep(Duration::from_millis(20));
    }
    if let Some(mut c) = self.child.take() {
      let _ = c.kill();
      let _ = c.wait();
    }
    self.update(|s| {
      s.state = State::Off;
      s.viewers.clear();
    });
  }

  fn reap(&mut self) {
    let Some(child) = &mut self.child else { return };
    let Ok(Some(status)) = child.try_wait() else {
      return;
    };
    self.child = None;
    self.generation += 1;
    self.update(|s| s.viewers.clear());
    if self.stopping {
      self.stopping = false;
      self.set_state(if self.settings.enabled {
        State::Starting
      } else {
        State::Off
      });
      return;
    }
    let reason = self
      .last_error
      .take()
      .unwrap_or_else(|| format!("The host exited ({status})"));
    self.append_log(format!("host exited: {status}"));
    self.set_state(State::Failed(reason));
    self.restart_at = Some(Instant::now() + self.restart_delay);
    self.restart_delay = (self.restart_delay * 2).min(Duration::from_secs(30));
  }

  /// A host log line. `from_service`: the systemd service's (its own
  /// options; the state stays `Service`).
  fn handle(&mut self, line: &str, from_service: bool) {
    self.append_log(line.to_string());
    // env_logger: "[time LEVEL module] message"
    let message = line.split_once("] ").map_or(line, |(_, m)| m).trim();
    let words: Vec<&str> = message.split_whitespace().collect();
    let after = |prefix: &[&str]| -> Option<String> {
      (words.len() > prefix.len() && words[..prefix.len()] == *prefix)
        .then(|| words[prefix.len()].trim_end_matches(';').to_string())
    };
    if let Some(fp) = after(&["host", "fingerprint"]) {
      self.update(|s| s.fingerprint = Some(fp));
    } else if from_service && !matches!(words.first(), Some(&"viewer" | &"rejected")) {
      // The service's state is `Service`; only its viewers and refusals
      // count.
    } else if message.starts_with("listening on ") {
      self.restart_delay = Duration::from_secs(1);
      self.last_error = None;
      self.set_state(State::Running);
    } else if words.len() >= 5 &&
      words[0] == "viewer" &&
      words[2] == "connected" &&
      words[3] == "from"
    {
      let v = Viewer {
        fingerprint: words[1].to_string(),
        address: words[4].to_string()
      };
      self.update(|s| {
        s.viewers.retain(|x| x.address != v.address);
        s.viewers.push(v);
      });
    } else if words.len() >= 3 && words[0] == "viewer" && words[2] == "disconnected" {
      let addr = words[1].to_string();
      self.update(|s| s.viewers.retain(|x| x.address != addr));
      self.viewer_left();
    } else if after(&["paired", "new", "viewer"]).is_some() {
      self.paired_this_session = true;
    } else if let Some(fp) = after(&["rejected", "unknown", "viewer"]) {
      self.update(|s| s.rejected = Some((fp, Instant::now())));
    } else if let Some(e) = message.strip_prefix("Error: ") {
      self.last_error = Some(e.to_string());
    }
  }

  fn viewer_left(&mut self) {
    if !self.viewers_empty() {
      return;
    }
    // Pairing is for one viewer at a time: once the one that just paired
    // has gone, stop accepting new ones.
    if self.paired_this_session {
      self.paired_this_session = false;
      self.settings.accept_new = false;
      // Saved from the UI thread (listeners must not call `update`).
      let _ = std::thread::spawn(|| settings::update(|s| s.host.accept_new = false));
    }
  }

  fn forget(&mut self, fp: &str) {
    let path = HostService::trust_file();
    let Ok(text) = std::fs::read_to_string(&path) else {
      return;
    };
    let kept: Vec<&str> = text
      .lines()
      .filter(|l| fingerprint_of_hex_key(l).as_deref() != Some(fp))
      .collect();
    let mut out = kept.join("\n");
    if !kept.is_empty() {
      out.push('\n');
    }
    if let Err(e) = std::fs::write(&path, out) {
      log::warn!("forgetting viewer {fp}: {e}");
      return;
    }
    self.trust_changed = true;
    self.update(|_| {});
  }
}

impl Drop for Supervisor {
  fn drop(&mut self) {
    self.stop_journal();
    if let Some(mut c) = self.child.take() {
      let _ = c.kill();
      let _ = c.wait();
    }
  }
}

/// Open at login: an XDG autostart entry that starts the app in the tray.
pub fn set_open_at_login(on: bool) {
  let Some(dir) = dirs::config_dir().map(|d| d.join("autostart")) else {
    return;
  };
  let path = dir.join("dev.continuum.Continuum.desktop");
  if !on {
    let _ = std::fs::remove_file(&path);
    return;
  }
  let Ok(exe) = std::env::current_exe() else {
    return;
  };
  let entry = [
    "[Desktop Entry]".to_string(),
    "Type=Application".into(),
    "Name=Continuum".into(),
    "Comment=Remote desktop: view and host".into(),
    format!("Exec={} --background", exe.display()),
    "Icon=dev.continuum.Continuum".into(),
    "X-KDE-autostart-phase=2".into(),
    String::new()
  ]
  .join("\n");
  if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, entry)) {
    log::warn!("autostart entry: {e}");
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn fingerprint_format() {
    let key = "0123456789abcdef".repeat(4);
    assert_eq!(
      fingerprint_of_hex_key(&key).as_deref(),
      Some("0123-4567-89ab-cdef")
    );
    assert_eq!(fingerprint_of_hex_key("abc"), None);
  }
}
