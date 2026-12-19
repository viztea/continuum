//! Threads:
//! - **video** (caller's thread): take latest frame → encode → FEC → seal →
//!   queue for sending
//! - **video-send**: paces and sends queued video and lossless tiles
//! - **tiles**: reads, compresses and paces lossless tile passes (the video
//!   thread only picks which tiles)
//! - **net**: handshakes, control messages, acks/pings, peer timeout
//! - **input**: injects viewer input through the platform sink

use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use continuum_core::abr::{RateController, Report, Sensitivity};
use continuum_core::clipboard::{self, ClipboardAssembler};
use continuum_core::crypto::{Identity, Responder, fingerprint};
use continuum_core::fec::{FecConfig, Fragmenter};
use continuum_core::input::InputEvent;
use continuum_core::session::{Incoming, Session};
use continuum_core::wire::{
  AudioPacket, CURSOR_CHUNK, Control, CursorShapeChunk, CursorState, DisplayList, DisplayTiming,
  FrameRegions, HostStats, RegionKind, StreamConfig, frame_flags, kind, shard_bytes_for, tiles
};
use continuum_core::{net, now_us};

use crate::capture::audio::EncodedAudio;
use crate::capture::clipboard::Content;
use crate::capture::cursor::{CursorFeed, CursorPos};
use crate::capture::{
  Damage, DisplayRegistry, Frame, FrameSlot, Source, StreamHooks, VIRTUAL_DISPLAY_ID,
  VirtualDisplay, add_damage
};
use crate::detect::ChangeDetector;
use crate::encode::{
  EncodedPart, EncoderConfig, MASK_CELL, QpHint, RegionMask, VideoEncoder, open_encoder
};
use crate::input::{InputSink, SinkCmd};
use crate::tiles::{Lossless, Pass, TileBackoff, TileGens};
use crate::trust::TrustStore;

pub struct ServerConfig {
  pub bind: SocketAddr,
  pub max_datagram: usize,
  pub parity_ratio: f32,
  pub pace_bps: u64,
  /// Keep encoding the last frame this long after the screen stops changing.
  pub idle_tail: Duration,
  /// Adaptive bitrate (None: fixed at the configured bitrate).
  pub abr: Option<Sensitivity>,
  /// QP offsets per frame: (blocks that changed, blocks that didn't).
  pub damage_qp: Option<(i8, i8)>,
  /// Sharpen what changed once the screen settles.
  pub refine: Option<Refine>,
  /// Lossless tiles for viewers that ask for them.
  pub lossless: Option<LosslessConfig>,
  /// Compare frames on the GPU to find what changed (where a backend
  /// exists: CUDA frames on Linux), rather than trusting damage.
  pub gpu_detect: bool
}

/// Once nothing has changed for `after`, send exact pixels for what changed
/// since the last pass, at `rate_factor` × the video bitrate.
#[derive(Clone, Copy, Debug)]
pub struct LosslessConfig {
  pub after: Duration,
  pub rate_factor: f32,
  /// Damage covering more of the frame than this is checked against the
  /// pixels before it drops tiles (a copy of the frame off the GPU on the
  /// encode thread). Above 1: never (only unknown damage is).
  pub diff_coverage: f32,
  /// Move tiles with scrolled content (viewers that can) instead of
  /// dropping them.
  pub moves: bool
}

/// Static refinement: once nothing has changed for `after`, re-encode the
/// last frame `frames` times with `delta` on everything that changed since
/// the last refinement, at `boost` × the bitrate.
#[derive(Clone, Copy, Debug)]
pub struct Refine {
  pub after: Duration,
  pub frames: u32,
  pub delta: i8,
  pub boost: f32
}

/// Frame timing: slack kept before the viewer's refresh (decode and network
/// jitter beyond the reported percentile).
const TIMING_MARGIN_US: u64 = 2_000;

/// Frame timing: a new frame captured at `capture_us` can wait for the next
/// one (`source_us` later) when that one still makes the same refresh on the
/// viewer.
fn next_makes_same_refresh(t: &DisplayTiming, capture_us: u64, source_us: u64) -> bool {
  let period = t.period_us as i64;
  let ready = t.ready_us as i64 + TIMING_MARGIN_US as i64;
  // Index of the first refresh at or after `x`.
  let refresh = |x: i64| (x - t.vsync_us as i64 + period - 1).div_euclid(period);
  let c = capture_us as i64;
  refresh(c + ready) == refresh(c + source_us as i64 + ready)
}

/// No refinement for this long after adaptive bitrate cuts (congestion).
const REFINE_AFTER_CUT: Duration = Duration::from_secs(2);
/// QP offset for video under lossless tiles the viewer draws, on frames
/// that re-encode still regions (recovery frames, refresh waves): hidden
/// there, and those frames are the big ones.
const UNDER_TILES_QP: i8 = 10;
/// QP offset over tiles a frame drops: the parts of a 64 px tile that
/// didn't change show the video again, often coarse.
const DROPPED_TILES_QP: i8 = -6;

const PEER_TIMEOUT_US: u64 = 5_000_000;
const SOCKET_BUFFER: usize = 8 << 20;

struct Peer {
  addr: SocketAddr,
  session: Session,
  /// Cursor shape serial this viewer has been sent (0 = none yet).
  cursor_shape_sent: u32,
  cursor_pos_sent: Option<CursorPos>,
  cursor_pos_us: u64,
  /// (registry generation, active display) of the last list sent.
  displays_sent: Option<(u64, u32)>,
  /// The viewer has reported its size at least once.
  sized: bool,
  /// The viewer wants host audio (not muted).
  audio_enabled: bool,
  /// Clipboard sync on for this viewer.
  clipboard_enabled: bool,
  clipboard_in: ClipboardAssembler,
  clipboard_serial: u32,
  /// When the bitrate target was last sent (0: send now).
  target_sent_us: u64,
  /// When the host's stats were last sent.
  stats_sent_us: u64,
  /// (time, `Shared::sent_bytes`) at the previous feedback report.
  sent_mark: Option<(u64, u64)>,
  /// The viewer draws lossless tiles, and can move them.
  lossless: bool,
  moves: bool,
  /// Tiles' own loss (the viewer's tile chunk count), and (time, tile
  /// datagrams sent) at the previous report.
  tile_backoff: TileBackoff,
  tile_mark: Option<(u64, u64)>,
  /// The viewer's debug overlay wants each frame's regions.
  debug_regions: bool
}

impl Peer {
  fn new(addr: SocketAddr, session: Session) -> Self {
    Self {
      addr,
      session,
      cursor_shape_sent: 0,
      cursor_pos_sent: None,
      cursor_pos_us: 0,
      displays_sent: None,
      sized: false,
      audio_enabled: true,
      clipboard_enabled: true,
      clipboard_in: ClipboardAssembler::default(),
      clipboard_serial: 0,
      target_sent_us: 0,
      stats_sent_us: 0,
      sent_mark: None,
      lossless: false,
      moves: false,
      tile_backoff: TileBackoff::default(),
      tile_mark: None,
      debug_regions: false
    }
  }

  /// Forward cursor changes: a new shape as reliable chunks, position and
  /// visibility (cheap, unreliable) on change and every 500 ms regardless.
  fn sync_cursor(&mut self, feed: &CursorFeed, now: u64, out: &mut Vec<Vec<u8>>) {
    let (shape, pos) = feed.snapshot();
    if let Some(shape) = shape &&
      shape.serial != self.cursor_shape_sent
    {
      for (i, chunk) in shape.bgra.chunks(CURSOR_CHUNK).enumerate() {
        let c = Control::CursorShape(CursorShapeChunk {
          serial: shape.serial,
          width: shape.width,
          height: shape.height,
          hot_x: shape.hot_x,
          hot_y: shape.hot_y,
          offset: (i * CURSOR_CHUNK) as u32,
          data: chunk.to_vec()
        });
        let mut dg = Vec::new();
        if self.session.send_control(c, true, now, &mut dg).is_ok() {
          out.push(dg);
        }
      }
      self.cursor_shape_sent = shape.serial;
    }
    let changed = self.cursor_pos_sent != Some(pos);
    let since = now.saturating_sub(self.cursor_pos_us);
    if (changed && since >= 16_000) || since >= 500_000 {
      let state = CursorState {
        serial: self.cursor_shape_sent,
        visible: pos.visible,
        x: pos.x,
        y: pos.y
      };
      let mut dg = Vec::new();
      if self
        .session
        .send_control(Control::CursorState(state), false, now, &mut dg)
        .is_ok()
      {
        out.push(dg);
      }
      self.cursor_pos_sent = Some(pos);
      self.cursor_pos_us = now;
    }
  }
}

#[derive(Default)]
struct Shared {
  peer: Mutex<Option<Peer>>,
  keyframe: AtomicBool,
  /// Viewer lost a frame of a self-healing stream: send a full refresh wave.
  refresh: AtomicBool,
  /// RFI stream: oldest frame the viewer lost since the last encode.
  invalidate: Mutex<Option<u32>>,
  config: Mutex<Option<StreamConfig>>,
  /// Adaptive bitrate: controller (per viewer), its current target, and the
  /// FEC parity ratio it asks for (f32 bits).
  abr: Mutex<Option<RateController>>,
  target_bps: AtomicU64,
  fec_ratio: AtomicU32,
  /// The latest report of the host's side for the viewer's stats, and
  /// when it was made (see `StatsReport`).
  host_stats: Mutex<Option<(HostStats, Instant)>>,
  /// Encoded video bytes sent so far (adaptive bitrate's actual rate).
  sent_bytes: AtomicU64,
  /// Configured bitrate: the adaptive bitrate's ceiling.
  max_bps: AtomicU64,
  /// Adaptive bitrate mode (None: off).
  abr_mode: Mutex<Option<Sensitivity>>,
  /// The viewer's display refresh (frame timing) and when it was reported.
  display_timing: Mutex<Option<(DisplayTiming, Instant)>>,
  /// The viewer's display refresh rate (Hz, 0 = unknown): frames beyond it
  /// can't be shown, so encoding and rate control stop there.
  viewer_hz: AtomicU32,
  /// Adaptive bitrate ignores delay until this time (`now_us`): just after
  /// a viewer connects or the encoder reopens, frames captured during the
  /// setup arrive late (46–408 ms measured), which isn't congestion but
  /// cut the bitrate to 2 Mbps, and it climbs back slowly.
  abr_settle_until_us: AtomicU64,
  /// The viewer asked for the whole screen in lossless tiles, now.
  sharpen: AtomicBool,
  /// Bitrate the encoder runs at: tiles are paced at a multiple of it.
  video_bps: AtomicU64,
  /// Share of the tile rate in use (f32 bits; `TileBackoff`).
  tile_scale: AtomicU32,
  /// Tile datagrams sent so far (counted as they leave).
  tiles_sent: Arc<AtomicU64>
}

/// Delay reports ignored after a viewer connects / the encoder reopens.
const ABR_SETTLE_CONNECT_US: u64 = 3_000_000;
const ABR_SETTLE_ENCODER_US: u64 = 1_500_000;

impl Shared {
  fn peer_addr(&self) -> Option<SocketAddr> {
    self.peer.lock().unwrap().as_ref().map(|p| p.addr)
  }
}

pub fn run(
  cfg: ServerConfig, enc_cfg: EncoderConfig, identity: Arc<Identity>, trust: TrustStore,
  mut source: Source, mut sink: Box<dyn InputSink>
) -> Result<()> {
  let socket = Arc::new(net::bind_udp(cfg.bind, SOCKET_BUFFER).context("binding UDP socket")?);
  log::info!(
    "listening on {} ({})",
    socket.local_addr()?,
    source.description
  );
  let shared = Arc::new(Shared::default());
  shared.max_bps.store(enc_cfg.bitrate, Ordering::Relaxed);
  *shared.abr_mode.lock().unwrap() = cfg.abr;
  shared.target_bps.store(enc_cfg.bitrate, Ordering::Relaxed);
  shared.video_bps.store(enc_cfg.bitrate, Ordering::Relaxed);
  shared.tile_scale.store(1f32.to_bits(), Ordering::Relaxed);
  shared
    .fec_ratio
    .store(cfg.parity_ratio.to_bits(), Ordering::Relaxed);

  let (input_tx, input_rx) = mpsc::channel::<SinkCmd>();
  std::thread::Builder::new()
    .name("input".into())
    .spawn(move || {
      let _rt = continuum_core::sched::promote("input");
      for cmd in input_rx {
        match cmd {
          SinkCmd::Input(ev) => sink.handle(ev),
          SinkCmd::ResetZoom => sink.reset_zoom()
        }
      }
    })?;

  let audio_active = source.audio.as_ref().map(|a| a.active.clone());
  let clipboard_remote = source.clipboard.as_ref().map(|c| c.remote.clone());
  if let Some(clip) = source.clipboard.take() {
    let socket = socket.clone();
    let shared = shared.clone();
    std::thread::Builder::new()
      .name("clipboard-send".into())
      .spawn(move || clipboard_loop(&socket, &shared, clip.local))?;
  }
  if let Some(audio) = source.audio.take() {
    let socket = socket.clone();
    let shared = shared.clone();
    std::thread::Builder::new()
      .name("audio-send".into())
      .spawn(move || audio_loop(&socket, &shared, audio.frames))?;
  }

  {
    let socket = socket.clone();
    let shared = shared.clone();
    let displays = Displays {
      list: source.displays.clone(),
      slot: source.slot.clone(),
      cursor: source.cursor.clone(),
      virt: source.virtual_display.clone(),
      audio_active,
      clipboard_remote,
      hooks: source.hooks.clone(),
      hooks_told: Mutex::new(None)
    };
    std::thread::Builder::new()
      .name("net".into())
      .spawn(move || {
        let _rt = continuum_core::sched::promote("network");
        net_loop(&socket, &shared, &identity, trust, &input_tx, &displays)
      })?;
  }

  video_loop(&cfg, &enc_cfg, &socket, &shared, &source)
}

