//! Synthetic source: scrolling bars, a bouncing block and a binary frame
//! counter. High-frequency edges make it a decent stress test for the encoder.

use std::time::{Duration, Instant};

use continuum_core::now_us;

use super::{Frame, FrameSlot, PixelLayout, Source};

pub fn start(width: u32, height: u32, fps: u32) -> Source {
  let slot = FrameSlot::default();
  let producer = slot.clone();
  std::thread::Builder::new()
    .name("testpattern".into())
    .spawn(move || run(producer, width, height, fps))
    .expect("spawn testpattern");
  Source {
    slot,
    description: format!("test pattern {width}x{height}@{fps}")
  }
}

fn run(slot: FrameSlot, w: u32, h: u32, fps: u32) {
  let interval = Duration::from_secs_f64(1.0 / fps as f64);
  let start = Instant::now();
  let mut n: u64 = 0;
  while !slot.is_closed() {
    let deadline = start + interval * n as u32;
    if let Some(d) = deadline.checked_duration_since(Instant::now()) {
      std::thread::sleep(d);
    }
    let stride = w as usize * 4;
    let mut data = slot.buffer();
    data.resize(stride * h as usize, 0);
    draw(&mut data, w as usize, h as usize, stride, n);
    slot.publish(Frame {
      width: w,
      height: h,
      stride,
      layout: PixelLayout::Bgra,
      capture_us: now_us(),
      data,
      gpu: None
    });
    n += 1;
  }
}

fn draw(buf: &mut [u8], w: usize, h: usize, stride: usize, n: u64) {
  let shift = (n * 4) as usize;
  // Bars: one row template, copied down.
  let (top, rest) = buf.split_at_mut(stride);
  for x in 0..w {
    let band = ((x + shift) / 64) % 8;
    let [b, g, r] = [
      if band & 1 != 0 { 0xff } else { 0x20 },
      if band & 2 != 0 { 0xff } else { 0x20 },
      if band & 4 != 0 { 0xff } else { 0x20 }
    ];
    top[x * 4..x * 4 + 4].copy_from_slice(&[b, g, r, 0xff]);
  }
  for row in rest.chunks_exact_mut(stride) {
    row.copy_from_slice(top);
  }

  // Bouncing white block.
  let size = h / 6;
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
