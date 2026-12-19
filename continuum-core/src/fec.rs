//! Frame ⇄ shards with Reed-Solomon (Leopard GF(2^16), up to 32768 shards).
//!
//! A frame of `L` bytes becomes `K = ceil(L / S)` data shards of `S` bytes
//! (last one zero-padded) plus `M` parity shards. Any `K` of the `K + M`
//! reconstruct the frame.

use std::collections::BTreeMap;

use reed_solomon_simd::{ReedSolomonDecoder, ReedSolomonEncoder};
use thiserror::Error;

use crate::wire::{VideoShard, frame_flags};

pub const MAX_DATA_SHARDS: usize = 16384;

#[derive(Debug, Error)]
pub enum FecError {
  #[error("frame too large ({0} bytes)")]
  FrameTooLarge(usize),
  #[error("reed-solomon: {0}")]
  Rs(#[from] reed_solomon_simd::Error)
}

#[derive(Clone, Copy, Debug)]
pub struct FecConfig {
  /// Bytes per shard (even).
  pub shard_bytes: usize,
  /// Parity shards as a fraction of data shards.
  pub parity_ratio: f32,
  /// At least this many parity shards per frame.
  pub min_parity: u16
}

impl Default for FecConfig {
  fn default() -> Self {
    Self {
      shard_bytes: crate::wire::shard_bytes_for(crate::wire::DEFAULT_MAX_DATAGRAM),
      parity_ratio: 0.10,
      min_parity: 1
    }
  }
}

impl FecConfig {
  pub fn parity_for(&self, data_shards: usize) -> usize {
    ((data_shards as f32 * self.parity_ratio).ceil() as usize).max(self.min_parity as usize)
  }
}

pub struct Fragmenter {
  pub cfg: FecConfig,
  encoder: Option<ReedSolomonEncoder>,
  tail: Vec<u8>
}

impl Fragmenter {
  pub fn new(cfg: FecConfig) -> Self {
    assert!(cfg.shard_bytes >= 2 && cfg.shard_bytes % 2 == 0);
    Self { cfg, encoder: None, tail: Vec::new() }
  }