// ---------------------------------------------------------------- tile sender

/// A finished pass: its tiles that never went out.
struct PassDone {
  gens: Arc<TileGens>,
  unsent: Vec<(u32, u32)>
}

/// The tiles thread: reads a pass's pixels (off the GPU, on Linux),
/// compresses its tiles and queues them, paced at a multiple of the video
/// bitrate. The video thread only picks the tiles, so a pass never holds up
/// a frame.
struct TileSender {
  jobs: Option<mpsc::Sender<(Pass, SocketAddr)>>,
  done: mpsc::Receiver<PassDone>,
  thread: Option<std::thread::JoinHandle<()>>,
  /// A pass is in progress (one at a time).
  busy: bool
}

impl TileSender {
  fn start(out: Arc<SendQueue>, shared: Arc<Shared>, rate_factor: f32, loud: bool) -> Result<Self> {
    let (jobs, rx) = mpsc::channel::<(Pass, SocketAddr)>();
    let (done_tx, done) = mpsc::channel();
    let thread = std::thread::Builder::new()
      .name("tiles".into())
      .spawn(move || {
        let mut spare = Vec::new();
        for (pass, addr) in rx {
          let done = tile_pass(pass, addr, &out, &shared, rate_factor, loud, &mut spare);
          if done_tx.send(done).is_err() {
            break;
          }
        }
      })?;
    Ok(Self {
      jobs: Some(jobs),
      done,
      thread: Some(thread),
      busy: false
    })
  }

  fn send(&mut self, pass: Pass, to: SocketAddr) {
    if let Some(j) = &self.jobs &&
      j.send((pass, to)).is_ok()
    {
      self.busy = true;
    }
  }

  /// The pass that finished, if one did.
  fn finished(&mut self) -> Option<PassDone> {
    let d = self.done.try_recv().ok()?;
    self.busy = false;
    Some(d)
  }
}

impl Drop for TileSender {
  fn drop(&mut self) {
    self.jobs = None;
    if let Some(t) = self.thread.take() {
      let _ = t.join();
    }
  }
}

/// Send one pass's tiles to `addr`; stops early if the viewer changes.
fn tile_pass(
  mut pass: Pass, addr: SocketAddr, out: &SendQueue, shared: &Shared, rate_factor: f32, loud: bool,
  spare: &mut Vec<u8>
) -> PassDone {
  let start = Instant::now();
  let mut done = PassDone { gens: pass.gens.clone(), unsent: Vec::new() };
  let px = match pass.load(spare) {
    Ok(px) => px,
    Err(e) => {
      log::warn!("lossless tiles: {e:#}");
      done.unsent = std::mem::take(&mut pass.tiles);
      return done;
    }
  };
  // Paced at a multiple of the video bitrate (more for a screenshot), less
  // while tiles get lost; at most 256 KiB at once.
  let factor = if pass.sharpen {
    rate_factor.max(8.0)
  } else {
    rate_factor
  } as f64;
  let mut budget = 0f64;
  let mut clock = start;
  let (mut tiles, mut bytes) = (0usize, 0usize);
  let mut raw = Vec::new();
  let mut chunks = Vec::new();
  let mut datagrams: Vec<Vec<u8>> = Vec::new();
  let mut pool: Vec<Vec<u8>> = Vec::new();
  let mut next = 0;
  while next < pass.tiles.len() {
    let (i, g) = pass.tiles[next];
    if !pass.current(i, g) {
      next += 1; // changed since: the viewer drops it anyway
      continue;
    }
    let now = Instant::now();
    let scale = f32::from_bits(shared.tile_scale.load(Ordering::Relaxed)).clamp(0.0, 1.0) as f64;
    let rate = shared.video_bps.load(Ordering::Relaxed) as f64 * factor * scale / 8.0;
    budget = (budget + rate * now.duration_since(clock).as_secs_f64()).min(256.0 * 1024.0);
    clock = now;
    if budget <= 0.0 || !out.has_room(Lane::Tiles) {
      std::thread::sleep(Duration::from_millis(1));
      continue;
    }
    chunks.clear();
    match pass.compress(&px, i, &mut raw, |c| chunks.push(c)) {
      Ok(n) => bytes += n,
      Err(e) => {
        log::warn!("lossless tiles: {e:#}");
        break;
      }
    }
    {
      let mut guard = shared.peer.lock().unwrap();
      let Some(peer) = guard.as_mut().filter(|p| p.addr == addr && p.lossless) else {
        break; // another viewer, or none
      };
      for c in chunks.drain(..) {
        let mut dg = pool.pop().unwrap_or_default();
        if peer
          .session
          .send_control(Control::Tile(c), false, now_us(), &mut dg)
          .is_ok()
        {
          datagrams.push(dg);
        }
      }
    }
    next += 1;
    tiles += 1;
    budget -= datagrams.iter().map(|d| d.len() as f64).sum::<f64>();
    out.push(Lane::Tiles, addr, false, &mut datagrams, &mut pool);
    // Buffers come back from every lane: keep only a tile pass's worth.
    pool.truncate(256);
  }
  done.unsent = pass.tiles.split_off(next);
  log::log!(
    if loud {
      log::Level::Info
    } else {
      log::Level::Debug
    },
    "lossless: {tiles} tiles, {} KiB in {:.0} ms{}",
    bytes / 1024,
    start.elapsed().as_secs_f64() * 1000.0,
    if done.unsent.is_empty() {
      String::new()
    } else {
      format!(" ({} not sent)", done.unsent.len())
    }
  );
  drop(pass);
  if let Ok(v) = Arc::try_unwrap(px.data) {
    *spare = v;
  }
  done
}

// ---------------------------------------------------------------- net thread

fn send(socket: &UdpSocket, dg: &[u8], to: SocketAddr) {
  if let Err(e) = socket.send_to(dg, to) {
    log::debug!("send_to {to}: {e}");
  }
}

/// What the viewer can pick from, and the switch that picks it.
struct Displays {
  list: DisplayRegistry,
  slot: FrameSlot,
  cursor: Option<CursorFeed>,
  virt: Option<Arc<dyn VirtualDisplay>>,
  /// Host audio capture switch: on while a viewer wants audio.
  audio_active: Option<Arc<AtomicBool>>,
  /// Puts viewer clipboard text on the host clipboard.
  clipboard_remote: Option<mpsc::Sender<Content>>,
  hooks: Option<Arc<dyn StreamHooks>>,
  /// What's streamed, as last told to the slot and `hooks` (outer None:
  /// never told).
  hooks_told: Mutex<Option<Option<u32>>>
}

impl Displays {
  /// Send the display list if it (or the active display) changed since the
  /// viewer last saw it.
  fn sync(&self, peer: &mut Peer, now: u64, out: &mut Vec<Vec<u8>>) {
    let (displays, generation) = self.list.snapshot();
    let active = self.slot.active();
    if peer.displays_sent == Some((generation, active)) {
      return;
    }
    let mut dg = Vec::new();
    let c = Control::DisplayList(DisplayList { active, displays });
    if peer.session.send_control(c, true, now, &mut dg).is_ok() {
      out.push(dg);
      peer.displays_sent = Some((generation, active));
    }
  }

  fn viewer_left(&self) {
    if let Some(v) = &self.virt {
      v.viewer_left();
    }
  }
}

