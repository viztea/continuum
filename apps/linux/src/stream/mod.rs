//! One stream: the viewer core's client, its window, decode, presentation,
//! audio and clipboard.
//!
//! Threads: the client's network thread decodes each frame as it completes
//! (like the Mac app) and hands the picture to the render thread, which
//! keeps only the newest. The window thread owns the Wayland connection and
//! forwards input straight to the client.

mod audio;
mod clipboard;
mod decode;
mod gpu;
mod overlay;
mod render;
mod window;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use continuum_core::audio::AudioStats;
use continuum_core::now_us;
use continuum_core::wire::{CursorState, DisplayList, HostStats, StreamConfig};
use continuum_viewer::client::{Client, CursorShape, Frame, Handler, State};
use smithay_client_toolkit::reexports::calloop::channel::Sender;

use self::decode::Decoder;
use self::render::TileOp;
use self::window::WinCmd;
use crate::settings::{self, Settings};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Display {
  pub id: u32,
  pub name: String,
  pub width: u32,
  pub height: u32,
  pub is_virtual: bool
}

/// What a stream tells the app (from any thread).
pub enum Event {
  /// Connected; the host's key fingerprint.
  Connected(String),
  Displays(Vec<Display>, u32),
  /// The connection ended: why, if it wasn't asked for.
  Ended(Option<String>),
  /// An admitted stream lost its host (it stopped answering or closed the
  /// session): worth reconnecting. The message says why.
  Lost(String),
  /// The stream window's full screen, stats and pointer lock.
  View {
    fullscreen: bool,
    stats: bool,
    pointer_locked: bool
  },
  /// Closed by the user (window closed, shortcut).
  Disconnect,
  Quit
}

pub type Events = Arc<dyn Fn(Event) + Send + Sync>;

/// Make the process's Vulkan objects (FFmpeg's shared device among them),
/// once: see `gpu`.
pub fn init_vulkan() {
  gpu::init_early();
}

pub struct Stream {
  client: Arc<Client>,
  shared: Arc<render::Shared>,
  window: window::WindowThread,
  audio: audio::Audio,
  clipboard: clipboard::ClipboardSync,
  /// For reconnecting.
  dial: String,
  title: String,
  events: Events,
  stats: Arc<Stats>
}

impl Stream {
  /// Open the window and connect to `dial` ("host:port"). `title` names
  /// the host in the window title.
  pub fn open(dial: &str, title: &str, events: Events) -> Result<Self> {
    let shared = Arc::new(render::Shared::default());
    let stats = Arc::new(Stats::new());
    let window = window::spawn(
      title.to_string(),
      shared.clone(),
      stats.clone(),
      events.clone()
    )?;
    // Until the host admits us (a handshake can take seconds).
    let _ = window
      .tx
      .send(WinCmd::Notice(Some(format!("Connecting to {title}…"))));
    let clipboard = clipboard::ClipboardSync::start();
    let net = Net::new(&shared, &window, &events, &stats, &clipboard, title, dial);
    let client = match Client::connect(dial, &settings::config_dir(), net) {
      Ok(c) => Arc::new(c),
      Err(e) => {
        let _ = window.tx.send(WinCmd::Close);
        let _ = window.thread.join();
        return Err(e);
      }
    };
    let _ = window.tx.send(WinCmd::Client(client.clone()));
    clipboard.attach(client.clone());
    let audio = audio::Audio::start(client.clone());
    Ok(Self {
      client,
      shared,
      window,
      audio,
      clipboard,
      dial: dial.to_string(),
      title: title.to_string(),
      events,
      stats
    })
  }