  /// Split one part of a frame into shards, calling `emit` for each (data
  /// shards first, then parity). Each part is its own FEC block; set
  /// `frame_flags::LAST_PART` in `flags` on a frame's final part (a frame sent
  /// whole is part 0 with LAST_PART).
  pub fn fragment(
    &mut self, frame_id: u32, part: u8, flags: u8, capture_us: u64, frame: &[u8],
    mut emit: impl FnMut(&VideoShard<'_>)
  ) -> Result<(), FecError> {
    let s = self.cfg.shard_bytes;
    let k = frame.len().div_ceil(s).max(1);
    if k > MAX_DATA_SHARDS {
      return Err(FecError::FrameTooLarge(frame.len()));
    }
    let m = self.cfg.parity_for(k);
    let base = VideoShard {
      frame_id,
      part,
      shard_index: 0,
      data_shards: k as u16,
      parity_shards: m as u16,
      frame_len: frame.len() as u32,
      flags,
      capture_us,
      payload: &[]
    };

    // Zero-padded copy of the final partial shard.
    let full = frame.len() / s;
    self.tail.clear();
    if full < k {
      self.tail.extend_from_slice(&frame[full * s..]);
      self.tail.resize(s, 0);
    }
    let tail = &self.tail;
    let shard = |i: usize| -> &[u8] {
      if i < full {
        &frame[i * s..(i + 1) * s]
      } else {
        tail
      }
    };

    for i in 0..k {
      emit(&VideoShard { shard_index: i as u16, payload: shard(i), ..base });
    }
    if m == 0 {
      return Ok(());
    }

    let enc = match &mut self.encoder {
      Some(e) => {
        e.reset(k, m, s)?;
        e
      }
      None => self.encoder.insert(ReedSolomonEncoder::new(k, m, s)?)
    };
    for i in 0..k {
      enc.add_original_shard(shard(i))?;
    }
    let res = enc.encode()?;
    for (j, p) in res.recovery_iter().enumerate() {
      emit(&VideoShard { shard_index: (k + j) as u16, payload: p, ..base });
    }
    Ok(())
  }
}

// ---------------------------------------------------------------- reassembly

#[derive(Debug)]
pub struct CompleteFrame {
  pub frame_id: u32,
  pub flags: u8,
  pub capture_us: u64,
  /// Local clock when the first shard arrived / when the frame became
  /// decodable.
  pub first_shard_us: u64,
  pub completed_us: u64,
  /// FEC had to reconstruct missing data shards.
  pub recovered: bool,
  pub data: Vec<u8>
}

impl CompleteFrame {
  pub fn is_keyframe(&self) -> bool {
    self.flags & frame_flags::KEYFRAME != 0
  }
}

#[derive(Debug)]
pub enum ReassemblyEvent {
  Frame(CompleteFrame),
  /// Frame could not be reconstructed. On keyframe-recovery streams decoding
  /// is blocked until a keyframe; self-healing streams keep going.
  Lost(u32),
  /// Transitioned into "waiting for keyframe"; ask the host for one.
  NeedKeyframe,
  /// Self-healing stream lost a frame: later frames are still delivered
  /// (with damage that the next intra-refresh wave repairs). Ask the host to
  /// make sure a full wave goes out.
  NeedRefresh,
  /// RFI stream lost this frame: ask the host to invalidate it and the
  /// frames after it. Frames are skipped until a `RECOVERED` one newer than
  /// the loss (or a keyframe).
  NeedInvalidate(u32)
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ReassemblyStats {
  pub shards_received: u32,
  /// Shards sent for the frame parts seen (data + parity, counted at a
  /// part's first shard). Against `shards_received`, the video's own loss:
  /// other datagrams (lossless tiles) don't count.
  pub shards_expected: u32,
  pub frames_delivered: u32,
  pub frames_recovered: u32,
  pub frames_lost: u32,
  pub frames_skipped: u32
}

struct Partial {
  k: usize,
  m: usize,
  shard_bytes: usize,
  frame_len: usize,
  flags: u8,
  capture_us: u64,
  first_us: u64,
  buf: Vec<u8>,
  have: Vec<bool>,
  n_data: usize,
  parity: Vec<(usize, Vec<u8>)>
}

impl Partial {
  fn decodable(&self) -> bool {
    self.n_data + self.parity.len() >= self.k
  }
}

/// A frame whose parts are arriving.
struct Assembly {
  parts: BTreeMap<u8, Vec<u8>>,
  /// Index of the final part, once it has been seen.
  last: Option<u8>,
  flags: u8,
  capture_us: u64,
  first_us: u64,
  recovered: bool
}

pub struct Reassembler {
  /// FEC blocks being received, per (frame, part).
  partial: BTreeMap<(u32, u8), Partial>,
  /// Frames with at least one completed part.
  assembling: BTreeMap<u32, Assembly>,
  ready: BTreeMap<u32, CompleteFrame>,
  next: Option<u32>,
  awaiting_keyframe: bool,
  /// The stream (per its latest frames) heals by intra refresh.
  self_healing: bool,
  /// The stream (per its latest frames) recovers by reference invalidation.
  rfi: bool,
  /// RFI: newest lost frame, and since when frames are being skipped.
  recovering: Option<(u32, u64)>,
  decoder: Option<ReedSolomonDecoder>,
  /// Incomplete frames older than this are declared lost.
  pub timeout_us: u64,
  pub stats: ReassemblyStats
}

/// Frames this far ahead of the delivery cursor mean the stream restarted.
const MAX_AHEAD: u32 = 1024;

impl Default for Reassembler {
  fn default() -> Self {
    Self {
      partial: BTreeMap::new(),
      assembling: BTreeMap::new(),
      ready: BTreeMap::new(),
      next: None,
      awaiting_keyframe: true,
      self_healing: false,
      rfi: false,
      recovering: None,
      decoder: None,
      timeout_us: 100_000,
      stats: ReassemblyStats::default()
    }
  }
}

impl Reassembler {
  pub fn awaiting_keyframe(&self) -> bool {
    self.awaiting_keyframe
  }

