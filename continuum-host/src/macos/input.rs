//! Input injection with CGEvent: keys from HID usages (with modifier flags
//! tracked so shortcuts work), mouse buttons with click counts (double
//! clicks), absolute motion mapped onto the active display, relative motion
//! with deltas (games), and smooth (pixel) or discrete (line) scrolling.
//! Posting events needs the Accessibility permission.

use std::time::{Duration, Instant};

use continuum_core::input::{InputEvent, MouseButton};
use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{
  CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
  CGEventType, CGMouseButton, CGScrollEventUnit
};

use super::capture::Display;
use crate::capture::FrameSlot;
use crate::input::{Held, InputSink, WheelAccumulator};

/// USB HID keyboard usage (page 0x07) → macOS virtual keycode (kVK_*).
#[rustfmt::skip]
const HID_TO_KVK: &[(u16, u16)] = &[
  // Letters a..z
  (0x04, 0x00), (0x05, 0x0b), (0x06, 0x08), (0x07, 0x02), (0x08, 0x0e), (0x09, 0x03),
  (0x0a, 0x05), (0x0b, 0x04), (0x0c, 0x22), (0x0d, 0x26), (0x0e, 0x28), (0x0f, 0x25),
  (0x10, 0x2e), (0x11, 0x2d), (0x12, 0x1f), (0x13, 0x23), (0x14, 0x0c), (0x15, 0x0f),
  (0x16, 0x01), (0x17, 0x11), (0x18, 0x20), (0x19, 0x09), (0x1a, 0x0d), (0x1b, 0x07),
  (0x1c, 0x10), (0x1d, 0x06),
  // 1..9, 0
  (0x1e, 0x12), (0x1f, 0x13), (0x20, 0x14), (0x21, 0x15), (0x22, 0x17), (0x23, 0x16),
  (0x24, 0x1a), (0x25, 0x1c), (0x26, 0x19), (0x27, 0x1d),
  (0x28, 0x24), // Return
  (0x29, 0x35), // Escape
  (0x2a, 0x33), // Backspace (Delete)
  (0x2b, 0x30), // Tab
  (0x2c, 0x31), // Space
  (0x2d, 0x1b), // -
  (0x2e, 0x18), // =
  (0x2f, 0x21), // [
  (0x30, 0x1e), // ]
  (0x31, 0x2a), // backslash
  (0x32, 0x2a), // non-US #
  (0x33, 0x29), // ;
  (0x34, 0x27), // '
  (0x35, 0x32), // `
  (0x36, 0x2b), // ,
  (0x37, 0x2f), // .
  (0x38, 0x2c), // /
  (0x39, 0x39), // Caps Lock
  // F1..F12
  (0x3a, 0x7a), (0x3b, 0x78), (0x3c, 0x63), (0x3d, 0x76), (0x3e, 0x60), (0x3f, 0x61),
  (0x40, 0x62), (0x41, 0x64), (0x42, 0x65), (0x43, 0x6d), (0x44, 0x67), (0x45, 0x6f),
  (0x46, 0x69), // Print Screen → F13
  (0x47, 0x6b), // Scroll Lock → F14
  (0x48, 0x71), // Pause → F15
  (0x49, 0x72), // Insert → Help
  (0x4a, 0x73), // Home
  (0x4b, 0x74), // Page Up
  (0x4c, 0x75), // Delete (forward)
  (0x4d, 0x77), // End
  (0x4e, 0x79), // Page Down
  (0x4f, 0x7c), // Right
  (0x50, 0x7b), // Left
  (0x51, 0x7d), // Down
  (0x52, 0x7e), // Up
  (0x53, 0x47), // Num Lock → Keypad Clear
  (0x54, 0x4b), // KP /
  (0x55, 0x43), // KP *
  (0x56, 0x4e), // KP -
  (0x57, 0x45), // KP +
  (0x58, 0x4c), // KP Enter
  (0x59, 0x53), (0x5a, 0x54), (0x5b, 0x55), (0x5c, 0x56), (0x5d, 0x57), (0x5e, 0x58),
  (0x5f, 0x59), (0x60, 0x5b), (0x61, 0x5c), // KP 1..9
  (0x62, 0x52), // KP 0
  (0x63, 0x41), // KP .
  (0x64, 0x0a), // non-US backslash (ISO §)
  (0x65, 0x6e), // Application (context menu)
  (0x67, 0x51), // KP =
  (0x68, 0x69), (0x69, 0x6b), (0x6a, 0x71), (0x6b, 0x6a), (0x6c, 0x40), (0x6d, 0x4f),
  (0x6e, 0x50), (0x6f, 0x5a), // F13..F20
  (0x75, 0x72), // Help
  (0x7f, 0x4a), // Mute
  (0x80, 0x48), // Volume Up
  (0x81, 0x49), // Volume Down
  (0x85, 0x5f), // KP , (JIS)
  (0x87, 0x5e), // International1 (JIS _)
  (0x89, 0x5d), // International3 (JIS ¥)
  (0x90, 0x68), // LANG1 (Kana)
  (0x91, 0x66), // LANG2 (Eisu)
  (0xe0, 0x3b), // Left Control
  (0xe1, 0x38), // Left Shift
  (0xe2, 0x3a), // Left Option
  (0xe3, 0x37), // Left Command
  (0xe4, 0x3e), // Right Control
  (0xe5, 0x3c), // Right Shift
  (0xe6, 0x3d), // Right Option
  (0xe7, 0x36)  // Right Command
];

