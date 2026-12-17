//! Synthetic source with two "displays" (landscape primary + portrait
//! secondary to its right) so display switching and aspect changes can be
//! tested without a Wayland session. Scrolling bars, a bouncing block and a
//! binary frame counter make it a decent encoder stress test.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use continuum_core::audio::{CHANNELS, Encoder, FRAME, SAMPLE_RATE};
use continuum_core::now_us;
use continuum_core::wire::DisplayInfo;

use super::audio::{AudioCapture, EncodedAudio};
use super::{Frame, FrameSlot, PixelLayout, Source};

/// `audio_bitrate`: None when the host has audio off.
pub fn start(width: u32, height: u32, fps: u32, audio_bitrate: Option<i32>) -> Source {
  let displays = vec![
    DisplayInfo {
      id: 0,
      name: "Test Primary".into(),
      x: 0,
      y: 0,
      width,
      height,
      is_virtual: false
    },
    DisplayInfo {
      id: 1,
      name: "Test Portrait".into(),
      x: width as i32,
      y: 0,
      width: 1080,
      height: 1920,
      is_virtual: false
    },
  ];
  let slot = FrameSlot::new(0);
  let producer = slot.clone();
  let sizes: Vec<(u32, u32)> = displays.iter().map(|d| (d.width, d.height)).collect();
  std::thread::Builder::new()
    .name("testpattern".into())
    .spawn(move || {
      let _rt = continuum_core::sched::promote("test pattern");
      run(producer, &sizes, fps)
    })
    .expect("spawn testpattern");
  Source {
    slot,
    description: format!("test pattern {width}x{height}@{fps} + portrait"),
    displays: super::DisplayRegistry::new(displays),
    virtual_display: None,
    audio: audio_bitrate.and_then(test_audio),
    // CONTINUUM_TESTPATTERN_CLIPBOARD (Linux): this Wayland session's
    // clipboard, as the screen sources have, for testing clipboard sync.
    clipboard: test_clipboard(),
    hooks: None,
    cursor: None
  }
}

/// CONTINUUM_TESTPATTERN_AUDIO: Opus frames of silence (`silence`) or a
/// 440 Hz tone at -20 dBFS (`tone`), every 10 ms while a viewer listens,
/// as the screen sources' audio is.
fn test_audio(bitrate: i32) -> Option<AudioCapture> {
  let tone = match std::env::var("CONTINUUM_TESTPATTERN_AUDIO").ok()?.as_str() {
    "tone" => true,
    _ => false
  };
  let (tx, rx) = mpsc::channel();
  let active = Arc::new(AtomicBool::new(false));
  let listening = active.clone();
  std::thread::Builder::new()
    .name("test-audio".into())
    .spawn(move || {
      let mut encoder = match Encoder::new(bitrate) {
        Ok(e) => e,
        Err(e) => {
          log::warn!("test audio: {e:?}");
          return;
        }
      };
      let period = Duration::from_millis(10);
      let start = Instant::now();
      let mut pcm = vec![0f32; FRAME * CHANNELS];
      let mut out = Vec::new();
      for n in 0u64.. {
        if let Some(d) = (start + period * n as u32).checked_duration_since(Instant::now()) {
          std::thread::sleep(d);
        }
        if !listening.load(Ordering::Relaxed) {
          continue;
        }
        if tone {
          for (i, px) in pcm.chunks_exact_mut(CHANNELS).enumerate() {
            let t = (n as usize * FRAME + i) as f32 / SAMPLE_RATE as f32;
            px.fill(0.1 * (std::f32::consts::TAU * 440.0 * t).sin());
          }
        }
        if encoder.encode(&pcm, &mut out).is_err() {
          continue;
        }
        let frame = EncodedAudio { capture_us: now_us(), data: out.clone() };
        if tx.send(frame).is_err() {
          break;
        }
      }
    })
    .ok()?;
  Some(AudioCapture { frames: rx, active })
}

