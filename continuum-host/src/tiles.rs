//! Lossless tiles: once the screen has settled, send exact pixels for the
//! regions that changed, which the viewer draws over the video until a frame
//! changes them again.
//!
//! The host tracks, per [`tiles::SIZE`] px tile, whether it changed since its
//! last lossless copy (`stale`) and whether the viewer may be drawing a copy
//! (`held`). A frame that changes held tiles carries their invalidation
//! (frame prefix, [`frame_flags::TILES`]), so the viewer drops them before
//! showing it. Tiles go out unreliably, tagged with the frame whose content
//! they match; one that's lost only leaves the video picture there.
//!
//! [`frame_flags::TILES`]: continuum_core::wire::frame_flags::TILES

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use continuum_core::wire::tiles::{self, Invalidate};
use continuum_core::wire::{TILE_CHUNK, TileChunk};

use crate::capture::{Frame, PixelLayout};
use crate::encode::RegionMask;

const SIZE: u32 = tiles::SIZE;

pub struct Lossless {
  width: u32,
  height: u32,
  cols: u32,
  rows: u32,
  /// Changed since its last lossless copy was sent.
  stale: Vec<bool>,
  /// The viewer may be drawing this tile's lossless copy.
  held: Vec<bool>,
  /// When each tile last changed: a tile is sent once it alone has been
  /// still for a while, whatever else is moving.
  changed_at: Vec<Instant>,
  /// The last frame that changed each tile, and the frame being encoded
  /// (see [`Self::encoding`]): after a loss the viewer must drop what the
  /// frames it missed changed.
  touched: Vec<Option<u32>>,
  encoding: u32,
  /// Tiles left in the current pass, the pixels they come from (packed
  /// rows, 4 bytes per pixel) and the frame those pixels are.
  queue: VecDeque<u32>,
  pixels: Vec<u8>,
  stride: usize,
  bgr_order: bool,
  frame_id: u32,
  raw: Vec<u8>,
  /// A frame being compared with `pixels` (unknown damage).
  scratch: Vec<u8>,
  /// What the last [`Self::diff`] found changed (for a debug overlay).
  diffed: Option<RegionMask>,
  /// Totals for the current pass: (tiles, compressed bytes).
  pub pass: (u32, usize)
}

impl Lossless {
  pub fn new(width: u32, height: u32) -> Self {
    let (cols, rows) = (width.div_ceil(SIZE), height.div_ceil(SIZE));
    let n = (cols * rows) as usize;
    Self {
      width,
      height,
      cols,
      rows,
      stale: vec![true; n],
      held: vec![false; n],
      changed_at: vec![Instant::now(); n],
      touched: vec![None; n],
      encoding: 0,
      queue: VecDeque::new(),
      pixels: Vec::new(),
      stride: 0,
      bgr_order: true,
      frame_id: 0,
      raw: Vec::new(),
      scratch: Vec::new(),
      diffed: None,
      pass: (0, 0)
    }
  }

  pub fn fits(&self, width: u32, height: u32) -> bool {
    self.width == width && self.height == height
  }

  /// What the last [`Self::diff`] found changed, once.
  pub fn take_diffed(&mut self) -> Option<RegionMask> {
    self.diffed.take()
  }

  /// The next [`Self::changed`] or [`Self::diff`] is for frame `id`.
  pub fn encoding(&mut self, id: u32) {
    self.encoding = id;
  }

