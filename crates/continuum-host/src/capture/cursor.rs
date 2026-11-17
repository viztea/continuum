//! Host cursor as data instead of pixels: the capture source reports the
//! cursor's shape and position, and the viewer draws it locally so it tracks
//! the viewer's own pointer with zero network latency.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::sync::{Arc, Mutex};

pub struct CursorShape {
  pub serial: u32,
  pub width: u16,
  pub height: u16,
  pub hot_x: u16,
  pub hot_y: u16,
  /// Premultiplied BGRA, top-down, tightly packed.
  pub bgra: Vec<u8>
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CursorPos {
  pub visible: bool,
  /// Normalized to the active display.
  pub x: f32,
  pub y: f32
}

#[derive(Default)]
struct Inner {
  shape: Option<Arc<CursorShape>>,
  next_serial: u32,
  pos: CursorPos
}

/// Latest cursor shape/position, written by capture and read by the network
/// thread.
#[derive(Clone, Default)]
pub struct CursorFeed {
  inner: Arc<Mutex<Inner>>
}

impl CursorFeed {
  /// New shape; ignored if identical to the current one.
  pub fn set_shape(&self, width: u16, height: u16, hot_x: u16, hot_y: u16, bgra: Vec<u8>) {
    let mut g = self.inner.lock().unwrap();
    if let Some(s) = &g.shape &&
      s.width == width &&
      s.height == height &&
      s.hot_x == hot_x &&
      s.hot_y == hot_y &&
      s.bgra == bgra
    {
      return;
    }
    g.next_serial = g.next_serial.wrapping_add(1).max(1);
    let serial = g.next_serial;
    g.shape = Some(Arc::new(CursorShape {
      serial,
      width,
      height,
      hot_x,
      hot_y,
      bgra
    }));
  }

  pub fn set_pos(&self, pos: CursorPos) {
    self.inner.lock().unwrap().pos = pos;
  }

  pub fn snapshot(&self) -> (Option<Arc<CursorShape>>, CursorPos) {
    let g = self.inner.lock().unwrap();
    (g.shape.clone(), g.pos)
  }
}

/// Convert a packed 32-bit cursor bitmap to premultiplied BGRA. `order` is
/// the byte order of the source pixels (indices of B, G, R, A).
pub fn to_bgra(
  src: &[u8], width: usize, height: usize, stride: usize, order: [usize; 4]
) -> Vec<u8> {
  let mut out = Vec::with_capacity(width * height * 4);
  for row in 0..height {
    let line = &src[row * stride..row * stride + width * 4];
    for px in line.chunks_exact(4) {
      out.extend_from_slice(&[px[order[0]], px[order[1]], px[order[2]], px[order[3]]]);
    }
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn identical_shape_keeps_serial() {
    let f = CursorFeed::default();
    f.set_shape(1, 1, 0, 0, vec![1, 2, 3, 4]);
    let s1 = f.snapshot().0.unwrap().serial;
    f.set_shape(1, 1, 0, 0, vec![1, 2, 3, 4]);
    assert_eq!(f.snapshot().0.unwrap().serial, s1);
    f.set_shape(1, 1, 0, 0, vec![9, 2, 3, 4]);
    assert_ne!(f.snapshot().0.unwrap().serial, s1);
  }

  #[test]
  fn rgba_to_bgra() {
    // one RGBA pixel, stride padded to 8
    let src = [10, 20, 30, 40, 0, 0, 0, 0];
    assert_eq!(to_bgra(&src, 1, 1, 8, [2, 1, 0, 3]), vec![30, 20, 10, 40]);
  }
}
