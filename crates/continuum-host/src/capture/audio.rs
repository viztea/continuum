//! Host audio handed from the platform capture to the server: Opus frames
//! plus the switch that says whether anyone is listening.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};

/// One encoded 10 ms Opus frame.
pub struct EncodedAudio {
  /// Host monotonic clock at the frame's first sample.
  pub capture_us: u64,
  pub data: Vec<u8>
}

pub struct AudioCapture {
  pub frames: mpsc::Receiver<EncodedAudio>,
  /// Capture runs only while set (a viewer is connected and not muted).
  pub active: Arc<AtomicBool>
}