  /// The viewer lost frames from `from` on and resumes at the frame being
  /// encoded, whose own changes (`own`, from [`Self::changed`] or
  /// [`Self::diff`]) are already recorded. It never saw the lost frames'
  /// invalidations, so it drops every tile changed since `from`, and keeps
  /// the rest: always a list, even an empty one, which tells it so (a
  /// recovery without one means drop everything).
  pub fn recovered(&mut self, from: u32, own: Option<Invalidate>) -> Invalidate {
    if own == Some(Invalidate::All) {
      return Invalidate::All;
    }
    let since = |t: Option<u32>| t.is_some_and(|t| t.wrapping_sub(from) as i32 >= 0);
    let mut list = Vec::new();
    for (i, &t) in self.touched.iter().enumerate() {
      if !since(t) {
        continue;
      }
      // Sent again since: the viewer drops that copy too (its frame is
      // older than this one), so it goes out once more.
      if self.held[i] {
        self.held[i] = false;
        self.stale[i] = true;
      }
      let i = i as u32;
      list.push(((i % self.cols) as u8, (i / self.cols) as u8));
    }
    let touched = &self.touched;
    self.queue.retain(|&i| !since(touched[i as usize]));
    Invalidate::Tiles(list)
  }

  /// A frame is about to be encoded that changes `mask` (None: everything,
  /// or unknown). Returns the tiles the viewer must stop drawing, if any.
  /// Changed tiles leave a pass in progress; the rest of it goes on.
  pub fn changed(&mut self, mask: Option<&RegionMask>, now: Instant) -> Option<Invalidate> {
    if mask.is_some_and(|m| m.is_empty()) {
      return None; // a re-encode of the same picture
    }
    let Some(mask) = mask else {
      self.queue.clear();
      self.stale.fill(true);
      self.changed_at.fill(now);
      self.touched.fill(Some(self.encoding));
      let any = self.held.contains(&true);
      self.held.fill(false);
      return any.then_some(Invalidate::All);
    };
    let mut list = Vec::new();
    for r in 0..self.rows {
      for c in 0..self.cols {
        if !mask.touches(c * SIZE, r * SIZE, SIZE) {
          continue;
        }
        let i = (r * self.cols + c) as usize;
        self.stale[i] = true;
        self.changed_at[i] = now;
        self.touched[i] = Some(self.encoding);
        if self.held[i] {
          self.held[i] = false;
          list.push((c as u8, r as u8));
        }
      }
    }
    if !list.is_empty() || self.sending() {
      let stale = &self.stale;
      let at = &self.changed_at;
      self
        .queue
        .retain(|&i| !(stale[i as usize] && at[i as usize] == now));
    }
    (!list.is_empty()).then_some(Invalidate::Tiles(list))
  }

  /// A frame with unknown damage is about to be encoded: find what changed
  /// by comparing it with the pixels of the last pass (held tiles match
  /// them: any change since would have invalidated them). Falls back to
  /// "everything" if it can't compare.
  pub fn diff(&mut self, frame: &Frame, now: Instant) -> Option<Invalidate> {
    if !self.fits(frame.width, frame.height) {
      return self.changed(None, now);
    }
    if self.pixels.is_empty() {
      // No pass yet: this frame is what the next ones are compared with.
      // Counting every frame as changing everything instead meant that
      // with anything always moving, no tile was ever still long enough
      // for a first pass.
      match read_pixels(frame, &mut self.pixels) {
        Ok(stride) => self.stride = stride,
        Err(e) => {
          log::debug!("tile diff: {e:#}");
          self.pixels.clear();
        }
      }
      return self.changed(None, now);
    }
    let mut cur = std::mem::take(&mut self.scratch);
    let stride = match read_pixels(frame, &mut cur) {
      Ok(s) => s,
      Err(e) => {
        log::debug!("tile diff: {e:#}");
        self.scratch = cur;
        return self.changed(None, now);
      }
    };
    let mut mask = RegionMask::new(self.width, self.height);
    for r in 0..self.rows {
      for c in 0..self.cols {
        let (x, y) = (c * SIZE, r * SIZE);
        let (w, h) = (SIZE.min(self.width - x) as usize, SIZE.min(self.height - y));
        let differs = (y..y + h).any(|row| {
          let a = row as usize * self.stride + x as usize * 4;
          let b = row as usize * stride + x as usize * 4;
          self.pixels[a..a + w * 4] != cur[b..b + w * 4]
        });
        if differs {
          mask.add(crate::capture::Rect { x, y, w: w as u32, h });
        }
      }
    }
    // The new frame is the reference from now on (unchanged tiles are the
    // same in both, so a pass in progress is unaffected).
    self.scratch = std::mem::replace(&mut self.pixels, cur);
    self.stride = stride;
    let inv = if mask.is_empty() {
      None
    } else {
      self.changed(Some(&mask), now)
    };
    self.diffed = Some(mask);
    inv
  }