  /// Connect again in the same window (after [`Event::Lost`]): a new
  /// client and decoder; the window, presentation and last picture stay.
  pub fn reconnect(&mut self) -> Result<()> {
    let net = Net::new(
      &self.shared,
      &self.window,
      &self.events,
      &self.stats,
      &self.clipboard,
      &self.title,
      &self.dial
    );
    let client = Arc::new(Client::connect(&self.dial, &settings::config_dir(), net)?);
    let _ = self.window.tx.send(WinCmd::Client(client.clone()));
    self.clipboard.attach(client.clone());
    let old_audio = std::mem::replace(&mut self.audio, audio::Audio::start(client.clone()));
    let old = std::mem::replace(&mut self.client, client);
    // Its network thread has ended; joining it (and the audio thread) off
    // the caller's thread anyway.
    std::thread::spawn(move || {
      old_audio.stop();
      drop(old);
    });
    Ok(())
  }

  /// A message over the video (reconnecting), or none.
  pub fn notice(&self, text: Option<String>) {
    let _ = self.window.tx.send(WinCmd::Notice(text));
  }

  /// Connected: apply the audio and clipboard settings.
  pub fn connected(&self) {
    self.apply(&settings::get());
  }

  /// Live settings: mute, clipboard sync, smooth presentation.
  pub fn apply(&self, s: &Settings) {
    self.client.set_audio_enabled(!s.audio_muted);
    self.audio.set_playing(!s.audio_muted);
    self.client.set_clipboard_sync(s.clipboard_sync);
    self.clipboard.set_enabled(s.clipboard_sync);
    self.shared.update(|p| p.smooth = Some(s.smooth_present));
  }

  pub fn toggle_fullscreen(&self) {
    let _ = self.window.tx.send(WinCmd::ToggleFullscreen);
  }

  pub fn toggle_stats(&self) {
    let _ = self.window.tx.send(WinCmd::ToggleStats);
  }

  pub fn toggle_pointer_lock(&self) {
    let _ = self.window.tx.send(WinCmd::TogglePointerLock);
  }

  pub fn select_display(&self, id: u32) {
    self.client.select_display(id);
  }

  pub fn reset_zoom(&self) {
    self.client.reset_zoom();
  }

  /// Close the window and disconnect (blocks briefly; call off the UI
  /// thread).
  pub fn close(self) {
    let _ = self.window.tx.send(WinCmd::Close);
    let _ = self.window.thread.join();
    self.audio.stop();
    self.clipboard.stop();
    // The last reference: joins the network thread.
    drop(self.client);
  }
}

/// The client's callbacks, on its network thread.
struct Net {
  decoder: Option<Decoder>,
  shared: Arc<render::Shared>,
  win: Sender<WinCmd>,
  events: Events,
  stats: Arc<Stats>,
  clipboard: std::sync::mpsc::Sender<clipboard::Msg>,
  tiles: bool,
  last_keyframe_request: u64,
  /// First decode failure of the current run (0 = decoding fine).
  failing_since: u64,
  last_error_log: u64,
  /// The host's name, and the address dialled, for messages.
  name: String,
  dial: String,
  /// The host sent its stream configuration (it admitted us).
  admitted: bool,
  /// The host's key fingerprint, from the handshake.
  fingerprint: String
}

impl Net {
  fn new(
    shared: &Arc<render::Shared>, window: &window::WindowThread, events: &Events,
    stats: &Arc<Stats>, clipboard: &clipboard::ClipboardSync, title: &str, dial: &str
  ) -> Self {
    Net {
      decoder: None,
      shared: shared.clone(),
      win: window.tx.clone(),
      events: events.clone(),
      stats: stats.clone(),
      clipboard: clipboard.sender(),
      tiles: settings::get().lossless_tiles,
      last_keyframe_request: 0,
      failing_since: 0,
      last_error_log: 0,
      name: title.to_string(),
      dial: dial.to_string(),
      admitted: false,
      fingerprint: String::new()
    }
  }

  fn request_keyframe(&mut self, now: u64) {
    if now.saturating_sub(self.last_keyframe_request) > 100_000 {
      self.last_keyframe_request = now;
      let _ = self.win.send(WinCmd::RequestKeyframe);
    }
  }
}

