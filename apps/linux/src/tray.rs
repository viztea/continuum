//! The tray item (StatusNotifierItem), shown while hosting is on or a
//! stream is open. It's the Mac app's menu bar item and Stream menu in one:
//!
//! - While streaming: the host's displays, full screen, stats, pointer lock,
//!   mute, clipboard sync, reset zoom, disconnect.
//! - While hosting: status, viewers, pairing, this PC's fingerprint and
//!   address, and shortcuts to the windows.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ksni::menu::{CheckmarkItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{MenuItem, ToolTip, Tray};

use crate::host_service::{State, Status};

#[derive(Clone, Debug)]
pub enum Action {
  OpenMain,
  HostingSettings,
  HostLog,
  SetAcceptNew(bool),
  Copy(String),
  StopHosting,
  Quit,
  // Stream
  SelectDisplay(u32),
  ToggleFullscreen,
  ToggleStats,
  TogglePointerLock,
  SetMuted(bool),
  SetClipboardSync(bool),
  ResetZoom,
  Disconnect
}

#[derive(Clone, Debug, Default)]
pub struct HostSection {
  pub status: Status,
  pub accept_new: bool,
  pub address: String
}

#[derive(Clone, Debug, Default)]
pub struct StreamSection {
  pub host: String,
  /// Still connecting.
  pub connecting: bool,
  /// (id, name) and the one streamed.
  pub displays: Vec<(u32, String)>,
  pub active: u32,
  pub fullscreen: bool,
  pub stats: bool,
  pub pointer_locked: bool,
  pub muted: bool,
  pub clipboard_sync: bool
}

pub struct AppTray {
  pub host: Option<HostSection>,
  pub stream: Option<StreamSection>,
  pub on_action: Arc<dyn Fn(Action) + Send + Sync>
}

impl AppTray {
  fn act(&self, a: Action) {
    (self.on_action)(a);
  }

  fn host_line(h: &HostSection) -> String {
    let n = h.status.viewers.len();
    match &h.status.state {
      State::Off | State::Starting => "Starting the host…".into(),
      State::Service if n == 0 => "Hosting through the systemd service".into(),
      State::Running | State::Service if n == 1 => "Streaming to 1 viewer".into(),
      State::Running | State::Service if n > 1 => format!("Streaming to {n} viewers"),
      State::Running | State::Service => "Waiting for viewers".into(),
      State::Failed(why) => format!("Host stopped: {why}")
    }
  }

  fn stream_line(s: &StreamSection) -> String {
    if s.connecting {
      format!("Connecting to {}…", s.host)
    } else {
      format!("Viewing {}", s.host)
    }
  }

  fn stream_menu(s: &StreamSection) -> Vec<MenuItem<Self>> {
    let mut m = vec![header(Self::stream_line(s))];
    if s.connecting {
      m.push(item("Cancel", |t| t.act(Action::Disconnect)));
      return m;
    }
    if s.displays.len() > 1 {
      let selected = s.displays.iter().position(|d| d.0 == s.active).unwrap_or(0);
      let ids: Vec<u32> = s.displays.iter().map(|d| d.0).collect();
      m.push(
        SubMenu {
          label: "Display".into(),
          submenu: vec![
            RadioGroup {
              selected,
              select: Box::new(move |t: &mut AppTray, i| {
                if let Some(&id) = ids.get(i) {
                  t.act(Action::SelectDisplay(id));
                }
              }),
              options: s
                .displays
                .iter()
                .enumerate()
                .map(|(i, d)| RadioItem {
                  label: if i < 9 {
                    format!("{} (Ctrl+Alt+Shift+{})", d.1, i + 1)
                  } else {
                    d.1.clone()
                  },
                  ..Default::default()
                })
                .collect()
            }
            .into(),
          ],
          ..Default::default()
        }
        .into()
      );
    }
    m.push(check("Full Screen", s.fullscreen, |t| {
      t.act(Action::ToggleFullscreen)
    }));
    m.push(check("Stats in the Title", s.stats, |t| {
      t.act(Action::ToggleStats)
    }));
    m.push(check("Pointer Lock", s.pointer_locked, |t| {
      t.act(Action::TogglePointerLock)
    }));
    let muted = s.muted;
    m.push(check("Mute Host Audio", muted, move |t| {
      t.act(Action::SetMuted(!muted))
    }));
    let sync = s.clipboard_sync;
    m.push(check("Sync Clipboard", sync, move |t| {
      t.act(Action::SetClipboardSync(!sync))
    }));
    m.push(item("Reset Host Zoom", |t| t.act(Action::ResetZoom)));
    m.push(item("Disconnect", |t| t.act(Action::Disconnect)));
    m
  }