  /// RFI stream: skipping frames since this time, waiting for a recovered
  /// frame (escalate to a keyframe request if it takes too long).
  pub fn recovering_since(&self) -> Option<u64> {
    self.recovering.map(|(_, t)| t)
  }

  pub fn push(&mut self, s: &VideoShard<'_>, now_us: u64, out: &mut Vec<ReassemblyEvent>) {
    self.stats.shards_received += 1;
    let next = *self.next.get_or_insert(s.frame_id);
    if s.frame_id < next {
      return; // late shard for a frame already delivered/lost
    }
    if s.frame_id - next > MAX_AHEAD {
      log::warn!("frame id jumped {} → {}; resetting", next, s.frame_id);
      self.partial.clear();
      self.assembling.clear();
      self.ready.clear();
      self.next = Some(s.frame_id);
      self.set_awaiting(out);
    }
    if self.ready.contains_key(&s.frame_id) ||
      self
        .assembling
        .get(&s.frame_id)
        .is_some_and(|a| a.parts.contains_key(&s.part))
    {
      return; // already reconstructed, surplus shard
    }
    self.self_healing = frame_flags::is_refresh(s.flags);
    self.rfi = s.flags & frame_flags::INVALIDATE != 0;

    let k = s.data_shards as usize;
    let m = s.parity_shards as usize;
    let sb = s.payload.len();
    if sb == 0 || sb % 2 != 0 || k > MAX_DATA_SHARDS || s.frame_len as usize > k * sb {
      return;
    }
    let key = (s.frame_id, s.part);
    if !self.partial.contains_key(&key) {
      self.stats.shards_expected = self.stats.shards_expected.wrapping_add((k + m) as u32);
    }
    let p = self.partial.entry(key).or_insert_with(|| Partial {
      k,
      m,
      shard_bytes: sb,
      frame_len: s.frame_len as usize,
      flags: s.flags,
      capture_us: s.capture_us,
      first_us: now_us,
      buf: vec![0; k * sb],
      have: vec![false; k],
      n_data: 0,
      parity: Vec::new()
    });
    if p.k != k || p.m != m || p.shard_bytes != sb || p.frame_len != s.frame_len as usize {
      return; // inconsistent with earlier shards of this frame
    }
    let idx = s.shard_index as usize;
    if idx < k {
      if p.have[idx] {
        return;
      }
      p.have[idx] = true;
      p.n_data += 1;
      p.buf[idx * sb..(idx + 1) * sb].copy_from_slice(s.payload);
    } else {
      if p.parity.iter().any(|(i, _)| *i == idx - k) {
        return;
      }
      p.parity.push((idx - k, s.payload.to_vec()));
    }

    if p.decodable() {
      let p = self.partial.remove(&key).unwrap();
      let (flags, capture_us, first_us) = (p.flags, p.capture_us, p.first_us);
      match self.finish(p) {
        Some((data, recovered)) => {
          let a = self
            .assembling
            .entry(s.frame_id)
            .or_insert_with(|| Assembly {
              parts: BTreeMap::new(),
              last: None,
              flags: flags & !frame_flags::LAST_PART,
              capture_us,
              first_us,
              recovered: false
            });
          a.first_us = a.first_us.min(first_us);
          a.recovered |= recovered;
          if flags & frame_flags::LAST_PART != 0 {
            a.last = Some(s.part);
          }
          a.parts.insert(s.part, data);
          if a.last.is_some_and(|l| a.parts.len() == l as usize + 1) {
            let a = self.assembling.remove(&s.frame_id).unwrap();
            let mut data = Vec::with_capacity(a.parts.values().map(Vec::len).sum());
            for part in a.parts.into_values() {
              data.extend_from_slice(&part);
            }
            self.ready.insert(
              s.frame_id,
              CompleteFrame {
                frame_id: s.frame_id,
                flags: a.flags,
                capture_us: a.capture_us,
                first_shard_us: a.first_us,
                completed_us: now_us,
                recovered: a.recovered,
                data
              }
            );
          }
        }
        None => log::warn!("FEC decode failed for frame {} part {}", s.frame_id, s.part)
      }
    }
    self.drain(now_us, out);
  }

