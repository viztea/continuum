//! USB HID keyboard usages ↔ Linux evdev keycodes (shared with the Linux
//! viewer, so it lives in `continuum-core`).

pub use continuum_core::input::evdev::{button_to_evdev, hid_to_evdev};
