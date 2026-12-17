//! Input event model. Keys are USB HID usages (page 0x07) so neither side's
//! native keycodes leak onto the wire; each platform maps to/from HID.

pub mod evdev;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MouseButton {
  Left    = 1,
  Right   = 2,
  Middle  = 3,
  Back    = 4,
  Forward = 5
}

impl MouseButton {
  pub fn from_u8(v: u8) -> Option<Self> {
    Some(match v {
      1 => Self::Left,
      2 => Self::Right,
      3 => Self::Middle,
      4 => Self::Back,
      5 => Self::Forward,
      _ => return None
    })
  }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InputEvent {
  /// USB HID keyboard usage (page 0x07), e.g. 0x04 = 'A'.
  Key {
    usage: u16,
    down: bool
  },
  Button {
    button: MouseButton,
    down: bool
  },
  /// Absolute pointer position, normalized to the streamed surface (0..=1).
  MoveAbs {
    x: f32,
    y: f32
  },
  /// Relative motion in host pixels (pointer-locked / gaming mode).
  MoveRel {
    dx: f32,
    dy: f32
  },
  /// Scroll. `precise` = trackpad pixel deltas, else wheel notches (120 = one
  /// notch).
  Scroll {
    dx: f32,
    dy: f32,
    precise: bool
  },
  /// Viewer lost focus: release every held key/button on the host.
  ReleaseAll
}

/// HID usage IDs for modifiers, handy for both sides.
pub mod hid {
  pub const LEFT_CTRL: u16 = 0xe0;
  pub const LEFT_SHIFT: u16 = 0xe1;
  pub const LEFT_ALT: u16 = 0xe2;
  pub const LEFT_GUI: u16 = 0xe3;
  pub const RIGHT_CTRL: u16 = 0xe4;
  pub const RIGHT_SHIFT: u16 = 0xe5;
  pub const RIGHT_ALT: u16 = 0xe6;
  pub const RIGHT_GUI: u16 = 0xe7;
}