fn net_loop(
  socket: &UdpSocket, shared: &Shared, identity: &Identity, mut trust: TrustStore,
  input: &mpsc::Sender<SinkCmd>, displays: &Displays
) {
  socket.set_read_timeout(Some(Duration::from_millis(5))).ok();
  let mut pending: HashMap<SocketAddr, Responder> = HashMap::new();
  let mut buf = vec![0u8; 65536];
  let mut plain = Vec::with_capacity(2048);
  let mut out: Vec<Vec<u8>> = Vec::new();

  loop {
    let received = socket.recv_from(&mut buf);
    let now = now_us();
    match received {
      Ok((n, from)) => {
        let dg = &buf[..n];
        match dg.first() {
          Some(&kind::HS_INIT) => match Responder::accept(identity, dg) {
            Ok((resp, reply)) => {
              if pending.len() > 32 {
                pending.clear();
              }
              pending.insert(from, resp);
              send(socket, &reply, from);
            }
            Err(e) => log::debug!("bad handshake init from {from}: {e}")
          },
          Some(&kind::HS_FINAL) => {
            let Some(resp) = pending.remove(&from) else {
              continue;
            };
            let transport = match resp.finish(dg) {
              Ok(t) => t,
              Err(e) => {
                log::warn!("handshake with {from} failed: {e}");
                continue;
              }
            };
            let mut session = Session::new(transport, now);
            let key = *session.remote_static();
            let mut dg = Vec::new();
            if !trust.admit(&key) {
              for _ in 0..3 {
                if session
                  .send_control(Control::Disconnect, false, now, &mut dg)
                  .is_ok()
                {
                  send(socket, &dg, from);
                }
              }
              continue;
            }
            if let Some(cfg) = *shared.config.lock().unwrap() &&
              session
                .send_control(Control::StreamConfig(cfg), true, now, &mut dg)
                .is_ok()
            {
              send(socket, &dg, from);
            }
            let old = shared
              .peer
              .lock()
              .unwrap()
              .replace(Peer::new(from, session));
            if let Some(old) = old {
              log::info!("viewer {} replaced by {from}", old.addr);
              displays.viewer_left();
            }
            let _ = input.send(SinkCmd::Input(InputEvent::ReleaseAll));
            shared.keyframe.store(true, Ordering::Relaxed);
            *shared.display_timing.lock().unwrap() = None;
            shared.viewer_hz.store(0, Ordering::Relaxed);
            shared
              .abr_settle_until_us
              .store(now_us() + ABR_SETTLE_CONNECT_US, Ordering::Relaxed);
            // Each viewer starts at the configured bitrate.
            let max = shared.max_bps.load(Ordering::Relaxed);
            let abr = *shared.abr_mode.lock().unwrap();
            *shared.abr.lock().unwrap() = abr.map(|s| RateController::with_sensitivity(max, s));
            shared.target_bps.store(max, Ordering::Relaxed);
            log::info!("viewer {} connected from {from}", fingerprint(&key));
          }
          Some(&kind::DATA) => {
            let mut guard = shared.peer.lock().unwrap();
            let Some(peer) = guard.as_mut().filter(|p| p.addr == from) else {
              continue;
            };
            out.clear();
            let incoming = match peer.session.handle(dg, now, &mut plain, &mut out) {
              Ok(i) => i,
              Err(e) => {
                log::debug!("dropping datagram from {from}: {e}");
                continue;
              }
            };
            let mut disconnect = false;
            match incoming {
              Some(Incoming::Control(Control::InvalidateFrames { from })) => {
                log::debug!("viewer lost frame {from}: invalidating");
                let mut inv = shared.invalidate.lock().unwrap();
                *inv = Some(inv.map_or(from, |f| f.min(from)));
              }
              Some(Incoming::Control(Control::RefreshRequest)) => {
                log::debug!("refresh requested");
                shared.refresh.store(true, Ordering::Relaxed);
              }
              Some(Incoming::Control(Control::KeyframeRequest)) => {
                log::debug!("keyframe requested");
                shared.keyframe.store(true, Ordering::Relaxed);
              }
              Some(Incoming::Control(Control::Input(ev))) => {
                let _ = input.send(SinkCmd::Input(ev));
              }
              Some(Incoming::Control(Control::Audio { enabled })) => {
                log::info!("viewer {} audio", if enabled { "enabled" } else { "muted" });
                peer.audio_enabled = enabled;
              }
              Some(Incoming::Control(Control::Clipboard(c))) => {
                if let Some((kind, data)) = peer.clipboard_in.push(c) &&
                  peer.clipboard_enabled &&
                  let Some(tx) = &displays.clipboard_remote
                {
                  log::debug!("viewer clipboard: kind {kind}, {} bytes", data.len());
                  let _ = tx.send((kind, data));
                }
              }
              Some(Incoming::Control(Control::DisplayTiming(t))) => {
                *shared.display_timing.lock().unwrap() = Some((t, Instant::now()));
              }
              Some(Incoming::Control(Control::SharpenAll)) => {
                log::info!("viewer asked for the whole screen sharp (screenshot)");
                shared.sharpen.store(true, Ordering::Relaxed);
              }
              Some(Incoming::Control(Control::LosslessTiles { enabled, moves })) => {
                log::info!(
                  "viewer lossless tiles {}{}",
                  if enabled { "on" } else { "off" },
                  if enabled && moves {
                    ", moved with scrolling"
                  } else {
                    ""
                  }
                );
                peer.lossless = enabled;
                peer.moves = moves;
                peer.tile_backoff = TileBackoff::default();
                peer.tile_mark = None;
                shared.tile_scale.store(1f32.to_bits(), Ordering::Relaxed);
              }
              Some(Incoming::Control(Control::DebugRegions { enabled })) => {
                log::info!(
                  "viewer debug regions {}",
                  if enabled { "on" } else { "off" }
                );
                peer.debug_regions = enabled;
              }
              Some(Incoming::Control(Control::ClipboardSync { enabled })) => {
                log::info!(
                  "viewer clipboard sync {}",
                  if enabled { "on" } else { "off" }
                );
                peer.clipboard_enabled = enabled;
              }
              Some(Incoming::Control(Control::ResetZoom)) => {
                log::info!("viewer asked to reset the desktop zoom");
                let _ = input.send(SinkCmd::ResetZoom);
              }
              Some(Incoming::Control(Control::Feedback(f))) => {
                log::trace!("feedback {f:?} rtt {:?}us", peer.session.clock.rtt_us());
                // Tiles back off on their own loss; the video's (loss_ppm)
                // is the adaptive bitrate's.
                if let Some(received) = f.tile_chunks {
                  let sent_now = shared.tiles_sent.load(Ordering::Relaxed);
                  let rtt = peer.session.clock.rtt_us().unwrap_or(0);
                  let sent = crate::tiles::sent_by(peer.tile_mark, now, sent_now, rtt);
                  peer.tile_mark = Some((now, sent_now));
                  let before = peer.tile_backoff.scale();
                  let loss = peer.tile_backoff.report(received, sent);
                  let scale = peer.tile_backoff.scale();
                  if scale < before {
                    log::info!(
                      "lossless tiles: {:.1}% lost, sending them at {:.0}% of their rate",
                      loss.unwrap_or(0.0) * 100.0,
                      scale * 100.0
                    );
                  }
                  shared.tile_scale.store(scale.to_bits(), Ordering::Relaxed);
                }
                let bytes = shared.sent_bytes.load(Ordering::Relaxed);
                let sent_bps = peer
                  .sent_mark
                  .replace((now, bytes))
                  .filter(|&(t, _)| now > t)
                  .map(|(t, b)| (bytes - b) * 8 * 1_000_000 / (now - t));
                if let Some(abr) = shared.abr.lock().unwrap().as_mut() {
                  let settling = now < shared.abr_settle_until_us.load(Ordering::Relaxed);
                  let report = Report {
                    now_us: now,
                    loss: f.loss_ppm as f32 / 1e6,
                    delay_us: (f.delay_us > 0 && !settling).then_some(f.delay_us),
                    sent_bps
                  };
                  if let Some(t) = abr.update(report) {
                    let old = shared.target_bps.swap(t, Ordering::Relaxed);
                    log::info!(
                      "bitrate {:.1} → {:.1} Mbps (sending {:.1} Mbps, loss {:.1}%, delay {:.1} \
                       ms)",
                      old as f64 / 1e6,
                      t as f64 / 1e6,
                      sent_bps.unwrap_or(0) as f64 / 1e6,
                      report.loss * 100.0,
                      f.delay_us as f64 / 1000.0
                    );
                    peer.target_sent_us = 0; // tell the viewer now
                  }
                  shared
                    .fec_ratio
                    .store(abr.fec_ratio().to_bits(), Ordering::Relaxed);
                }
              }
              Some(Incoming::Control(Control::Disconnect)) => disconnect = true,
              Some(Incoming::Control(Control::SelectDisplay { id })) => {
                if let Some(d) = displays.list.get(id) {
                  log::info!(
                    "viewer selected display {id} ({}, {}x{})",
                    d.name,
                    d.width,
                    d.height
                  );
                  displays.slot.select(id);
                  shared.keyframe.store(true, Ordering::Relaxed);
                } else {
                  log::warn!("viewer selected unknown display {id}");
                }
                // Confirm (or correct) the viewer's idea of the active display.
                peer.displays_sent = None;
              }
              Some(Incoming::Control(Control::ViewerSize(size))) => {
                if size.refresh_hz > 0 {
                  shared
                    .viewer_hz
                    .store(size.refresh_hz as u32, Ordering::Relaxed);
                }
                let first = !peer.sized;
                peer.sized = true;
                log::info!(
                  "viewer size {}x{} at scale {}{}",
                  size.width,
                  size.height,
                  size.scale,
                  if first { " (new connection)" } else { "" }
                );
                if let Some(v) = &displays.virt {
                  // Reconnecting within the grace period: the virtual
                  // display still exists, so switch to it right away.
                  if first && displays.list.get(VIRTUAL_DISPLAY_ID).is_some() {
                    displays.slot.select(VIRTUAL_DISPLAY_ID);
                    shared.keyframe.store(true, Ordering::Relaxed);
                  }
                  v.viewer_size(size, first);
                }
              }
              _ => {}
            }
            for dg in &out {
              send(socket, dg, from);
            }
            if disconnect {
              log::info!("viewer {from} disconnected");
              *guard = None;
              let _ = input.send(SinkCmd::Input(InputEvent::ReleaseAll));
              displays.viewer_left();
            }
          }
          _ => {}
        }
      }
      Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
      Err(e) => log::debug!("recv: {e}")
    }

    // Timers: retransmits, pings, liveness.
    let mut guard = shared.peer.lock().unwrap();
    {
      let now_streaming = guard.as_ref().map(|_| displays.slot.active());
      let mut told = displays.hooks_told.lock().unwrap();
      if *told != Some(now_streaming) {
        *told = Some(now_streaming);
        // Capture idles while no viewer is connected.
        displays.slot.set_watched(now_streaming.is_some());
        if let Some(h) = &displays.hooks {
          // kscreen-doctor takes ~50 ms; keep it off the network thread.
          let h = h.clone();
          std::thread::spawn(move || h.streaming(now_streaming));
        }
      }
    }
    if let Some(a) = &displays.audio_active {
      a.store(
        guard.as_ref().is_some_and(|p| p.audio_enabled),
        Ordering::Relaxed
      );
    }
    if let Some(peer) = guard.as_mut() {
      out.clear();
      if let Err(e) = peer.session.poll(now, &mut out) {
        log::warn!("session poll: {e}");
      }
      displays.sync(peer, now, &mut out);
      if now.saturating_sub(peer.target_sent_us) >= 2_000_000 {
        let bps = shared
          .target_bps
          .load(Ordering::Relaxed)
          .min(u32::MAX as u64) as u32;
        let mut dg = Vec::new();
        if peer
          .session
          .send_control(Control::TargetBitrate { bps }, false, now, &mut dg)
          .is_ok()
        {
          out.push(dg);
        }
        peer.target_sent_us = now;
      }
      // The host's side, for the viewer's stats: the last report, or an
      // idle one once frames have stopped (a still screen encodes nothing).
      if now.saturating_sub(peer.stats_sent_us) >= 1_000_000 {
        let report = shared.host_stats.lock().unwrap().clone();
        if let Some((mut stats, at)) = report {
          if at.elapsed() > Duration::from_secs(2) {
            stats = HostStats {
              encoder: stats.encoder,
              fec_permille: stats.fec_permille,
              ..HostStats::default()
            };
          }
          let mut dg = Vec::new();
          if peer
            .session
            .send_control(Control::HostStats(stats), false, now, &mut dg)
            .is_ok()
          {
            out.push(dg);
          }
        }
        peer.stats_sent_us = now;
      }
      if let Some(feed) = &displays.cursor {
        peer.sync_cursor(feed, now, &mut out);
      }
      for dg in &out {
        send(socket, dg, peer.addr);
      }
      if peer.session.idle_us(now) > PEER_TIMEOUT_US {
        log::info!("viewer {} timed out", peer.addr);
        *guard = None;
        let _ = input.send(SinkCmd::Input(InputEvent::ReleaseAll));
        displays.viewer_left();
      }
    }
  }
}

// ---------------------------------------------------------------- audio thread

/// Seal and send each Opus frame with the previous one attached, so a
/// single lost packet is recovered from the next. Never waits on video.
fn audio_loop(socket: &UdpSocket, shared: &Shared, frames: mpsc::Receiver<EncodedAudio>) {
  let mut seq: u32 = 0;
  let mut prev: Vec<u8> = Vec::new();
  let mut dg = Vec::with_capacity(512);
  for f in frames {
    let mut guard = shared.peer.lock().unwrap();
    let Some(peer) = guard.as_mut().filter(|p| p.audio_enabled) else {
      prev.clear();
      continue;
    };
    seq = seq.wrapping_add(1);
    let packet = AudioPacket {
      seq,
      capture_us: f.capture_us,
      data: &f.data,
      prev: &prev
    };
    dg.clear();
    let sealed = peer.session.seal_audio(&packet, &mut dg).is_ok();
    let addr = peer.addr;
    drop(guard);
    if sealed {
      send(socket, &dg, addr);
    }
    prev = f.data;
  }
}

// ---------------------------------------------------------------- clipboard

/// Send host clipboard changes to the viewer as reliable chunks, keeping at
/// most `SEND_WINDOW` unacked so a big image doesn't flood the session.
fn clipboard_loop(socket: &UdpSocket, shared: &Shared, local: mpsc::Receiver<Content>) {
  'next: for (kind, data) in local {
    let (addr, serial) = {
      let mut guard = shared.peer.lock().unwrap();
      let Some(peer) = guard.as_mut().filter(|p| p.clipboard_enabled) else {
        continue;
      };
      peer.clipboard_serial = peer.clipboard_serial.wrapping_add(1);
      (peer.addr, peer.clipboard_serial)
    };
    let started = Instant::now();
    for c in clipboard::chunks(serial, kind, &data) {
      loop {
        let mut guard = shared.peer.lock().unwrap();
        // Gone, replaced, or a newer copy started: drop this one.
        let Some(peer) = guard
          .as_mut()
          .filter(|p| p.addr == addr && p.clipboard_serial == serial)
        else {
          continue 'next;
        };
        if peer.session.unacked() >= clipboard::SEND_WINDOW {
          drop(guard);
          std::thread::sleep(Duration::from_millis(2));
          continue;
        }
        let mut dg = Vec::new();
        if peer
          .session
          .send_control(c, true, now_us(), &mut dg)
          .is_ok()
        {
          drop(guard);
          send(socket, &dg, addr);
        }
        break;
      }
    }
    log::debug!(
      "host clipboard → viewer: kind {kind}, {} bytes in {:.0} ms",
      data.len(),
      started.elapsed().as_secs_f64() * 1000.0
    );
  }
}

// ---------------------------------------------------------------- video thread

/// Token bucket so a 500 KB keyframe doesn't hit the NIC / Wi-Fi AP as one
/// line-rate burst (the main cause of self-inflicted loss on LANs).
struct Pacer {
  bytes_per_sec: f64,
  burst: f64,
  tokens: f64,
  last: Instant
}

/// Smallest pacer burst (bytes).
const MIN_BURST: f64 = 64.0 * 1024.0;

impl Pacer {
  fn new(bps: u64) -> Self {
    Self {
      bytes_per_sec: bps as f64 / 8.0,
      burst: MIN_BURST,
      tokens: MIN_BURST,
      last: Instant::now()
    }
  }

  /// Let a whole frame out at once: the encoder's buffer allows frames up
  /// to two frame-times of bitrate (VBV), plus FEC parity and headers. A
  /// fixed 64 KiB burst paced the rest of a big frame (scrolling text,
  /// refinement) at the pacing rate: ~1 ms extra at 20 Mbps, ~5 ms at 40.
  fn fit_frames(&mut self, video_bps: u64, fps: u32) {
    let vbv_bytes = video_bps as f64 / fps.clamp(1, 60) as f64 * 2.0 / 8.0;
    self.burst = (vbv_bytes * 1.25).max(MIN_BURST);
  }

