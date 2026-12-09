//! The tray item (StatusNotifierItem) shown while hosting is on, like the
//! Mac menu bar item: status, viewers, pairing, this PC's fingerprint and
//! address, and shortcuts to the windows.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ksni::menu::{CheckmarkItem, StandardItem};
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
  Quit
}

pub struct HostTray {
  pub status: Status,
  pub accept_new: bool,
  pub address: String,
  pub on_action: Arc<dyn Fn(Action) + Send + Sync>
}

impl HostTray {
  fn act(&self, a: Action) {
    (self.on_action)(a);
  }

  fn status_line(&self) -> String {
    let n = self.status.viewers.len();
    match &self.status.state {
      State::Off | State::Starting => "Starting the host…".into(),
      State::Service if n == 0 => "Hosting through the systemd service".into(),
      State::Running | State::Service if n == 1 => "Streaming to 1 viewer".into(),
      State::Running | State::Service if n > 1 => format!("Streaming to {n} viewers"),
      State::Running | State::Service => "Waiting for viewers".into(),
      State::Failed(why) => format!("Host stopped: {why}")
    }
  }
}

fn item(
  label: impl Into<String>, f: impl Fn(&mut HostTray) + Send + 'static
) -> MenuItem<HostTray> {
  StandardItem {
    label: label.into(),
    activate: Box::new(f),
    ..Default::default()
  }
  .into()
}

fn header(label: impl Into<String>) -> MenuItem<HostTray> {
  StandardItem {
    label: label.into(),
    enabled: false,
    ..Default::default()
  }
  .into()
}

impl Tray for HostTray {
  fn id(&self) -> String {
    "dev.continuum.Continuum".into()
  }

  fn title(&self) -> String {
    "Continuum".into()
  }

  fn icon_name(&self) -> String {
    match &self.status.state {
      State::Failed(_) => "dialog-warning",
      _ if !self.status.viewers.is_empty() => "media-playback-start",
      _ => "video-display"
    }
    .into()
  }

  fn tool_tip(&self) -> ToolTip {
    ToolTip {
      title: "Continuum".into(),
      description: self.status_line(),
      ..Default::default()
    }
  }

  fn activate(&mut self, _x: i32, _y: i32) {
    self.act(Action::OpenMain);
  }

  fn menu(&self) -> Vec<MenuItem<Self>> {
    let mut m = vec![header(self.status_line())];
    for v in &self.status.viewers {
      m.push(header(format!("    {} · {}", v.fingerprint, v.address)));
    }
    if let Some((fp, at)) = &self.status.rejected &&
      at.elapsed() < Duration::from_secs(600) &&
      !self.accept_new
    {
      m.push(item(
        format!("Viewer {fp} was refused. Accept New Viewers…"),
        |t| t.act(Action::SetAcceptNew(true))
      ));
    }
    m.push(MenuItem::Separator);
    m.push(
      CheckmarkItem {
        label: "Accept New Viewers".into(),
        checked: self.accept_new,
        enabled: self.status.state != State::Service,
        activate: Box::new(|t: &mut HostTray| t.act(Action::SetAcceptNew(!t.accept_new))),
        ..Default::default()
      }
      .into()
    );
    if let Some(fp) = &self.status.fingerprint {
      let fp = fp.clone();
      m.push(item(format!("This PC: {fp} (copy)"), move |t| {
        t.act(Action::Copy(fp.clone()))
      }));
    }
    let address = self.address.clone();
    m.push(item(format!("Address: {address} (copy)"), move |t| {
      t.act(Action::Copy(address.clone()))
    }));
    m.push(MenuItem::Separator);
    m.push(item("Open Continuum", |t| t.act(Action::OpenMain)));
    m.push(item("Hosting Settings…", |t| {
      t.act(Action::HostingSettings)
    }));
    m.push(item("Host Log", |t| t.act(Action::HostLog)));
    m.push(MenuItem::Separator);
    m.push(item("Stop Hosting", |t| t.act(Action::StopHosting)));
    m.push(item("Quit Continuum", |t| t.act(Action::Quit)));
    m
  }
}

/// Keeps "refused" entries from lingering in a tooltip after ten minutes.
pub fn recently(at: Instant) -> bool {
  at.elapsed() < Duration::from_secs(600)
}
