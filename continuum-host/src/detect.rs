//! Change detection: which parts of a new frame differ from the last one
//! encoded, from the pixels rather than the compositor's damage (KWin's
//! blur damages whole windows, even the whole screen, when anything behind
//! them changes).
//!
//! The Linux CUDA backend (`linux::detect`) compares each new frame with the
//! previous one on the GPU, one 16 px cell (the encoder's region grid,
//! [`MASK_CELL`]) per thread block, and hashes every row of every 64 px tile
//! column for scroll detection ([`crate::scroll`]); only those results
//! (~0.5 MB) come back to the CPU. Elsewhere there is no backend: damage
//! (and `Lossless::diff`) as before.
//!
//! The backend is checked against the CPU on its first frames ([`cells`],
//! [`row_hashes`] define what it must compute) and switched off for good on
//! any mismatch or error.

use anyhow::Result;
use continuum_core::wire::tiles::Move;

use crate::capture::Frame;
use crate::encode::{MASK_CELL, RegionMask};
use crate::scroll;

/// What changed between the previous fresh frame and this one.
pub struct Detection {
  /// Cells whose pixels differ (`RegionMask` grid).
  pub cells: RegionMask,
  /// Content that moved vertically (only when asked for).
  pub moves: Vec<Move>
}

/// A way to compare frames on the GPU.
pub trait Backend: Send {
  /// Compare `frame` with the previous frame given (then keep it as the
  /// next one's reference): one byte per [`MASK_CELL`] cell, nonzero where
  /// any pixel differs (row-major, `RegionMask::dims`), and [`row_hashes`]
  /// of `frame`. `Ok(false)`: no reference yet (none given, or a different
  /// size): only the hashes are set.
  fn run(&mut self, frame: &Frame, cells: &mut Vec<u8>, hashes: &mut Vec<u64>) -> Result<bool>;
  /// Forget the reference.
  fn reset(&mut self);
}

/// Frames checked against the CPU after the backend starts.
const SELF_CHECK_FRAMES: u32 = 3;

pub struct ChangeDetector {
  backend: Option<Box<dyn Backend>>,
  /// Off for good (not wanted, unavailable, or it failed).
  off: bool,
  size: (u32, u32),
  cells: Vec<u8>,
  hashes: Vec<u64>,
  prev_hashes: Vec<u64>,
  /// The previous frame's pixels while self-checking, and checks left.
  check_ref: Option<Vec<u8>>,
  checks_left: u32
}

impl ChangeDetector {
  /// `enabled`: try the GPU backend (where there is one).
  pub fn new(enabled: bool) -> Self {
    Self {
      backend: None,
      off: !enabled || !cfg!(target_os = "linux"),
      size: (0, 0),
      cells: Vec::new(),
      hashes: Vec::new(),
      prev_hashes: Vec::new(),
      check_ref: None,
      checks_left: SELF_CHECK_FRAMES
    }
  }

  /// Comparing frames on the GPU (so far).
  pub fn active(&self) -> bool {
    !self.off && self.backend.is_some()
  }

  /// The next frame starts afresh (size change, new encoder, skipped
  /// frames): it has nothing to be compared with.
  pub fn reset(&mut self) {
    if let Some(b) = self.backend.as_mut() {
      b.reset();
    }
    self.prev_hashes.clear();
    self.check_ref = None;
  }

  fn disable(&mut self, why: &str) {
    log::warn!("GPU change detection off: {why}; using damage and CPU checks");
    self.off = true;
    self.backend = None;
    self.prev_hashes.clear();
    self.check_ref = None;
  }

  /// What changed since the previous frame given (each fresh frame once,
  /// in order). None: unknown (no backend, first frame, an error).
  pub fn detect(&mut self, frame: &Frame, want_moves: bool) -> Option<Detection> {
    if self.off {
      return None;
    }
    if self.backend.is_none() {
      match open_backend(frame) {
        Ok(Some(b)) => {
          log::info!("GPU change detection on");
          self.backend = Some(b);
        }
        // Not a GPU frame (yet): try again with the next.
        Ok(None) => return None,
        Err(e) => {
          self.disable(&format!("{e:#}"));
          return None;
        }
      }
    }
    if self.size != (frame.width, frame.height) {
      self.size = (frame.width, frame.height);
      self.reset();
    }
    let backend = self.backend.as_mut()?;
    let t0 = std::time::Instant::now();
    let compared = match backend.run(frame, &mut self.cells, &mut self.hashes) {
      Ok(c) => c,
      Err(e) => {
        self.disable(&format!("{e:#}"));
        return None;
      }
    };
    log::trace!(
      "change detection: {:.2} ms",
      t0.elapsed().as_secs_f64() * 1000.0
    );
    let mut cells = RegionMask::new(frame.width, frame.height);
    let (cols, rows) = cells.dims();
    let n_strips = scroll::strips(frame.width);
    if (compared && self.cells.len() != (cols * rows) as usize) ||
      self.hashes.len() != n_strips * frame.height as usize
    {
      self.disable("the GPU returned the wrong amount of data");
      return None;
    }
    if self.checks_left > 0 &&
      let Err(e) = self.self_check(frame, compared)
    {
      self.disable(&format!("{e:#}"));
      return None;
    }
    if !compared {
      // The next frame's moves are found against this one.
      std::mem::swap(&mut self.prev_hashes, &mut self.hashes);
      return None;
    }
    for (c, &b) in cells.cells_mut().iter_mut().zip(&self.cells) {
      *c = b != 0;
    }
    let moves = if want_moves && self.prev_hashes.len() == self.hashes.len() && !cells.is_empty() {
      scroll::find_moves(&self.prev_hashes, &self.hashes, frame.width, frame.height)
    } else {
      Vec::new()
    };
    std::mem::swap(&mut self.prev_hashes, &mut self.hashes);
    Some(Detection { cells, moves })
  }

