//! Headless viewer: connects, receives for N seconds, prints per-second stats
//! and optionally dumps the elementary stream for `ffprobe`.
//!
//!   cargo run --example probe -- 127.0.0.1:9870 5 /tmp/out.h265
//!
//! `CONTINUUM_PROBE_WIGGLE=1` sweeps the host pointer diagonally across the
//! middle of the screen (motion only: no clicks or keys) to test injection.
//! `CONTINUUM_PROBE_CLICK=<x>,<y>[,<n>]` moves to the normalized point and
//! clicks the left button `n` times (default 1) before typing.
//! `CONTINUUM_PROBE_TYPE=<text>` types `text` as HID key events after the
//! wiggle (letters, digits, space, `.`, `,`; `⌘x` presses Command+x).
//! `CONTINUUM_PROBE_CLIPBOARD=<text>` puts `text` on the host clipboard
//! after connecting; host clipboard changes are always printed.
//! `CONTINUUM_PROBE_SCROLL=<dy>[,<steps>]` sends `steps` (default 10) smooth
//! scroll events of `dy` points each (macOS sign: negative scrolls down).
//! `CONTINUUM_PROBE_AUDIO=1` reads host audio each second and prints its
//! stats and peak level.
//! `CONTINUUM_PROBE_SELECT=<id>` switches to that display right after
//! connecting. `CONTINUUM_PROBE_CURSOR=1` prints the host cursor position
//! and shape updates (`CONTINUUM_PROBE_CURSOR=<dir>` also saves each shape
//! as `cursor-<serial>.ppm`, composited on grey).
//! `CONTINUUM_PROBE_SIZE=<w>x<h>@<scale>[,<w>x<h>@<scale> after 4 s]` reports a
//! viewer size (the host sizes its virtual display to it).
//! `CONTINUUM_PROBE_TILES=<dir>` asks for lossless tiles, assembles them into
//! a picture, and saves it (`tiles-<n>.ppm`, invalid tiles magenta) each time
//! a frame invalidates tiles, i.e. the settled state just before a change.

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
  frames: Arc<Mutex<(u32, u32, u64)>>, // frames, keyframes, latency sum
  tiles: Option<Canvas>,
  /// When the connection started, until the first frame arrives.
  connecting: Option<Instant>
}

/// Lossless tiles assembled into the stream's picture.
struct Canvas {
  dir: PathBuf,
  width: usize,
  height: usize,
  bgra: Vec<u8>,
  valid: Vec<bool>,
  cols: usize,
  /// Tiles received since the last save.
  fresh: u32,
  saved: u32
}

impl Canvas {
  fn save(&mut self) {
    if self.fresh == 0 || self.width == 0 {
      return;
    }
    let mut ppm = format!("P6\n{} {}\n255\n", self.width, self.height).into_bytes();
    let mut valid_tiles = 0;
    for y in 0..self.height {
      for x in 0..self.width {
        let t = (y / 64) * self.cols + x / 64;
        let p = &self.bgra[(y * self.width + x) * 4..];
        if self.valid[t] {
          ppm.extend_from_slice(&[p[2], p[1], p[0]]);
        } else {
          ppm.extend_from_slice(&[255, 0, 255]);
        }
      }
    }
    for v in &self.valid {
      valid_tiles += *v as u32;
    }
    let path = self.dir.join(format!("tiles-{}.ppm", self.saved));
    std::fs::write(&path, ppm).unwrap();
    eprintln!(
      "saved {} ({valid_tiles}/{} tiles valid, {} new)",
      path.display(),
      self.valid.len(),
      self.fresh
    );
    self.saved += 1;
    self.fresh = 0;
  }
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