impl Handler for Net {
  fn state(&mut self, state: State, message: &str) {
    match state {
      State::Connecting => {}
      // Connected once the host admits us (its stream configuration).
      State::Connected => self.fingerprint = message.to_string(),
      // A host closes at once on a viewer it hasn't paired: before any
      // stream configuration.
      State::Disconnected if !self.admitted && message.contains("closed") => {
        (self.events)(Event::Ended(Some(format!(
          "{} refused this PC: it isn't paired yet. On {0}, turn on Accept new viewers (Settings \
           → Hosting, or its menu bar or tray item), then connect again.",
          self.name
        ))))
      }
      // The host went away mid-stream (restarted, network blip): the app
      // tries to reconnect.
      State::Disconnected if self.admitted && message.contains("host closed") => {
        (self.events)(Event::Lost(format!("{} closed the connection.", self.name)))
      }
      State::Failed if self.admitted && message.starts_with("host stopped responding") => {
        (self.events)(Event::Lost(friendly(&self.name, &self.dial, message)))
      }
      State::Disconnected => (self.events)(Event::Ended(
        (message != "closed").then(|| format!("Disconnected: {message}"))
      )),
      State::Failed => (self.events)(Event::Ended(Some(friendly(
        &self.name, &self.dial, message
      ))))
    }
  }

  fn stream_config(&mut self, c: StreamConfig) {
    if !self.admitted {
      self.admitted = true;
      // "Connecting…" or "Reconnecting…".
      let _ = self.win.send(WinCmd::Notice(None));
      (self.events)(Event::Connected(self.fingerprint.clone()));
    }
    log::info!("stream {}x{}@{} {:?}", c.width, c.height, c.fps, c.codec);
    let (w, h) = (c.width as u32, c.height as u32);
    let _ = self.win.send(WinCmd::VideoSize(w, h));
    self.shared.update(|p| p.stream_size = Some((w, h)));
  }

  fn displays(&mut self, list: &DisplayList) {
    let displays: Vec<Display> = list
      .displays
      .iter()
      .map(|d| Display {
        id: d.id,
        name: d.name.clone(),
        width: d.width,
        height: d.height,
        is_virtual: d.is_virtual
      })
      .collect();
    let _ = self
      .win
      .send(WinCmd::Displays(displays.clone(), list.active));
    (self.events)(Event::Displays(displays, list.active));
  }

  fn cursor_shape(&mut self, s: &CursorShape) {
    let _ = self.win.send(WinCmd::CursorShape {
      width: s.width as u32,
      height: s.height as u32,
      hot: (s.hot_x as u32, s.hot_y as u32),
      bgra: s.bgra.clone()
    });
  }

  fn cursor_state(&mut self, s: CursorState) {
    let _ = self.win.send(WinCmd::CursorVisible(s.visible));
  }

  fn clipboard(&mut self, kind: u8, data: &[u8]) {
    let _ = self
      .clipboard
      .send(clipboard::Msg::FromHost(kind, data.to_vec()));
  }

  fn wants_tiles(&self) -> bool {
    self.tiles
  }

  fn tile(&mut self, x: u32, y: u32, w: u32, h: u32, bgra: &[u8]) {
    let bgra = bgra.to_vec();
    self
      .shared
      .update(|p| p.tiles.push(TileOp::Set { x, y, w, h, bgra }));
  }

  fn drop_tiles(&mut self, tiles: Option<&[(u8, u8)]>) {
    let list = tiles.map(<[_]>::to_vec).unwrap_or_default();
    self.shared.update(|p| p.tiles.push(TileOp::Drop(list)));
  }

