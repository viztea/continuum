//! macOS host: ScreenCaptureKit capture (one stream per display, frames as
//! IOSurface-backed pixel buffers), VideoToolbox encoding without copies,
//! CGEvent input, cursor as data. Built on the objc2 framework crates.

pub mod audio;
pub mod capture;
pub mod clipboard;
pub mod cursor;
pub mod input;
pub mod power;
pub mod sys;
pub mod vt;

use anyhow::Result;

use crate::capture::cursor::CursorFeed;
use crate::capture::{DisplayRegistry, FrameSlot, Source};
use crate::input::InputSink;

/// Start capturing every display; input goes to the active one.
/// `audio_bitrate`: capture system audio as Opus at this rate.
pub fn start(
  fps: u32, yuv: bool, audio_bitrate: Option<i32>, clipboard: bool
) -> Result<(Source, Box<dyn InputSink>)> {
  if !objc2_core_graphics::CGPreflightScreenCaptureAccess() {
    log::warn!(
      "no Screen Recording permission yet: allow this app (or the terminal running \
       continuum-host) in System Settings → Privacy & Security → Screen & System Audio Recording, \
       then restart the host"
    );
    objc2_core_graphics::CGRequestScreenCaptureAccess();
  }
  let slot = FrameSlot::new(0);
  let (audio_sink, audio) = audio_bitrate.and_then(audio::start).unzip();
  let cap = std::sync::Arc::new(capture::start(&slot, fps, yuv, audio_sink)?);
  let cursor = CursorFeed::default();
  cursor::start(cursor.clone(), slot.clone(), cap.displays.clone());
  input::check_permission();
  let sink = input::MacInput::new(slot.clone(), cap.displays.clone());
  let source = Source {
    slot,
    description: format!("ScreenCaptureKit, {} display(s)", cap.info.len()),
    displays: DisplayRegistry::new(cap.info.clone()),
    virtual_display: None,
    audio,
    clipboard: if clipboard { clipboard::start() } else { None },
    hooks: Some(power::KeepAwake::start(cap.clone())),
    cursor: Some(cursor)
  };
  Ok((source, Box::new(sink)))
}
