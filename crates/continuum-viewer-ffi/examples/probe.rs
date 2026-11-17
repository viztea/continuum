//! Headless viewer: connects, receives for N seconds, prints per-second stats
//! and optionally dumps the elementary stream for `ffprobe`.
//!
//!   cargo run --example probe -- 127.0.0.1:9870 5 /tmp/out.h265
//!
//! `CONTINUUM_PROBE_WIGGLE=1` sweeps the host pointer diagonally across the
//! middle of the screen (motion only: no clicks or keys) to test injection.
//! `CONTINUUM_PROBE_SELECT=<id>` switches to that display right after
//! connecting. `CONTINUUM_PROBE_CURSOR=1` prints the host cursor position
//! updates. `CONTINUUM_PROBE_SIZE=<w>x<h>@<scale>[,<w>x<h>@<scale> after 4 s]`
//! reports a viewer size (the host sizes its virtual display to it).

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use continuum_core::input::InputEvent;
use continuum_core::now_us;
use continuum_viewer::client::{Client, Frame, Handler, State};

struct Probe {
  out: Option<File>,
  frames: Arc<Mutex<(u32, u32, u64)>> // frames, keyframes, latency sum
}

impl Handler for Probe {
  fn state(&mut self, state: State, message: &str) {
    eprintln!("state {state:?}: {message}");
  }

  fn displays(&mut self, list: &continuum_core::wire::DisplayList) {
    for d in &list.displays {
      eprintln!(
        "display {}{}{}: {} {}x{} at {},{}",
        d.id,
        if d.id == list.active { " (active)" } else { "" },
        if d.is_virtual { " (virtual)" } else { "" },
        d.name,
        d.width,
        d.height,
        d.x,
        d.y
      );
    }
  }

  fn cursor_state(&mut self, c: continuum_core::wire::CursorState) {
    if std::env::var_os("CONTINUUM_PROBE_CURSOR").is_some() {
      eprintln!("cursor visible={} at {:.3},{:.3}", c.visible, c.x, c.y);
    }
  }

  fn frame(&mut self, f: &Frame<'_>) {
    let mut s = self.frames.lock().unwrap();
    s.0 += 1;
    s.1 += f.keyframe as u32;
    if let Some(c) = f.capture_local_us {
      s.2 += now_us().saturating_sub(c);
    }
    if let Some(out) = &mut self.out {
      out.write_all(&f.au.to_annexb()).unwrap();
    }
  }
}

fn main() -> anyhow::Result<()> {
  env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
  let mut args = std::env::args().skip(1);
  let addr = args.next().unwrap_or_else(|| "127.0.0.1:9870".into());
  let secs: u64 = args.next().map(|s| s.parse()).transpose()?.unwrap_or(5);
  let out = args.next().map(File::create).transpose()?;
  let dir = std::env::temp_dir().join("continuum-probe");
  let frames = Arc::new(Mutex::new((0, 0, 0)));

  let client = Client::connect(
    &addr,
    &PathBuf::from(&dir),
    Probe { out, frames: frames.clone() }
  )?;
  let start = Instant::now();
  let parse_size = |s: &str| -> Option<(u32, u32, f32)> {
    let (wh, scale) = s.split_once('@').unwrap_or((s, "1"));
    let (w, h) = wh.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?, scale.parse().ok()?))
  };
  let sizes: Vec<(u32, u32, f32)> = std::env::var("CONTINUUM_PROBE_SIZE")
    .map(|v| v.split(',').filter_map(parse_size).collect())
    .unwrap_or_default();
  if let Some(&(w, h, s)) = sizes.first() {
    std::thread::sleep(Duration::from_millis(500)); // after the handshake
    eprintln!("reporting viewer size {w}x{h} @{s}");
    client.viewer_size(w, h, s, 0);
  }
  let select: Option<u32> = std::env::var("CONTINUUM_PROBE_SELECT")
    .ok()
    .and_then(|s| s.parse().ok());
  if let Some(id) = select {
    std::thread::sleep(Duration::from_millis(700));
    eprintln!("selecting display {id}");
    client.select_display(id);
  }
  if std::env::var_os("CONTINUUM_PROBE_WIGGLE").is_some() {
    std::thread::sleep(Duration::from_secs(1));
    // 0.3 → 0.7 along the diagonal over ~2 s, ending at 0.7, 0.7.
    for i in 0..=120 {
      let t = 0.3 + 0.4 * i as f32 / 120.0;
      client.send_input(InputEvent::MoveAbs { x: t, y: t });
      std::thread::sleep(Duration::from_millis(16));
    }
  }
  let mut selected = true;
  while start.elapsed() < Duration::from_secs(secs) {
    if let Some(id) = select &&
      !selected &&
      start.elapsed() >= Duration::from_secs(2)
    {
      eprintln!("selecting display {id}");
      client.select_display(id);
      selected = true;
    }
    if let Some(&(w, h, s)) = sizes.get(1) &&
      start.elapsed() >= Duration::from_secs(4) &&
      start.elapsed() < Duration::from_secs(5)
    {
      eprintln!("reporting viewer size {w}x{h} @{s}");
      client.viewer_size(w, h, s, 0);
    }
    std::thread::sleep(Duration::from_secs(1));
    let s = client.stats();
    let (n, k, lat) = std::mem::take(&mut *frames.lock().unwrap());
    eprintln!(
      "{n} frames ({k} key) | {:.1} Mbps | rtt {:.2} ms | capture→delivered {:.2} ms | assembly \
       {:.2} ms | lost {} recovered {}",
      s.mbps,
      s.rtt_us as f64 / 1e3,
      lat as f64 / n.max(1) as f64 / 1e3,
      s.assembly_us as f64 / 1e3,
      s.frames_lost,
      s.frames_recovered
    );
  }
  drop(client);
  Ok(())
}