  fn frame(&mut self, f: &Frame<'_>) {
    if self.decoder.as_ref().is_none_or(|d| d.codec() != f.codec) {
      // On the renderer's device when it shares one (it starts with the
      // window, normally before the first frame).
      let device = self.shared.device(std::time::Duration::from_millis(1500));
      match Decoder::new(f.codec, device) {
        Ok(d) => {
          self.stats.set_decoder(d.label());
          self.decoder = Some(d);
        }
        Err(e) => {
          log::error!("{e:#}");
          (self.events)(Event::Ended(Some(format!("Can't decode this stream: {e}"))));
          return;
        }
      }
    }
    let dec = self.decoder.as_mut().unwrap();
    let start = now_us();
    let result = dec.decode(&f.au.to_annexb(), f.keyframe);
    // Another decoder took over, or pictures stopped staying on the GPU.
    if dec.label() != self.stats.decoder() {
      self.stats.set_decoder(dec.label());
    }
    match result {
      Ok(Some(picture)) => {
        self.failing_since = 0;
        let now = now_us();
        let us = now - start;
        self.stats.decoded(us);
        let _ = self.win.send(WinCmd::DecodeTime(us));
        let capture = f.capture_local_us.unwrap_or(0);
        if capture > 0 && now > capture {
          let mut r = self.shared.ready.lock().unwrap();
          r.push(now - capture);
          if r.len() > 240 {
            r.drain(..120);
          }
        }
        self.shared.update(|p| {
          if p.picture.replace((picture, capture, now)).is_some() {
            p.skipped += 1;
          }
        });
      }
      Ok(None) => {}
      Err(e) => {
        let now = now_us();
        self.stats.decode_failed();
        if now.saturating_sub(self.last_error_log) > 2_000_000 {
          self.last_error_log = now;
          log::debug!("frame {}: {e:#}", f.frame_id);
        }
        // Self-healing stream: damage after a loss clears with the next
        // refresh wave, so only escalate to a keyframe if decoding stays
        // broken for a while (or can't start at all).
        if f.refresh && dec.primed() {
          if self.failing_since == 0 {
            self.failing_since = now;
          }
          if now - self.failing_since < 500_000 {
            return;
          }
        }
        self.request_keyframe(now);
      }
    }
  }
}

/// The port `dial` names ("host:port", "[v6]:port"), else the default.
fn port_of(dial: &str) -> u16 {
  let dial = dial.trim();
  let port = match dial.rsplit_once(':') {
    // A bare IPv6 address has colons but no port.
    Some((host, port)) if !host.contains(':') || host.ends_with(']') => port.parse().ok(),
    _ => None
  };
  port.unwrap_or(9870)
}

/// The viewer core's failures, in words for the home window. `dial`: the
/// address connected to.
pub fn friendly(name: &str, dial: &str, message: &str) -> String {
  if message.starts_with("no response from host") {
    format!(
      "{name} didn't answer. Check that hosting is on there, and that this PC can reach it (UDP \
       port {}).",
      port_of(dial)
    )
  } else if message.starts_with("host stopped responding") {
    format!("The connection to {name} was lost.")
  } else if message.contains("did not resolve") || message.starts_with("resolving") {
    format!("Couldn't find {name} on the network.")
  } else if message.starts_with("host key for") {
    format!(
      "{name}'s key has changed since this PC last connected, so the connection was stopped. If \
       {name} was reinstalled, remove its line from ~/.config/continuum/known_hosts. Details: \
       {message}"
    )
  } else {
    message.to_string()
  }
}

/// Stats for the overlay (Ctrl+Alt+Shift+S) and `CONTINUUM_LOG_STATS`.
pub struct Stats {
  pub log: bool,
  frames: AtomicU64,
  decode_sum: AtomicU64,
  decode_errors: AtomicU64,
  inner: Mutex<StatsInner>
}

#[derive(Default)]
struct StatsInner {
  decoder: &'static str,
  snapshot: Option<Snapshot>,
  /// Bumped with each new snapshot.
  generation: u64,
  /// Latency (ms) a second, oldest first.
  history: std::collections::VecDeque<f32>,
  last_at: u64,
  last_lost: u32
}

/// Seconds of latency history the overlay graphs.
const HISTORY: usize = 60;

