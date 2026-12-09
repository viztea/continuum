//! Settings, stored as JSON in `~/.config/continuum/linux-app.json`. The
//! same groups as the Mac app; streams and the host pick changes up as they
//! happen (see [`subscribe`]).

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
  // Display
  /// Present in step with the display (FIFO): no tearing, more latency.
  pub smooth_present: bool,
  /// Full screen: present immediately, tearing allowed (wp_tearing_control).
  pub fullscreen_tearing: bool,
  pub lossless_tiles: bool,
  pub start_fullscreen: bool,
  /// Resizing keeps the host display's shape (a physical display).
  pub keep_aspect: bool,
  /// Experimental: the host times frames to this display's refresh.
  pub frame_timing: bool,
  // Input
  /// Keyboard shortcuts inhibit: Meta, Alt+Tab etc. go to the host.
  pub capture_system_shortcuts: bool,
  pub reverse_scroll: bool,
  /// Touchpad scroll speed multiplier.
  pub scroll_speed: f32,
  // Audio & Clipboard
  pub audio_muted: bool,
  pub clipboard_sync: bool,
  // Network
  pub prefer_lan: bool,
  pub recents: Vec<RecentHost>,
  pub host: HostSettings
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentHost {
  pub name: String,
  pub address: String
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostSettings {
  pub enabled: bool,
  pub accept_new: bool,
  pub name: String,
  pub port: u16,
  pub bitrate_mbps: u32,
  pub fps: u32,
  /// "sensitive", "relaxed" or "off".
  pub abr: String,
  pub advertise: bool,
  pub audio: bool,
  pub clipboard: bool,
  pub yuv444: bool,
  pub virtual_display: bool,
  pub open_at_login: bool,
  /// Desktop notifications when a viewer connects or is turned away.
  pub notify: bool
}

impl Default for Settings {
  fn default() -> Self {
    Self {
      smooth_present: false,
      fullscreen_tearing: true,
      lossless_tiles: true,
      start_fullscreen: false,
      keep_aspect: true,
      frame_timing: false,
      capture_system_shortcuts: false,
      reverse_scroll: false,
      scroll_speed: 1.0,
      audio_muted: false,
      clipboard_sync: true,
      prefer_lan: true,
      recents: Vec::new(),
      host: HostSettings::default()
    }
  }
}

impl Default for HostSettings {
  fn default() -> Self {
    Self {
      enabled: false,
      accept_new: false,
      name: String::new(),
      port: 9870,
      bitrate_mbps: 40,
      fps: 120,
      abr: "sensitive".into(),
      advertise: true,
      audio: true,
      clipboard: true,
      yuv444: false,
      virtual_display: true,
      open_at_login: false,
      notify: true
    }
  }
}

/// `~/.config/continuum` (shared with the host and the viewer core).
pub fn config_dir() -> PathBuf {
  dirs::config_dir()
    .unwrap_or_else(|| PathBuf::from("."))
    .join("continuum")
}

fn path() -> PathBuf {
  config_dir().join("linux-app.json")
}

type Listener = Box<dyn Fn(&Settings) + Send>;

struct Store {
  settings: Settings,
  listeners: Vec<Listener>
}

fn store() -> &'static Mutex<Store> {
  static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
  STORE.get_or_init(|| {
    let settings = std::fs::read(path())
      .ok()
      .and_then(|b| serde_json::from_slice(&b).ok())
      .unwrap_or_default();
    Mutex::new(Store { settings, listeners: Vec::new() })
  })
}

pub fn get() -> Settings {
  store().lock().unwrap().settings.clone()
}

/// Change settings, save them and tell listeners (on this thread).
pub fn update(f: impl FnOnce(&mut Settings)) {
  let mut s = store().lock().unwrap();
  let before = s.settings.clone();
  f(&mut s.settings);
  if s.settings == before {
    return;
  }
  let dir = config_dir();
  let _ = std::fs::create_dir_all(&dir);
  match serde_json::to_vec_pretty(&s.settings) {
    Ok(bytes) => {
      let tmp = dir.join("linux-app.json.tmp");
      if let Err(e) = std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, path())) {
        log::warn!("saving settings: {e}");
      }
    }
    Err(e) => log::warn!("saving settings: {e}")
  }
  let now = s.settings.clone();
  for l in &s.listeners {
    l(&now);
  }
}

/// Called after every change, with the new settings. Runs on the thread
/// that made the change, with the store locked: don't call [`update`] from
/// it.
pub fn subscribe(f: impl Fn(&Settings) + Send + 'static) {
  store().lock().unwrap().listeners.push(Box::new(f));
}

/// Remember a host at the top of the recents (six at most).
pub fn remember(name: &str, address: &str) {
  update(|s| {
    s.recents.retain(|r| r.address != address);
    s.recents.insert(
      0,
      RecentHost {
        name: name.to_string(),
        address: address.to_string()
      }
    );
    s.recents.truncate(6);
  });
}
