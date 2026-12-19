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
//! The encode thread keeps this bookkeeping and picks a pass's tiles
//! ([`Pass`]); reading the pixels, compressing and sending happen on the
//! tile sender's thread. A pass's tiles count as held from the moment it
//! starts, so a frame that changes one before it goes out invalidates it
//! (harmless: the viewer ignores a tile older than an invalidation), and the
//! sender skips tiles changed since ([`TileGens`]).
//!
//! Content that scrolled moves held tiles instead of dropping them
//! ([`Move`], the same rule on both sides).
//!
//! [`frame_flags::TILES`]: continuum_core::wire::frame_flags::TILES

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use continuum_core::wire::tiles::{self, Invalidate, Move};
use continuum_core::wire::{TILE_CHUNK, TileChunk};

use crate::capture::{Frame, PixelLayout, Rect};
use crate::encode::RegionMask;

const SIZE: u32 = tiles::SIZE;

/// Per tile, a count of its changes, shared with the tile sender: a pass
/// skips a tile that changed after it began.
pub struct TileGens {
  gens: Vec<AtomicU32>,
  /// The tiles' owner is gone (new size, viewer left): send nothing.
  dead: AtomicBool
}

impl TileGens {
  fn new(n: usize) -> Self {
    Self {
      gens: (0..n).map(|_| AtomicU32::new(0)).collect(),
      dead: AtomicBool::new(false)
    }
  }

  fn get(&self, i: usize) -> u32 {
    self.gens[i].load(Ordering::Acquire)
  }

  fn bump(&self, i: usize) {
    self.gens[i].fetch_add(1, Ordering::AcqRel);
  }

  /// Tile `i` hasn't changed since its count was `gen`.
  pub fn current(&self, i: u32, gen_at: u32) -> bool {
    !self.dead.load(Ordering::Acquire) && self.get(i as usize) == gen_at
  }
}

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
  gens: Arc<TileGens>,
  /// What [`Self::diff`] compares with (packed rows, 4 bytes per pixel):
  /// the pixels of the last pass that copied them, or the last frame
  /// diffed. Held tiles match it (any change since would have invalidated
  /// them). Empty: none.
  pixels: Arc<Vec<u8>>,
  stride: usize,
  /// [`crate::detect::fast_row_hashes`] of `pixels`, once computed.
  ref_hashes: Option<Vec<u64>>,
  /// A frame being compared with `pixels`.
  scratch: Vec<u8>,
  /// What the last [`Self::diff`] found changed (for a debug overlay).
  diffed: Option<RegionMask>
}

impl Drop for Lossless {
  fn drop(&mut self) {
    self.gens.dead.store(true, Ordering::Release);
  }
}

/// Where a pass's pixels come from.
enum Source {
  /// Copied at the start (they're also [`Lossless::diff`]'s reference).
  Copied(Arc<Vec<u8>>, usize),
  /// Read by the sender (a GPU frame is copied off the GPU there).
  Frame(Arc<Frame>)
}

/// A pass's pixels: packed rows, 4 bytes per pixel.
pub struct Pixels {
  pub data: Arc<Vec<u8>>,
  pub stride: usize
}

/// Tiles of one frame to send, picked on the encode thread, sent by the
/// tile sender.
pub struct Pass {
  /// The frame the pixels are (tiles are tagged with it).
  pub frame_id: u32,
  width: u32,
  height: u32,
  cols: u32,
  bgr_order: bool,
  source: Option<Source>,
  /// (tile index, its change count when the pass began).
  pub tiles: Vec<(u32, u32)>,
  pub gens: Arc<TileGens>,
  /// A screenshot's: everything, faster.
  pub sharpen: bool
}

impl Pass {
  /// The pass's pixels; a frame is read (off the GPU: tiles' sender thread)
  /// into `spare` and let go of at once, so the capture pool gets it back.
  pub fn load(&mut self, spare: &mut Vec<u8>) -> Result<Pixels> {
    match self.source.take() {
      Some(Source::Copied(data, stride)) => Ok(Pixels { data, stride }),
      Some(Source::Frame(frame)) => {
        let stride = read_pixels(&frame, spare)?;
        drop(frame);
        Ok(Pixels { data: Arc::new(std::mem::take(spare)), stride })
      }
      None => bail!("pass already loaded")
    }
  }

