//! USB HID keyboard usages (page 0x07) ↔ Linux evdev keycodes, for the
//! Linux host (injecting) and the Linux viewer (Wayland reports evdev codes).

use super::MouseButton;

#[rustfmt::skip]
const HID_TO_EVDEV: &[(u16, u16)] = &[
  // Letters a..z
  (0x04, 30), (0x05, 48), (0x06, 46), (0x07, 32), (0x08, 18), (0x09, 33), (0x0a, 34),
  (0x0b, 35), (0x0c, 23), (0x0d, 36), (0x0e, 37), (0x0f, 38), (0x10, 50), (0x11, 49),
  (0x12, 24), (0x13, 25), (0x14, 16), (0x15, 19), (0x16, 31), (0x17, 20), (0x18, 22),
  (0x19, 47), (0x1a, 17), (0x1b, 45), (0x1c, 21), (0x1d, 44),
  // 1..9, 0
  (0x1e, 2), (0x1f, 3), (0x20, 4), (0x21, 5), (0x22, 6), (0x23, 7), (0x24, 8), (0x25, 9),
  (0x26, 10), (0x27, 11),
  (0x28, 28),  // Enter
  (0x29, 1),   // Escape
  (0x2a, 14),  // Backspace
  (0x2b, 15),  // Tab
  (0x2c, 57),  // Space
  (0x2d, 12),  // -
  (0x2e, 13),  // =
  (0x2f, 26),  // [
  (0x30, 27),  // ]
  (0x31, 43),  // backslash
  (0x32, 43),  // non-US #
  (0x33, 39),  // ;
  (0x34, 40),  // '
  (0x35, 41),  // `
  (0x36, 51),  // ,
  (0x37, 52),  // .
  (0x38, 53),  // /
  (0x39, 58),  // Caps Lock
  // F1..F12
  (0x3a, 59), (0x3b, 60), (0x3c, 61), (0x3d, 62), (0x3e, 63), (0x3f, 64), (0x40, 65),
  (0x41, 66), (0x42, 67), (0x43, 68), (0x44, 87), (0x45, 88),
  (0x46, 99),  // Print Screen (SysRq)
  (0x47, 70),  // Scroll Lock
  (0x48, 119), // Pause
  (0x49, 110), // Insert
  (0x4a, 102), // Home
  (0x4b, 104), // Page Up
  (0x4c, 111), // Delete
  (0x4d, 107), // End
  (0x4e, 109), // Page Down
  (0x4f, 106), // Right
  (0x50, 105), // Left
  (0x51, 108), // Down
  (0x52, 103), // Up
  (0x53, 69),  // Num Lock
  (0x54, 98),  // KP /
  (0x55, 55),  // KP *
  (0x56, 74),  // KP -
  (0x57, 78),  // KP +
  (0x58, 96),  // KP Enter
  (0x59, 79), (0x5a, 80), (0x5b, 81), (0x5c, 75), (0x5d, 76), (0x5e, 77), (0x5f, 71),
  (0x60, 72), (0x61, 73), (0x62, 82), // KP 1..9, 0
  (0x63, 83),  // KP .
  (0x64, 86),  // non-US backslash (ISO key)
  (0x65, 127), // Application / Menu
  (0x66, 116), // Power
  (0x67, 117), // KP =
  // F13..F24
  (0x68, 183), (0x69, 184), (0x6a, 185), (0x6b, 186), (0x6c, 187), (0x6d, 188),
  (0x6e, 189), (0x6f, 190), (0x70, 191), (0x71, 192), (0x72, 193), (0x73, 194),
  (0x7f, 113), // Mute
  (0x80, 115), // Volume Up
  (0x81, 114), // Volume Down
  (0x85, 121), // KP comma (JIS)
  (0x87, 89),  // International1 (Ro)
  (0x89, 124), // International3 (Yen)
  (0x90, 122), // LANG1 (Hangeul / Kana)
  (0x91, 123), // LANG2 (Hanja / Eisu)
  // Modifiers
  (0xe0, 29), (0xe1, 42), (0xe2, 56), (0xe3, 125), (0xe4, 97), (0xe5, 54), (0xe6, 100),
  (0xe7, 126),
];

pub fn hid_to_evdev(usage: u16) -> Option<u16> {
  HID_TO_EVDEV
    .iter()
    .find(|(h, _)| *h == usage)
    .map(|(_, e)| *e)
}

/// The HID usage for an evdev keycode. Where two usages share a key (US
/// backslash and non-US #), the first listed wins.
pub fn evdev_to_hid(code: u16) -> Option<u16> {
  HID_TO_EVDEV
    .iter()
    .find(|(_, e)| *e == code)
    .map(|(h, _)| *h)
}

pub fn button_to_evdev(b: MouseButton) -> u16 {
  match b {
    MouseButton::Left => 0x110,
    MouseButton::Right => 0x111,
    MouseButton::Middle => 0x112,
    MouseButton::Back => 0x113,
    MouseButton::Forward => 0x114
  }
}

/// evdev BTN_LEFT.. → wire button.
pub fn evdev_to_button(code: u32) -> Option<MouseButton> {
  Some(match code {
    0x110 => MouseButton::Left,
    0x111 => MouseButton::Right,
    0x112 => MouseButton::Middle,
    0x113 | 0x116 => MouseButton::Back,
    0x114 | 0x115 => MouseButton::Forward,
    _ => return None
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn letters_and_modifiers() {
    assert_eq!(hid_to_evdev(0x04), Some(30)); // A
    assert_eq!(hid_to_evdev(0x1d), Some(44)); // Z
    assert_eq!(hid_to_evdev(0x27), Some(11)); // 0
    assert_eq!(hid_to_evdev(0xe3), Some(125)); // Left GUI → KEY_LEFTMETA
    assert_eq!(hid_to_evdev(0x00), None);
  }

  #[test]
  fn round_trip() {
    assert_eq!(evdev_to_hid(30), Some(0x04));
    assert_eq!(evdev_to_hid(43), Some(0x31)); // backslash, not non-US #
    assert_eq!(evdev_to_hid(125), Some(0xe3));
    assert_eq!(evdev_to_button(0x110), Some(MouseButton::Left));
  }

  #[test]
  fn no_duplicate_hid_entries() {
    let mut seen = std::collections::HashSet::new();
    for (h, _) in HID_TO_EVDEV {
      assert!(seen.insert(h), "duplicate HID usage {h:#x}");
    }
  }
}