  fn refill(&mut self) {
    let now = Instant::now();
    self.tokens = (self.tokens + now.duration_since(self.last).as_secs_f64() * self.bytes_per_sec)
      .min(self.burst);
    self.last = now;
  }

  fn wait(&mut self, bytes: usize) {
    self.refill();
    let need = bytes as f64 - self.tokens;
    if need > 0.0 {
      let until = Instant::now() + Duration::from_secs_f64(need / self.bytes_per_sec);
      let remaining = until.saturating_duration_since(Instant::now());
      if remaining > Duration::from_micros(1500) {
        std::thread::sleep(remaining - Duration::from_micros(1000));
      }
      while Instant::now() < until {
        std::hint::spin_loop();
      }
      self.refill();
    }
    self.tokens -= bytes as f64;
  }
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
fn send_retrying(socket: &UdpSocket, dg: &[u8], to: SocketAddr) {
  for attempt in 0..20 {
    match socket.send_to(dg, to) {
      Ok(_) => return,
      // macOS returns ENOBUFS when the interface queue is full.
      Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) || e.kind() == ErrorKind::WouldBlock => {
        std::thread::sleep(Duration::from_micros(100 << attempt.min(4)));
      }
      Err(e) => {
        log::debug!("send_to {to}: {e}");
        return;
      }
    }
  }
}

/// Datagrams per `sendmmsg` call.
const SEND_BATCH: usize = 64;

/// Send `dgs` to `to`, paced, in batches: one `sendmmsg` per up to 64
/// datagrams on Linux instead of a `sendto` each (a 100 KB frame is ~75
/// datagrams; separate calls made sending its slowest part take 1.5–2.3 ms).
fn send_all(socket: &UdpSocket, pacer: &mut Pacer, dgs: &[Vec<u8>], to: SocketAddr) {
  for batch in dgs.chunks(SEND_BATCH) {
    pacer.wait(batch.iter().map(|d| d.len() + 28).sum());
    #[cfg(target_os = "linux")]
    send_batch(socket, batch, to);
    #[cfg(not(target_os = "linux"))]
    for dg in batch {
      send_retrying(socket, dg, to);
    }
  }
}

#[cfg(target_os = "linux")]
fn send_batch(socket: &UdpSocket, batch: &[Vec<u8>], to: SocketAddr) {
  use std::os::fd::AsRawFd;
  // SAFETY: plain sockaddr/iovec/mmsghdr structs pointing into `batch` and
  // `addr`, which outlive the sendmmsg calls.
  unsafe {
    let mut addr: libc::sockaddr_storage = std::mem::zeroed();
    let addr_len = match to {
      SocketAddr::V4(a) => {
        let sin = &mut *(&mut addr as *mut _ as *mut libc::sockaddr_in);
        sin.sin_family = libc::AF_INET as libc::sa_family_t;
        sin.sin_port = a.port().to_be();
        sin.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes(a.ip().octets()) };
        std::mem::size_of::<libc::sockaddr_in>()
      }
      SocketAddr::V6(a) => {
        let sin6 = &mut *(&mut addr as *mut _ as *mut libc::sockaddr_in6);
        sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        sin6.sin6_port = a.port().to_be();
        sin6.sin6_flowinfo = a.flowinfo();
        sin6.sin6_addr = libc::in6_addr { s6_addr: a.ip().octets() };
        sin6.sin6_scope_id = a.scope_id();
        std::mem::size_of::<libc::sockaddr_in6>()
      }
    } as libc::socklen_t;
    let mut iov: Vec<libc::iovec> = batch
      .iter()
      .map(|d| libc::iovec { iov_base: d.as_ptr() as *mut _, iov_len: d.len() })
      .collect();
    let mut msgs: Vec<libc::mmsghdr> = iov
      .iter_mut()
      .map(|v| {
        let mut m: libc::mmsghdr = std::mem::zeroed();
        m.msg_hdr.msg_name = &mut addr as *mut _ as *mut libc::c_void;
        m.msg_hdr.msg_namelen = addr_len;
        m.msg_hdr.msg_iov = v;
        m.msg_hdr.msg_iovlen = 1;
        m
      })
      .collect();
    let fd = socket.as_raw_fd();
    let mut sent = 0usize;
    let mut attempt = 0u32;
    while sent < msgs.len() {
      let n = libc::sendmmsg(fd, msgs[sent..].as_mut_ptr(), (msgs.len() - sent) as u32, 0);
      if n > 0 {
        sent += n as usize;
        continue;
      }
      let e = std::io::Error::last_os_error();
      let full = e.raw_os_error() == Some(libc::ENOBUFS) || e.kind() == ErrorKind::WouldBlock;
      if !full || attempt >= 20 {
        log::debug!("sendmmsg {to}: {e}");
        return;
      }
      std::thread::sleep(Duration::from_micros(100 << attempt.min(4)));
      attempt += 1;
    }
  }
}

// ---------------------------------------------------------------- send thread

/// Which queue of the send thread a batch waits in.
///
/// Video goes first; lossless tiles go only while no video waits, and a
/// tile batch being sent stops between `sendmmsg` batches when video
/// arrives (the rest goes after it). Within a queue, order is kept.
///
/// Why only tiles step aside: every video frame (keyframes, refinement
/// passes, tail and refresh re-encodes) is a reference for the frames after
/// it, and the viewer reassembles and decodes frames by id in order, so a
/// newer frame can't go ahead of (or cut short) one still being sent: it
/// can't be decoded without it. Tiles are unreliable and independent, and
/// late ones are safe: each is tagged with the frame it matches, the frame
/// that changes it carries its invalidation, and the viewer drops a tile
/// that arrives after a frame that changed it (`TileAssembler::current`).
/// Tiles are generated from the last frame already queued, so a tile never
/// goes ahead of the frame it matches. None are dropped: the host already
/// counts them as held by the viewer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lane {
  Video = 0,
  Tiles = 1
}

/// Video frames that may wait in the send queue (counting the one being
/// sent). Two lets the next frame encode while a big one (keyframe,
/// refinement) drains, without a standing queue adding latency when
/// sending can't keep up: then encoding waits, as it did when it sent
/// itself, and the capture slot keeps only the newest frame.
const VIDEO_QUEUE_FRAMES: usize = 2;

/// Tile bytes that may wait in the send queue. The video thread compresses
/// more tiles only below this, so a frame cuts in ahead of at most this
/// much and tiles stay paced by their own budget.
const TILE_QUEUE_BYTES: usize = 128 * 1024;

/// Sealed datagrams for one peer, sent in order.
struct Batch {
  dgs: Vec<Vec<u8>>,
  to: SocketAddr,
  lane: Lane,
  bytes: usize,
  /// The last part of a frame: its send time is the frame's.
  frame_end: bool,
  queued: Instant,
  /// Datagrams already sent (a tile batch that video cut in on).
  sent: usize
}

#[derive(Default, Debug)]
struct SendStats {
  /// Longest last part of a frame queued → its last datagram out.
  max_send_us: u64,
  /// The same over the current viewer report (`StatsReport`).
  report_max_send_us: u64,
  /// Pushes that waited for room (backpressure), and the longest wait.
  full: u32,
  max_full_us: u64
}

#[derive(Default)]
struct SendState {
  lanes: [VecDeque<Batch>; 2],
  bytes: [usize; 2],
  /// Frame ends in the video queue (`VIDEO_QUEUE_FRAMES`).
  frames: usize,
  /// Sent batches, for the video thread to reuse their buffers, and empty
  /// batch vectors for the next pushes.
  done: Vec<Vec<Vec<u8>>>,
  empty: Vec<Vec<Vec<u8>>>,
  /// Video bitrate and frame rate for `Pacer::fit_frames`.
  fit: Option<(u64, u32)>,
  stats: SendStats,
  closed: bool
}

impl SendState {
  fn full(&self, lane: Lane) -> bool {
    let i = lane as usize;
    !self.lanes[i].is_empty() &&
      match lane {
        Lane::Video => self.frames >= VIDEO_QUEUE_FRAMES,
        Lane::Tiles => self.bytes[i] >= TILE_QUEUE_BYTES
      }
  }
}

#[derive(Default)]
struct SendInner {
  state: Mutex<SendState>,
  /// Something to send (or closed).
  work: Condvar,
  /// Room in a queue.
  room: Condvar,
  /// Tile datagrams sent so far.
  tiles_sent: Arc<AtomicU64>
}

/// Paces and sends video and tiles on their own thread, so a big frame or
/// a tile burst draining at the pacing rate doesn't hold back the next
/// encode. Sent buffers come back to the pusher's pool.
struct SendQueue {
  inner: Arc<SendInner>,
  thread: Option<std::thread::JoinHandle<()>>
}

impl SendQueue {
  /// `tiles_sent` counts tile datagrams as they leave.
  fn start(socket: UdpSocket, pace_bps: u64, tiles_sent: Arc<AtomicU64>) -> Result<Self> {
    let inner = Arc::new(SendInner { tiles_sent, ..SendInner::default() });
    let thread = {
      let inner = inner.clone();
      std::thread::Builder::new()
        .name("video-send".into())
        .spawn(move || {
          let _rt = continuum_core::sched::promote("send");
          send_loop(&socket, &inner, pace_bps)
        })?
    };
    Ok(Self { inner, thread: Some(thread) })
  }

  /// The pacer's burst follows the video bitrate (`Pacer::fit_frames`).
  fn fit_frames(&self, video_bps: u64, fps: u32) {
    self.inner.state.lock().unwrap().fit = Some((video_bps, fps));
  }

  /// `lane` has room for another batch without waiting.
  fn has_room(&self, lane: Lane) -> bool {
    !self.inner.state.lock().unwrap().full(lane)
  }

  /// Queue `dgs` for `to`, leaving it empty; buffers of sent batches go to
  /// `pool`. Waits while the queue is full (counted in the stats): video is
  /// never dropped. `frame_end`: the last part of a frame.
  fn push(
    &self, lane: Lane, to: SocketAddr, frame_end: bool, dgs: &mut Vec<Vec<u8>>,
    pool: &mut Vec<Vec<u8>>
  ) {
    let mut g = self.inner.state.lock().unwrap();
    if !dgs.is_empty() && g.full(lane) {
      let t = Instant::now();
      while g.full(lane) && !g.closed {
        g = self.inner.room.wait(g).unwrap();
      }
      g.stats.full += 1;
      g.stats.max_full_us = g.stats.max_full_us.max(t.elapsed().as_micros() as u64);
    }
    let SendState { done, empty, .. } = &mut *g;
    for mut b in done.drain(..) {
      pool.append(&mut b);
      empty.push(b);
    }
    if dgs.is_empty() {
      return;
    }
    let next = g.empty.pop().unwrap_or_default();
    let dgs = std::mem::replace(dgs, next);
    let bytes = dgs.iter().map(|d| d.len()).sum();
    let i = lane as usize;
    g.bytes[i] += bytes;
    g.frames += frame_end as usize;
    g.lanes[i].push_back(Batch {
      dgs,
      to,
      lane,
      bytes,
      frame_end,
      queued: Instant::now(),
      sent: 0
    });
    drop(g);
    self.inner.work.notify_one();
  }

  /// Stats since the last call.
  fn take_stats(&self) -> SendStats {
    let mut g = self.inner.state.lock().unwrap();
    // The report window keeps its own maximum.
    let report = g.stats.report_max_send_us;
    let stats = std::mem::take(&mut g.stats);
    g.stats.report_max_send_us = report;
    stats
  }

  /// The longest send since the last call (for `StatsReport`).
  fn take_report_max_send_us(&self) -> u64 {
    std::mem::take(&mut self.inner.state.lock().unwrap().stats.report_max_send_us)
  }
}

impl Drop for SendQueue {
  fn drop(&mut self) {
    self.inner.state.lock().unwrap().closed = true;
    self.inner.work.notify_all();
    self.inner.room.notify_all();
    if let Some(t) = self.thread.take() {
      let _ = t.join();
    }
  }
}