  /// Call periodically (every few ms) to time out stalled frames.
  pub fn tick(&mut self, now_us: u64, out: &mut Vec<ReassemblyEvent>) {
    let Some(next) = self.next else { return };
    let old = |first_us: u64| now_us.saturating_sub(first_us) > self.timeout_us;
    let stale = self
      .partial
      .iter()
      .filter(|(_, p)| old(p.first_us))
      .map(|((id, _), _)| *id)
      .chain(
        self
          .assembling
          .iter()
          .filter(|(_, a)| old(a.first_us))
          .map(|(id, _)| *id)
      )
      .max();
    if let Some(id) = stale {
      for lost in next..=id {
        self.mark_lost(lost, now_us, out);
      }
      self.next = Some(id + 1);
      self.drain(now_us, out);
    }
  }

  /// Reconstruct one part's bytes (running FEC if data shards are missing).
  fn finish(&mut self, mut p: Partial) -> Option<(Vec<u8>, bool)> {
    let recovered = p.n_data < p.k;
    if recovered {
      let dec = match &mut self.decoder {
        Some(d) => {
          d.reset(p.k, p.m, p.shard_bytes).ok()?;
          d
        }
        None => self
          .decoder
          .insert(ReedSolomonDecoder::new(p.k, p.m, p.shard_bytes).ok()?)
      };
      let sb = p.shard_bytes;
      for i in (0..p.k).filter(|&i| p.have[i]) {
        dec
          .add_original_shard(i, &p.buf[i * sb..(i + 1) * sb])
          .ok()?;
      }
      for (i, shard) in &p.parity {
        dec.add_recovery_shard(*i, shard).ok()?;
      }
      let res = dec.decode().ok()?;
      for (i, shard) in res.restored_original_iter() {
        p.buf[i * sb..(i + 1) * sb].copy_from_slice(shard);
      }
      self.stats.frames_recovered += 1;
    }
    p.buf.truncate(p.frame_len);
    Some((p.buf, recovered))
  }

  fn set_awaiting(&mut self, out: &mut Vec<ReassemblyEvent>) {
    if !self.awaiting_keyframe {
      self.awaiting_keyframe = true;
      out.push(ReassemblyEvent::NeedKeyframe);
    }
  }

  fn mark_lost(&mut self, id: u32, now_us: u64, out: &mut Vec<ReassemblyEvent>) {
    let partial: Vec<(u8, Partial)> = {
      let keys: Vec<(u32, u8)> = self
        .partial
        .range((id, 0)..=(id, u8::MAX))
        .map(|(k, _)| *k)
        .collect();
      keys
        .into_iter()
        .filter_map(|k| self.partial.remove(&k).map(|p| (k.1, p)))
        .collect()
    };
    let done = self.assembling.remove(&id).map_or(0, |a| a.parts.len());
    if partial.is_empty() && done == 0 {
      log::debug!("frame {id} lost: no shards received");
    } else {
      for (part, p) in &partial {
        log::debug!(
          "frame {id} lost: part {part} {}/{} data + {}/{} parity ({done} parts complete)",
          p.n_data,
          p.k,
          p.parity.len(),
          p.m
        );
      }
    }
    if self.ready.remove(&id).is_none() {
      self.stats.frames_lost += 1;
      out.push(ReassemblyEvent::Lost(id));
      if self.self_healing && !self.awaiting_keyframe {
        out.push(ReassemblyEvent::NeedRefresh);
      } else if self.rfi && !self.awaiting_keyframe {
        let since = self.recovering.map_or(now_us, |(_, t)| t);
        self.recovering = Some((id, since));
        out.push(ReassemblyEvent::NeedInvalidate(id));
      } else {
        self.set_awaiting(out);
      }
    }
  }