  /// Tile `i` (of [`Self::tiles`]) still matches the pass's frame.
  pub fn current(&self, i: u32, gen_at: u32) -> bool {
    self.gens.current(i, gen_at)
  }

  /// Compress tile `i` and hand out its chunks; returns the compressed
  /// size.
  pub fn compress(
    &self, px: &Pixels, i: u32, raw: &mut Vec<u8>, mut emit: impl FnMut(TileChunk)
  ) -> Result<usize> {
    let (c, r) = (i % self.cols, i / self.cols);
    let (x, y) = (c * SIZE, r * SIZE);
    let (w, h) = (SIZE.min(self.width - x), SIZE.min(self.height - y));
    raw.clear();
    for row in y..y + h {
      let start = row as usize * px.stride + x as usize * 4;
      let Some(line) = px.data.get(start..start + w as usize * 4) else {
        bail!("tile pixels out of range");
      };
      for p in line.chunks_exact(4) {
        if self.bgr_order {
          raw.extend_from_slice(&p[..3]);
        } else {
          raw.extend_from_slice(&[p[2], p[1], p[0]]);
        }
      }
    }
    let data = zstd::bulk::compress(raw, 1)?;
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
    Ok(data.len())
  }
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
      gens: Arc::new(TileGens::new(n)),
      pixels: Arc::default(),
      stride: 0,
      ref_hashes: None,
      scratch: Vec::new(),
      diffed: None
    }
  }

  pub fn fits(&self, width: u32, height: u32) -> bool {
    self.width == width && self.height == height
  }

  /// The viewer may be drawing some tile (moves can keep something).
  pub fn holds_any(&self) -> bool {
    self.held.contains(&true)
  }

  /// Mark in `out` (cleared first) the cells under tiles the viewer may be
  /// drawing: the video there is hidden, so the encoder can spend little
  /// on it.
  pub fn held_cells(&self, out: &mut RegionMask) {
    out.clear();
    for (i, _) in self.held.iter().enumerate().filter(|(_, h)| **h) {
      let (c, r) = (i as u32 % self.cols, i as u32 / self.cols);
      let (x, y) = (c * SIZE, r * SIZE);
      out.add(Rect {
        x,
        y,
        w: SIZE.min(self.width - x),
        h: SIZE.min(self.height - y)
      });
    }
  }

  /// What the last [`Self::diff`] found changed, once.
  pub fn take_diffed(&mut self) -> Option<RegionMask> {
    self.diffed.take()
  }

  /// The next [`Self::changed`] or [`Self::diff`] is for frame `id`.
  pub fn encoding(&mut self, id: u32) {
    self.encoding = id;
  }

  /// Tile `i` changed (`now`, in the frame being encoded).
  fn touch(&mut self, i: usize, now: Instant) {
    self.stale[i] = true;
    self.changed_at[i] = now;
    self.touched[i] = Some(self.encoding);
    self.gens.bump(i);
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
    for i in 0..self.touched.len() {
      if !since(self.touched[i]) {
        continue;
      }
      // Sent again since: the viewer drops that copy too (its frame is
      // older than this one), so it goes out once more.
      if self.held[i] {
        self.held[i] = false;
        self.stale[i] = true;
      }
      self.gens.bump(i);
      let i = i as u32;
      list.push(((i % self.cols) as u8, (i / self.cols) as u8));
    }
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
      for i in 0..self.held.len() {
        self.touch(i, now);
      }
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
        self.touch(i, now);
        if self.held[i] {
          self.held[i] = false;
          list.push((c as u8, r as u8));
        }
      }
    }
    (!list.is_empty()).then_some(Invalidate::Tiles(list))
  }

  /// A frame that shows `moves` (scrolled content) and otherwise changes
  /// `mask` is about to be encoded. Each move that keeps a tile is applied
  /// by [`Move::apply`]'s rule, as the viewer will: of the tiles its
  /// destination overlaps, those it keeps stay held with their new content,
  /// the rest are dropped (the viewer drops them by the same rule, unlisted).
  /// The rest of `mask` goes through [`Self::changed`]. Returns its
  /// invalidation and the moves to send (before it).
  pub fn changed_moved(
    &mut self, mask: &RegionMask, moves: &[Move], now: Instant
  ) -> (Option<Invalidate>, Vec<Move>) {
    if moves.is_empty() {
      return (self.changed(Some(mask), now), Vec::new());
    }
    let mut applied = Vec::new();
    let mut explained = RegionMask::new(self.width, self.height);
    for m in moves {
      let cols = self.cols;
      let held = &self.held;
      let Some(tiles) = m.apply(self.width, self.height, |c, r| {
        held[(r as u32 * cols + c as u32) as usize]
      }) else {
        continue;
      };
      if !tiles.iter().any(|t| t.1) {
        continue; // keeps nothing: an ordinary change
      }
      for ((c, r), keep) in tiles {
        let i = (r as u32 * self.cols + c as u32) as usize;
        self.touch(i, now);
        self.held[i] = keep;
        self.stale[i] = !keep;
        let (x, y) = (c as u32 * SIZE, r as u32 * SIZE);
        explained.add(Rect {
          x,
          y,
          w: SIZE.min(self.width - x),
          h: SIZE.min(self.height - y)
        });
      }
      applied.push(*m);
    }
    let mut rest = mask.clone();
    rest.subtract(&explained);
    (self.changed(Some(&rest), now), applied)
  }

  /// A frame with unknown damage is about to be encoded: find what changed
  /// by comparing it with the pixels of the last pass (held tiles match
  /// them: any change since would have invalidated them). Falls back to
  /// "everything" if it can't compare. With `want_moves`, also looks for
  /// scrolled content and moves tiles with it ([`Self::changed_moved`]).
  pub fn diff(
    &mut self, frame: &Frame, now: Instant, want_moves: bool
  ) -> (Option<Invalidate>, Vec<Move>) {
    if !self.fits(frame.width, frame.height) {
      return (self.changed(None, now), Vec::new());
    }
    if self.pixels.is_empty() {
      // No pass yet: this frame is what the next ones are compared with.
      // Counting every frame as changing everything instead meant that
      // with anything always moving, no tile was ever still long enough
      // for a first pass.
      let mut px = std::mem::take(&mut self.scratch);
      match read_pixels(frame, &mut px) {
        Ok(stride) => {
          self.stride = stride;
          self.pixels = Arc::new(px);
        }
        Err(e) => log::debug!("tile diff: {e:#}")
      }
      self.ref_hashes = None;
      return (self.changed(None, now), Vec::new());
    }
    let mut cur = std::mem::take(&mut self.scratch);
    let stride = match read_pixels(frame, &mut cur) {
      Ok(s) => s,
      Err(e) => {
        log::debug!("tile diff: {e:#}");
        self.scratch = cur;
        return (self.changed(None, now), Vec::new());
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
          mask.add(Rect { x, y, w: w as u32, h });
        }
      }
    }
    // Scrolled content: rows of the reference found again elsewhere.
    let mut moves = Vec::new();
    let mut cur_hashes = None;
    if want_moves && !mask.is_empty() && self.holds_any() {
      let (w, h) = (self.width, self.height);
      let prev = self
        .ref_hashes
        .take()
        .unwrap_or_else(|| crate::detect::fast_row_hashes(&self.pixels, self.stride, w, h));
      let next = crate::detect::fast_row_hashes(&cur, stride, w, h);
      moves = crate::scroll::find_moves(&prev, &next, w, h);
      cur_hashes = Some(next);
    }
    // The new frame is the reference from now on (unchanged tiles are the
    // same in both, so a pass in progress is unaffected).
    let old = std::mem::replace(&mut self.pixels, Arc::new(cur));
    self.scratch = Arc::try_unwrap(old).unwrap_or_default();
    self.stride = stride;
    self.ref_hashes = cur_hashes;
    let out = if mask.is_empty() {
      (None, Vec::new())
    } else {
      self.changed_moved(&mask, &moves, now)
    };
    self.diffed = Some(mask);
    out
  }

  /// A tile changed since its last copy and has been still for `quiet`.
  pub fn ready(&self, now: Instant, quiet: Duration) -> bool {
    self
      .stale
      .iter()
      .zip(&self.changed_at)
      .any(|(&s, &t)| s && now.duration_since(t) >= quiet)
  }

  /// A pass over `tiles` of `frame` (encoded as `frame_id`): they count as
  /// held from now. `copy`: read the pixels here, as [`Self::diff`]'s
  /// reference (needed while frames are compared on the CPU); otherwise
  /// the sender reads them and `diff` starts over.
  fn pass(
    &mut self, frame: &Arc<Frame>, frame_id: u32, tiles: Vec<u32>, copy: bool
  ) -> Result<Option<Pass>> {
    if !self.fits(frame.width, frame.height) {
      bail!("frame size changed");
    }
    let source = if copy {
      let mut px = std::mem::take(&mut self.scratch);
      let stride = read_pixels(frame, &mut px)?;
      self.pixels = Arc::new(px);
      self.stride = stride;
      self.ref_hashes = None;
      Source::Copied(self.pixels.clone(), stride)
    } else {
      self.pixels = Arc::default();
      self.ref_hashes = None;
      Source::Frame(frame.clone())
    };
    if tiles.is_empty() {
      return Ok(None);
    }
    let tiles = tiles
      .into_iter()
      .map(|i| {
        self.stale[i as usize] = false;
        self.held[i as usize] = true;
        (i, self.gens.get(i as usize))
      })
      .collect();
    Ok(Some(Pass {
      frame_id,
      width: self.width,
      height: self.height,
      cols: self.cols,
      bgr_order: matches!(frame.layout, PixelLayout::Bgra | PixelLayout::Bgrx),
      source: Some(source),
      tiles,
      gens: self.gens.clone(),
      sharpen: false
    }))
  }

  /// Send the tiles of `frame` (encoded as `frame_id`) that changed since
  /// their last copy and have been still for `quiet`.
  pub fn begin(
    &mut self, frame: &Arc<Frame>, frame_id: u32, now: Instant, quiet: Duration, copy: bool
  ) -> Result<Option<Pass>> {
    let tiles = (0..self.cols * self.rows)
      .filter(|&i| {
        let i = i as usize;
        self.stale[i] && now.duration_since(self.changed_at[i]) >= quiet
      })
      .collect();
    self.pass(frame, frame_id, tiles, copy)
  }

  /// Send every tile of `frame` the viewer doesn't already hold, still or
  /// not (a screenshot wants the whole screen sharp).
  pub fn begin_all(
    &mut self, frame: &Arc<Frame>, frame_id: u32, copy: bool
  ) -> Result<Option<Pass>> {
    let tiles = (0..self.cols * self.rows)
      .filter(|&i| !self.held[i as usize])
      .collect();
    let pass = self.pass(frame, frame_id, tiles, copy)?;
    Ok(pass.map(|p| Pass { sharpen: true, ..p }))
  }

  /// Tiles of a pass that never went out (`gens` is the pass's): unless
  /// they changed since, they're stale again rather than held.
  pub fn unsent(&mut self, gens: &Arc<TileGens>, tiles: &[(u32, u32)]) {
    if !Arc::ptr_eq(gens, &self.gens) {
      return;
    }
    for &(i, g) in tiles {
      if self.gens.current(i, g) {
        self.held[i as usize] = false;
        self.stale[i as usize] = true;
      }
    }
  }
}

