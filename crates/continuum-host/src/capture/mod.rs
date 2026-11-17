//! Capture sources publish frames into a latest-wins [`FrameSlot`]; the
//! encoder never queues behind a stale frame.

pub mod testpattern;

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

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

#[derive(Default)]
struct SlotInner {
  latest: Option<Frame>,
  free: Vec<Vec<u8>>,
  closed: bool
}

/// Single-producer, single-consumer latest-frame mailbox with buffer recycling.
#[derive(Clone, Default)]
pub struct FrameSlot {
  inner: Arc<(Mutex<SlotInner>, Condvar)>
}

impl FrameSlot {
  /// Get a recycled buffer (or a new one) to capture into.
  pub fn buffer(&self) -> Vec<u8> {
    self.inner.0.lock().unwrap().free.pop().unwrap_or_default()
  }

  /// Publish a frame, replacing (and recycling) any unconsumed one.
  pub fn publish(&self, frame: Frame) {
    let (m, cv) = &*self.inner;
    let mut g = m.lock().unwrap();
    if let Some(old) = g.latest.replace(frame) {
      g.free.push(old.data);
    }
    cv.notify_one();
  }

  /// Wait up to `timeout` for a new frame.
  pub fn take(&self, timeout: Duration) -> Option<Frame> {
    let (m, cv) = &*self.inner;
    let g = m.lock().unwrap();
    let (mut g, _) = cv
      .wait_timeout_while(g, timeout, |s| s.latest.is_none() && !s.closed)
      .unwrap();
    g.latest.take()
  }

  /// Return a consumed frame's buffer for reuse.
  pub fn recycle(&self, data: Vec<u8>) {
    let mut g = self.inner.0.lock().unwrap();
    if g.free.len() < 4 {
      g.free.push(data);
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
  pub description: String
}