  fn host_menu(h: &HostSection) -> Vec<MenuItem<Self>> {
    let mut m = vec![header(Self::host_line(h))];
    for v in &h.status.viewers {
      m.push(header(format!("    {} · {}", v.fingerprint, v.address)));
    }
    if let Some((fp, at)) = &h.status.rejected &&
      recently(*at) &&
      !h.accept_new
    {
      m.push(item(
        format!("Viewer {fp} was refused. Accept New Viewers…"),
        |t| t.act(Action::SetAcceptNew(true))
      ));
    }
    let accept = h.accept_new;
    m.push(
      CheckmarkItem {
        label: "Accept New Viewers".into(),
        checked: accept,
        enabled: h.status.state != State::Service,
        activate: Box::new(move |t: &mut AppTray| t.act(Action::SetAcceptNew(!accept))),
        ..Default::default()
      }
      .into()
    );
    if let Some(fp) = h.status.fingerprint.clone() {
      m.push(item(format!("This PC: {fp} (copy)"), move |t| {
        t.act(Action::Copy(fp.clone()))
      }));
    }
    let address = h.address.clone();
    m.push(item(format!("Address: {address} (copy)"), move |t| {
      t.act(Action::Copy(address.clone()))
    }));
    m
  }
}

fn item(label: impl Into<String>, f: impl Fn(&mut AppTray) + Send + 'static) -> MenuItem<AppTray> {
  StandardItem {
    label: label.into(),
    activate: Box::new(f),
    ..Default::default()
  }
  .into()
}

fn check(
  label: &str, checked: bool, f: impl Fn(&mut AppTray) + Send + 'static
) -> MenuItem<AppTray> {
  CheckmarkItem {
    label: label.into(),
    checked,
    activate: Box::new(f),
    ..Default::default()
  }
  .into()
}

fn header(label: impl Into<String>) -> MenuItem<AppTray> {
  StandardItem {
    label: label.into(),
    enabled: false,
    ..Default::default()
  }
  .into()
}

impl Tray for AppTray {
  fn id(&self) -> String {
    "dev.continuum.Continuum".into()
  }

  fn title(&self) -> String {
    "Continuum".into()
  }

  fn icon_name(&self) -> String {
    let failed = self
      .host
      .as_ref()
      .is_some_and(|h| matches!(h.status.state, State::Failed(_)));
    let busy = self.stream.is_some() ||
      self
        .host
        .as_ref()
        .is_some_and(|h| !h.status.viewers.is_empty());
    if failed {
      "dialog-warning"
    } else if busy {
      "media-playback-start"
    } else {
      "video-display"
    }
    .into()
  }

  fn tool_tip(&self) -> ToolTip {
    let lines: Vec<String> = self
      .stream
      .iter()
      .map(AppTray::stream_line)
      .chain(self.host.iter().map(AppTray::host_line))
      .collect();
    ToolTip {
      title: "Continuum".into(),
      description: lines.join("\n"),
      ..Default::default()
    }
  }

  fn activate(&mut self, _x: i32, _y: i32) {
    self.act(Action::OpenMain);
  }

  fn menu(&self) -> Vec<MenuItem<Self>> {
    let mut m = Vec::new();
    if let Some(s) = &self.stream {
      m.extend(Self::stream_menu(s));
      m.push(MenuItem::Separator);
    }
    if let Some(h) = &self.host {
      m.extend(Self::host_menu(h));
      m.push(MenuItem::Separator);
    }
    m.push(item("Open Continuum", |t| t.act(Action::OpenMain)));
    if self.host.is_some() {
      m.push(item("Hosting Settings…", |t| {
        t.act(Action::HostingSettings)
      }));
      m.push(item("Host Log", |t| t.act(Action::HostLog)));
      m.push(MenuItem::Separator);
      m.push(item("Stop Hosting", |t| t.act(Action::StopHosting)));
    }
    m.push(item("Quit Continuum", |t| t.act(Action::Quit)));
    m
  }
}

/// A refused viewer is offered for ten minutes.
pub fn recently(at: Instant) -> bool {
  at.elapsed() < Duration::from_secs(600)
}