fn send_loop(socket: &UdpSocket, inner: &SendInner, pace_bps: u64) {
  let mut pacer = Pacer::new(pace_bps);
  let mut g = inner.state.lock().unwrap();
  loop {
    if g.closed {
      return;
    }
    let Some(mut b) = g.lanes[Lane::Video as usize]
      .pop_front()
      .or_else(|| g.lanes[Lane::Tiles as usize].pop_front())
    else {
      g = inner.work.wait(g).unwrap();
      continue;
    };
    if let Some((bps, fps)) = g.fit {
      pacer.fit_frames(bps, fps);
    }
    drop(g);
    while b.sent < b.dgs.len() {
      let end = (b.sent + SEND_BATCH).min(b.dgs.len());
      send_all(socket, &mut pacer, &b.dgs[b.sent..end], b.to);
      if b.lane == Lane::Tiles {
        inner
          .tiles_sent
          .fetch_add((end - b.sent) as u64, Ordering::Relaxed);
      }
      b.sent = end;
      if b.lane == Lane::Tiles &&
        b.sent < b.dgs.len() &&
        !inner.state.lock().unwrap().lanes[Lane::Video as usize].is_empty()
      {
        break; // video cuts in; the rest of this batch goes next
      }
    }
    g = inner.state.lock().unwrap();
    let i = b.lane as usize;
    if b.sent < b.dgs.len() {
      g.lanes[i].push_front(b);
      continue;
    }
    g.bytes[i] -= b.bytes;
    if b.frame_end {
      g.frames -= 1;
      let us = b.queued.elapsed().as_micros() as u64;
      g.stats.max_send_us = g.stats.max_send_us.max(us);
      g.stats.report_max_send_us = g.stats.report_max_send_us.max(us);
    }
    g.done.push(b.dgs);
    inner.room.notify_all();
  }
}

#[derive(Default)]
struct Stats {
  frames: u32,
  bytes: u64,
  keyframes: u32,
  encode_us: u64,
  max_encode_us: u64,
  first_part_us: u64,
  parts: u32,
  /// Bitrate the encoder runs at (adaptive), and the FEC parity ratio.
  target_bps: u64,
  fec: f32,
  /// New frames: capture → encode start (sum, sum of squares, max, count).
  /// Its spread is uneven frame pacing, which shows as judder.
  wait: (u64, u64, u64, u32),
  /// New frames skipped by frame timing (a newer one made the same refresh).
  held: u32,
  since: Option<Instant>,
  /// The viewer's report, over its own one-second window.
  report: StatsReport
}

/// The host's side over about a second, sent to the viewer for its stats
/// (`Control::HostStats`).
#[derive(Default)]
struct StatsReport {
  /// The encoder's name (set when one opens).
  encoder: String,
  frames: u32,
  keyframes: u32,
  encode_us: u64,
  max_encode_us: u64,
  wait_us: u64,
  waits: u32,
  since: Option<Instant>
}

impl StatsReport {
  /// The finished window's report, once it's a second long.
  fn take(&mut self, out: &SendQueue, fec: f32) -> Option<HostStats> {
    let secs = self.since?.elapsed().as_secs_f64();
    if secs < 1.0 {
      return None;
    }
    let n = self.frames.max(1) as u64;
    let stats = HostStats {
      encoder: self.encoder.clone(),
      fps_x10: (self.frames as f64 / secs * 10.0)
        .round()
        .min(u16::MAX as f64) as u16,
      encode_avg_us: (self.encode_us / n) as u32,
      encode_max_us: self.max_encode_us.min(u32::MAX as u64) as u32,
      wait_avg_us: (self.wait_us / self.waits.max(1) as u64) as u32,
      send_max_us: out.take_report_max_send_us().min(u32::MAX as u64) as u32,
      fec_permille: (fec * 1000.0).round().clamp(0.0, u16::MAX as f32) as u16,
      keyframes: self.keyframes.min(u16::MAX as u32) as u16
    };
    *self = StatsReport {
      encoder: std::mem::take(&mut self.encoder),
      ..StatsReport::default()
    };
    Some(stats)
  }
}

impl Stats {
  fn waited(&mut self, us: u64) {
    self.wait.0 += us;
    self.wait.1 += us * us;
    self.wait.2 = self.wait.2.max(us);
    self.wait.3 += 1;
    self.report.wait_us += us;
    self.report.waits += 1;
  }

  fn record(
    &mut self, bytes: usize, key: bool, encode_us: u64, first_part_us: u64, parts: u32,
    out: &SendQueue
  ) {
    self.frames += 1;
    self.bytes += bytes as u64;
    self.keyframes += key as u32;
    self.encode_us += encode_us;
    self.max_encode_us = self.max_encode_us.max(encode_us);
    let r = &mut self.report;
    // A window that began before a pause would report the pause's rate.
    if r
      .since
      .is_some_and(|t| t.elapsed() > Duration::from_secs(2))
    {
      *r = StatsReport {
        encoder: std::mem::take(&mut r.encoder),
        ..StatsReport::default()
      };
    }
    r.since.get_or_insert_with(Instant::now);
    r.frames += 1;
    r.keyframes += key as u32;
    r.encode_us += encode_us;
    r.max_encode_us = r.max_encode_us.max(encode_us);
    self.first_part_us += first_part_us;
    self.parts += parts;
    let since = *self.since.get_or_insert_with(Instant::now);
    let secs = since.elapsed().as_secs_f64();
    if secs >= 5.0 {
      let n = self.frames.max(1) as f64;
      // Send: a frame's last part queued (encode done) → its last datagram
      // out, on the send thread. Queue full: pushes that waited for room.
      let sent = out.take_stats();
      log::info!(
        "{:.1} fps, {:.1} Mbps, encode avg {:.2} ms / max {:.2} ms, first part after {:.2} ms, \
         {:.1} parts/frame, {} keyframes, target {:.1} Mbps, FEC {:.0}%, new frames wait {:.2} ± \
         {:.2} ms (max {:.2}), {} held for frame timing, send max {:.2} ms, send queue full {}× \
         (max {:.2} ms)",
        self.frames as f64 / secs,
        self.bytes as f64 * 8.0 / secs / 1e6,
        self.encode_us as f64 / n / 1000.0,
        self.max_encode_us as f64 / 1000.0,
        self.first_part_us as f64 / n / 1000.0,
        self.parts as f64 / n,
        self.keyframes,
        self.target_bps as f64 / 1e6,
        self.fec * 100.0,
        self.wait_avg_ms(),
        self.wait_sd_ms(),
        self.wait.2 as f64 / 1000.0,
        self.held,
        sent.max_send_us as f64 / 1000.0,
        sent.full,
        sent.max_full_us as f64 / 1000.0
      );
      *self = Self {
        report: std::mem::take(&mut self.report),
        ..Self::default()
      };
    }
  }

  fn wait_avg_ms(&self) -> f64 {
    self.wait.0 as f64 / self.wait.3.max(1) as f64 / 1000.0
  }

  fn wait_sd_ms(&self) -> f64 {
    let n = self.wait.3.max(1) as f64;
    let mean = self.wait.0 as f64 / n;
    ((self.wait.1 as f64 / n - mean * mean).max(0.0)).sqrt() / 1000.0
  }
}

/// Encoder failures in a row before the host gives up (and exits, for the
/// supervisor to restart it), or the time since the first of them.
const ENCODER_MAX_FAILURES: u32 = 5;
const ENCODER_GIVE_UP_AFTER: Duration = Duration::from_secs(10);
/// Wait before reopening the encoder: doubles per failure, up to the cap.
const ENCODER_RETRY_FIRST: Duration = Duration::from_millis(50);
const ENCODER_RETRY_MAX: Duration = Duration::from_secs(2);

/// Rides out encoder failures (a VideoToolbox session invalidated by sleep
/// or a GPU switch, a transient NVENC error): the failed encoder is dropped
/// and the reopen path runs after a growing delay, starting the stream again
/// with a keyframe. Only persistent failure ends the video loop.
#[derive(Default)]
struct EncoderRecovery {
  /// Failures since the last successful encode, and when the first was.
  failures: u32,
  since: Option<Instant>,
  /// The encoder is to be reopened, not before this.
  retry_at: Option<Instant>
}

impl EncoderRecovery {
  /// An encode or open failed (the encoder is already dropped). `Err` once
  /// failures persist.
  fn failed(&mut self, now: Instant, e: anyhow::Error) -> Result<()> {
    self.failures += 1;
    let since = *self.since.get_or_insert(now);
    if self.failures >= ENCODER_MAX_FAILURES || now.duration_since(since) > ENCODER_GIVE_UP_AFTER {
      return Err(e.context(format!(
        "encoder failed {} times in a row over {:.1} s",
        self.failures,
        now.duration_since(since).as_secs_f64()
      )));
    }
    let delay = ENCODER_RETRY_FIRST
      .saturating_mul(1 << (self.failures - 1).min(16))
      .min(ENCODER_RETRY_MAX);
    log::warn!(
      "{e:#}; reopening the encoder in {} ms (failure {} of {ENCODER_MAX_FAILURES})",
      delay.as_millis(),
      self.failures
    );
    self.retry_at = Some(now + delay);
    Ok(())
  }

  /// Waiting to reopen, and not yet due.
  fn waiting(&self, now: Instant) -> bool {
    self.retry_at.is_some_and(|t| now < t)
  }

  /// A new encoder is open: the retry is done (failures count on until a
  /// frame encodes).
  fn opened(&mut self) {
    self.retry_at = None;
  }

  /// A frame encoded: the encoder works.
  fn encoded(&mut self) {
    if self.failures > 0 {
      log::info!("encoder recovered after {} failures", self.failures);
      *self = Self::default();
    }
  }
}