/// Lossless tiles' own loss: the viewer reports tile chunks received; on
/// over [`TileBackoff::CUT_LOSS`] of them lost, tiles go at half the rate,
/// then recover a little per clean report (additive increase,
/// multiplicative decrease). Video loss doesn't count: tiles only take
/// what's spare, and the video's adaptive bitrate handles its own.
#[derive(Debug)]
pub struct TileBackoff {
  /// Share of the configured tile rate in use.
  scale: f32,
  /// The previous report: (chunks received, chunks sent by then).
  prev: Option<(u32, u64)>,
  /// Reports to ignore after a cut (tiles sent before it still arrive).
  hold: u32
}

impl Default for TileBackoff {
  fn default() -> Self {
    Self { scale: 1.0, prev: None, hold: 0 }
  }
}

impl TileBackoff {
  pub const CUT_LOSS: f32 = 0.02;
  /// Fewer chunks than this say nothing.
  const MIN_CHUNKS: u64 = 20;
  const MIN_SCALE: f32 = 1.0 / 32.0;
  /// Recovery per clean report (5 a second): from half to all in 2 s.
  const RECOVER: f32 = 0.05;

  pub fn scale(&self) -> f32 {
    self.scale
  }

  /// A report: tile chunks the viewer has received so far (a running count)
  /// and those sent by the time it counted. Returns the loss seen, if the
  /// report says anything.
  pub fn report(&mut self, received: u32, sent: u64) -> Option<f32> {
    let (r0, s0) = self.prev.replace((received, sent))?;
    let got = received.wrapping_sub(r0) as u64;
    let sent = sent.saturating_sub(s0);
    if sent < Self::MIN_CHUNKS {
      // Idle: nothing to learn, so drift back up.
      self.scale = (self.scale + Self::RECOVER).min(1.0);
      return None;
    }
    let loss = 1.0 - (got as f32 / sent as f32).min(1.0);
    if self.hold > 0 {
      self.hold -= 1;
    } else if loss > Self::CUT_LOSS {
      self.scale = (self.scale * 0.5).max(Self::MIN_SCALE);
      self.hold = 1;
    } else {
      self.scale = (self.scale + Self::RECOVER).min(1.0);
    }
    Some(loss)
  }
}