  fn cursor_shape(&mut self, s: &continuum_viewer::client::CursorShape) {
    let Some(dir) = std::env::var_os("CONTINUUM_PROBE_CURSOR") else {
      return;
    };
    eprintln!(
      "cursor shape {}: {}x{}, hotspot {},{}",
      s.serial, s.width, s.height, s.hot_x, s.hot_y
    );
    let dir = PathBuf::from(dir);
    if dir.is_dir() {
      // Premultiplied BGRA over mid grey.
      let mut ppm = format!("P6\n{} {}\n255\n", s.width, s.height).into_bytes();
      for px in s.bgra.chunks_exact(4) {
        let a = px[3] as u32;
        for c in [px[2], px[1], px[0]] {
          ppm.push((c as u32 + 128 * (255 - a) / 255).min(255) as u8);
        }
      }
      let _ = std::fs::write(dir.join(format!("cursor-{}.ppm", s.serial)), ppm);
    }
  }

  fn clipboard(&mut self, kind: u8, data: &[u8]) {
    match kind {
      continuum_core::clipboard::KIND_TEXT => {
        eprintln!("host clipboard: text {:?}", String::from_utf8_lossy(data))
      }
      _ => eprintln!("host clipboard: kind {kind}, {} bytes", data.len())
    }
  }

  fn cursor_state(&mut self, c: continuum_core::wire::CursorState) {
    if std::env::var_os("CONTINUUM_PROBE_CURSOR").is_some() {
      eprintln!("cursor visible={} at {:.3},{:.3}", c.visible, c.x, c.y);
    }
  }

  fn stream_config(&mut self, c: continuum_core::wire::StreamConfig) {
    if let Some(t) = &mut self.tiles {
      t.save();
      t.width = c.width as usize;
      t.height = c.height as usize;
      t.cols = t.width.div_ceil(64);
      t.bgra = vec![0; t.width * t.height * 4];
      t.valid = vec![false; t.cols * t.height.div_ceil(64)];
    }
  }

  fn wants_tiles(&self) -> bool {
    self.tiles.is_some()
  }

  fn tile(&mut self, x: u32, y: u32, w: u32, h: u32, bgra: &[u8]) {
    let Some(t) = &mut self.tiles else { return };
    let (x, y, w, h) = (x as usize, y as usize, w as usize, h as usize);
    if x + w > t.width || y + h > t.height {
      return;
    }
    for row in 0..h {
      let dst = ((y + row) * t.width + x) * 4;
      t.bgra[dst..dst + w * 4].copy_from_slice(&bgra[row * w * 4..(row + 1) * w * 4]);
    }
    t.valid[(y / 64) * t.cols + x / 64] = true;
    t.fresh += 1;
  }

  fn drop_tiles(&mut self, list: Option<&[(u8, u8)]>) {
    let Some(t) = &mut self.tiles else { return };
    t.save();
    match list {
      None => t.valid.fill(false),
      Some(l) => {
        for &(c, r) in l {
          if let Some(v) = t.valid.get_mut(r as usize * t.cols + c as usize) {
            *v = false;
          }
        }
      }
    }
  }