/// A second of stats: what the overlay shows, and (as text) what
/// `CONTINUUM_LOG_STATS` logs.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
  pub fps: f32,
  pub mbps: f32,
  /// The host's adaptive bitrate target (Mbps), when it reports one.
  pub target_mbps: Option<f32>,
  pub rtt_ms: f32,
  /// Host capture → frame complete here (average): the host's encode and
  /// send, and the network.
  pub received_ms: f32,
  pub decoder: &'static str,
  /// The decode call (ms); with Vulkan Video only queueing the work.
  pub decode_ms: f32,
  /// Capture → presented: average and p95, when frames were presented.
  pub presented_ms: Option<(f32, f32)>,
  /// Capture → on screen (average), from presentation feedback.
  pub shown_ms: Option<f32>,
  /// Decoded → on screen: average and p95.
  pub decoded_shown_ms: Option<(f32, f32)>,
  pub lost_per_s: f32,
  pub lost_total: u32,
  /// Frames the client skipped (total), pictures replaced before they were
  /// drawn, frames that failed to decode (this second).
  pub skipped: u32,
  pub replaced: u32,
  pub decode_errors: u32,
  pub host: Option<HostStats>,
  pub audio: Option<AudioStats>,
  /// Latency to the screen (or to presenting, without feedback), a value
  /// a second, oldest first.
  pub history: Vec<f32>
}

impl Snapshot {
  /// The latency the headline and the graph show: to the screen, else to
  /// presenting.
  pub fn latency_ms(&self) -> Option<f32> {
    self.shown_ms.or(self.presented_ms.map(|p| p.0))
  }

  /// Where the time went, capture to screen: (stage, ms), in order. The
  /// host's part comes from its reports; without them it's in the network
  /// stage.
  pub fn stages(&self) -> Vec<(Stage, f32)> {
    let mut out = Vec::new();
    match self.host.as_ref().filter(|h| h.fps_x10 > 0) {
      Some(h) => {
        let wait = h.wait_avg_us as f32 / 1000.0;
        let encode = h.encode_avg_us as f32 / 1000.0;
        out.push((Stage::HostWait, wait));
        out.push((Stage::Encode, encode));
        out.push((Stage::Network, (self.received_ms - wait - encode).max(0.0)));
      }
      None => out.push((Stage::HostAndNetwork, self.received_ms))
    }
    if let Some((presented, _)) = self.presented_ms {
      out.push((Stage::DecodeRender, (presented - self.received_ms).max(0.0)));
      if let Some(shown) = self.shown_ms {
        out.push((Stage::Display, (shown - presented).max(0.0)));
      }
    }
    out
  }

  /// The stats as lines of text.
  pub fn lines(&self) -> Vec<String> {
    let target = self
      .target_mbps
      .map_or(String::new(), |t| format!(" (target {t:.1})"));
    // Vulkan Video decodes on the GPU after the call returns: its time is
    // in capture→present, not here.
    let decode = if self.decoder.starts_with("Vulkan") {
      format!(
        "decode queued in {:.1} ms ({})",
        self.decode_ms, self.decoder
      )
    } else {
      format!("decode {:.1} ms ({})", self.decode_ms, self.decoder)
    };
    let present = self.presented_ms.map_or("–".to_string(), |(a, p)| {
      format!("{a:.1} ms (p95 {p:.1})")
    });
    let mut lines = vec![
      format!(
        "{:.0} fps   {:.1} Mbps{target}   rtt {:.1} ms",
        self.fps, self.mbps, self.rtt_ms
      ),
      format!("net {:.1} ms   {decode}", self.received_ms),
      format!("capture→present {present}"),
    ];
    if let Some((d, p)) = self.decoded_shown_ms {
      let capture = self
        .shown_ms
        .map_or(String::new(), |c| format!("capture→shown {c:.1} ms   "));
      lines.push(format!("{capture}decoded→shown {d:.1} ms (p95 {p:.1})"));
    }
    lines.push(format!(
      "lost {:.0}/s   skipped {}   decode errors {}   replaced {}",
      self.lost_per_s, self.skipped, self.decode_errors, self.replaced
    ));
    if let Some(h) = &self.host {
      let ms = |us: u32| us as f64 / 1000.0;
      lines.insert(
        1,
        if h.fps_x10 == 0 {
          format!("host {}   idle", h.encoder)
        } else {
          format!(
            "host {}   {:.0} fps   encode {:.1} ms (max {:.1})   wait {:.1} ms   send {:.1} ms",
            h.encoder,
            h.fps_x10 as f64 / 10.0,
            ms(h.encode_avg_us),
            ms(h.encode_max_us),
            ms(h.wait_avg_us),
            ms(h.send_max_us)
          )
        }
      );
    }
    if let Some(a) = &self.audio {
      lines.push(format!(
        "audio {:.0} ms (target {:.0})   concealed {}   recovered {}   underruns {}",
        a.buffered_ms, a.target_ms, a.concealed, a.recovered, a.underruns
      ));
    }
    lines
  }
}

