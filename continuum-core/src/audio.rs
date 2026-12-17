//! Host audio: 48 kHz stereo Opus in 10 ms frames, sent unreliably with the
//! previous frame repeated in each packet ([`crate::wire::AudioPacket`]).
//!
//! [`AudioReceiver`] is the viewer side: reorders/recovers packets, conceals
//! losses (Opus PLC) and keeps a small adaptive jitter buffer that the audio
//! output pulls from. It favours latency: it starts at 20 ms, grows only on
//! underruns, shrinks back when calm, and drops audio rather than let
//! latency build up.

use std::collections::VecDeque;
use std::ffi::c_int;
use std::ptr::NonNull;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Samples per channel in one 10 ms frame.
pub const FRAME: usize = 480;
/// Largest Opus packet.
pub const MAX_PACKET: usize = 1275;

#[repr(C)]
struct OpusEncoder {
  _p: [u8; 0]
}
#[repr(C)]
struct OpusDecoder {
  _p: [u8; 0]
}

unsafe extern "C" {
  fn opus_encoder_create(
    fs: i32, channels: c_int, application: c_int, error: *mut c_int
  ) -> *mut OpusEncoder;
  fn opus_encoder_ctl(st: *mut OpusEncoder, request: c_int, ...) -> c_int;
  fn opus_encode_float(
    st: *mut OpusEncoder, pcm: *const f32, frame_size: c_int, data: *mut u8, max_bytes: i32
  ) -> i32;
  fn opus_encoder_destroy(st: *mut OpusEncoder);
  fn opus_decoder_create(fs: i32, channels: c_int, error: *mut c_int) -> *mut OpusDecoder;
  fn opus_decode_float(
    st: *mut OpusDecoder, data: *const u8, len: i32, pcm: *mut f32, frame_size: c_int,
    decode_fec: c_int
  ) -> c_int;
  fn opus_decoder_destroy(st: *mut OpusDecoder);
}

const OPUS_APPLICATION_RESTRICTED_LOWDELAY: c_int = 2051;
const OPUS_SET_BITRATE: c_int = 4002;
const OPUS_SET_COMPLEXITY: c_int = 4010;
const OPUS_SET_SIGNAL: c_int = 4024;
const OPUS_SIGNAL_MUSIC: c_int = 3002;

#[derive(Debug, thiserror::Error)]
#[error("opus error {0}")]
pub struct OpusError(pub i32);

fn check(code: c_int) -> Result<c_int, OpusError> {
  if code < 0 {
    Err(OpusError(code))
  } else {
    Ok(code)
  }
}

pub struct Encoder(NonNull<OpusEncoder>);

// SAFETY: an Opus encoder state is plain memory, used from one thread at a
// time (&mut self).
unsafe impl Send for Encoder {}

impl Encoder {
  /// Restricted low-delay mode (no speech/SILK path, ~2.5 ms algorithmic
  /// delay), music signal.
  pub fn new(bitrate: i32) -> Result<Self, OpusError> {
    let mut err = 0;
    // SAFETY: valid arguments; the result is checked.
    let st = unsafe {
      opus_encoder_create(
        SAMPLE_RATE as i32,
        CHANNELS as c_int,
        OPUS_APPLICATION_RESTRICTED_LOWDELAY,
        &mut err
      )
    };
    check(err)?;
    let st = NonNull::new(st).ok_or(OpusError(-7))?;
    // SAFETY: st is a live encoder; these requests take one int.
    unsafe {
      check(opus_encoder_ctl(
        st.as_ptr(),
        OPUS_SET_BITRATE,
        bitrate as c_int
      ))?;
      check(opus_encoder_ctl(
        st.as_ptr(),
        OPUS_SET_COMPLEXITY,
        8 as c_int
      ))?;
      check(opus_encoder_ctl(
        st.as_ptr(),
        OPUS_SET_SIGNAL,
        OPUS_SIGNAL_MUSIC
      ))?;
    }
    Ok(Self(st))
  }

  /// Encode one frame (`FRAME * CHANNELS` interleaved samples) into `out`.
  pub fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<(), OpusError> {
    assert_eq!(pcm.len(), FRAME * CHANNELS);
    out.resize(MAX_PACKET, 0);
    // SAFETY: pcm holds one frame; out has MAX_PACKET bytes.
    let n = unsafe {
      opus_encode_float(
        self.0.as_ptr(),
        pcm.as_ptr(),
        FRAME as c_int,
        out.as_mut_ptr(),
        MAX_PACKET as i32
      )
    };
    out.truncate(check(n)? as usize);
    Ok(())
  }
}

impl Drop for Encoder {
  fn drop(&mut self) {
    // SAFETY: created by opus_encoder_create, destroyed once.
    unsafe { opus_encoder_destroy(self.0.as_ptr()) }
  }
}

pub struct Decoder(NonNull<OpusDecoder>);

// SAFETY: see Encoder.
unsafe impl Send for Decoder {}