fn video_loop(
  cfg: &ServerConfig, enc_cfg: &EncoderConfig, socket: &UdpSocket, shared: &Arc<Shared>,
  source: &Source
) -> Result<()> {
  let _rt = continuum_core::sched::promote("encode");
  let mut fragmenter = Fragmenter::new(FecConfig {
    shard_bytes: shard_bytes_for(cfg.max_datagram),
    parity_ratio: cfg.parity_ratio,
    min_parity: 1
  });
  let out = Arc::new(SendQueue::start(
    socket.try_clone().context("cloning the UDP socket")?,
    cfg.pace_bps,
    shared.tiles_sent.clone()
  )?);
  let mut encoder: Option<Box<dyn VideoEncoder>> = None;
  let mut last: Option<Arc<Frame>> = None;
  let mut frame_id: u32 = 0;
  let mut datagrams: Vec<Vec<u8>> = Vec::new();
  let mut pool: Vec<Vec<u8>> = Vec::new();
  let mut stats = Stats::default();
  // Compositors deliver at display refresh (e.g. 144 Hz); encode at most
  // `fps`, but always encode the newest frame once its slot comes due so the
  // end of a burst (then a static screen) isn't left stale.
  // The encode cap: --fps, and the viewer's refresh rate once known (more
  // frames than it can show only spread the bitrate thinner). Updated each
  // iteration.
  let cap_of = |hz: u32| match hz {
    0 => enc_cfg.fps,
    hz => enc_cfg.fps.min(hz.max(24))
  };
  let mut cap_fps = cap_of(shared.viewer_hz.load(Ordering::Relaxed));
  let mut interval = Duration::from_secs_f64(1.0 / cap_fps as f64);
  // Re-encodes of the last frame (tail, refinement, refresh waves) are due at
  // `next_due`; a new frame at `fresh_due`, which only new frames move, so a
  // re-encode never pushes a new frame back. Uneven delays there show as
  // judder (a 60 Hz viewer misses a refresh, then catches up).
  let mut next_due = Instant::now();
  let mut fresh_due = Instant::now();
  let mut pending = false;
  // When the last new frame arrived, and the usual gap between them: the
  // tail starts only once a gap is clearly longer (motion stopped), never
  // between the frames of continuous motion.
  let mut last_fresh_at: Option<Instant> = None;
  let mut fresh_gap = interval;
  // The source's frame rate while things move (gaps under 40 ms only, so
  // pauses don't count). Rate control budgets bitrate / fps per frame: told
  // 144 fps while a 60 Hz desktop sends 60, each frame got a 144th of the
  // bitrate and most of it went unused (text visibly softer).
  let mut motion_gap = interval;
  let mut rc_fps = enc_cfg.fps;
  let mut rc_checked = Instant::now();
  let mut last_fresh_encode: Option<Instant> = None;
  // Frame timing: a new frame held back because the next one will still
  // make the same refresh on the viewer (encoded anyway if none comes).
  let mut hold_until: Option<Instant> = None;
  // Frames still owed for a requested refresh wave. While > 0 the last frame
  // is re-encoded even if the screen is static, so a damaged picture heals.
  let mut refresh_left: u32 = 0;
  // After the last new frame, keep re-encoding it at the frame-rate cap for
  // a short while (tiny P-frames). The viewer's decode/present pipeline
  // then doesn't go cold, so the first frame after a pause isn't slow.
  let mut tail_until: Option<Instant> = None;
  // Bitrate the encoder currently runs at (adaptive bitrate applies the
  // controller's target when the encoder supports live changes).
  let mut applied_bps = enc_cfg.bitrate;
  let mut abr_unsupported_logged = false;
  // Frame id of the current encoder's first frame (encode index 0), to map
  // the viewer's lost frame ids onto encoder timestamps for invalidation.
  let mut encoder_base: u32 = 0;
  // Change since the last encoded frame (None: unknown, all of it), that
  // change on the region grid, and everything changed since the last
  // refinement.
  let mut damage: Damage = None;
  let mut changed = RegionMask::default();
  let mut dirty = RegionMask::default();
  // When each region cell last changed: a region is refined once it has
  // been still for a while, even if something elsewhere keeps moving (a
  // clock, a spinner).
  let mut cell_changed_at: Vec<Instant> = Vec::new();
  // Refinement frames still to encode, the area they sharpen, and what
  // they've cost so far.
  let mut refine_left: u32 = 0;
  let mut refine_mask = RegionMask::default();
  // Cells under tiles the viewer draws, everywhere else, and the tiles this
  // frame drops (see UNDER_TILES_QP, DROPPED_TILES_QP).
  let mut held_mask = RegionMask::default();
  let mut focus = RegionMask::default();
  let mut dropped = RegionMask::default();
  let mut refine_cost = (0usize, 0.0f32);
  // Bitrate the controller last asked for; a cut means congestion.
  let mut prev_want = enc_cfg.bitrate;
  let mut last_cut: Option<Instant> = None;
  let trace_qp = std::env::var_os("CONTINUUM_TRACE_QP").is_some();
  // Lossless tiles for a viewer that draws them: state, the thread that
  // sends passes, when the last pass started, a screenshot's pass waiting
  // for the one in progress, and the prefix (moves, invalidation) of the
  // frame being sent.
  let mut lossless: Option<Lossless> = None;
  let mut tile_sender = match cfg.lossless {
    Some(lc) => Some(TileSender::start(
      out.clone(),
      shared.clone(),
      lc.rate_factor,
      trace_qp
    )?),
    None => None
  };
  let mut pass_start = Instant::now();
  let mut sharpen_waiting = false;
  let mut moves: Vec<tiles::Move> = Vec::new();
  // Changed pixels found on the GPU, where it can (each new frame compared
  // with the one before).
  let mut detector = ChangeDetector::new(cfg.gpu_detect);
  let mut prefix: Vec<u8> = Vec::new();
  let mut joined: Vec<u8> = Vec::new();
  let mut recovery = EncoderRecovery::default();

  loop {
    // Frame timing reports the viewer's true refresh (its size message
    // then asks for twice that for the virtual display).
    let timed_hz = shared
      .display_timing
      .lock()
      .unwrap()
      .filter(|(_, at)| at.elapsed() < Duration::from_secs(1))
      .map(|(t, _)| (1_000_000.0 / t.period_us as f64).round() as u32);
    let cap = cap_of(timed_hz.unwrap_or_else(|| shared.viewer_hz.load(Ordering::Relaxed)));
    if cap != cap_fps {
      cap_fps = cap;
      interval = Duration::from_secs_f64(1.0 / cap as f64);
      log::info!("encoding at most {cap} fps (the viewer's refresh)");
    }
    let tail = tail_until.is_some_and(|t| Instant::now() < t);
    let wait = if shared.peer_addr().is_none() {
      // Nobody to send to: just keep the newest frame. A connecting viewer
      // wakes the slot.
      Duration::from_millis(500)
    } else if pending {
      hold_until
        .map_or(fresh_due, |h| h.max(fresh_due))
        .saturating_duration_since(Instant::now())
    } else if refresh_left > 0 || refine_left > 0 || tail {
      next_due.saturating_duration_since(Instant::now())
    } else {
      Duration::from_millis(20)
    };
    // Reopening a failed encoder: come back when it's due.
    let wait = match recovery.retry_at {
      Some(t) => t
        .saturating_duration_since(Instant::now())
        .min(Duration::from_millis(20)),
      None => wait
    };
    // A screenshot's pass waits for the one in progress: come back soon.
    let wait = if sharpen_waiting {
      wait.min(Duration::from_millis(5))
    } else {
      wait
    };
    let fresh = source.slot.take(wait.max(Duration::from_micros(200)));
    if let Some((f, d)) = fresh {
      let at = Instant::now();
      if let Some(t) = last_fresh_at {
        let gap = at.duration_since(t).min(Duration::from_millis(100));
        fresh_gap = fresh_gap.mul_f32(0.875) + gap.mul_f32(0.125);
      }
      last_fresh_at = Some(at);
      hold_until = None;
      let timing = shared
        .display_timing
        .lock()
        .unwrap()
        .filter(|(_, at)| at.elapsed() < Duration::from_secs(1))
        .map(|(t, _)| t);
      if let Some(t) = timing {
        let source_us = fresh_gap.as_micros() as u64;
        // Only when frames come clearly faster than the viewer refreshes.
        if source_us * 3 / 2 < t.period_us as u64 &&
          next_makes_same_refresh(&t, f.capture_us, source_us)
        {
          hold_until = Some(at + Duration::from_micros(source_us * 5 / 4));
          stats.held += 1;
        }
      }
      pending = true;
      add_damage(&mut damage, &d);
      if !cfg.idle_tail.is_zero() {
        tail_until = Some(Instant::now() + cfg.idle_tail);
      }
      if let Some(old) = last.replace(f) {
        source.slot.recycle(old);
      }
    }
    // Capture paused while nobody watched: wait for a current frame (all of
    // it new) rather than show the last one it saw.
    if last.as_ref().is_some_and(|f| source.slot.is_stale(f)) &&
      let Some(old) = last.take()
    {
      source.slot.recycle(old);
      damage = None;
    }
    let Some(addr) = shared.peer_addr() else {
      // A failed encoder is reopened for the next viewer, afresh.
      recovery = EncoderRecovery::default();
      continue;
    };
    let Some(frame) = &last else { continue };
    if !dirty.fits(frame.width, frame.height) {
      dirty = RegionMask::new(frame.width, frame.height);
      dirty.fill();
      changed = RegionMask::new(frame.width, frame.height);
      refine_mask = RegionMask::new(frame.width, frame.height);
      held_mask = RegionMask::new(frame.width, frame.height);
      focus = RegionMask::new(frame.width, frame.height);
      dropped = RegionMask::new(frame.width, frame.height);
      cell_changed_at = vec![Instant::now(); dirty.cells().len()];
    }
    let wants_tiles = cfg.lossless.is_some() &&
      shared
        .peer
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|p| p.addr == addr && p.lossless);
    if !wants_tiles {
      lossless = None;
    } else if lossless
      .as_ref()
      .is_none_or(|l| !l.fits(frame.width, frame.height))
    {
      lossless = Some(Lossless::new(frame.width, frame.height));
    }
    // A pass that ended: its tiles that never went out go again.
    if let Some(ts) = tile_sender.as_mut() &&
      let Some(d) = ts.finished() &&
      let Some(l) = lossless.as_mut()
    {
      l.unsent(&d.gens, &d.unsent);
    }
    let tiles_busy = tile_sender.as_ref().is_some_and(|t| t.busy);

    // A static desktop produces no new frames; re-encode the last one when the
    // viewer needs a keyframe so it can recover.
    let mut force_key = shared.keyframe.swap(false, Ordering::Relaxed);
    if shared.refresh.swap(false, Ordering::Relaxed) {
      match encoder.as_ref().and_then(|e| e.refresh_period()) {
        Some(p) => refresh_left = refresh_left.max(p),
        None => force_key = true
      }
    }
    // RFI: drop lost frames from the references and encode the next frame
    // at once (even a static screen), flagged as the point to resume at.
    let mut recovered_from = None;
    if let Some(from) = shared.invalidate.lock().unwrap().take() {
      match encoder.as_mut() {
        Some(e) if e.invalidation() => {
          let last = frame_id.wrapping_sub(1);
          let ok = from.wrapping_sub(encoder_base) as i32 >= 0 &&
            e.invalidate(
              from.wrapping_sub(encoder_base) as u64,
              last.wrapping_sub(encoder_base) as u64
            );
          if ok {
            recovered_from = Some(from);
          } else {
            log::debug!("can't invalidate frames {from}..={last}; sending a keyframe");
            force_key = true;
          }
        }
        _ => force_key = true
      }
    }
    let recovered = recovered_from.is_some();
    let now = Instant::now();
    if let Some(r) = cfg.refine &&
      refine_left == 0 &&
      !dirty.is_empty() &&
      last_cut.is_none_or(|t| now.duration_since(t) >= REFINE_AFTER_CUT) &&
      encoder.as_ref().is_some_and(|e| e.region_qp())
    {
      // Dirty cells that have been still long enough.
      let dirty_cells = dirty.cells();
      for (i, q) in refine_mask.cells_mut().iter_mut().enumerate() {
        *q = dirty_cells[i] && now.duration_since(cell_changed_at[i]) >= r.after;
      }
      // Not under tiles the viewer draws: they hide the video. Those cells
      // stay dirty, so they're sharpened once their tiles are dropped.
      if let Some(l) = &lossless {
        l.held_cells(&mut held_mask);
        refine_mask.subtract(&held_mask);
      }
      if !refine_mask.is_empty() {
        refine_left = r.frames;
        refine_cost = (0, refine_mask.coverage());
      }
    }
    // Passes copy their pixels here only while frames are compared on the
    // CPU (the copy is the next comparison's reference).
    let copy = !detector.active();
    // A screenshot: every tile now, whatever is moving, and faster (after
    // the pass in progress, if any).
    if shared.sharpen.swap(false, Ordering::Relaxed) && lossless.is_some() {
      sharpen_waiting = true;
    }
    if sharpen_waiting &&
      !tiles_busy &&
      let (Some(l), Some(ts)) = (lossless.as_mut(), tile_sender.as_mut()) &&
      frame_id != 0 &&
      encoder.is_some()
    {
      sharpen_waiting = false;
      match l.begin_all(frame, frame_id.wrapping_sub(1), copy) {
        Ok(Some(pass)) => {
          pass_start = now;
          ts.send(pass, addr);
        }
        Ok(None) => {}
        Err(e) => log::warn!("can't sharpen for a screenshot: {e:#}")
      }
    }
    if lossless.is_none() {
      sharpen_waiting = false;
    }
    if let (Some(l), Some(lc), Some(ts)) = (lossless.as_mut(), cfg.lossless, tile_sender.as_mut()) {
      // At most one pass start per quiet period: each reads the frame.
      if !ts.busy &&
        !pending &&
        refine_left == 0 &&
        frame_id != 0 &&
        encoder.is_some() &&
        now.duration_since(pass_start) >= lc.after &&
        l.ready(now, lc.after) &&
        last_cut.is_none_or(|t| now.duration_since(t) >= REFINE_AFTER_CUT)
      {
        // The last encoded frame is `frame`: its tiles match it exactly.
        match l.begin(frame, frame_id.wrapping_sub(1), now, lc.after, copy) {
          Ok(pass) => {
            pass_start = now;
            if let Some(pass) = pass {
              ts.send(pass, addr);
            }
          }
          Err(e) => {
            log::warn!("lossless tiles off: {e:#}");
            lossless = None;
          }
        }
      }
    }
    let tail_now = tail_until.is_some_and(|t| now < t) &&
      last_fresh_at.is_none_or(|t| now.duration_since(t) >= fresh_gap.mul_f32(1.5));
    let flush = (refresh_left > 0 || refine_left > 0 || tail_now) && now >= next_due;
    let fresh_ready = pending && now >= fresh_due && hold_until.is_none_or(|h| now >= h);
    // A failed encoder is reopened (with a keyframe) once its retry is due,
    // even if nothing else is.
    if recovery.waiting(now) ||
      (!force_key && !recovered && !flush && !fresh_ready && recovery.retry_at.is_none())
    {
      continue;
    }
    if pending {
      stats.waited(now_us().saturating_sub(frame.capture_us));
    }
    // A re-encode for a refresh wave (not a new frame), for the debug
    // overlay.
    let wave = refresh_left > 0 && !pending;
    let fresh = pending;
    refresh_left = refresh_left.saturating_sub(1);
    // Allow 10% early so frame timing jitter doesn't halve the rate.
    // Re-encodes go at the rate rate control expects, so they don't
    // overspend the bitrate.
    let fill = Duration::from_secs_f64(1.0 / rc_fps as f64).max(interval);
    if pending {
      fresh_due = now + interval.mul_f32(0.9);
      next_due = now + fill;
      // The encoded frame rate (not the source's: frame timing skips some).
      if let Some(t) = last_fresh_encode {
        let gap = now.duration_since(t);
        if gap < Duration::from_millis(40) {
          motion_gap = motion_gap.mul_f32(0.9) + gap.mul_f32(0.1);
        }
      }
      last_fresh_encode = Some(now);
      hold_until = None;
    } else {
      next_due = (next_due + fill).max(now + fill.mul_f32(0.9));
    }
    pending = false;

    if encoder.as_ref().is_none_or(|e| !e.matches(frame)) {
      drop(encoder.take()); // release the hardware session before opening a new one
      let e = match open_encoder(enc_cfg, frame) {
        Ok(e) => e,
        Err(e) => {
          recovery.failed(now, e.context("opening the encoder"))?;
          continue;
        }
      };
      recovery.opened();
      stats.report.encoder = e.name(enc_cfg.codec);
      let sc = StreamConfig {
        codec: enc_cfg.codec,
        width: frame.width as u16,
        height: frame.height as u16,
        fps: enc_cfg.fps as u16
      };
      *shared.config.lock().unwrap() = Some(sc);
      // Queued behind the old stream's frames: the viewer starts the new
      // stream after them.
      let to = shared.peer.lock().unwrap().as_mut().and_then(|peer| {
        let mut dg = Vec::new();
        let r = peer
          .session
          .send_control(Control::StreamConfig(sc), true, now_us(), &mut dg);
        r.is_ok().then(|| {
          datagrams.push(dg);
          peer.addr
        })
      });
      if let Some(to) = to {
        out.push(Lane::Video, to, false, &mut datagrams, &mut pool);
      }
      encoder = Some(e);
      shared
        .abr_settle_until_us
        .store(now_us() + ABR_SETTLE_ENCODER_US, Ordering::Relaxed);
      encoder_base = frame_id;
      applied_bps = enc_cfg.bitrate;
      // A new stream starts from a keyframe: nothing to compare with.
      detector.reset();
      rc_fps = enc_cfg.fps;
      rc_checked = now - Duration::from_secs(1);
      force_key = true;
    }
    let want = shared.target_bps.load(Ordering::Relaxed);
    if want < prev_want {
      last_cut = Some(now);
      refine_left = 0;
    }
    prev_want = want;
    // Refinement frames get a short burst of extra bitrate.
    let target = match cfg.refine {
      Some(r) if refine_left > 0 => (want as f64 * r.boost as f64) as u64,
      _ => want
    };
    // Follow the source's frame rate (re-checked each second; changes of
    // over 15% only).
    if now.duration_since(rc_checked) >= Duration::from_secs(1) {
      rc_checked = now;
      let want_fps = ((1.0 / motion_gap.as_secs_f64()).round() as u32).clamp(24, cap_fps);
      if want_fps.abs_diff(rc_fps) * 100 > rc_fps * 15 &&
        encoder.as_mut().unwrap().set_frame_rate(want_fps)
      {
        log::info!("rate control at {want_fps} fps (the source's frame rate)");
        rc_fps = want_fps;
      }
    }
    if target != applied_bps {
      let enc = encoder.as_mut().unwrap();
      if enc.set_bitrate(target) {
        applied_bps = target;
      } else if !abr_unsupported_logged {
        abr_unsupported_logged = true;
        log::info!("this encoder can't change bitrate live; adaptive bitrate is off");
      }
    }
    fragmenter.cfg.parity_ratio =
      f32::from_bits(shared.fec_ratio.load(Ordering::Relaxed)).max(cfg.parity_ratio);
    stats.target_bps = applied_bps;
    shared.video_bps.store(applied_bps, Ordering::Relaxed);
    out.fit_frames(applied_bps, rc_fps);
    stats.fec = fragmenter.cfg.parity_ratio;
    let enc = encoder.as_mut().unwrap();
    let refresh = enc.refresh_period().is_some();
    let mode = if enc.invalidation() {
      frame_flags::INVALIDATE
    } else {
      0
    };

    // Tiles move with scrolled content only for a viewer that moves them,
    // and not while a pass is in progress (its tiles may not have gone out:
    // the viewer would drop what the host thinks it moved).
    let want_moves = fresh &&
      !force_key &&
      !recovered &&
      !tiles_busy &&
      cfg.lossless.is_some_and(|c| c.moves) &&
      lossless.as_ref().is_some_and(|l| l.holds_any()) &&
      shared
        .peer
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|p| p.addr == addr && p.moves);
    // Each new frame is compared with the one before (on the GPU), which
    // beats the compositor's damage when there is one.
    let detected = if fresh {
      detector.detect(frame, want_moves)
    } else {
      None
    };
    // Where this frame changed, and where to spend its bits.
    match (&detected, &damage) {
      (Some(d), _) if !force_key && !recovered => changed.clone_from(&d.cells),
      (None, Some(rects)) if !force_key && !recovered => {
        changed.clear();
        for r in rects {
          changed.add(*r);
        }
      }
      _ => changed.fill()
    }
    dirty.union(&changed);
    for (i, &c) in changed.cells().iter().enumerate() {
      if c {
        cell_changed_at[i] = now;
      }
    }
    // What changes now isn't still any more: no point sharpening it.
    refine_mask.subtract(&changed);
    if refine_mask.is_empty() {
      refine_left = 0;
    }
    let refining = refine_left > 0 && !force_key && !recovered;
    let coverage = changed.coverage();
    let unknown = damage.is_none() && detected.is_none();
    // Tiles the viewer holds that this frame changes: it drops them before
    // showing the frame. After a loss, also those the lost frames changed.
    // Content that scrolled moves the tiles that showed it instead.
    prefix.clear();
    moves.clear();
    dropped.clear();
    if let Some(l) = lossless.as_mut() &&
      let Some(inv) = {
        l.encoding(frame_id);
        if force_key {
          l.changed(None, now)
        } else {
          let own = if !fresh {
            // A re-encode of the last frame (a recovery on a still screen,
            // say): the same picture, so it changes no tile itself. (With
            // GPU detection, passes keep no CPU copy to compare with, and
            // comparing would drop them all.)
            None
          } else if let Some(d) = &detected {
            // Exact (a recovery frame's too: what it changed itself).
            let (inv, mv) = l.changed_moved(&d.cells, &d.moves, now);
            moves = mv;
            inv
          } else {
            // Damage that's unknown or covers most of the frame (a recovery
            // frame counts as all of it; KWin's blur damages whole windows
            // when anything behind them changes) is checked against the
            // pixels, so it only drops tiles that really changed.
            let check = cfg.lossless.map_or(1.0, |c| c.diff_coverage);
            if unknown || coverage > check {
              let (inv, mv) = l.diff(frame, now, want_moves);
              moves = mv;
              inv
            } else {
              l.changed(Some(&changed), now)
            }
          };
          match recovered_from {
            Some(from) => Some(l.recovered(from, own)),
            None => own
          }
        }
      }
    {
      tiles::encode(&moves, &inv, &mut prefix);
      if let tiles::Invalidate::Tiles(list) = &inv &&
        !force_key &&
        !recovered
      {
        for &(c, r) in list {
          let (x, y) = (c as u32 * tiles::SIZE, r as u32 * tiles::SIZE);
          if x < frame.width && y < frame.height {
            dropped.add(crate::capture::Rect {
              x,
              y,
              w: tiles::SIZE.min(frame.width - x),
              h: tiles::SIZE.min(frame.height - y)
            });
          }
        }
      }
    } else if !moves.is_empty() {
      tiles::encode(&moves, &tiles::Invalidate::Tiles(Vec::new()), &mut prefix);
    }
    if !moves.is_empty() {
      log::trace!("frame {frame_id}: tiles moved {moves:?}");
    }

    // Where to spend this frame's bits. The viewer draws lossless tiles
    // over the video, so recovery frames and refresh waves (which re-encode
    // still regions, and are the big frames) spend little under them; tiles
    // this frame drops get a little more, so their unchanged parts don't
    // show coarse video.
    let held_any = match &lossless {
      Some(l) if recovered || wave => {
        l.held_cells(&mut held_mask);
        !held_mask.is_empty()
      }
      _ => false
    };
    if held_any {
      focus.fill();
      focus.subtract(&held_mask);
    }
    let calm = cfg.damage_qp.map_or(0, |d| d.1);
    let hint = match (cfg.refine, cfg.damage_qp) {
      (Some(r), _) if refining => {
        Some(QpHint { mask: &refine_mask, inside: r.delta, outside: calm })
      }
      _ if held_any && !force_key => {
        Some(QpHint { mask: &focus, inside: 0, outside: UNDER_TILES_QP })
      }
      (_, Some((inside, outside)))
        if (damage.is_some() || detected.is_some()) && !force_key && !recovered =>
      {
        changed.union(&dropped);
        Some(QpHint { mask: &changed, inside, outside })
      }
      _ if !dropped.is_empty() => Some(QpHint {
        mask: &dropped,
        inside: DROPPED_TILES_QP,
        outside: 0
      }),
      _ => None
    };

    // The viewer's debug overlay: where and why this frame is encoded, just
    // before it.
    {
      let mut guard = shared.peer.lock().unwrap();
      if let Some(peer) = guard.as_mut().filter(|p| p.addr == addr && p.debug_regions) {
        let (cols, rows) = changed.dims();
        let grid = |kind, mask: Option<&RegionMask>| match mask {
          Some(m) => FrameRegions::from_cells(
            frame_id,
            kind,
            MASK_CELL as u8,
            cols as u16,
            rows as u16,
            m.cells()
          ),
          None => FrameRegions {
            frame_id,
            kind,
            cell: MASK_CELL as u8,
            cols: cols as u16,
            rows: rows as u16,
            runs: Vec::new()
          }
        };
        let mut reports = Vec::new();
        // Where the pixels changed, if they were compared (64 px tiles),
        // rather than what the damage claimed.
        let diffed = lossless.as_mut().and_then(|l| l.take_diffed());
        let seen = diffed.as_ref().unwrap_or(&changed);
        if force_key {
          reports.push(grid(RegionKind::Keyframe, None));
        } else {
          if fresh && !seen.is_empty() {
            reports.push(grid(RegionKind::Changed, Some(seen)));
          }
          if refining {
            reports.push(grid(RegionKind::Refine, Some(&refine_mask)));
          } else if wave {
            reports.push(grid(RegionKind::Refresh, None));
          }
        }
        for r in reports {
          let mut dg = pool.pop().unwrap_or_default();
          if peer
            .session
            .send_control(Control::FrameRegions(r), false, now_us(), &mut dg)
            .is_ok()
          {
            datagrams.push(dg);
          }
        }
      }
    }
    if !datagrams.is_empty() {
      out.push(Lane::Video, addr, false, &mut datagrams, &mut pool);
    }

    // Parts go out the moment the encoder produces them (one per slice with
    // direct NVENC), so transmission overlaps the rest of the encode.
    let t0 = now_us();
    let mut encoded = 0usize;
    let mut part: u8 = 0;
    let mut frame_bytes = 0usize;
    let mut first_part_us = 0u64;
    let mut fec_err = None;
    let result = enc.encode(frame, force_key, hint.as_ref(), &mut |p: EncodedPart<
      '_
    >| {
      encoded += p.data.len();
      if part == 0 {
        first_part_us = now_us() - t0;
      }
      let mut flags = frame_flags::new(enc_cfg.codec, p.keyframe, refresh) | mode;
      if recovered {
        flags |= frame_flags::RECOVERED;
      }
      if p.last {
        flags |= frame_flags::LAST_PART;
      }
      if !prefix.is_empty() {
        flags |= frame_flags::TILES;
      }
      let data = if part == 0 && !prefix.is_empty() {
        joined.clear();
        joined.extend_from_slice(&prefix);
        joined.extend_from_slice(p.data);
        &joined[..]
      } else {
        p.data
      };
      {
        let mut guard = shared.peer.lock().unwrap();
        let Some(peer) = guard.as_mut().filter(|x| x.addr == addr) else {
          return;
        };
        let session = &mut peer.session;
        let mut seal_err = None;
        let r = fragmenter.fragment(frame_id, part, flags, frame.capture_us, data, |shard| {
          let mut dg = pool.pop().unwrap_or_default();
          match session.seal_video(shard, &mut dg) {
            Ok(()) => datagrams.push(dg),
            Err(e) => seal_err = Some(e)
          }
        });
        if let Err(e) = r {
          fec_err = Some(e);
          return;
        }
        if let Some(e) = seal_err {
          log::warn!("seal: {e}");
        }
      }
      // The send thread paces and sends; this thread goes on encoding.
      out.push(Lane::Video, addr, p.last, &mut datagrams, &mut pool);
      frame_bytes += p.data.len();
      shared
        .sent_bytes
        .fetch_add(p.data.len() as u64, Ordering::Relaxed);
      if p.last {
        if p.keyframe {
          log::debug!("keyframe {frame_id}: {} KiB", frame_bytes / 1024);
        }
        stats.record(
          frame_bytes,
          p.keyframe,
          now_us() - t0,
          first_part_us,
          part as u32 + 1,
          &out
        );
        if let Some(report) = stats.report.take(&out, stats.fec) {
          *shared.host_stats.lock().unwrap() = Some((report, Instant::now()));
        }
        frame_id = frame_id.wrapping_add(1);
        part = 0;
        frame_bytes = 0;
      } else {
        part = part.saturating_add(1);
      }
    });
    if let Some(e) = fec_err {
      return Err(e.into());
    }
    if let Err(e) = result {
      // Drop the encoder: the reopen path above runs next (after a delay),
      // sends the stream config (the viewer drops its lossless tiles) and
      // forces a keyframe, which invalidates every tile here too.
      encoder = None;
      let e = e.context(format!("encoding frame {frame_id}"));
      // Parts of this frame went out: its id is spent, and the viewer counts
      // the frame lost rather than mixing those parts with the next one's.
      if frame_bytes > 0 {
        frame_id = frame_id.wrapping_add(1);
      }
      recovery.failed(now, e)?;
      continue;
    }
    recovery.encoded();
    damage = Some(Vec::new());
    let qp = enc.last_qp();
    if trace_qp {
      log::info!(
        "frame {}: {} B, QP {}, {}, changed {:.0}%{}",
        frame_id.wrapping_sub(1),
        encoded,
        qp.map_or("?".into(), |q| q.to_string()),
        if force_key {
          "keyframe"
        } else if refining {
          "refine"
        } else if hint.is_some() {
          "region QP"
        } else {
          "plain"
        },
        coverage * 100.0,
        if unknown { " (unknown)" } else { "" }
      );
    }
    if refining {
      refine_left -= 1;
      refine_cost.0 += encoded;
      if refine_left == 0 {
        log::log!(
          if trace_qp {
            log::Level::Info
          } else {
            log::Level::Debug
          },
          "refined {:.0}% of the screen: {} KiB, last QP {}",
          refine_cost.1 * 100.0,
          refine_cost.0 / 1024,
          qp.map_or("?".into(), |q| q.to_string())
        );
        dirty.subtract(&refine_mask);
      }
    }
  }
}