  /// Deliver ready frames in order. A newer ready frame means every older
  /// incomplete frame is lost (shards are sent in frame order).
  fn drain(&mut self, now_us: u64, out: &mut Vec<ReassemblyEvent>) {
    while let Some(next) = self.next {
      if let Some(f) = self.ready.remove(&next) {
        self.next = Some(next + 1);
        if self.awaiting_keyframe {
          if !f.is_keyframe() {
            self.stats.frames_skipped += 1;
            continue;
          }
          self.awaiting_keyframe = false;
        }
        if let Some((lost, _)) = self.recovering {
          let recovered = f.flags & frame_flags::RECOVERED != 0 && f.frame_id > lost;
          if !recovered && !f.is_keyframe() {
            self.stats.frames_skipped += 1;
            continue;
          }
          self.recovering = None;
        }
        self.stats.frames_delivered += 1;
        out.push(ReassemblyEvent::Frame(f));
      } else if let Some((&first_ready, _)) = self.ready.first_key_value() {
        for lost in next..first_ready {
          self.mark_lost(lost, now_us, out);
        }
        self.next = Some(first_ready);
      } else {
        break;
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  struct Owned {
    frame_id: u32,
    part: u8,
    idx: u16,
    k: u16,
    m: u16,
    len: u32,
    flags: u8,
    payload: Vec<u8>
  }

  impl Owned {
    fn shard(&self) -> VideoShard<'_> {
      VideoShard {
        frame_id: self.frame_id,
        part: self.part,
        shard_index: self.idx,
        data_shards: self.k,
        parity_shards: self.m,
        frame_len: self.len,
        flags: self.flags,
        capture_us: 0,
        payload: &self.payload
      }
    }
  }

  fn frag(f: &mut Fragmenter, id: u32, key: bool, data: &[u8]) -> Vec<Owned> {
    let mut v = Vec::new();
    let flags = if key { frame_flags::KEYFRAME } else { 0 };
    f.fragment(id, 0, flags | frame_flags::LAST_PART, 0, data, |s| {
      v.push(Owned {
        frame_id: s.frame_id,
        part: s.part,
        idx: s.shard_index,
        k: s.data_shards,
        m: s.parity_shards,
        len: s.frame_len,
        flags: s.flags,
        payload: s.payload.to_vec()
      })
    })
    .unwrap();
    v
  }

  fn payload(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
      .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
      .collect()
  }

  fn frames(ev: &[ReassemblyEvent]) -> Vec<(u32, bool)> {
    ev.iter()
      .filter_map(|e| match e {
        ReassemblyEvent::Frame(f) => Some((f.frame_id, f.recovered)),
        _ => None
      })
      .collect()
  }

  #[test]
  fn clean_delivery() {
    let mut f = Fragmenter::new(FecConfig { shard_bytes: 100, ..Default::default() });
    let mut r = Reassembler::default();
    let mut ev = Vec::new();
    let data = payload(950, 1);
    for s in frag(&mut f, 0, true, &data) {
      r.push(&s.shard(), 0, &mut ev);
    }
    let ReassemblyEvent::Frame(fr) = &ev[0] else {
      panic!("{ev:?}")
    };
    assert_eq!(fr.data, data);
    assert!(!fr.recovered);
  }

  #[test]
  fn recovers_lost_data_shards() {
    let mut f = Fragmenter::new(FecConfig { shard_bytes: 64, parity_ratio: 0.25, min_parity: 1 });
    let mut r = Reassembler::default();
    let mut ev = Vec::new();
    let data = payload(64 * 40 + 13, 7);
    let shards = frag(&mut f, 0, true, &data);
    assert_eq!(shards.len(), 41 + 11);
    // drop 11 data shards: exactly the parity budget
    for s in shards.iter().filter(|s| !(5..16).contains(&s.idx)) {
      r.push(&s.shard(), 0, &mut ev);
    }
    let ReassemblyEvent::Frame(fr) = &ev[0] else {
      panic!("{ev:?}")
    };
    assert!(fr.recovered);
    assert_eq!(fr.data, data);
    // The video's own loss: 11 of the 52 shards sent.
    assert_eq!((r.stats.shards_expected, r.stats.shards_received), (52, 41));
  }

  #[test]
  fn single_tiny_frame_from_parity() {
    let mut f = Fragmenter::new(FecConfig::default());
    let mut r = Reassembler::default();
    let mut ev = Vec::new();
    let shards = frag(&mut f, 0, true, &[42]);
    assert_eq!(shards.len(), 2);
    r.push(&shards[1].shard(), 0, &mut ev);
    let ReassemblyEvent::Frame(fr) = &ev[0] else {
      panic!("{ev:?}")
    };
    assert_eq!(fr.data, vec![42]);
  }

  #[test]
  fn loss_blocks_until_keyframe() {
    let mut f = Fragmenter::new(FecConfig { shard_bytes: 32, parity_ratio: 0.0, min_parity: 0 });
    let mut r = Reassembler::default();
    let mut ev = Vec::new();
    let f0 = frag(&mut f, 0, true, &payload(100, 0));
    let f1 = frag(&mut f, 1, false, &payload(100, 1));
    let f2 = frag(&mut f, 2, false, &payload(100, 2));
    let f3 = frag(&mut f, 3, true, &payload(100, 3));
    for s in &f0 {
      r.push(&s.shard(), 0, &mut ev);
    }
    for s in f1.iter().skip(1) {
      r.push(&s.shard(), 0, &mut ev);
    }
    for s in f2.iter().chain(&f3) {
      r.push(&s.shard(), 0, &mut ev);
    }
    assert_eq!(frames(&ev), vec![(0, false), (3, false)]);
    assert!(ev.iter().any(|e| matches!(e, ReassemblyEvent::Lost(1))));
    assert!(
      ev.iter()
        .any(|e| matches!(e, ReassemblyEvent::NeedKeyframe))
    );
    assert_eq!(r.stats.frames_skipped, 1);
    assert!(!r.awaiting_keyframe());
  }

  #[test]
  fn self_healing_stream_keeps_delivering_after_loss() {
    let mut f = Fragmenter::new(FecConfig { shard_bytes: 32, parity_ratio: 0.0, min_parity: 0 });
    let mut r = Reassembler::default();
    let mut ev = Vec::new();
    let refresh = frame_flags::REFRESH;
    let mut push_all =
      |r: &mut Reassembler, id: u32, flags: u8, skip_first: bool, ev: &mut Vec<_>| {
        let mut v = Vec::new();
        f.fragment(
          id,
          0,
          flags | frame_flags::LAST_PART,
          0,
          &payload(100, id as u8),
          |s| {
            v.push(Owned {
              frame_id: s.frame_id,
              part: s.part,
              idx: s.shard_index,
              k: s.data_shards,
              m: s.parity_shards,
              len: s.frame_len,
              flags: s.flags,
              payload: s.payload.to_vec()
            })
          }
        )
        .unwrap();
        for s in v.iter().skip(skip_first as usize) {
          r.push(&s.shard(), 0, ev);
        }
      };
    push_all(&mut r, 0, frame_flags::KEYFRAME | refresh, false, &mut ev);
    push_all(&mut r, 1, refresh, true, &mut ev); // incomplete → lost
    push_all(&mut r, 2, refresh, false, &mut ev);
    push_all(&mut r, 3, refresh, false, &mut ev);
    assert_eq!(frames(&ev), vec![(0, false), (2, false), (3, false)]);
    assert!(ev.iter().any(|e| matches!(e, ReassemblyEvent::NeedRefresh)));
    assert!(
      !ev
        .iter()
        .any(|e| matches!(e, ReassemblyEvent::NeedKeyframe))
    );
    assert!(!r.awaiting_keyframe());
  }

  #[test]
  fn rfi_stream_skips_until_recovered_frame() {
    let mut f = Fragmenter::new(FecConfig { shard_bytes: 32, parity_ratio: 0.0, min_parity: 0 });
    let mut r = Reassembler::default();
    let mut ev = Vec::new();
    let rfi = frame_flags::INVALIDATE;
    let mut push_all =
      |r: &mut Reassembler, id: u32, flags: u8, skip_first: bool, ev: &mut Vec<_>| {
        let mut v = Vec::new();
        f.fragment(
          id,
          0,
          flags | frame_flags::LAST_PART,
          0,
          &payload(100, id as u8),
          |s| {
            v.push(Owned {
              frame_id: s.frame_id,
              part: s.part,
              idx: s.shard_index,
              k: s.data_shards,
              m: s.parity_shards,
              len: s.frame_len,
              flags: s.flags,
              payload: s.payload.to_vec()
            })
          }
        )
        .unwrap();
        for s in v.iter().skip(skip_first as usize) {
          r.push(&s.shard(), 1_000, ev);
        }
      };
    push_all(&mut r, 0, frame_flags::KEYFRAME | rfi, false, &mut ev);
    push_all(&mut r, 1, rfi, true, &mut ev); // lost
    push_all(&mut r, 2, rfi, false, &mut ev); // references 1: skipped
    assert!(
      ev.iter()
        .any(|e| matches!(e, ReassemblyEvent::NeedInvalidate(1)))
    );
    assert_eq!(r.recovering_since(), Some(1_000));
    // A recovered flag on an older frame than the loss doesn't count.
    push_all(&mut r, 3, rfi, false, &mut ev);
    push_all(&mut r, 4, rfi | frame_flags::RECOVERED, false, &mut ev);
    push_all(&mut r, 5, rfi, false, &mut ev);
    assert_eq!(frames(&ev), vec![(0, false), (4, false), (5, false)]);
    assert!(
      !ev
        .iter()
        .any(|e| matches!(e, ReassemblyEvent::NeedKeyframe))
    );
    assert_eq!(r.recovering_since(), None);
    assert_eq!(r.stats.frames_skipped, 2);
  }

  fn frag_parts(f: &mut Fragmenter, id: u32, flags: u8, parts: &[&[u8]]) -> Vec<Vec<Owned>> {
    parts
      .iter()
      .enumerate()
      .map(|(i, data)| {
        let last = if i + 1 == parts.len() {
          frame_flags::LAST_PART
        } else {
          0
        };
        let mut v = Vec::new();
        f.fragment(id, i as u8, flags | last, 0, data, |s| {
          v.push(Owned {
            frame_id: s.frame_id,
            part: s.part,
            idx: s.shard_index,
            k: s.data_shards,
            m: s.parity_shards,
            len: s.frame_len,
            flags: s.flags,
            payload: s.payload.to_vec()
          })
        })
        .unwrap();
        v
      })
      .collect()
  }

  #[test]
  fn parts_assemble_in_any_order() {
    let mut f = Fragmenter::new(FecConfig { shard_bytes: 32, ..Default::default() });
    let mut r = Reassembler::default();
    let mut ev = Vec::new();
    let (a, b, c) = (payload(70, 1), payload(5, 2), payload(130, 3));
    let parts = frag_parts(&mut f, 0, frame_flags::KEYFRAME, &[&a, &b, &c]);
    // last part first, then the others
    for s in parts[2].iter().chain(&parts[0]).chain(&parts[1]) {
      r.push(&s.shard(), 0, &mut ev);
    }
    let ReassemblyEvent::Frame(fr) = &ev[0] else {
      panic!("{ev:?}")
    };
    assert_eq!(fr.data, [a, b, c].concat());
    assert_eq!(fr.flags & frame_flags::LAST_PART, 0);
    assert!(fr.is_keyframe());
  }

  #[test]
  fn lost_part_loses_frame() {
    let mut f = Fragmenter::new(FecConfig { shard_bytes: 32, parity_ratio: 0.0, min_parity: 0 });
    let mut r = Reassembler::default();
    let mut ev = Vec::new();
    let f0 = frag_parts(
      &mut f,
      0,
      frame_flags::KEYFRAME,
      &[&payload(64, 0), &payload(64, 1)]
    );
    let f1 = frag_parts(&mut f, 1, 0, &[&payload(64, 2), &payload(64, 3)]);
    let f2 = frag_parts(
      &mut f,
      2,
      frame_flags::KEYFRAME,
      &[&payload(64, 4), &payload(64, 5)]
    );
    for s in f0.iter().flatten() {
      r.push(&s.shard(), 0, &mut ev);
    }
    for s in &f1[0] {
      r.push(&s.shard(), 0, &mut ev); // part 1 of frame 1 never arrives
    }
    for s in f2.iter().flatten() {
      r.push(&s.shard(), 0, &mut ev);
    }
    assert_eq!(frames(&ev), vec![(0, false), (2, false)]);
    assert!(ev.iter().any(|e| matches!(e, ReassemblyEvent::Lost(1))));
  }

  #[test]
  fn parts_recover_independently() {
    let mut f = Fragmenter::new(FecConfig { shard_bytes: 32, parity_ratio: 0.5, min_parity: 1 });
    let mut r = Reassembler::default();
    let mut ev = Vec::new();
    let (a, b) = (payload(128, 7), payload(96, 8));
    let parts = frag_parts(&mut f, 0, frame_flags::KEYFRAME, &[&a, &b]);
    // drop the first data shard of each part; parity fills in
    for s in parts.iter().flat_map(|p| p.iter().skip(1)) {
      r.push(&s.shard(), 0, &mut ev);
    }
    let ReassemblyEvent::Frame(fr) = &ev[0] else {
      panic!("{ev:?}")
    };
    assert!(fr.recovered);
    assert_eq!(fr.data, [a, b].concat());
  }

  #[test]
  fn newer_frame_completing_declares_older_lost() {
    let mut f = Fragmenter::new(FecConfig { shard_bytes: 32, ..Default::default() });
    let mut r = Reassembler::default();
    let mut ev = Vec::new();
    let f0 = frag(&mut f, 0, true, &payload(64, 0));
    let f1 = frag(&mut f, 1, false, &payload(64, 1));
    r.push(&f0[0].shard(), 0, &mut ev);
    for s in &f1 {
      r.push(&s.shard(), 0, &mut ev);
    }
    assert!(frames(&ev).is_empty());
    assert_eq!(r.stats.frames_lost, 1);
  }

  #[test]
  fn timeout_declares_loss() {
    let mut f = Fragmenter::new(FecConfig { shard_bytes: 32, ..Default::default() });
    let mut r = Reassembler::default();
    let mut ev = Vec::new();
    let f0 = frag(&mut f, 0, true, &payload(200, 0));
    r.push(&f0[0].shard(), 0, &mut ev);
    r.tick(50_000, &mut ev);
    assert!(ev.is_empty());
    r.tick(200_000, &mut ev);
    assert!(matches!(ev[0], ReassemblyEvent::Lost(0)));
  }

  #[test]
  fn large_frame_many_shards() {
    let mut f = Fragmenter::new(FecConfig::default());
    let mut r = Reassembler::default();
    let mut ev = Vec::new();
    let data = payload(2_000_000, 9); // ~1500 shards, a fat 4K keyframe
    let shards = frag(&mut f, 0, true, &data);
    for (i, s) in shards.iter().enumerate() {
      if i % 17 != 3 {
        r.push(&s.shard(), 0, &mut ev);
      }
    }
    let ReassemblyEvent::Frame(fr) = &ev[0] else {
      panic!("{ev:?}")
    };
    assert!(fr.recovered);
    assert_eq!(fr.data, data);
  }
}