impl Decoder {
  pub fn new() -> Result<Self, OpusError> {
    let mut err = 0;
    // SAFETY: valid arguments; the result is checked.
    let st = unsafe { opus_decoder_create(SAMPLE_RATE as i32, CHANNELS as c_int, &mut err) };
    check(err)?;
    Ok(Self(NonNull::new(st).ok_or(OpusError(-7))?))
  }

  /// Decode one packet into `out` (interleaved; one frame), or conceal a
  /// lost one with `None`. Returns samples per channel.
  pub fn decode(&mut self, data: Option<&[u8]>, out: &mut [f32]) -> Result<usize, OpusError> {
    let (ptr, len) = data.map_or((std::ptr::null(), 0), |d| (d.as_ptr(), d.len() as i32));
    // SAFETY: out holds out.len() / CHANNELS samples per channel.
    let n = unsafe {
      opus_decode_float(
        self.0.as_ptr(),
        ptr,
        len,
        out.as_mut_ptr(),
        (out.len() / CHANNELS) as c_int,
        0
      )
    };
    Ok(check(n)? as usize)
  }
}

impl Drop for Decoder {
  fn drop(&mut self) {
    // SAFETY: created by opus_decoder_create, destroyed once.
    unsafe { opus_decoder_destroy(self.0.as_ptr()) }
  }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AudioStats {
  pub received: u64,
  /// Lost packets restored from the next packet's copy.
  pub recovered: u64,
  /// Lost packets concealed (PLC).
  pub concealed: u64,
  pub late: u64,
  pub underruns: u64,
  /// Samples (per channel) dropped to keep latency down.
  pub dropped: u64,
  /// Current buffer target (ms).
  pub target_ms: f32,
  pub buffered_ms: f32
}

const MS: usize = SAMPLE_RATE as usize / 1000;
const MIN_TARGET: usize = 10 * MS;
const START_TARGET: usize = 20 * MS;
const MAX_TARGET: usize = 80 * MS;
/// Buffer allowed above target before audio is dropped to catch up.
const SLACK: usize = 30 * MS;
/// Concealment beyond this many missing frames is skipped (silence instead
/// of stretching a long blackout).
const MAX_PLC_FRAMES: u32 = 3;
/// Calm time after which the target shrinks a step.
const CALM_US: u64 = 8_000_000;
/// No packet for this long is a network blackout (Wi-Fi scan, AWDL), not
/// jitter: running dry then doesn't deepen the buffer, which couldn't have
/// covered it anyway.
const BLACKOUT_US: u64 = 80_000;

pub struct AudioReceiver {
  dec: Decoder,
  next_seq: Option<u32>,
  /// Interleaved stereo samples waiting to be played.
  buf: VecDeque<f32>,
  /// Target buffer level (samples per channel).
  target: usize,
  playing: bool,
  calm_since_us: u64,
  last_push_us: u64,
  frame: Vec<f32>,
  stats: AudioStats
}

impl AudioReceiver {
  pub fn new() -> Result<Self, OpusError> {
    Ok(Self {
      dec: Decoder::new()?,
      next_seq: None,
      buf: VecDeque::with_capacity(MAX_TARGET * 4),
      target: START_TARGET,
      playing: false,
      calm_since_us: 0,
      last_push_us: 0,
      frame: vec![0.0; FRAME * CHANNELS],
      stats: AudioStats::default()
    })
  }

  fn buffered(&self) -> usize {
    self.buf.len() / CHANNELS
  }

  fn decode_into_buf(&mut self, data: Option<&[u8]>) {
    match self.dec.decode(data, &mut self.frame) {
      Ok(n) => self.buf.extend(self.frame[..n * CHANNELS].iter().copied()),
      Err(e) => log::debug!("opus decode: {e}")
    }
  }

  pub fn push(&mut self, seq: u32, data: &[u8], prev: &[u8], now_us: u64) {
    self.stats.received += 1;
    self.last_push_us = now_us;
    let next = *self.next_seq.get_or_insert(seq);
    let ahead = seq.wrapping_sub(next) as i32;
    if ahead < 0 {
      self.stats.late += 1;
      return;
    }
    if ahead > 50 {
      // Stream restarted (unmuted, host restart): start over.
      self.buf.clear();
      self.playing = false;
    } else if ahead > 0 {
      let missing = ahead as u32;
      for i in 0..missing {
        let m = next.wrapping_add(i);
        if m == seq.wrapping_sub(1) && !prev.is_empty() {
          self.decode_into_buf(Some(prev));
          self.stats.recovered += 1;
        } else if missing - i <= MAX_PLC_FRAMES {
          self.decode_into_buf(None);
          self.stats.concealed += 1;
        }
      }
    }
    self.decode_into_buf(Some(data));
    self.next_seq = Some(seq.wrapping_add(1));

    // Bursts and clock drift: never let latency creep above target + slack.
    if self.playing && self.buffered() > self.target + SLACK {
      let excess = self.buffered() - self.target;
      self.buf.drain(..excess * CHANNELS);
      self.stats.dropped += excess as u64;
    }
  }