#[cfg(target_os = "linux")]
fn test_clipboard() -> Option<super::clipboard::ClipboardChannel> {
  std::env::var_os("CONTINUUM_TESTPATTERN_CLIPBOARD").and_then(|_| crate::linux::clipboard::start())
}

#[cfg(not(target_os = "linux"))]
fn test_clipboard() -> Option<super::clipboard::ClipboardChannel> {
  None
}

fn run(slot: FrameSlot, sizes: &[(u32, u32)], fps: u32) {
  let interval = Duration::from_secs_f64(1.0 / fps as f64);
  let start = Instant::now();
  // CONTINUUM_TESTPATTERN_STILL: the bars stay put (only the block and the
  // counter move), so lossless tiles have still areas to cover.
  let still = std::env::var_os("CONTINUUM_TESTPATTERN_STILL").is_some();
  let mut n: u64 = 0;
  while !slot.is_closed() {
    let deadline = start + interval * n as u32;
    if let Some(d) = deadline.checked_duration_since(Instant::now()) {
      std::thread::sleep(d);
    }
    // Only the active display is rendered; the others are idle "screens".
    let display = slot.active();
    let (w, h) = sizes.get(display as usize).copied().unwrap_or(sizes[0]);
    let stride = w as usize * 4;
    let mut data = slot.buffer();
    data.resize(stride * h as usize, 0);
    draw(&mut data, w as usize, h as usize, stride, n, display, still);
    slot.publish(
      display,
      Frame {
        width: w,
        height: h,
        stride,
        layout: PixelLayout::Bgra,
        capture_us: now_us(),
        data,
        gpu: None,
        native: None,
        damage: None
      }
    );
    n += 1;
  }
}

fn draw(buf: &mut [u8], w: usize, h: usize, stride: usize, n: u64, display: u32, still: bool) {
  let shift = if still { 0 } else { (n * 4) as usize };
  // Bars: one row template, copied down. Display 1 uses a different palette.
  let (top, rest) = buf.split_at_mut(stride);
  for x in 0..w {
    let band = ((x + shift) / 64) % 8;
    let band = if display == 0 { band } else { 7 - band };
    let lo = if display == 0 { 0x20 } else { 0x50 };
    let [b, g, r] = [
      if band & 1 != 0 { 0xff } else { lo },
      if band & 2 != 0 { 0xff } else { lo },
      if band & 4 != 0 { 0xff } else { lo }
    ];
    top[x * 4..x * 4 + 4].copy_from_slice(&[b, g, r, 0xff]);
  }
  for row in rest.chunks_exact_mut(stride) {
    row.copy_from_slice(top);
  }

  // Bouncing white block.
  let size = w.min(h) / 6;
  let period_x = 2 * (w - size);
  let period_y = 2 * (h - size);
  let px = (n as usize * 9) % period_x;
  let py = (n as usize * 6) % period_y;
  let bx = if px < w - size { px } else { period_x - px };
  let by = if py < h - size { py } else { period_y - py };
  fill(buf, stride, bx, by, size, size, [0xff, 0xff, 0xff, 0xff]);

  // 32-bit frame counter, MSB left, black/white cells along the top.
  let cell = (w / 40).max(4);
  for bit in 0..32 {
    let on = (n >> (31 - bit)) & 1 != 0;
    let c = if on { 0xff } else { 0x00 };
    fill(
      buf,
      stride,
      8 + bit * cell,
      8,
      cell - 2,
      cell - 2,
      [c, c, c, 0xff]
    );
  }
}

fn fill(buf: &mut [u8], stride: usize, x: usize, y: usize, w: usize, h: usize, px: [u8; 4]) {
  for row in y..y + h {
    let line = &mut buf[row * stride + x * 4..row * stride + (x + w) * 4];
    for p in line.chunks_exact_mut(4) {
      p.copy_from_slice(&px);
    }
  }
}