pub fn hid_to_kvk(usage: u16) -> Option<u16> {
  HID_TO_KVK
    .binary_search_by_key(&usage, |&(h, _)| h)
    .ok()
    .map(|i| HID_TO_KVK[i].1)
}

/// Modifier flags a held modifier key contributes: the generic mask plus
/// the device-dependent left/right bit (NX_DEVICE*KEYMASK), which some apps
/// check.
fn modifier_flags(usage: u16) -> Option<u64> {
  let (generic, device) = match usage {
    0xe0 => (CGEventFlags::MaskControl, 0x0001),
    0xe1 => (CGEventFlags::MaskShift, 0x0002),
    0xe2 => (CGEventFlags::MaskAlternate, 0x0020),
    0xe3 => (CGEventFlags::MaskCommand, 0x0008),
    0xe4 => (CGEventFlags::MaskControl, 0x2000),
    0xe5 => (CGEventFlags::MaskShift, 0x0004),
    0xe6 => (CGEventFlags::MaskAlternate, 0x0040),
    0xe7 => (CGEventFlags::MaskCommand, 0x0010),
    _ => return None
  };
  Some(generic.0 | device)
}

/// Keys on the numeric keypad carry the NumericPad flag; arrows and the
/// navigation block carry it plus SecondaryFn, as real keyboards send them.
fn key_flags(usage: u16) -> u64 {
  match usage {
    0x54..=0x63 | 0x67 | 0x85 => CGEventFlags::MaskNumericPad.0,
    0x4f..=0x52 => CGEventFlags::MaskNumericPad.0 | CGEventFlags::MaskSecondaryFn.0,
    0x49..=0x4e | 0x3a..=0x45 | 0x68..=0x6f | 0x75 => CGEventFlags::MaskSecondaryFn.0,
    _ => 0
  }
}

/// Clicks this close in time and space count as a multi-click.
const MULTI_CLICK: Duration = Duration::from_millis(500);
const MULTI_CLICK_DIST: f64 = 4.0;

pub struct MacInput {
  slot: FrameSlot,
  displays: Vec<Display>,
  source: Option<CFRetained<CGEventSource>>,
  held: Held,
  /// Held modifier usages.
  modifiers: Vec<u16>,
  buttons: [bool; 5],
  /// Where we last put the pointer, and when.
  pos: CGPoint,
  moved_at: Instant,
  wheel: WheelAccumulator,
  last_click: Option<(MouseButton, Instant, CGPoint, i64)>
}

// SAFETY: the sink lives on the input thread; the event source is only used
// from there (CGEventSource is a thread-safe CF object, just not marked so).
unsafe impl Send for MacInput {}

impl MacInput {
  pub fn new(slot: FrameSlot, displays: Vec<Display>) -> Self {
    let pos = CGEvent::new(None)
      .map(|e| CGEvent::location(Some(&e)))
      .unwrap_or_default();
    Self {
      slot,
      displays,
      source: CGEventSource::new(CGEventSourceStateID::HIDSystemState),
      held: Held::default(),
      modifiers: Vec::new(),
      buttons: [false; 5],
      pos,
      moved_at: Instant::now(),
      wheel: WheelAccumulator::default(),
      last_click: None
    }
  }

