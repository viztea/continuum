//! Input injection. Platform sinks translate wire events into native input.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

pub mod keymap;

use std::collections::HashSet;

use continuum_core::input::{InputEvent, MouseButton};

pub trait InputSink: Send {
  fn handle(&mut self, ev: InputEvent);
  /// Undo the compositor's desktop zoom (see `Control::ResetZoom`).
  fn reset_zoom(&mut self) {}
}

/// What the input thread executes.
pub enum SinkCmd {
  Input(InputEvent),
  ResetZoom
}

/// Sink for sources that can't inject (test pattern): just logs.
#[derive(Default)]
pub struct LogSink;

impl InputSink for LogSink {
  fn handle(&mut self, ev: InputEvent) {
    log::debug!("input {ev:?}");
  }
}

/// Tracks held keys/buttons so `ReleaseAll` (viewer lost focus or
/// disconnected) can't leave a modifier stuck on the host.
#[derive(Default)]
pub struct Held {
  keys: HashSet<u16>,
  buttons: HashSet<MouseButton>
}

impl Held {
  pub fn track(&mut self, ev: &InputEvent) {
    match *ev {
      InputEvent::Key { usage, down: true } => {
        self.keys.insert(usage);
      }
      InputEvent::Key { usage, down: false } => {
        self.keys.remove(&usage);
      }
      InputEvent::Button { button, down: true } => {
        self.buttons.insert(button);
      }
      InputEvent::Button { button, down: false } => {
        self.buttons.remove(&button);
      }
      _ => {}
    }
  }

  /// Release events for everything held, clearing the set.
  pub fn drain_releases(&mut self) -> Vec<InputEvent> {
    let keys = self
      .keys
      .drain()
      .map(|usage| InputEvent::Key { usage, down: false });
    let buttons = self
      .buttons
      .drain()
      .map(|button| InputEvent::Button { button, down: false });
    keys.chain(buttons).collect()
  }
}

/// Accumulates fractional wheel motion (120 units per notch) into whole steps.
#[derive(Default)]
pub struct WheelAccumulator {
  x: f32,
  y: f32
}

impl WheelAccumulator {
  pub fn add(&mut self, dx: f32, dy: f32) -> (i32, i32) {
    self.x += dx / 120.0;
    self.y += dy / 120.0;
    let (sx, sy) = (self.x.trunc(), self.y.trunc());
    self.x -= sx;
    self.y -= sy;
    (sx as i32, sy as i32)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn held_releases() {
    let mut h = Held::default();
    h.track(&InputEvent::Key { usage: 4, down: true });
    h.track(&InputEvent::Key { usage: 5, down: true });
    h.track(&InputEvent::Key { usage: 5, down: false });
    h.track(&InputEvent::Button { button: MouseButton::Left, down: true });
    let r = h.drain_releases();
    assert_eq!(r.len(), 2);
    assert!(h.drain_releases().is_empty());
  }

  #[test]
  fn wheel_accumulates() {
    let mut w = WheelAccumulator::default();
    assert_eq!(w.add(0.0, 60.0), (0, 0));
    assert_eq!(w.add(0.0, 60.0), (0, 1));
    assert_eq!(w.add(-240.0, -120.0), (-2, -1));
  }
}