#[cfg(test)]
mod timing_tests {
  use super::*;

  #[test]
  fn holds_a_frame_only_if_the_next_still_makes_the_refresh() {
    // Viewer refreshes every 16 ms at 1000, 1016, ...; frames take 6 ms
    // (+2 ms margin) to be ready; the source runs every 8 ms.
    let t = DisplayTiming {
      period_us: 16_000,
      vsync_us: 1_000_000,
      ready_us: 6_000
    };
    let ms = |m: u64| 1_000_000 + m * 1000;
    // Captured at +0: ready by +8 → refresh +16. The next (+8) is ready
    // by +16 → also refresh +16: hold this one.
    assert!(next_makes_same_refresh(&t, ms(0), 8_000));
    // Captured at +8: next (+16) would only make refresh +32: send.
    assert!(!next_makes_same_refresh(&t, ms(8), 8_000));
    // Refresh times before the reported one work too.
    assert!(next_makes_same_refresh(&t, ms(0) - 32_000, 8_000));
  }
}

#[cfg(test)]
mod pacer_tests {
  use super::*;

  #[test]
  fn burst_fits_a_full_vbv_frame() {
    let mut p = Pacer::new(200_000_000);
    p.fit_frames(20_000_000, 60);
    // 20 Mbps / 60 fps × 2 frames = 83 KB, +25%
    assert!((p.burst - 104_166.0).abs() < 1.0, "{}", p.burst);
    p.fit_frames(1_000_000, 60);
    assert_eq!(p.burst, MIN_BURST);
    // a full burst goes out without waiting
    let t = Instant::now();
    p.fit_frames(40_000_000, 60);
    p.tokens = p.burst;
    p.wait(200_000);
    assert!(t.elapsed() < Duration::from_millis(1));
  }
}