/// Chunks sent by `at`, from two readings of the running count: the
/// viewer's count is from about a round trip ago, so compare it with what
/// had been sent half a round trip before it was made (chunks still on the
/// way aren't lost).
pub fn sent_by(prev: Option<(u64, u64)>, now_us: u64, sent_now: u64, rtt_us: u64) -> u64 {
  let Some((t0, s0)) = prev.filter(|&(t, s)| now_us > t && sent_now >= s) else {
    return sent_now;
  };
  let back = rtt_us.min(now_us - t0);
  sent_now - ((sent_now - s0) as u128 * back as u128 / (now_us - t0) as u128) as u64
}

/// Copy `frame`'s pixels (4 bytes each) into `out`; returns the row stride.
pub fn read_pixels(frame: &Frame, out: &mut Vec<u8>) -> Result<usize> {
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

  fn frame(w: u32, h: u32) -> Arc<Frame> {
    let data = (0..w * h * 4).map(|i| (i % 251) as u8).collect();
    Arc::new(frame_with(w, h, data))
  }

  fn frame_with(w: u32, h: u32, data: Vec<u8>) -> Frame {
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

  /// What the tile sender does with a pass: every tile still current.
  fn send(pass: Option<Pass>) -> Vec<TileChunk> {
    let Some(mut pass) = pass else {
      return Vec::new();
    };
    let px = pass.load(&mut Vec::new()).unwrap();
    let mut out = Vec::new();
    for &(i, g) in &pass.tiles {
      if pass.current(i, g) {
        pass
          .compress(&px, i, &mut Vec::new(), |c| out.push(c))
          .unwrap();
      }
    }
    out
  }

  fn heads(chunks: Vec<TileChunk>) -> Vec<(u8, u8)> {
    chunks
      .into_iter()
      .filter(|c| c.offset == 0)
      .map(|c| (c.col, c.row))
      .collect()
  }

  #[test]
  fn held_cells_cover_held_tiles_only() {
    let (w, h) = (150, 70); // 3×2 tiles, 10×5 cells of 16 px
    let mut l = Lossless::new(w, h);
    let mut m = RegionMask::new(w, h);
    l.held_cells(&mut m);
    assert!(m.is_empty(), "nothing held yet");
    l.begin_all(&frame(w, h), 1, false).unwrap();
    // one tile changes: the rest stay held
    let mut c = RegionMask::new(w, h);
    c.add(Rect { x: 70, y: 1, w: 2, h: 2 });
    l.changed(Some(&c), Instant::now());
    l.held_cells(&mut m);
    let (cols, _) = m.dims();
    let held: Vec<bool> = (0..cols).map(|x| m.cells()[x as usize]).collect();
    // cells 0–3 under tile (0, 0), 4–7 under the dropped (1, 0), 8–9 under
    // the 22 px wide (2, 0)
    assert_eq!(
      held,
      [
        true, true, true, true, false, false, false, false, true, true
      ]
    );
    assert!(m.cells()[(4 * cols) as usize], "row 4 is under tile (0, 1)");
  }

  #[test]
  fn recovery_drops_only_tiles_changed_since_the_loss() {
    let (w, h) = (150, 70); // 3×2 tiles
    let mut l = Lossless::new(w, h);
    let f = frame(w, h);
    let t0 = Instant::now();
    send(l.begin_all(&f, 1, false).unwrap());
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
    send(l.begin_all(&f, 4, false).unwrap());
    // the viewer recovers at frame 5, which changes (2, 1): it drops what
    // frames 3 and 5 changed and keeps the rest
    l.encoding(5);
    let own = l.changed(Some(&at(140, 66)), t0);
    assert_eq!(l.recovered(3, own), Invalidate::Tiles(vec![(1, 0), (2, 1)]));
    // both go out again; (0, 0) was sent at frame 4, still good
    let again = heads(send(l.begin_all(&f, 6, false).unwrap()));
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
    let pass = l.begin_all(&f, 3, false).unwrap();
    assert!(pass.as_ref().unwrap().sharpen);
    assert_eq!(heads(send(pass)).len(), 6);
    // one tile changes: only it is sent again
    let mut m = RegionMask::new(w, h);
    m.add(Rect { x: 70, y: 1, w: 2, h: 2 });
    assert_eq!(
      l.changed(Some(&m), t0),
      Some(Invalidate::Tiles(vec![(1, 0)]))
    );
    let again: Vec<_> = send(l.begin_all(&f, 4, false).unwrap())
      .into_iter()
      .filter(|c| c.offset == 0)
      .map(|c| (c.col, c.row, c.frame_id))
      .collect();
    assert_eq!(again, vec![(1, 0, 4)]);
    // nothing left to send: no pass
    assert!(l.begin_all(&f, 5, false).unwrap().is_none());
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
    let chunks = send(l.begin(&f, 5, t1, q, true).unwrap());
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
    assert_eq!(heads(send(l.begin(&f, 9, t2, q, false).unwrap())).len(), 1);

    // unknown change: everything
    assert_eq!(l.changed(None, t2), Some(Invalidate::All));
    assert!(l.ready(t2 + q, q));
  }

  #[test]
  fn unknown_damage_compares_pixels() {
    let mut l = Lossless::new(128, 64);
    let t0 = Instant::now() + Duration::from_secs(1);
    let q = Duration::from_millis(100);
    let f = frame(128, 64);
    assert_eq!(l.diff(&f, t0, false).0, None, "nothing held yet");
    let t1 = t0 + q;
    send(l.begin(&f, 1, t1, q, true).unwrap());
    assert_eq!(l.diff(&f, t1, false).0, None, "same picture");
    let mut data = f.data.clone();
    data[(3 * 128 + 100) * 4] ^= 1; // a pixel in tile 1
    let g = frame_with(128, 64, data);
    assert_eq!(
      l.diff(&g, t1, false).0,
      Some(Invalidate::Tiles(vec![(1, 0)]))
    );
    assert_eq!(
      l.diff(&g, t1, false).0,
      None,
      "compared with the new picture now"
    );
    // A pass that leaves the pixels to the sender leaves no reference: the
    // next diff starts over.
    l.begin(&f, 2, t1 + q * 3, q, false).unwrap();
    assert_eq!(l.diff(&g, t1, false).0, Some(Invalidate::All));
  }

  #[test]
  fn unknown_damage_before_the_first_pass() {
    // Tile 1 changes every frame and damage is unknown: tile 0 still goes.
    let mut l = Lossless::new(128, 64);
    let t0 = Instant::now() + Duration::from_secs(1);
    let q = Duration::from_millis(100);
    let mut data = frame(128, 64).data.clone();
    for i in 0..5u32 {
      data[(3 * 128 + 100) * 4] ^= 1;
      l.diff(&frame_with(128, 64, data.clone()), t0 + q / 2 * i, false);
    }
    let now = t0 + q * 2;
    assert!(l.ready(now, q));
    let f = Arc::new(frame_with(128, 64, data));
    let pass = l.begin(&f, 1, now, q, true).unwrap().unwrap();
    assert_eq!(pass.tiles.iter().map(|t| t.0).collect::<Vec<_>>(), [0]);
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
    let sent: Vec<_> = heads(send(l.begin(&frame(128, 64), 3, now, q, false).unwrap()));
    assert_eq!(sent, vec![(0, 0)]);
  }

  #[test]
  fn change_skips_tiles_of_a_pass_and_unsent_ones_go_again() {
    let mut l = Lossless::new(192, 64); // 3 tiles
    let t0 = Instant::now() + Duration::from_secs(1);
    let q = Duration::from_millis(100);
    let f = frame(192, 64);
    let mut pass = l.begin(&f, 1, t0, q, false).unwrap().unwrap();
    let px = pass.load(&mut Vec::new()).unwrap();
    let mut sent = Vec::new();
    // tile 0 goes out
    let (i, g) = pass.tiles[0];
    pass
      .compress(&px, i, &mut Vec::new(), |c| sent.push(c))
      .unwrap();
    let mut m = RegionMask::new(192, 64);
    assert_eq!(l.changed(Some(&m), t0), None);
    assert!(
      pass.current(pass.tiles[1].0, pass.tiles[1].1),
      "same picture"
    );
    // tile 0 (sent) and tile 1 (queued) change: both were held from the
    // pass's start, so both are listed (the viewer ignores the late one)
    m.add(Rect { x: 0, y: 0, w: 1, h: 1 });
    m.add(Rect { x: 64, y: 0, w: 1, h: 1 });
    assert_eq!(
      l.changed(Some(&m), t0),
      Some(Invalidate::Tiles(vec![(0, 0), (1, 0)]))
    );
    let rest: Vec<u32> = pass.tiles[1..]
      .iter()
      .filter(|&&(i, g)| pass.current(i, g))
      .map(|t| t.0)
      .collect();
    assert_eq!(rest, vec![2], "tile 2 is still sent");
    assert!(!pass.current(i, g));
    // tile 2 never went out after all: it's stale again, not held
    l.unsent(&pass.gens.clone(), &pass.tiles[2..]);
    assert!(l.ready(t0 + q * 2, q));
    let again = heads(send(l.begin(&f, 2, t0 + q * 2, q, false).unwrap()));
    assert_eq!(again, vec![(0, 0), (1, 0), (2, 0)]);
  }

  #[test]
  fn a_new_size_stops_the_old_passes() {
    let mut l = Lossless::new(128, 64);
    let f = frame(128, 64);
    let pass = l.begin_all(&f, 1, false).unwrap().unwrap();
    let (i, g) = pass.tiles[0];
    assert!(pass.current(i, g));
    l = Lossless::new(64, 64);
    assert!(!pass.current(i, g));
    assert!(l.begin_all(&f, 2, false).is_err());
  }

  /// A 2-column frame whose rows are lines of a document, scrolled by
  /// `by` rows.
  fn document(w: u32, h: u32, by: i64) -> Frame {
    let mut data = vec![0u8; (w * h * 4) as usize];
    for y in 0..h as usize {
      let line = (y as i64 + by) as u64;
      for x in 0..w as usize {
        let v = line.wrapping_mul(2654435761).wrapping_add(x as u64 * 7);
        data[(y * w as usize + x) * 4..][..3].copy_from_slice(&v.to_le_bytes()[..3]);
      }
    }
    frame_with(w, h, data)
  }

  #[test]
  fn scrolled_content_moves_held_tiles() {
    let (w, h) = (128, 256); // 2 × 4 tiles
    let mut l = Lossless::new(w, h);
    let t0 = Instant::now() + Duration::from_secs(1);
    let f = Arc::new(document(w, h, 0));
    // The reference, then everything held.
    l.diff(&f, t0, true);
    send(l.begin_all(&f, 1, true).unwrap());
    // Scrolled down the document by 64 rows: content moves up.
    l.encoding(2);
    let g = document(w, h, 64);
    let (inv, moves) = l.diff(&g, t0, true);
    assert_eq!(moves, vec![Move { x: 0, y: 0, w: 128, h: 192, dy: -64 }]);
    // Rows 0..192 show what rows 64..256 showed: tile rows 0..3 keep their
    // (moved) tiles, without being listed; the last row is new content.
    assert_eq!(inv, Some(Invalidate::Tiles(vec![(0, 3), (1, 3)])));
    assert_eq!(l.held, [true, true, true, true, true, true, false, false]);
    // Every tile is marked for a lost frame's recovery.
    l.encoding(3);
    assert_eq!(
      l.recovered(2, None),
      Invalidate::Tiles((0..4).flat_map(|r| [(0, r), (1, r)]).collect())
    );
  }

  #[test]
  fn a_move_that_keeps_nothing_is_a_plain_change() {
    let (w, h) = (64, 256);
    let mut l = Lossless::new(w, h);
    let t0 = Instant::now();
    let mut mask = RegionMask::new(w, h);
    mask.fill();
    let m = Move { x: 0, y: 0, w: 64, h: 192, dy: -64 };
    // Nothing held: nothing to keep, no move sent.
    assert_eq!(l.changed_moved(&mask, &[m], t0), (None, vec![]));
    assert!(l.stale.iter().all(|&s| s));
  }

  #[test]
  fn backoff_halves_on_tile_loss_and_recovers_slowly() {
    let mut b = TileBackoff::default();
    assert_eq!(b.report(0, 0), None);
    // 1% lost: fine
    assert!(b.report(99, 100).is_some_and(|l| (l - 0.01).abs() < 1e-4));
    assert_eq!(b.scale(), 1.0);
    // 10% lost: half, and the next report is ignored
    assert!(b.report(189, 200).is_some());
    assert_eq!(b.scale(), 0.5);
    b.report(239, 300);
    assert_eq!(b.scale(), 0.5);
    // then clean reports win it back, 5% each
    b.report(339, 400);
    assert!((b.scale() - 0.55).abs() < 1e-6);
    // the count wraps
    let mut b = TileBackoff::default();
    b.report(u32::MAX - 49, 1000);
    b.report(50, 1100);
    assert_eq!(b.scale(), 1.0);
    // idle: drifts back up
    let mut b = TileBackoff { scale: 0.25, ..TileBackoff::default() };
    b.report(0, 0);
    assert_eq!(b.report(5, 5), None);
    assert!((b.scale() - 0.30).abs() < 1e-6);
  }

  #[test]
  fn tiles_sent_by_the_viewers_count() {
    // 1000 sent over the last 200 ms, round trip 20 ms: the last ~100 may
    // still be on the way.
    assert_eq!(sent_by(Some((0, 0)), 200_000, 1000, 20_000), 900);
    assert_eq!(sent_by(None, 200_000, 1000, 20_000), 1000);
    assert_eq!(sent_by(Some((0, 0)), 200_000, 1000, 1_000_000), 0);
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
    let mut f = frame_with(w, h, Vec::new());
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