  /// The first frames: the GPU's answers must match the CPU's.
  fn self_check(&mut self, frame: &Frame, compared: bool) -> Result<()> {
    let mut cur = Vec::new();
    let stride = match crate::tiles::read_pixels(frame, &mut cur) {
      Ok(s) => s,
      // Can't check (no pixels): the size checks will have to do.
      Err(e) => {
        log::debug!("change detection self-check skipped: {e:#}");
        self.checks_left = 0;
        return Ok(());
      }
    };
    let (w, h) = (frame.width, frame.height);
    let want = row_hashes(&cur, stride, w, h);
    if let Some(at) = self.hashes.iter().zip(&want).position(|(a, b)| a != b) {
      anyhow::bail!("row hashes differ from the CPU's (first at {at})");
    }
    if compared && let Some(prev) = &self.check_ref {
      let want = cells(prev, &cur, stride, w, h);
      if let Some(at) = self
        .cells
        .iter()
        .zip(&want)
        .position(|(a, b)| (*a != 0) != (*b != 0))
      {
        anyhow::bail!("changed cells differ from the CPU's (first at {at})");
      }
      self.checks_left -= 1;
      if self.checks_left == 0 {
        log::info!("GPU change detection matches the CPU");
      }
    }
    self.check_ref = (self.checks_left > 0).then_some(cur);
    Ok(())
  }
}

#[cfg(target_os = "linux")]
fn open_backend(frame: &Frame) -> Result<Option<Box<dyn Backend>>> {
  let Some(gpu) = &frame.gpu else {
    return Ok(None);
  };
  Ok(Some(Box::new(crate::linux::detect::CudaDetector::new(
    gpu
  )?)))
}

#[cfg(not(target_os = "linux"))]
fn open_backend(_: &Frame) -> Result<Option<Box<dyn Backend>>> {
  Ok(None)
}

/// A pixel as compared: colour only (the fourth byte is padding, or alpha
/// that tiles don't carry).
fn px(p: &[u8]) -> u32 {
  u32::from_le_bytes([p[0], p[1], p[2], p[3]]) & 0x00ff_ffff
}

/// Which [`MASK_CELL`] cells differ between two `w`×`h` frames (4 bytes per
/// pixel, rows `stride` apart): what the GPU computes.
pub fn cells(prev: &[u8], cur: &[u8], stride: usize, w: u32, h: u32) -> Vec<u8> {
  let (cols, rows) = (w.div_ceil(MASK_CELL), h.div_ceil(MASK_CELL));
  let mut out = vec![0u8; (cols * rows) as usize];
  for y in 0..h as usize {
    let (a, b) = (&prev[y * stride..], &cur[y * stride..]);
    let row = (y / MASK_CELL as usize) * cols as usize;
    for x in 0..w as usize {
      let i = x * 4;
      if px(&a[i..i + 4]) != px(&b[i..i + 4]) {
        out[row + x / MASK_CELL as usize] = 1;
      }
    }
  }
  out
}

/// A pixel's share of its row hash: its colour and position in the strip,
/// mixed (SplitMix64's finalizer). Summed, so the GPU can add up a row's
/// pixels in any order.
pub fn mix(px: u32, x_in_strip: u32) -> u64 {
  let mut z = (px as u64 | ((x_in_strip as u64) << 32)).wrapping_add(0x9e37_79b9_7f4a_7c15);
  z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
  z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
  z ^ (z >> 31)
}

/// Per row, per 64 px tile column: the sum of [`mix`] over its pixels
/// (row-major, `scroll::strips` per row). What the GPU computes.
pub fn row_hashes(px_data: &[u8], stride: usize, w: u32, h: u32) -> Vec<u64> {
  let n = scroll::strips(w);
  let mut out = vec![0u64; n * h as usize];
  for y in 0..h as usize {
    let row = &px_data[y * stride..];
    for x in 0..w as usize {
      let i = x * 4;
      let s = x / 64;
      let v = &mut out[y * n + s];
      *v = v.wrapping_add(mix(px(&row[i..i + 4]), (x % 64) as u32));
    }
  }
  out
}