  fn flags(&self) -> u64 {
    self
      .modifiers
      .iter()
      .filter_map(|&u| modifier_flags(u))
      .fold(0, |a, f| a | f)
  }

  fn post(&self, e: &CGEvent, extra_flags: u64) {
    CGEvent::set_flags(Some(e), CGEventFlags(self.flags() | extra_flags));
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(e));
  }

  fn active(&self) -> Option<&Display> {
    self.displays.get(self.slot.active() as usize)
  }

  fn key(&mut self, usage: u16, down: bool) {
    let Some(code) = hid_to_kvk(usage) else {
      log::debug!("no macOS key for HID usage {usage:#x}");
      return;
    };
    let is_mod = modifier_flags(usage).is_some();
    if is_mod {
      self.modifiers.retain(|&u| u != usage);
      if down {
        self.modifiers.push(usage);
      }
    }
    let Some(e) = CGEvent::new_keyboard_event(self.source.as_deref(), code, down) else {
      return;
    };
    if is_mod {
      // Modifiers arrive as flag changes, not key presses.
      CGEvent::set_type(Some(&e), CGEventType::FlagsChanged);
    }
    self.post(&e, key_flags(usage));
  }

  /// The pointer position to act at. Ours, unless someone moved the mouse
  /// on the Mac itself since (reading the system's at once could miss a
  /// move we've just posted).
  fn sync_pos(&mut self) {
    if self.moved_at.elapsed() > Duration::from_millis(250) &&
      let Some(e) = CGEvent::new(None)
    {
      self.pos = CGEvent::location(Some(&e));
    }
  }

  fn button_index(b: MouseButton) -> usize {
    match b {
      MouseButton::Left => 0,
      MouseButton::Right => 1,
      MouseButton::Middle => 2,
      MouseButton::Back => 3,
      MouseButton::Forward => 4
    }
  }

  fn button(&mut self, b: MouseButton, down: bool) {
    self.sync_pos();
    let i = Self::button_index(b);
    self.buttons[i] = down;
    let (kind, cg) = match (b, down) {
      (MouseButton::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
      (MouseButton::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
      (MouseButton::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
      (MouseButton::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
      (_, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
      (_, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center)
    };
    // Click count: consecutive presses of one button close together.
    let clicks = if down {
      let n = match self.last_click {
        Some((lb, t, p, n))
          if lb == b &&
            t.elapsed() < MULTI_CLICK &&
            (p.x - self.pos.x).abs() <= MULTI_CLICK_DIST &&
            (p.y - self.pos.y).abs() <= MULTI_CLICK_DIST =>
        {
          n + 1
        }
        _ => 1
      };
      self.last_click = Some((b, Instant::now(), self.pos, n));
      n
    } else {
      self.last_click.map_or(1, |c| c.3)
    };
    let Some(e) = CGEvent::new_mouse_event(self.source.as_deref(), kind, self.pos, cg) else {
      return;
    };
    CGEvent::set_integer_value_field(Some(&e), CGEventField::MouseEventClickState, clicks);
    CGEvent::set_integer_value_field(Some(&e), CGEventField::MouseEventButtonNumber, i as i64);
    self.post(&e, 0);
  }

  /// Move the pointer to `p` (global points), as a drag if a button is held.
  fn move_to(&mut self, p: CGPoint, delta: (f64, f64)) {
    self.pos = p;
    self.moved_at = Instant::now();
    let (kind, cg) = if self.buttons[0] {
      (CGEventType::LeftMouseDragged, CGMouseButton::Left)
    } else if self.buttons[1] {
      (CGEventType::RightMouseDragged, CGMouseButton::Right)
    } else if self.buttons[2..].iter().any(|&b| b) {
      (CGEventType::OtherMouseDragged, CGMouseButton::Center)
    } else {
      (CGEventType::MouseMoved, CGMouseButton::Left)
    };
    let Some(e) = CGEvent::new_mouse_event(self.source.as_deref(), kind, p, cg) else {
      return;
    };
    CGEvent::set_integer_value_field(
      Some(&e),
      CGEventField::MouseEventDeltaX,
      delta.0.round() as i64
    );
    CGEvent::set_integer_value_field(
      Some(&e),
      CGEventField::MouseEventDeltaY,
      delta.1.round() as i64
    );
    self.post(&e, 0);
  }

  fn scroll(&mut self, units: CGScrollEventUnit, dx: i32, dy: i32) {
    if dx == 0 && dy == 0 {
      return;
    }
    self.sync_pos();
    let Some(e) = CGEvent::new_scroll_wheel_event2(self.source.as_deref(), units, 2, dy, dx, 0)
    else {
      return;
    };
    CGEvent::set_location(Some(&e), self.pos);
    self.post(&e, 0);
  }
}

impl InputSink for MacInput {
  fn handle(&mut self, ev: InputEvent) {
    self.held.track(&ev);
    match ev {
      InputEvent::Key { usage, down } => self.key(usage, down),
      InputEvent::Button { button, down } => self.button(button, down),
      InputEvent::MoveAbs { x, y } => {
        let Some(d) = self.active().copied() else {
          return;
        };
        let b = d.bounds;
        // Stay a fraction inside the right/bottom edge (still on this
        // display).
        let p = CGPoint {
          x: b.origin.x + (x as f64).clamp(0.0, 1.0) * (b.size.width - 0.01),
          y: b.origin.y + (y as f64).clamp(0.0, 1.0) * (b.size.height - 0.01)
        };
        let delta = (p.x - self.pos.x, p.y - self.pos.y);
        self.move_to(p, delta);
      }
      InputEvent::MoveRel { dx, dy } => {
        // Points, as the viewer's own mouse deltas are.
        let (dx, dy) = (dx as f64, dy as f64);
        self.sync_pos();
        let mut p = CGPoint { x: self.pos.x + dx, y: self.pos.y + dy };
        if let Some(d) = self.active() {
          let b = d.bounds;
          p.x = p.x.clamp(b.origin.x, b.origin.x + b.size.width - 0.01);
          p.y = p.y.clamp(b.origin.y, b.origin.y + b.size.height - 0.01);
        }
        self.move_to(p, (dx, dy));
      }
      // The viewer sends macOS scroll deltas as they are (positive = up),
      // which is CGEvent's convention too.
      InputEvent::Scroll { dx, dy, precise: true } => self.scroll(
        CGScrollEventUnit::Pixel,
        dx.round() as i32,
        dy.round() as i32
      ),
      InputEvent::Scroll { dx, dy, precise: false } => {
        let (sx, sy) = self.wheel.add(dx, dy);
        self.scroll(CGScrollEventUnit::Line, sx, sy);
      }
      InputEvent::ReleaseAll => {
        for r in self.held.drain_releases() {
          self.handle(r);
        }
      }
    }
  }
}

/// Can this process post events? Logs how to grant it if not, and asks
/// macOS to prompt (once).
pub fn check_permission() -> bool {
  if objc2_core_graphics::CGPreflightPostEventAccess() {
    log::info!("input: Accessibility permission granted, injecting with CGEvent");
    return true;
  }
  log::warn!(
    "input: no Accessibility permission, so viewer input is IGNORED by macOS. Allow this app (or \
     the terminal running continuum-host) in System Settings → Privacy & Security → \
     Accessibility, then restart the host."
  );
  objc2_core_graphics::CGRequestPostEventAccess();
  false
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn keymap_is_sorted_and_maps_basics() {
    assert!(HID_TO_KVK.windows(2).all(|w| w[0].0 < w[1].0));
    assert_eq!(hid_to_kvk(0x04), Some(0x00)); // a
    assert_eq!(hid_to_kvk(0x1d), Some(0x06)); // z
    assert_eq!(hid_to_kvk(0x28), Some(0x24)); // Return
    assert_eq!(hid_to_kvk(0xe3), Some(0x37)); // Command
    assert_eq!(hid_to_kvk(0x02), None);
  }

  #[test]
  fn modifier_flags_combine() {
    let f = modifier_flags(0xe3).unwrap() | modifier_flags(0xe1).unwrap();
    assert_ne!(f & CGEventFlags::MaskCommand.0, 0);
    assert_ne!(f & CGEventFlags::MaskShift.0, 0);
    assert_eq!(f & CGEventFlags::MaskControl.0, 0);
  }
}