  /// A tile changed since its last copy and has been still for `quiet`.
  pub fn ready(&self, now: Instant, quiet: Duration) -> bool {
    self
      .stale
      .iter()
      .zip(&self.changed_at)
      .any(|(&s, &t)| s && now.duration_since(t) >= quiet)
  }

  /// A pass is in progress.
  pub fn sending(&self) -> bool {
    !self.queue.is_empty()
  }

  /// Start sending the tiles of `frame` (encoded as `frame_id`) that
  /// changed since their last copy and have been still for `quiet`.
  pub fn begin(
    &mut self, frame: &Frame, frame_id: u32, now: Instant, quiet: Duration
  ) -> Result<()> {
    if !self.fits(frame.width, frame.height) {
      bail!("frame size changed");
    }
    self.stride = read_pixels(frame, &mut self.pixels)?;
    self.bgr_order = matches!(frame.layout, PixelLayout::Bgra | PixelLayout::Bgrx);
    self.frame_id = frame_id;
    self.queue = (0..self.cols * self.rows)
      .filter(|&i| {
        let i = i as usize;
        self.stale[i] && now.duration_since(self.changed_at[i]) >= quiet
      })
      .collect();
    self.pass = (0, 0);
    Ok(())
  }

  /// Start sending every tile of `frame` the viewer doesn't already hold,
  /// still or not (a screenshot wants the whole screen sharp).
  pub fn begin_all(&mut self, frame: &Frame, frame_id: u32) -> Result<()> {
    if !self.fits(frame.width, frame.height) {
      bail!("frame size changed");
    }
    self.stride = read_pixels(frame, &mut self.pixels)?;
    self.bgr_order = matches!(frame.layout, PixelLayout::Bgra | PixelLayout::Bgrx);
    self.frame_id = frame_id;
    self.queue = (0..self.cols * self.rows)
      .filter(|&i| !self.held[i as usize])
      .collect();
    self.pass = (0, 0);
    Ok(())
  }

  /// Compress the next tile of the pass and hand out its chunks. Returns the
  /// compressed size, or None when the pass is done.
  pub fn next(&mut self, mut emit: impl FnMut(TileChunk)) -> Option<usize> {
    let i = self.queue.pop_front()?;
    let (c, r) = (i % self.cols, i / self.cols);
    let (x, y) = (c * SIZE, r * SIZE);
    let (w, h) = (SIZE.min(self.width - x), SIZE.min(self.height - y));
    self.raw.clear();
    for row in y..y + h {
      let start = row as usize * self.stride + x as usize * 4;
      for px in self.pixels[start..start + w as usize * 4].chunks_exact(4) {
        if self.bgr_order {
          self.raw.extend_from_slice(&px[..3]);
        } else {
          self.raw.extend_from_slice(&[px[2], px[1], px[0]]);
        }
      }
    }
    let data = match zstd::bulk::compress(&self.raw, 1) {
      Ok(d) => d,
      Err(e) => {
        log::warn!("compressing tile: {e}");
        return Some(0);
      }
    };
    let total = data.len() as u32;
    for (k, chunk) in data.chunks(TILE_CHUNK).enumerate() {
      emit(TileChunk {
        frame_id: self.frame_id,
        col: c as u8,
        row: r as u8,
        width: w as u8,
        height: h as u8,
        total,
        offset: (k * TILE_CHUNK) as u32,
        data: chunk.to_vec()
      });
    }
    self.stale[i as usize] = false;
    self.held[i as usize] = true;
    self.pass.0 += 1;
    self.pass.1 += data.len();
    Some(data.len())
  }
}