/// A cheaper row hash for frames already on the CPU (`Lossless::diff`):
/// not what the GPU computes, so never mixed with its hashes.
pub fn fast_row_hashes(px_data: &[u8], stride: usize, w: u32, h: u32) -> Vec<u64> {
  const K: u64 = 0x9e37_79b9_7f4a_7c15;
  let n = scroll::strips(w);
  let mut out = vec![0u64; n * h as usize];
  for y in 0..h as usize {
    let row = &px_data[y * stride..y * stride + w as usize * 4];
    for (s, strip) in row.chunks(64 * 4).enumerate() {
      let mut v = strip.len() as u64;
      let (words, rest) = strip.as_chunks::<8>();
      for word in words {
        let w = u64::from_le_bytes(*word) & 0x00ff_ffff_00ff_ffff;
        v = (v.rotate_left(23) ^ w).wrapping_mul(K);
      }
      for p in rest.as_chunks::<4>().0 {
        v = (v.rotate_left(23) ^ px(p) as u64).wrapping_mul(K);
      }
      out[y * n + s] = v ^ (v >> 29);
    }
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  fn image(w: u32, h: u32, seed: u8) -> Vec<u8> {
    (0..w * h * 4)
      .map(|i| {
        (i as u8)
          .wrapping_mul(37)
          .wrapping_add(seed ^ (i / 997) as u8)
      })
      .collect()
  }

  #[test]
  fn cells_cover_partial_edges_and_ignore_padding() {
    let (w, h) = (40, 20); // 3 × 2 cells, the last ones partial
    let a = image(w, h, 1);
    let mut b = a.clone();
    assert!(cells(&a, &b, w as usize * 4, w, h).iter().all(|&c| c == 0));
    b[3] ^= 0xff; // padding byte of pixel (0, 0): not a change
    assert!(cells(&a, &b, w as usize * 4, w, h).iter().all(|&c| c == 0));
    let at = |x: usize, y: usize| (y * w as usize + x) * 4;
    b[at(39, 19)] ^= 1;
    b[at(17, 3)] ^= 1;
    assert_eq!(cells(&a, &b, w as usize * 4, w, h), vec![0, 1, 0, 0, 0, 1]);
  }

  #[test]
  fn row_hashes_see_every_pixel_and_its_place() {
    let (w, h) = (130, 3); // 3 strips, the last 2 px wide
    let a = image(w, h, 5);
    let ha = row_hashes(&a, w as usize * 4, w, h);
    assert_eq!(ha.len(), 9);
    let mut b = a.clone();
    b[(w as usize + 129) * 4 + 1] ^= 1; // row 1, last strip
    let hb = row_hashes(&b, w as usize * 4, w, h);
    let diff: Vec<_> = (0..9).filter(|&i| ha[i] != hb[i]).collect();
    assert_eq!(diff, vec![5]);
    // Swapping two pixels changes the hash (position counts).
    let mut c = a.clone();
    for k in 0..4 {
      c.swap(k, 4 + k);
    }
    assert_ne!(row_hashes(&c, w as usize * 4, w, h)[0], ha[0]);
    // The same for the CPU-only hash, which ignores padding too.
    let fa = fast_row_hashes(&a, w as usize * 4, w, h);
    let fb = fast_row_hashes(&b, w as usize * 4, w, h);
    let diff: Vec<_> = (0..9).filter(|&i| fa[i] != fb[i]).collect();
    assert_eq!(diff, vec![5]);
    let mut d = a.clone();
    d[3] ^= 0x55;
    assert_eq!(fast_row_hashes(&d, w as usize * 4, w, h), fa);
  }

  #[test]
  fn equal_rows_hash_equal_wherever_they_are() {
    // A row moved down by 2 has the same hash at its new place.
    let (w, h) = (64, 4);
    let a = image(w, h, 9);
    let mut b = vec![0u8; a.len()];
    let row = w as usize * 4;
    b[2 * row..3 * row].copy_from_slice(&a[..row]);
    assert_eq!(row_hashes(&b, row, w, h)[2], row_hashes(&a, row, w, h)[0]);
  }

  #[test]
  fn no_backend_means_unknown() {
    let mut d = ChangeDetector::new(true);
    let f = Frame {
      width: 64,
      height: 64,
      stride: 256,
      layout: crate::capture::PixelLayout::Bgrx,
      capture_us: 0,
      data: vec![0; 64 * 256],
      gpu: None,
      native: None,
      damage: None
    };
    assert!(d.detect(&f, true).is_none());
    assert!(!d.active());
  }
}