  fn frame(&mut self, f: &Frame<'_>) {
    if let Some(at) = self.connecting.take() {
      // How long a connecting viewer waits for a picture, and how old that
      // picture is (a stale one was captured long before the viewer asked).
      eprintln!(
        "first frame {:.1} ms after connecting ({}), captured {}",
        at.elapsed().as_secs_f64() * 1e3,
        if f.keyframe {
          "keyframe"
        } else {
          "not a keyframe"
        },
        f.capture_local_us
          .map_or("at an unknown time".into(), |c| format!(
            "{:.1} ms before it arrived",
            now_us().saturating_sub(c) as f64 / 1e3
          ))
      );
    }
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
    Probe {
      out,
      frames: frames.clone(),
      connecting: Some(Instant::now()),
      tiles: std::env::var_os("CONTINUUM_PROBE_TILES").map(|d| {
        let dir = PathBuf::from(d);
        std::fs::create_dir_all(&dir).unwrap();
        Canvas {
          dir,
          width: 0,
          height: 0,
          bgra: Vec::new(),
          valid: Vec::new(),
          cols: 0,
          fresh: 0,
          saved: 0
        }
      })
    }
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
  if let Ok(text) = std::env::var("CONTINUUM_PROBE_CLIPBOARD") {
    std::thread::sleep(Duration::from_millis(500));
    client.send_clipboard(continuum_core::clipboard::KIND_TEXT, text.into_bytes());
  }
  if let Ok(spec) = std::env::var("CONTINUUM_PROBE_CLICK") {
    let v: Vec<f32> = spec
      .split(',')
      .filter_map(|p| p.trim().parse().ok())
      .collect();
    if let [x, y, ref rest @ ..] = v[..] {
      std::thread::sleep(Duration::from_millis(500));
      client.send_input(InputEvent::MoveAbs { x, y });
      std::thread::sleep(Duration::from_millis(50));
      for _ in 0..rest.first().map_or(1, |n| *n as u32) {
        for down in [true, false] {
          client.send_input(InputEvent::Button {
            button: continuum_core::input::MouseButton::Left,
            down
          });
          std::thread::sleep(Duration::from_millis(40));
        }
      }
    }
  }
  if let Ok(spec) = std::env::var("CONTINUUM_PROBE_SCROLL") {
    let v: Vec<f32> = spec
      .split(',')
      .filter_map(|p| p.trim().parse().ok())
      .collect();
    if let Some(&dy) = v.first() {
      for _ in 0..v.get(1).map_or(10, |n| *n as u32) {
        client.send_input(InputEvent::Scroll { dx: 0.0, dy, precise: true });
        std::thread::sleep(Duration::from_millis(16));
      }
    }
  }
  if let Ok(text) = std::env::var("CONTINUUM_PROBE_TYPE") {
    std::thread::sleep(Duration::from_millis(300));
    type_text(&client, &text);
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
    if std::env::var_os("CONTINUUM_PROBE_AUDIO").is_some() {
      // Drain the jitter buffer as a speaker would, then report.
      let (mut l, mut r) = (vec![0f32; 48_000], vec![0f32; 48_000]);
      client.read_audio(&mut l, &mut r);
      let peak = l.iter().chain(&r).fold(0f32, |m, v| m.max(v.abs()));
      eprintln!("audio {:?}, peak {peak:.3}", client.audio_stats());
    }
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
    if let Some(h) = client.host_stats() {
      eprintln!(
        "host {}: {:.1} fps | encode {:.2} ms (max {:.2}) | wait {:.2} ms | send max {:.2} ms | \
         FEC {:.1}% | {} keyframes",
        h.encoder,
        h.fps_x10 as f64 / 10.0,
        h.encode_avg_us as f64 / 1e3,
        h.encode_max_us as f64 / 1e3,
        h.wait_avg_us as f64 / 1e3,
        h.send_max_us as f64 / 1e3,
        h.fec_permille as f64 / 10.0,
        h.keyframes
      );
    }
  }
  drop(client);
  Ok(())
}

/// HID usage (page 7) and shift for a printable ASCII character.
fn hid_for(c: char) -> Option<(u16, bool)> {
  Some(match c {
    'a'..='z' => (0x04 + (c as u16 - 'a' as u16), false),
    'A'..='Z' => (0x04 + (c as u16 - 'A' as u16), true),
    '1'..='9' => (0x1e + (c as u16 - '1' as u16), false),
    '0' => (0x27, false),
    ' ' => (0x2c, false),
    '.' => (0x37, false),
    ',' => (0x36, false),
    _ => return None
  })
}

fn type_text(client: &Client, text: &str) {
  use continuum_core::input::hid;
  let key = |usage: u16, down: bool| {
    client.send_input(InputEvent::Key { usage, down });
    std::thread::sleep(Duration::from_millis(15));
  };
  let mut command = false;
  for c in text.chars() {
    if c == '⌘' {
      command = true;
      continue;
    }
    let Some((usage, shift)) = hid_for(c) else {
      continue;
    };
    let modifier = if command {
      Some(hid::LEFT_GUI)
    } else {
      shift.then_some(hid::LEFT_SHIFT)
    };
    if let Some(m) = modifier {
      key(m, true);
    }
    key(usage, true);
    key(usage, false);
    if let Some(m) = modifier {
      key(m, false);
    }
    command = false;
  }
}
