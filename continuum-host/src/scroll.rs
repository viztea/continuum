//! Scroll detection: content that moved vertically between two frames, so
//! lossless tiles can move with it instead of being dropped and sent again.
//!
//! Input is a hash of every row of every tile column (a 64 px strip), for
//! the previous frame and the current one. Per strip, rows that changed vote
//! for an offset by finding their content, unique in the strip, at another
//! row of the previous frame; the winning offset's longest run of matching
//! rows becomes a [`Move`]. Equal hashes stand for equal pixels (64-bit
//! hashes: a false match is astronomically unlikely), so a move is exact.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use continuum_core::wire::tiles::{self, Move};

/// Shortest run of rows worth a move: a tile's height.
const MIN_RUN: usize = tiles::SIZE as usize;
/// Rows that must have changed (in the strip, and in the run): an offset
/// that only matches unchanged or blank rows explains nothing.
const MIN_CHANGED: usize = 16;
/// Changed rows that must agree on the offset.
const MIN_VOTES: u32 = 8;

/// Row hashes are already hashes: use them as they are.
#[derive(Default)]
struct Identity(u64);

impl Hasher for Identity {
  fn finish(&self) -> u64 {
    self.0
  }

  fn write(&mut self, bytes: &[u8]) {
    for &b in bytes {
      self.0 = self.0.rotate_left(8) ^ b as u64;
    }
  }

  fn write_u64(&mut self, v: u64) {
    self.0 = v;
  }
}

/// Hashes of a frame's rows, one per tile column: `rows` × `strips`,
/// row-major.
pub fn strips(width: u32) -> usize {
  width.div_ceil(tiles::SIZE) as usize
}

