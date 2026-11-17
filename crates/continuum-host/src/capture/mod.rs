//! Capture sources publish frames into a display-aware, latest-wins
//! [`FrameSlot`]. The encoder only ever sees the active display, and never
//! queues behind a stale frame.

pub mod cursor;
pub mod testpattern;

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use continuum_core::wire::DisplayInfo;

/// Packed 32-bit pixel layouts (byte order in memory).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelLayout {
  Bgra,
  Bgrx,
  Rgba,
  Rgbx
}

pub struct Frame {
  pub width: u32,
  pub height: u32,
  pub stride: usize,
  pub layout: PixelLayout,
  /// Host monotonic clock (`continuum_core::now_us`) at capture.
  pub capture_us: u64,
  /// Packed pixels in CPU memory (empty when `gpu` is set).
  pub data: Vec<u8>,
  /// Zero-copy path: a hardware frame (e.g. CUDA) the encoder takes as-is.
  pub gpu: Option<ffmpeg_next::frame::Video>
}

// SAFETY: the hardware frame is a refcounted handle; it is only read (encoded)
// after being handed over, never mutated concurrently.
unsafe impl Sync for Frame {}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// How often inactive displays refresh their standby frame, so switching to
/// a static screen shows current content immediately.
pub const STANDBY_INTERVAL_US: u64 = 500_000;

struct Entry {
  frame: Arc<Frame>,
  fresh: bool
}

#[derive(Default)]
struct SlotInner {
  frames: HashMap<u32, Entry>,
  active: u32,
  free: Vec<Vec<u8>>,
  closed: bool
}

/// Latest frame per display; the consumer takes the active display's.
#[derive(Clone, Default)]
pub struct FrameSlot {
  inner: Arc<(Mutex<SlotInner>, Condvar)>
}

impl FrameSlot {
  pub fn new(active: u32) -> Self {
    let slot = Self::default();
    slot.inner.0.lock().unwrap().active = active;
    slot
  }

  /// Get a recycled buffer (or a new one) to capture into.
  pub fn buffer(&self) -> Vec<u8> {
    self.inner.0.lock().unwrap().free.pop().unwrap_or_default()
  }

  pub fn active(&self) -> u32 {
    self.inner.0.lock().unwrap().active
  }

  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  /// Should `display` capture this frame? Always for the active display;
  /// throttled to a standby refresh otherwise.
  pub fn wants(&self, display: u32, last_publish_us: u64, now_us: u64) -> bool {
    self.active() == display || now_us.saturating_sub(last_publish_us) >= STANDBY_INTERVAL_US
  }

  /// Publish `display`'s newest frame, replacing any unconsumed one.
  pub fn publish(&self, display: u32, frame: Frame) {
    let (m, cv) = &*self.inner;
    let mut g = m.lock().unwrap();
    let entry = Entry { frame: Arc::new(frame), fresh: true };
    if let Some(old) = g.frames.insert(display, entry) &&
      let Ok(f) = Arc::try_unwrap(old.frame) &&
      g.free.len() < 4
    {
      g.free.push(f.data);
    }
    if g.active == display {
      cv.notify_one();
    }
  }

  /// Switch the active display. Its last known frame becomes due at once.
  pub fn select(&self, display: u32) {
    let (m, cv) = &*self.inner;
    let mut g = m.lock().unwrap();
    g.active = display;
    if let Some(e) = g.frames.get_mut(&display) {
      e.fresh = true;
    }
    cv.notify_one();
  }

  /// Wait up to `timeout` for a new frame of the active display.
  pub fn take(&self, timeout: Duration) -> Option<Arc<Frame>> {
    let (m, cv) = &*self.inner;
    let g = m.lock().unwrap();
    let (mut g, _) = cv
      .wait_timeout_while(g, timeout, |s| {
        !s.closed && !s.frames.get(&s.active).is_some_and(|e| e.fresh)
      })
      .unwrap();
    let active = g.active;
    let e = g.frames.get_mut(&active).filter(|e| e.fresh)?;
    e.fresh = false;
    Some(e.frame.clone())
  }

  /// Return a consumed frame; its buffer is reused if nothing else holds it.
  pub fn recycle(&self, frame: Arc<Frame>) {
    if let Ok(f) = Arc::try_unwrap(frame) {
      let mut g = self.inner.0.lock().unwrap();
      if g.free.len() < 4 && !f.data.is_empty() {
        g.free.push(f.data);
      }
    }
  }

  #[allow(dead_code)]
  pub fn close(&self) {
    let (m, cv) = &*self.inner;
    m.lock().unwrap().closed = true;
    cv.notify_all();
  }

  pub fn is_closed(&self) -> bool {
    self.inner.0.lock().unwrap().closed
  }
}

pub struct Source {
  pub slot: FrameSlot,
  pub description: String,
  pub displays: Vec<DisplayInfo>,
  /// Set when the cursor is captured as metadata (not baked into frames),
  /// so the viewer should draw it.
  pub cursor: Option<cursor::CursorFeed>
}

#[cfg(test)]
mod tests {
  use super::*;

  fn frame(w: u32) -> Frame {
    Frame {
      width: w,
      height: 1,
      stride: 4,
      layout: PixelLayout::Bgra,
      capture_us: 0,
      data: vec![0; 4],
      gpu: None
    }
  }

  #[test]
  fn only_active_display_is_taken() {
    let slot = FrameSlot::new(0);
    slot.publish(1, frame(11));
    assert!(slot.take(Duration::ZERO).is_none());
    slot.publish(0, frame(10));
    assert_eq!(slot.take(Duration::ZERO).unwrap().width, 10);
    assert!(slot.take(Duration::ZERO).is_none());
  }

  #[test]
  fn switching_resurfaces_last_frame() {
    let slot = FrameSlot::new(0);
    slot.publish(0, frame(10));
    slot.publish(1, frame(11));
    assert_eq!(slot.take(Duration::ZERO).unwrap().width, 10);
    slot.select(1);
    assert_eq!(slot.take(Duration::ZERO).unwrap().width, 11);
    // back to a display that was already consumed and is static
    slot.select(0);
    assert_eq!(slot.take(Duration::ZERO).unwrap().width, 10);
  }

  #[test]
  fn standby_throttle() {
    let slot = FrameSlot::new(0);
    assert!(slot.wants(0, 0, 1));
    assert!(!slot.wants(1, 0, 1));
    assert!(slot.wants(1, 0, STANDBY_INTERVAL_US));
  }
}