  /// Fill planar output. Plays silence while (re)buffering.
  pub fn read(&mut self, left: &mut [f32], right: &mut [f32], now_us: u64) {
    let n = left.len().min(right.len());
    if !self.playing && self.buffered() >= self.target {
      self.playing = true;
      self.calm_since_us = now_us;
    }
    let mut i = 0;
    if self.playing {
      while i < n && self.buf.len() >= CHANNELS {
        left[i] = self.buf.pop_front().unwrap();
        right[i] = self.buf.pop_front().unwrap();
        i += 1;
      }
      if i < n && self.next_seq.is_some() {
        // Underrun: rebuffer, deeper unless the network went silent.
        self.stats.underruns += 1;
        self.playing = false;
        if now_us.saturating_sub(self.last_push_us) < BLACKOUT_US {
          self.target = (self.target + 5 * MS).min(MAX_TARGET);
        }
        self.calm_since_us = now_us;
      } else if now_us.saturating_sub(self.calm_since_us) > CALM_US {
        self.target = self.target.saturating_sub(2 * MS).max(MIN_TARGET);
        self.calm_since_us = now_us;
      }
    }
    left[i..n].fill(0.0);
    right[i..n].fill(0.0);
  }

  /// Forget the stream (muted / reconnected).
  pub fn reset(&mut self) {
    self.next_seq = None;
    self.buf.clear();
    self.playing = false;
    if let Ok(d) = Decoder::new() {
      self.dec = d;
    }
  }

  pub fn stats(&self) -> AudioStats {
    AudioStats {
      target_ms: self.target as f32 / MS as f32,
      buffered_ms: self.buffered() as f32 / MS as f32,
      ..self.stats
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn tone(seq: u32) -> Vec<f32> {
    (0..FRAME)
      .flat_map(|i| {
        let t = (seq as usize * FRAME + i) as f32 / SAMPLE_RATE as f32;
        let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.3;
        [v, v]
      })
      .collect()
  }

  fn packets(n: u32) -> Vec<Vec<u8>> {
    let mut enc = Encoder::new(128_000).unwrap();
    (0..n)
      .map(|s| {
        let mut out = Vec::new();
        enc.encode(&tone(s), &mut out).unwrap();
        out
      })
      .collect()
  }

  #[test]
  fn plays_after_prebuffer_and_recovers_single_loss() {
    let p = packets(10);
    let mut rx = AudioReceiver::new().unwrap();
    for s in 0..10u32 {
      if s == 4 {
        continue; // lost; packet 5 carries it
      }
      let prev: &[u8] = if s > 0 { &p[s as usize - 1] } else { &[] };
      rx.push(s, &p[s as usize], prev, 0);
    }
    let st = rx.stats();
    assert_eq!(st.recovered, 1);
    assert_eq!(st.concealed, 0);
    let (mut l, mut r) = (vec![0.0; 480], vec![0.0; 480]);
    rx.read(&mut l, &mut r, 0);
    assert!(l.iter().any(|&x| x.abs() > 0.01), "audio plays");
  }

  #[test]
  fn conceals_double_loss_and_drops_late() {
    let p = packets(8);
    let mut rx = AudioReceiver::new().unwrap();
    rx.push(0, &p[0], &[], 0);
    rx.push(1, &p[1], &p[0], 0);
    rx.push(4, &p[4], &p[3], 0); // 2 concealed, 3 recovered
    rx.push(2, &p[2], &p[1], 0); // late
    let st = rx.stats();
    assert_eq!((st.concealed, st.recovered, st.late), (1, 1, 1));
    // 0, 1, PLC(2), 3, 4
    assert_eq!(rx.buffered(), 5 * FRAME);
  }

  #[test]
  fn underrun_deepens_target() {
    let p = packets(4);
    let mut rx = AudioReceiver::new().unwrap();
    for s in 0..4u32 {
      rx.push(s, &p[s as usize], &[], 0);
    }
    let (mut l, mut r) = (vec![0.0; 4096], vec![0.0; 4096]);
    rx.read(&mut l, &mut r, 10_000);
    assert_eq!(rx.stats().underruns, 1);
    assert!(rx.stats().target_ms > 20.0);
  }

  #[test]
  fn blackout_does_not_deepen_target() {
    let p = packets(4);
    let mut rx = AudioReceiver::new().unwrap();
    for s in 0..4u32 {
      rx.push(s, &p[s as usize], &[], 0);
    }
    let (mut l, mut r) = (vec![0.0; 4096], vec![0.0; 4096]);
    rx.read(&mut l, &mut r, 500_000); // nothing arrived for 500 ms
    assert_eq!(rx.stats().underruns, 1);
    assert_eq!(rx.stats().target_ms, 20.0);
  }
}