/// Moves (at most one per tile column, merged across neighbouring columns
/// that moved alike) explaining the change from `prev` to `cur` in a
/// `width`×`height` frame.
pub fn find_moves(prev: &[u64], cur: &[u64], width: u32, height: u32) -> Vec<Move> {
  let n = strips(width);
  let rows = height as usize;
  if n == 0 || prev.len() != n * rows || cur.len() != n * rows {
    return Vec::new();
  }
  let mut found: Vec<Option<(usize, usize, i32)>> = vec![None; n];
  let mut index: HashMap<u64, Option<u32>, BuildHasherDefault<Identity>> = HashMap::default();
  let mut votes: HashMap<i32, u32> = HashMap::new();
  for (s, slot) in found.iter_mut().enumerate() {
    let p = |r: usize| prev[r * n + s];
    let c = |r: usize| cur[r * n + s];
    if (0..rows)
      .filter(|&r| p(r) != c(r))
      .take(MIN_CHANGED)
      .count() <
      MIN_CHANGED
    {
      continue;
    }
    // Previous rows by content; content on several rows (blank, repeated
    // lines) can't say where it came from.
    index.clear();
    for r in 0..rows {
      index
        .entry(p(r))
        .and_modify(|v| *v = None)
        .or_insert(Some(r as u32));
    }
    votes.clear();
    for r in (0..rows).filter(|&r| p(r) != c(r)) {
      if let Some(&Some(from)) = index.get(&c(r)) {
        *votes.entry(r as i32 - from as i32).or_default() += 1;
      }
    }
    // Most votes; ties go to the smaller offset.
    let Some((&dy, &v)) = votes
      .iter()
      .max_by_key(|&(&dy, &v)| (v, std::cmp::Reverse(dy.unsigned_abs())))
    else {
      continue;
    };
    if v < MIN_VOTES {
      continue;
    }
    // Longest run of destination rows whose source row matches.
    let (lo, hi) = (dy.max(0) as usize, (rows as i32 + dy.min(0)) as usize);
    let mut best: Option<(usize, usize)> = None;
    let mut r = lo;
    while r < hi {
      if c(r) != p((r as i32 - dy) as usize) {
        r += 1;
        continue;
      }
      let start = r;
      let mut changed = 0;
      while r < hi && c(r) == p((r as i32 - dy) as usize) {
        changed += (c(r) != p(r)) as usize;
        r += 1;
      }
      let len = r - start;
      if len >= MIN_RUN && changed >= MIN_CHANGED && best.is_none_or(|b| len > b.1) {
        best = Some((start, len));
      }
    }
    if let Some((y, h)) = best {
      *slot = Some((y, h, dy));
    }
  }
  // One move per run of neighbouring columns that moved alike.
  let size = tiles::SIZE as usize;
  let mut moves: Vec<Move> = Vec::new();
  let mut last: Option<(usize, (usize, usize, i32))> = None;
  for (s, f) in found.into_iter().enumerate() {
    let Some(f) = f else {
      last = None;
      continue;
    };
    let x = s * size;
    let w = size.min(width as usize - x);
    match (last, moves.last_mut()) {
      (Some((prev_s, prev_f)), Some(m)) if prev_s + 1 == s && prev_f == f => {
        m.w += w as u16;
      }
      _ => moves.push(Move {
        x: x as u16,
        y: f.0 as u16,
        w: w as u16,
        h: f.1 as u16,
        dy: f.2 as i16
      })
    }
    last = Some((s, f));
  }
  moves.retain(|m| m.valid(width, height));
  moves.truncate(tiles::MAX_MOVES);
  moves
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Row hashes of a frame whose column `s`, row `r` shows line `line(s, r)`
  /// of some document.
  fn frame(width: u32, height: u32, line: impl Fn(usize, usize) -> u64) -> Vec<u64> {
    let n = strips(width);
    let mut v = vec![0; n * height as usize];
    for r in 0..height as usize {
      for s in 0..n {
        v[r * n + s] = line(s, r);
      }
    }
    v
  }

  fn text(s: usize, line: i64) -> u64 {
    // Distinct lines, with blank ones between paragraphs.
    if line.rem_euclid(9) == 0 {
      0
    } else {
      (line as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ s as u64
    }
  }

  #[test]
  fn finds_a_scrolled_pane() {
    // 200 px wide (4 columns, the last 8 px), 400 rows. Columns 1 and 2
    // scroll a document by 37 rows (content moves up) between rows 50 and
    // 350; the rest stays.
    let (w, h) = (200, 400);
    let pane = |s: usize, r: usize| (1..=2).contains(&s) && (50..350).contains(&r);
    let prev = frame(w, h, |s, r| if pane(s, r) { text(s, r as i64) } else { 7 });
    let cur = frame(w, h, |s, r| {
      if pane(s, r) {
        text(s, r as i64 + 37)
      } else {
        7
      }
    });
    let moves = find_moves(&prev, &cur, w, h);
    // Rows 50..313 show what 87..350 showed; the 37 rows below are new.
    assert_eq!(moves, vec![Move { x: 64, y: 50, w: 128, h: 263, dy: -37 }]);
  }

  #[test]
  fn scrolling_down_and_the_partial_last_column() {
    let (w, h) = (136, 300); // columns of 64, 64 and 8 px
    let prev = frame(w, h, |s, r| text(s, r as i64));
    let cur = frame(w, h, |s, r| text(s, r as i64 - 80));
    let moves = find_moves(&prev, &cur, w, h);
    assert_eq!(moves, vec![Move { x: 0, y: 80, w: 136, h: 220, dy: 80 }]);
    assert!(moves[0].valid(w, h));
  }

  #[test]
  fn nothing_moved() {
    let (w, h) = (128, 256);
    let prev = frame(w, h, |s, r| text(s, r as i64));
    // Unchanged, or changed into new content.
    assert!(find_moves(&prev, &prev, w, h).is_empty());
    let cur = frame(w, h, |s, r| text(s, r as i64 + 100_000));
    assert!(find_moves(&prev, &cur, w, h).is_empty());
    // A short move (under a tile's height of rows) isn't worth one.
    let cur = frame(w, h, |s, r| {
      if r < 40 {
        text(s, r as i64 + 3)
      } else {
        text(s, r as i64)
      }
    });
    assert!(find_moves(&prev, &cur, w, h).is_empty());
    // Wrong sizes.
    assert!(find_moves(&prev, &cur, w, h + 1).is_empty());
  }

  #[test]
  fn columns_that_moved_differently_stay_apart() {
    let (w, h) = (192, 300);
    let prev = frame(w, h, |s, r| text(s, r as i64));
    let cur = frame(w, h, |s, r| match s {
      0 => text(s, r as i64 + 20),
      1 => text(s, r as i64),
      _ => text(s, r as i64 + 20)
    });
    let moves = find_moves(&prev, &cur, w, h);
    assert_eq!(
      moves,
      vec![
        Move { x: 0, y: 0, w: 64, h: 280, dy: -20 },
        Move { x: 128, y: 0, w: 64, h: 280, dy: -20 }
      ]
    );
  }
}