#[cfg(test)]
mod send_tests {
  use super::*;

  #[test]
  fn batched_sends_all_arrive_in_order() {
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let to = rx.local_addr().unwrap();
    // Read while sending: an unread socket's default buffer drops a burst.
    let reader = std::thread::spawn(move || {
      let mut got = Vec::new();
      let mut buf = [0u8; 2048];
      while got.len() < 150 {
        let Ok(n) = rx.recv(&mut buf) else { break };
        got.push((n, buf[0]));
      }
      got
    });
    std::thread::sleep(Duration::from_millis(50));
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let dgs: Vec<Vec<u8>> = (0..150u8).map(|i| vec![i; 1200]).collect();
    // ~1 Gbit/s: a few batches, paced
    let mut pacer = Pacer::new(1_000_000_000);
    send_all(&tx, &mut pacer, &dgs, to);
    let got = reader.join().unwrap();
    let want: Vec<(usize, u8)> = (0..150u8).map(|i| (1200, i)).collect();
    assert_eq!(got, want);
  }
}

#[cfg(test)]
mod encoder_recovery_tests {
  use super::*;
  use crate::capture::PixelLayout;

  /// Fails the first encodes (as many as `fail` says, across reopens), then
  /// works.
  struct Flaky {
    fail: Arc<AtomicU32>
  }

  impl VideoEncoder for Flaky {
    fn matches(&self, _: &Frame) -> bool {
      true
    }

    fn refresh_period(&self) -> Option<u32> {
      None
    }

    fn encode(
      &mut self, _: &Frame, force_keyframe: bool, _: Option<&QpHint<'_>>,
      emit: &mut dyn FnMut(EncodedPart<'_>)
    ) -> Result<()> {
      if self.fail.load(Ordering::Relaxed) > 0 {
        self.fail.fetch_sub(1, Ordering::Relaxed);
        anyhow::bail!("session invalidated");
      }
      emit(EncodedPart {
        data: &[0; 16],
        keyframe: force_keyframe,
        last: true
      });
      Ok(())
    }
  }

  #[derive(Default)]
  struct Run {
    /// When each open was tried (ms since the start).
    opens: Vec<u64>,
    /// Keyframe flag of each frame that went out.
    sent: Vec<bool>,
    recovery: EncoderRecovery
  }

  /// The video loop's encoder handling on simulated time (1 ms ticks): wait
  /// out a pending retry, open with a keyframe if there's no encoder,
  /// encode; a failure drops the encoder.
  fn run(encode_failures: u32, mut open_failures: u32, frames: usize) -> Result<Run> {
    let fail = Arc::new(AtomicU32::new(encode_failures));
    let frame = Frame {
      width: 64,
      height: 64,
      stride: 256,
      layout: PixelLayout::Bgrx,
      capture_us: 0,
      data: vec![0; 64 * 256],
      gpu: None,
      native: None,
      damage: None
    };
    let start = Instant::now();
    let mut r = Run::default();
    let mut encoder: Option<Box<dyn VideoEncoder>> = None;
    for ms in 1..60_000u64 {
      if r.sent.len() == frames {
        return Ok(r);
      }
      let now = start + Duration::from_millis(ms);
      if r.recovery.waiting(now) {
        continue;
      }
      let mut force_key = false;
      if encoder.is_none() {
        r.opens.push(ms);
        if open_failures > 0 {
          open_failures -= 1;
          r.recovery.failed(now, anyhow::anyhow!("no session"))?;
          continue;
        }
        encoder = Some(Box::new(Flaky { fail: fail.clone() }));
        r.recovery.opened();
        force_key = true;
      }
      let mut key = None;
      let result = encoder
        .as_mut()
        .unwrap()
        .encode(&frame, force_key, None, &mut |p| key = Some(p.keyframe));
      if let Err(e) = result {
        encoder = None;
        r.recovery.failed(now, e)?;
        continue;
      }
      r.recovery.encoded();
      r.sent.push(key.unwrap());
    }
    panic!("stalled");
  }

  #[test]
  fn encode_failures_reopen_with_a_keyframe_after_growing_delays() {
    let r = run(3, 0, 5).unwrap();
    // Opened at once, then reopened 50, 100 and 200 ms after each failure.
    assert_eq!(r.opens, [1, 51, 151, 351]);
    assert_eq!(r.sent, [true, false, false, false, false]);
    assert_eq!(r.recovery.failures, 0);
  }

  #[test]
  fn failed_opens_are_retried() {
    let r = run(0, 3, 2).unwrap();
    assert_eq!(r.opens, [1, 51, 151, 351]);
    assert_eq!(r.sent, [true, false]);
  }

  #[test]
  fn open_and_encode_failures_count_together() {
    // 2 failed opens + 2 failed encodes: recovers.
    let r = run(2, 2, 1).unwrap();
    assert_eq!(r.sent, [true]);
    // One more: the fifth failure in a row ends the loop.
    let e = run(3, 2, 1).err().unwrap();
    let msg = format!("{e:#}");
    assert!(msg.contains("failed 5 times"), "{msg}");
    assert!(msg.contains("session invalidated"), "{msg}");
  }

  #[test]
  fn persistent_failure_gives_up() {
    assert!(run(u32::MAX, 0, 1).is_err());
    assert!(run(0, u32::MAX, 1).is_err());
  }

  #[test]
  fn a_success_resets_the_count() {
    let t = Instant::now();
    let mut r = EncoderRecovery::default();
    for _ in 0..4 {
      r.failed(t, anyhow::anyhow!("x")).unwrap();
    }
    r.encoded();
    for _ in 0..4 {
      r.failed(t, anyhow::anyhow!("x")).unwrap();
    }
    assert!(r.failed(t, anyhow::anyhow!("x")).is_err());
  }

  #[test]
  fn gives_up_after_ten_seconds_without_an_encode() {
    let t = Instant::now();
    let mut r = EncoderRecovery::default();
    r.failed(t, anyhow::anyhow!("x")).unwrap();
    r.failed(t + Duration::from_secs(6), anyhow::anyhow!("x"))
      .unwrap();
    assert!(
      r.failed(t + Duration::from_millis(10_500), anyhow::anyhow!("x"))
        .is_err()
    );
  }
}

#[cfg(test)]
mod send_queue_tests {
  use super::*;

  #[test]
  fn video_cuts_in_ahead_of_tiles_and_each_lane_stays_in_order() {
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let to = rx.local_addr().unwrap();
    let reader = std::thread::spawn(move || {
      let mut got = Vec::new();
      let mut buf = [0u8; 2048];
      while got.len() < 210 {
        let Ok(_) = rx.recv(&mut buf) else { break };
        got.push((buf[0], buf[1]));
      }
      got
    });
    std::thread::sleep(Duration::from_millis(50));
    // 20 Mbit/s: the tiles take ~80 ms past the first burst.
    let sent = Arc::new(AtomicU64::new(0));
    let out = SendQueue::start(
      UdpSocket::bind("127.0.0.1:0").unwrap(),
      20_000_000,
      sent.clone()
    )
    .unwrap();
    let mut pool = Vec::new();
    let mut tiles: Vec<Vec<u8>> = (0..200u8).map(|i| [b't', i, 0, 0].repeat(300)).collect();
    out.push(Lane::Tiles, to, false, &mut tiles, &mut pool);
    assert!(tiles.is_empty());
    let mut video: Vec<Vec<u8>> = (0..10u8).map(|i| [b'v', i, 0, 0].repeat(300)).collect();
    out.push(Lane::Video, to, true, &mut video, &mut pool);
    let got = reader.join().unwrap();
    assert_eq!(got.len(), 210);
    // The frame went out as one run, ahead of most tiles.
    let first_video = got.iter().position(|&(l, _)| l == b'v').unwrap();
    let want: Vec<(u8, u8)> = (0..10).map(|i| (b'v', i)).collect();
    assert_eq!(got[first_video..first_video + 10], want[..]);
    assert!(first_video < 150, "video after {first_video} tiles");
    let tile_order: Vec<u8> = got
      .iter()
      .filter(|&&(l, _)| l == b't')
      .map(|&(_, i)| i)
      .collect();
    assert_eq!(tile_order, (0..200).collect::<Vec<u8>>());
    // Both batches come back for reuse, and the frame's send was measured.
    std::thread::sleep(Duration::from_millis(50));
    out.push(Lane::Video, to, false, &mut Vec::new(), &mut pool);
    assert_eq!(pool.len(), 210);
    assert!(out.take_stats().max_send_us > 0);
    assert_eq!(sent.load(Ordering::Relaxed), 200, "tile datagrams counted");
  }

  #[test]
  fn a_full_video_queue_waits_and_counts_it() {
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let to = rx.local_addr().unwrap();
    // 10 Mbit/s: each 144 KB frame takes ~60 ms past the first burst.
    let out = SendQueue::start(
      UdpSocket::bind("127.0.0.1:0").unwrap(),
      10_000_000,
      Arc::default()
    )
    .unwrap();
    let mut pool = Vec::new();
    let frame = || (0..120).map(|_| vec![0u8; 1200]).collect::<Vec<_>>();
    out.push(Lane::Video, to, true, &mut frame(), &mut pool);
    out.push(Lane::Video, to, true, &mut frame(), &mut pool);
    assert!(!out.has_room(Lane::Video));
    out.push(Lane::Video, to, true, &mut frame(), &mut pool);
    let s = out.take_stats();
    assert_eq!(s.full, 1);
    assert!(s.max_full_us > 20_000, "{s:?}");
    // The first frame was sent before the third went in.
    assert!(pool.len() >= 120);
    drop(rx);
  }
}