/// A stage of a frame's way from capture to the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
  /// Captured, waiting for its turn to be encoded.
  HostWait,
  Encode,
  /// Sending and the network (and the host's part, when it doesn't report).
  Network,
  HostAndNetwork,
  /// Decoding, then drawing and presenting.
  DecodeRender,
  /// Presented, waiting for the compositor and the display.
  Display
}

impl Stage {
  pub fn label(self) -> &'static str {
    match self {
      Stage::HostWait => "Host wait",
      Stage::Encode => "Encode",
      Stage::Network => "Network",
      Stage::HostAndNetwork => "Host and network",
      Stage::DecodeRender => "Decode and draw",
      Stage::Display => "Display"
    }
  }
}

impl Stats {
  fn new() -> Self {
    Self {
      log: std::env::var_os("CONTINUUM_LOG_STATS").is_some(),
      frames: AtomicU64::new(0),
      decode_sum: AtomicU64::new(0),
      decode_errors: AtomicU64::new(0),
      inner: Mutex::default()
    }
  }

  fn set_decoder(&self, name: &'static str) {
    self.inner.lock().unwrap().decoder = name;
  }

  fn decoder(&self) -> &'static str {
    self.inner.lock().unwrap().decoder
  }

  fn decoded(&self, us: u64) {
    self.frames.fetch_add(1, Ordering::Relaxed);
    self.decode_sum.fetch_add(us, Ordering::Relaxed);
  }

  fn decode_failed(&self) {
    self.decode_errors.fetch_add(1, Ordering::Relaxed);
  }

  /// The overlay's text: a few lines.
  /// The latest second's stats, and a number that changes with each.
  pub fn snapshot(&self) -> (Option<Snapshot>, u64) {
    let inner = self.inner.lock().unwrap();
    (inner.snapshot.clone(), inner.generation)
  }

  /// Recompute the line once a second.
  pub fn tick(&self, client: Option<&Client>, shared: &render::Shared) {
    let now = now_us();
    let mut inner = self.inner.lock().unwrap();
    if now.saturating_sub(inner.last_at) < 1_000_000 {
      return;
    }
    let secs = if inner.last_at > 0 {
      (now - inner.last_at) as f64 / 1e6
    } else {
      1.0
    };
    inner.last_at = now;
    let Some(c) = client else { return };
    let s = c.stats();
    let frames = self.frames.swap(0, Ordering::Relaxed).max(1);
    let decode_ms = self.decode_sum.swap(0, Ordering::Relaxed) as f64 / frames as f64 / 1000.0;
    let errors = self.decode_errors.swap(0, Ordering::Relaxed);
    let ms = |us: u64| us as f32 / 1000.0;
    let mut lat = std::mem::take(&mut *shared.latencies.lock().unwrap());
    lat.sort_unstable();
    let presented_ms = (!lat.is_empty()).then(|| {
      (
        ms(lat.iter().sum::<u64>() / lat.len() as u64),
        ms(lat[lat.len() * 95 / 100])
      )
    });
    // On screen, from the compositor's presentation feedback: (capture →
    // shown, decoded → shown) per frame.
    let mut v = std::mem::take(&mut *shared.shown.lock().unwrap());
    let (shown_ms, decoded_shown_ms) = if v.is_empty() {
      (None, None)
    } else {
      let capture: Vec<u64> = v.iter().map(|x| x.0).filter(|&c| c > 0).collect();
      v.sort_unstable_by_key(|x| x.1);
      let decoded = v.iter().map(|x| x.1).sum::<u64>() / v.len() as u64;
      (
        (!capture.is_empty()).then(|| ms(capture.iter().sum::<u64>() / capture.len() as u64)),
        Some((ms(decoded), ms(v[v.len() * 95 / 100].1)))
      )
    };
    let lost = s.frames_lost.wrapping_sub(inner.last_lost) as f64 / secs;
    inner.last_lost = s.frames_lost;
    let replaced = std::mem::take(&mut shared.pending.lock().unwrap().skipped);
    let target = c.target_bitrate();
    let mut snap = Snapshot {
      fps: s.fps,
      mbps: s.mbps,
      target_mbps: (target > 0).then_some(target as f32 / 1e6),
      rtt_ms: s.rtt_us as f32 / 1000.0,
      received_ms: s.network_latency_us as f32 / 1000.0,
      decoder: inner.decoder,
      decode_ms: decode_ms as f32,
      presented_ms,
      shown_ms,
      decoded_shown_ms,
      lost_per_s: lost as f32,
      lost_total: s.frames_lost,
      skipped: s.frames_skipped,
      replaced: replaced as u32,
      decode_errors: errors as u32,
      host: c.host_stats(),
      audio: c.audio_stats(),
      history: Vec::new()
    };
    // Not the first two seconds: connecting (the host starting its encoder,
    // the first keyframe) would dwarf the rest of the graph.
    if let Some(l) = snap.latency_ms().filter(|_| inner.generation >= 2) {
      inner.history.push_back(l);
      while inner.history.len() > HISTORY {
        inner.history.pop_front();
      }
    }
    snap.history = inner.history.iter().copied().collect();
    if self.log {
      log::info!("stats: {}", snap.lines().join(" | "));
    }
    inner.snapshot = Some(snap);
    inner.generation += 1;
  }
}