/// Copy `frame`'s pixels (4 bytes each) into `out`; returns the row stride.
fn read_pixels(frame: &Frame, out: &mut Vec<u8>) -> Result<usize> {
  #[cfg(target_os = "macos")]
  if frame.layout == PixelLayout::Nv12 {
    bail!("4:2:0 capture has no exact pixels (--capture-yuv)");
  }
  if !frame.data.is_empty() {
    out.clear();
    out.extend_from_slice(&frame.data);
    return Ok(frame.stride);
  }
  #[cfg(target_os = "linux")]
  {
    let Some(gpu) = &frame.gpu else {
      bail!("frame has no pixels")
    };
    crate::linux::gpu::download(gpu, out)?;
    Ok(frame.width as usize * 4)
  }
  #[cfg(target_os = "macos")]
  {
    let Some(pb) = &frame.native else {
      bail!("frame has no pixels")
    };
    // IOSurface memory is shared with the GPU: reading it is a plain copy.
    let row = frame.width as usize * 4;
    pb.with_pixels(|px, stride| {
      out.clear();
      for y in 0..frame.height as usize {
        out.extend_from_slice(&px[y * stride..y * stride + row]);
      }
    })
    .ok_or_else(|| anyhow::anyhow!("can't lock the pixel buffer"))?;
    Ok(row)
  }
  #[cfg(not(any(target_os = "linux", target_os = "macos")))]
  bail!("frame has no pixels")
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::capture::Rect;

  fn frame(w: u32, h: u32) -> Frame {
    let data = (0..w * h * 4).map(|i| (i % 251) as u8).collect();
    Frame {
      width: w,
      height: h,
      stride: w as usize * 4,
      layout: PixelLayout::Bgrx,
      capture_us: 0,
      data,
      gpu: None,
      native: None,
      damage: None
    }
  }

  fn send_all(l: &mut Lossless) -> Vec<TileChunk> {
    let mut out = Vec::new();
    while l.next(|c| out.push(c)).is_some() {}
    out
  }

  #[test]
  fn recovery_drops_only_tiles_changed_since_the_loss() {
    let (w, h) = (150, 70); // 3×2 tiles
    let mut l = Lossless::new(w, h);
    let f = frame(w, h);
    let t0 = Instant::now();
    l.begin_all(&f, 1).unwrap();
    send_all(&mut l);
    let at = |x, y| {
      let mut m = RegionMask::new(w, h);
      m.add(Rect { x, y, w: 2, h: 2 });
      m
    };
    // frame 2 changes tile (0, 0); the viewer gets it
    l.encoding(2);
    assert_eq!(
      l.changed(Some(&at(1, 1)), t0),
      Some(Invalidate::Tiles(vec![(0, 0)]))
    );
    // frame 3 is lost: it changed (1, 0), which goes out again (frame 4)
    l.encoding(3);
    l.changed(Some(&at(70, 1)), t0);
    l.begin_all(&f, 4).unwrap();
    send_all(&mut l);
    // the viewer recovers at frame 5, which changes (2, 1): it drops what
    // frames 3 and 5 changed and keeps the rest
    l.encoding(5);
    let own = l.changed(Some(&at(140, 66)), t0);
    assert_eq!(l.recovered(3, own), Invalidate::Tiles(vec![(1, 0), (2, 1)]));
    // both go out again; (0, 0) was sent at frame 4, still good
    l.begin_all(&f, 6).unwrap();
    let again: Vec<_> = send_all(&mut l)
      .into_iter()
      .filter(|c| c.offset == 0)
      .map(|c| (c.col, c.row))
      .collect();
    assert_eq!(again, vec![(1, 0), (2, 1)]);
    // nothing changed since a loss: still a list, an empty one
    l.encoding(7);
    let own = l.changed(Some(&RegionMask::new(w, h)), t0);
    assert_eq!(l.recovered(7, own), Invalidate::Tiles(vec![]));
  }

  #[test]
  fn sharpen_sends_every_tile_not_held_even_moving_ones() {
    let (w, h) = (150, 70); // 3×2 tiles
    let mut l = Lossless::new(w, h);
    let f = frame(w, h);
    let t0 = Instant::now();
    // nothing has been still: a normal pass would send nothing yet
    assert!(!l.ready(t0, Duration::from_millis(100)));
    l.begin_all(&f, 3).unwrap();
    assert_eq!(send_all(&mut l).iter().filter(|c| c.offset == 0).count(), 6);
    // one tile changes: only it is sent again
    let mut m = RegionMask::new(w, h);
    m.add(Rect { x: 70, y: 1, w: 2, h: 2 });
    assert_eq!(
      l.changed(Some(&m), t0),
      Some(Invalidate::Tiles(vec![(1, 0)]))
    );
    l.begin_all(&f, 4).unwrap();
    let again: Vec<_> = send_all(&mut l)
      .into_iter()
      .filter(|c| c.offset == 0)
      .map(|c| (c.col, c.row, c.frame_id))
      .collect();
    assert_eq!(again, vec![(1, 0, 4)]);
  }

  #[test]
  fn sends_stale_tiles_once_and_invalidates_held_ones() {
    let (w, h) = (150, 70); // 3×2 tiles, the last column 22 px wide
    let mut l = Lossless::new(w, h);
    let f = frame(w, h);
    let t0 = Instant::now();
    let q = Duration::from_millis(100);
    assert!(!l.ready(t0, q), "nothing has been still long enough");
    let t1 = t0 + Duration::from_millis(200);
    assert!(l.ready(t1, q));
    l.begin(&f, 5, t1, q).unwrap();
    let chunks = send_all(&mut l);
    let tiles: Vec<_> = chunks.iter().filter(|c| c.offset == 0).collect();
    assert_eq!(tiles.len(), 6);
    let edge = tiles.iter().find(|c| c.col == 2 && c.row == 1).unwrap();
    assert_eq!((edge.width, edge.height, edge.frame_id), (22, 6, 5));
    // exact pixels, BGR
    let all: Vec<u8> = chunks
      .iter()
      .filter(|c| c.col == 1 && c.row == 0)
      .flat_map(|c| c.data.clone())
      .collect();
    let raw = zstd::bulk::decompress(&all, 64 * 64 * 3).unwrap();
    let src = (64usize * 4) + 3 * w as usize * 4; // pixel (64, 3)
    assert_eq!(&raw[3 * 64 * 3..3 * 64 * 3 + 3], &f.data[src..src + 3]);
    assert!(!l.ready(t1, q));

    // a change in tile (0,0) invalidates just that one; it's resent once
    // it has been still again
    let mut m = RegionMask::new(w, h);
    m.add(Rect { x: 1, y: 1, w: 2, h: 2 });
    assert_eq!(
      l.changed(Some(&m), t1),
      Some(Invalidate::Tiles(vec![(0, 0)]))
    );
    assert_eq!(l.changed(Some(&m), t1), None, "already dropped");
    assert!(!l.ready(t1 + Duration::from_millis(50), q));
    let t2 = t1 + Duration::from_millis(150);
    l.begin(&f, 9, t2, q).unwrap();
    assert_eq!(send_all(&mut l).iter().filter(|c| c.offset == 0).count(), 1);

    // unknown change: everything
    assert_eq!(l.changed(None, t2), Some(Invalidate::All));
    assert!(l.ready(t2 + q, q));
  }

  #[test]
  fn unknown_damage_compares_pixels() {
    let mut l = Lossless::new(128, 64);
    let t0 = Instant::now() + Duration::from_secs(1);
    let q = Duration::from_millis(100);
    let mut f = frame(128, 64);
    assert_eq!(l.diff(&f, t0), None, "nothing held yet");
    let t1 = t0 + q;
    l.begin(&f, 1, t1, q).unwrap();
    send_all(&mut l);
    assert_eq!(l.diff(&f, t1), None, "same picture");
    f.data[(3 * 128 + 100) * 4] ^= 1; // a pixel in tile 1
    assert_eq!(l.diff(&f, t1), Some(Invalidate::Tiles(vec![(1, 0)])));
    assert_eq!(l.diff(&f, t1), None, "compared with the new picture now");
  }

  #[test]
  fn unknown_damage_before_the_first_pass() {
    // Tile 1 changes every frame and damage is unknown: tile 0 still goes.
    let mut l = Lossless::new(128, 64);
    let t0 = Instant::now() + Duration::from_secs(1);
    let q = Duration::from_millis(100);
    let mut f = frame(128, 64);
    for i in 0..5u32 {
      f.data[(3 * 128 + 100) * 4] ^= 1;
      l.diff(&f, t0 + q / 2 * i);
    }
    let now = t0 + q * 2;
    assert!(l.ready(now, q));
    l.begin(&f, 1, now, q).unwrap();
    assert_eq!(l.queue, [0]);
  }

  #[test]
  fn moving_tile_doesnt_hold_back_still_ones() {
    let mut l = Lossless::new(128, 64); // 2 tiles
    let t0 = Instant::now();
    let q = Duration::from_millis(100);
    let mut m = RegionMask::new(128, 64);
    m.add(Rect { x: 70, y: 0, w: 1, h: 1 }); // tile 1 keeps changing
    for k in 0..10 {
      l.changed(Some(&m), t0 + Duration::from_millis(50 * k));
    }
    let now = t0 + Duration::from_millis(500);
    l.begin(&frame(128, 64), 3, now, q).unwrap();
    let sent: Vec<_> = send_all(&mut l).into_iter().map(|c| c.col).collect();
    assert_eq!(sent, vec![0]);
  }

  #[test]
  fn change_drops_tiles_from_a_pass() {
    let mut l = Lossless::new(192, 64); // 3 tiles
    let t0 = Instant::now() + Duration::from_secs(1);
    let q = Duration::from_millis(100);
    l.begin(&frame(192, 64), 1, t0, q).unwrap();
    assert!(l.next(|_| {}).is_some()); // tile 0 sent
    let mut m = RegionMask::new(192, 64);
    assert_eq!(l.changed(Some(&m), t0), None);
    assert!(l.sending(), "re-encoding the same picture doesn't stop it");
    m.add(Rect { x: 0, y: 0, w: 1, h: 1 }); // tile 0 (held) and
    m.add(Rect { x: 64, y: 0, w: 1, h: 1 }); // tile 1 (queued) change
    assert_eq!(
      l.changed(Some(&m), t0),
      Some(Invalidate::Tiles(vec![(0, 0)]))
    );
    let rest: Vec<_> = send_all(&mut l).into_iter().map(|c| c.col).collect();
    assert_eq!(rest, vec![2], "tile 2 is still sent");
  }

  #[cfg(target_os = "macos")]
  #[test]
  fn reads_capture_pixel_buffers() {
    let (w, h) = (70u32, 3u32);
    let pb = crate::macos::sys::test_buffer(
      w,
      h,
      objc2_core_video::kCVPixelFormatType_32BGRA,
      |px, stride| {
        for y in 0..h as usize {
          for x in 0..w as usize * 4 {
            px[y * stride + x] = (x + y * 7) as u8;
          }
        }
      }
    );
    assert!(pb.stride() >= w as usize * 4);
    let mut f = frame(w, h);
    f.data.clear();
    f.stride = pb.stride();
    f.native = Some(pb);
    let mut out = Vec::new();
    // Rows come out tightly packed.
    assert_eq!(read_pixels(&f, &mut out).unwrap(), w as usize * 4);
    assert_eq!(out.len(), (w * h * 4) as usize);
    assert_eq!(out[(w * 4 + 5) as usize], (5 + 7) as u8);
    f.layout = PixelLayout::Nv12;
    assert!(read_pixels(&f, &mut out).is_err());
  }
}
