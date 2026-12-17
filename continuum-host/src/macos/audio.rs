//! Host audio output through ScreenCaptureKit (system audio, this process
//! excluded), 48 kHz stereo float, encoded to Opus in 10 ms frames like the
//! Linux path. Samples are dropped while nobody is listening.

use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use continuum_core::audio::{CHANNELS, Encoder, FRAME, SAMPLE_RATE};
use continuum_core::now_us;
use objc2_core_audio_types::{
  AudioBufferList, kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
  CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMSampleBuffer,
  kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment
};

use super::capture::AudioSink;
use crate::capture::audio::{AudioCapture, EncodedAudio};

struct State {
  encoder: Encoder,
  pending: Vec<f32>,
  out: Vec<u8>,
  tx: mpsc::Sender<EncodedAudio>,
  logged: bool,
  list_error_logged: bool
}

/// A sink for the capture stream's audio buffers, and the server's end.
pub fn start(bitrate: i32) -> Option<(AudioSink, AudioCapture)> {
  let encoder = match Encoder::new(bitrate) {
    Ok(e) => e,
    Err(e) => {
      log::warn!("audio off: Opus encoder: {e:?}");
      return None;
    }
  };
  let (tx, rx) = mpsc::channel();
  let active = Arc::new(AtomicBool::new(false));
  let flag = active.clone();
  let state = Mutex::new(State {
    encoder,
    pending: Vec::with_capacity(FRAME * CHANNELS * 4),
    out: Vec::new(),
    tx,
    logged: false,
    list_error_logged: false
  });
  let sink: AudioSink = Box::new(move |sample: &CMSampleBuffer| {
    let mut st = state.lock().unwrap();
    if !flag.load(Ordering::Relaxed) {
      st.pending.clear();
      return;
    }
    let now = now_us();
    if !append_samples(sample, &mut st) {
      return;
    }
    let per_frame = FRAME * CHANNELS;
    while st.pending.len() >= per_frame {
      // Timestamp of this frame's first sample.
      let queued = (st.pending.len() / CHANNELS) as u64;
      let capture_us = now.saturating_sub(queued * 1_000_000 / SAMPLE_RATE as u64);
      let State { encoder, pending, out, tx, .. } = &mut *st;
      match encoder.encode(&pending[..per_frame], out) {
        Ok(()) => {
          let _ = tx.send(EncodedAudio { capture_us, data: out.clone() });
        }
        Err(e) => log::debug!("opus: {e:?}")
      }
      pending.drain(..per_frame);
    }
  });
  log::info!(
    "audio capture ready (system audio, Opus {} kbps)",
    bitrate / 1000
  );
  Some((sink, AudioCapture { frames: rx, active }))
}

/// Append `sample`'s PCM to `st.pending` as interleaved stereo f32.
fn append_samples(sample: &CMSampleBuffer, st: &mut State) -> bool {
  let Some(fmt) = (unsafe { sample.format_description() }) else {
    return false;
  };
  let asbd = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&fmt) };
  let Some(asbd) = (unsafe { asbd.as_ref() }) else {
    return false;
  };
  let float = asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0 && asbd.mBitsPerChannel == 32;
  let planar = asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
  let channels = asbd.mChannelsPerFrame as usize;
  if !st.logged {
    st.logged = true;
    log::info!(
      "system audio: {} Hz, {channels} ch, {}{}",
      asbd.mSampleRate,
      if float { "f32" } else { "unsupported format" },
      if planar { " planar" } else { "" }
    );
  }
  if !float || channels == 0 || asbd.mSampleRate as u32 != SAMPLE_RATE {
    return false;
  }
  // Ask for the list's size first (one buffer per channel when planar).
  let mut needed = 0usize;
  unsafe {
    sample.audio_buffer_list_with_retained_block_buffer(
      &mut needed,
      ptr::null_mut(),
      0,
      None,
      None,
      0,
      ptr::null_mut()
    )
  };
  let mut storage = vec![0u64; needed.div_ceil(8).max(4)];
  let list = storage.as_mut_ptr() as *mut AudioBufferList;
  let mut block: *mut CMBlockBuffer = ptr::null_mut();
  let st_code = unsafe {
    sample.audio_buffer_list_with_retained_block_buffer(
      ptr::null_mut(),
      list,
      storage.len() * 8,
      None,
      None,
      kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
      &mut block
    )
  };
  // Keeps the sample memory alive while we read it.
  let _block = NonNull::new(block).map(|b| unsafe { CFRetained::<CMBlockBuffer>::from_raw(b) });
  if st_code != 0 {
    if !st.list_error_logged {
      st.list_error_logged = true;
      log::warn!("system audio: can't read sample buffer (OSStatus {st_code})");
    }
    return false;
  }
  let list = unsafe { &*list };
  let n = list.mNumberBuffers as usize;
  if n == 0 {
    return false;
  }
  let bufs = unsafe { std::slice::from_raw_parts(list.mBuffers.as_ptr(), n) };
  let plane = |i: usize| -> &[f32] {
    let b = &bufs[i.min(n - 1)];
    unsafe { std::slice::from_raw_parts(b.mData as *const f32, b.mDataByteSize as usize / 4) }
  };
  if planar {
    let (l, r) = (plane(0), plane(if channels > 1 { 1 } else { 0 }));
    for (a, b) in l.iter().zip(r) {
      st.pending.extend_from_slice(&[*a, *b]);
    }
  } else {
    for f in plane(0).chunks_exact(channels) {
      st.pending
        .extend_from_slice(&[f[0], f[if channels > 1 { 1 } else { 0 }]]);
    }
  }
  true
}