#[cfg(test)]
mod tests {
  #[test]
  fn ports_in_messages() {
    assert_eq!(super::port_of("127.0.0.1:9"), 9);
    assert_eq!(super::port_of("desk-pc"), 9870);
    assert_eq!(super::port_of("[fe80::1]:9871"), 9871);
    assert_eq!(super::port_of("fe80::1"), 9870);
  }

  #[test]
  fn stages_add_up_to_the_screen() {
    use super::{HostStats, Snapshot, Stage};
    let mut snap = Snapshot {
      received_ms: 8.0,
      presented_ms: Some((9.0, 11.0)),
      shown_ms: Some(20.0),
      host: Some(HostStats {
        fps_x10: 600,
        wait_avg_us: 3_500,
        encode_avg_us: 3_500,
        ..HostStats::default()
      }),
      ..Snapshot::default()
    };
    let stages = snap.stages();
    let total: f32 = stages.iter().map(|s| s.1).sum();
    assert!((total - 20.0).abs() < 1e-4);
    assert_eq!(stages[2], (Stage::Network, 1.0));
    // Without the host's reports its part is in the network stage.
    snap.host = None;
    assert_eq!(snap.stages()[0], (Stage::HostAndNetwork, 8.0));
    // Averages over different frames can disagree: no negative stages.
    snap.presented_ms = Some((7.0, 9.0));
    assert!(snap.stages().iter().all(|s| s.1 >= 0.0));
  }
}
