//! Viewer network client: handshake, host-key pinning, reassembly, control.
//!
//! One background thread receives and reassembles; input is sent directly
//! from the caller's thread (no queue hop) under a short session lock.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use continuum_core::audio::{AudioReceiver, AudioStats};
use continuum_core::clipboard::{self, ClipboardAssembler};
use continuum_core::crypto::{Identity, Initiator, fingerprint};
use continuum_core::fec::{CompleteFrame, Reassembler, ReassemblyEvent};
use continuum_core::input::InputEvent;
use continuum_core::session::{Incoming, Session};
use continuum_core::wire::{
  Codec, Control, CursorShapeChunk, CursorState, DisplayList, Feedback, FrameRegions, HostStats,
  StreamConfig, TileChunk, frame_flags, kind, tiles
};
use continuum_core::{net, now_us};

use crate::annexb::AccessUnit;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum State {
  Connecting   = 0,
  Connected    = 1,
  Disconnected = 2,
  Failed       = 3
}

pub struct Frame<'a> {
  pub codec: Codec,
  pub keyframe: bool,
  pub recovered: bool,
  /// The stream heals from loss by intra refresh (keep decoding after loss).
  pub refresh: bool,
  pub frame_id: u32,
  pub au: &'a AccessUnit,
  /// Host capture time mapped onto the local clock (None until clock sync).
  pub capture_local_us: Option<u64>,
  pub first_shard_us: u64,
  pub completed_us: u64
}

pub trait Handler: Send + 'static {
  fn state(&mut self, state: State, message: &str);
  fn stream_config(&mut self, _config: StreamConfig) {}
  /// The host's displays and which one is being streamed.
  fn displays(&mut self, _list: &DisplayList) {}
  /// A complete host cursor image (premultiplied BGRA). The host captures
  /// without the cursor; draw this one locally.
  fn cursor_shape(&mut self, _shape: &CursorShape) {}
  fn cursor_state(&mut self, _state: CursorState) {}
  /// The host's clipboard changed (`kind`: `clipboard::KIND_TEXT` /
  /// `KIND_PNG`).
  fn clipboard(&mut self, _kind: u8, _data: &[u8]) {}
  fn frame(&mut self, frame: &Frame<'_>);
  /// Draws lossless tiles (the host only sends them to viewers that do).
  fn wants_tiles(&self) -> bool {
    false
  }
  /// Exact pixels for the `w`×`h` region at (`x`, `y`) of the stream:
  /// tightly packed BGRA. Draw them instead of the video there until
  /// [`drop_tiles`](Self::drop_tiles) says otherwise.
  fn tile(&mut self, _x: u32, _y: u32, _w: u32, _h: u32, _bgra: &[u8]) {}
  /// Stop drawing these tiles (column, row of [`tiles::SIZE`] px tiles);
  /// `None`: all of them. Called before the frame that changes them.
  fn drop_tiles(&mut self, _tiles: Option<&[(u8, u8)]>) {}
  /// Can shift the tiles it draws ([`move_tiles`](Self::move_tiles)): the
  /// host then moves them with scrolled content instead of dropping them.
  fn moves_tiles(&self) -> bool {
    false
  }
  /// Content moved (scrolling), before the frame that shows it: shift the
  /// tile pixels drawn in `m`'s columns so rows `y .. y + h` show what rows
  /// `y - dy .. y + h - dy` showed (source and destination may overlap).
  /// Then, of the tiles the destination overlaps, draw exactly those in
  /// `keep` and drop those in `drop`.
  fn move_tiles(&mut self, _m: &tiles::Move, _keep: &[(u8, u8)], _drop: &[(u8, u8)]) {}
  /// Where and why the host encoded the frame delivered next (only while
  /// [`Client::set_debug_regions`] is on).
  fn regions(&mut self, _regions: &FrameRegions) {}
}

/// Why lossless tiles were dropped, since connecting (for a debug panel).
#[derive(Clone, Copy, Debug, Default)]
pub struct TileDrops {
  /// All of them: a frame was lost (it may have changed any tile).
  pub all_lost: u32,
  /// All of them: the host said so (keyframe, recovery, a frame it
  /// couldn't compare).
  pub all_host: u32,
  /// All of them: a new stream (size or display changed).
  pub all_stream: u32,
  /// Single tiles a frame changed.
  pub tiles: u32,
  /// Tiles kept by moves (scrolling) rather than dropped.
  pub moved: u32
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
  pub rtt_us: u64,
  pub fps: f32,
  pub mbps: f32,
  pub frames_lost: u32,
  pub frames_recovered: u32,
  pub frames_skipped: u32,
  /// Mean capture → fully-received, valid once clocks are synced.
  pub network_latency_us: u64,
  /// Mean first shard → frame complete.
  pub assembly_us: u64
}

struct Inner {
  socket: UdpSocket,
  session: Mutex<Option<Session>>,
  stats: Mutex<Stats>,
  decode_us: Mutex<(u64, u32)>,
  /// Host audio, pulled by the audio output; created on the first packet.
  audio: Mutex<Option<AudioReceiver>>,
  audio_enabled: AtomicBool,
  clipboard_enabled: AtomicBool,
  clipboard_serial: AtomicU32,
  /// Host's adaptive-bitrate target (0 until reported).
  target_bps: AtomicU32,
  /// The host's last report of its side, and when it came (`now_us`).
  host_stats: Mutex<Option<(HostStats, u64)>>,
  /// Ask the host for each frame's regions (a debug overlay).
  debug_regions: AtomicBool,
  tile_drops: Mutex<TileDrops>,
  stop: AtomicBool
}

pub struct Client {
  inner: Arc<Inner>,
  thread: Option<JoinHandle<()>>
}

const HANDSHAKE_ATTEMPTS: u32 = 10;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(500);
const IDLE_TIMEOUT_US: u64 = 5_000_000;

impl Client {
  pub fn connect(addr: &str, config_dir: &Path, handler: impl Handler) -> Result<Self> {
    let remote: SocketAddr = addr
      .to_socket_addrs()
      .with_context(|| format!("resolving {addr}"))?
      .next()
      .ok_or_else(|| anyhow!("{addr} did not resolve"))?;
    let bind: SocketAddr = if remote.is_ipv4() {
      "0.0.0.0:0".parse()?
    } else {
      "[::]:0".parse()?
    };
    let socket = net::bind_udp(bind, 8 << 20)?;
    socket.connect(remote)?;
    let identity = Identity::load_or_create(&config_dir.join("viewer.key"))?;
    let inner = Arc::new(Inner {
      socket,
      session: Mutex::new(None),
      stats: Mutex::new(Stats::default()),
      decode_us: Mutex::new((0, 0)),
      audio: Mutex::new(None),
      audio_enabled: AtomicBool::new(true),
      clipboard_enabled: AtomicBool::new(true),
      clipboard_serial: AtomicU32::new(0),
      target_bps: AtomicU32::new(0),
      host_stats: Mutex::new(None),
      debug_regions: AtomicBool::new(false),
      tile_drops: Mutex::new(TileDrops::default()),
      stop: AtomicBool::new(false)
    });
    let ctx = Ctx {
      inner: inner.clone(),
      identity,
      host_label: addr.to_string(),
      known_hosts: config_dir.join("known_hosts")
    };
    let thread = std::thread::Builder::new()
      .name("continuum-net".into())
      .spawn(move || ctx.run(handler))?;
    Ok(Self { inner, thread: Some(thread) })
  }

  fn send_control(&self, control: Control, reliable: bool) {
    let mut dg = Vec::with_capacity(64);
    {
      let mut guard = self.inner.session.lock().unwrap();
      let Some(session) = guard.as_mut() else {
        return;
      };
      if session
        .send_control(control, reliable, now_us(), &mut dg)
        .is_err()
      {
        return;
      }
    }
    let _ = self.inner.socket.send(&dg);
  }

  pub fn send_input(&self, ev: InputEvent) {
    // Motion is latest-wins; everything else must arrive.
    let reliable = !matches!(ev, InputEvent::MoveAbs { .. } | InputEvent::MoveRel { .. });
    self.send_control(Control::Input(ev), reliable);
  }

  /// Ask the host to stream another display (ids from [`Handler::displays`]).
  pub fn select_display(&self, id: u32) {
    self.send_control(Control::SelectDisplay { id }, true);
  }

  /// Report the video area (pixels) and backing scale so the host can size
  /// a virtual display to it.
  pub fn viewer_size(&self, width: u32, height: u32, scale: f32, refresh_hz: u16) {
    self.send_control(
      Control::ViewerSize(continuum_core::wire::ViewerSize { width, height, scale, refresh_hz }),
      true
    );
  }

  /// Report this display's refresh (period, the next refresh on the local
  /// clock) and capture → ready-to-present time, for frame timing. Sent
  /// once the clocks are synced.
  pub fn display_timing(&self, period_us: u32, next_vsync_local_us: u64, ready_us: u32) {
    let vsync = {
      let guard = self.inner.session.lock().unwrap();
      guard
        .as_ref()
        .and_then(|s| s.clock.local_to_remote(next_vsync_local_us))
    };
    if let Some(vsync_us) = vsync {
      self.send_control(
        Control::DisplayTiming(continuum_core::wire::DisplayTiming {
          period_us,
          vsync_us,
          ready_us
        }),
        false
      );
    }
  }

  /// Fill planar 48 kHz stereo output with host audio (silence when there
  /// is none). Called from the audio render thread.
  pub fn read_audio(&self, left: &mut [f32], right: &mut [f32]) {
    match self.inner.audio.lock().unwrap().as_mut() {
      Some(rx) => rx.read(left, right, continuum_core::now_us()),
      None => {
        left.fill(0.0);
        right.fill(0.0);
      }
    }
  }

  /// Mute (the host stops capturing and sending) or unmute host audio.
  pub fn set_audio_enabled(&self, enabled: bool) {
    self.inner.audio_enabled.store(enabled, Ordering::Relaxed);
    if !enabled && let Some(rx) = self.inner.audio.lock().unwrap().as_mut() {
      rx.reset();
    }
    self.send_control(Control::Audio { enabled }, true);
  }

  /// The host's current video bitrate target (bits/s; 0 = not reported).
  pub fn target_bitrate(&self) -> u32 {
    self.inner.target_bps.load(Ordering::Relaxed)
  }

  /// The host's side of the pipeline as it last reported it (about once a
  /// second); None from a host that doesn't report, or after 3 s without
  /// a report.
  pub fn host_stats(&self) -> Option<HostStats> {
    let g = self.inner.host_stats.lock().unwrap();
    let (stats, at) = g.as_ref()?;
    (now_us().saturating_sub(*at) < 3_000_000).then(|| stats.clone())
  }

  pub fn audio_stats(&self) -> Option<AudioStats> {
    self.inner.audio.lock().unwrap().as_ref().map(|r| r.stats())
  }

  /// Send local clipboard content (`clipboard::KIND_*`) to the host. Runs
  /// on its own thread, keeping at most `SEND_WINDOW` chunks unacked; a
  /// newer copy cancels one still being sent.
  pub fn send_clipboard(&self, kind: u8, data: Vec<u8>) {
    if !self.inner.clipboard_enabled.load(Ordering::Relaxed) ||
      data.len() > clipboard::max_size(kind)
    {
      return;
    }
    let serial = self
      .inner
      .clipboard_serial
      .fetch_add(1, Ordering::Relaxed)
      .wrapping_add(1);
    let inner = self.inner.clone();
    let _ = std::thread::Builder::new()
      .name("clipboard-send".into())
      .spawn(move || {
        for c in clipboard::chunks(serial, kind, &data) {
          let mut dg = Vec::with_capacity(1300);
          loop {
            if inner.clipboard_serial.load(Ordering::Relaxed) != serial ||
              inner.stop.load(Ordering::Relaxed)
            {
              return;
            }
            let mut guard = inner.session.lock().unwrap();
            let Some(session) = guard.as_mut() else {
              return;
            };
            if session.unacked() >= clipboard::SEND_WINDOW {
              drop(guard);
              std::thread::sleep(Duration::from_millis(2));
              continue;
            }
            let ok = session.send_control(c, true, now_us(), &mut dg).is_ok();
            drop(guard);
            if ok {
              let _ = inner.socket.send(&dg);
            }
            break;
          }
        }
      });
  }

  /// Turn clipboard sync on/off for this session (both directions).
  pub fn set_clipboard_sync(&self, enabled: bool) {
    self
      .inner
      .clipboard_enabled
      .store(enabled, Ordering::Relaxed);
    self.send_control(Control::ClipboardSync { enabled }, true);
  }

  /// Undo the host desktop's zoom (KWin's Zoom effect).
  pub fn reset_zoom(&self) {
    self.send_control(Control::ResetZoom, true);
  }

  /// Why lossless tiles were dropped, since connecting.
  pub fn tile_drops(&self) -> TileDrops {
    *self.inner.tile_drops.lock().unwrap()
  }

  /// Ask the host where and why it encodes each frame (for a debug
  /// overlay; see [`Handler::regions`]), or stop.
  pub fn set_debug_regions(&self, enabled: bool) {
    self.inner.debug_regions.store(enabled, Ordering::Relaxed);
    self.send_control(Control::DebugRegions { enabled }, true);
  }

  /// Ask for lossless tiles over the whole screen now (a screenshot).
  pub fn sharpen_all(&self) {
    self.send_control(Control::SharpenAll, true);
  }

  pub fn request_keyframe(&self) {
    self.send_control(Control::KeyframeRequest, true);
  }

  pub fn report_decode_time(&self, us: u64) {
    let mut d = self.inner.decode_us.lock().unwrap();
    d.0 += us;
    d.1 += 1;
  }

  pub fn stats(&self) -> Stats {
    *self.inner.stats.lock().unwrap()
  }
}

impl Drop for Client {
  fn drop(&mut self) {
    for _ in 0..3 {
      self.send_control(Control::Disconnect, false);
    }
    self.inner.stop.store(true, Ordering::Relaxed);
    if let Some(t) = self.thread.take() {
      let _ = t.join();
    }
  }
}

// ---------------------------------------------------------------- net thread

struct Ctx {
  inner: Arc<Inner>,
  identity: Identity,
  host_label: String,
  known_hosts: PathBuf
}

/// TOFU pinning: `known_hosts` lines are `<label> <hex public key>`.
fn check_pin(path: &Path, label: &str, key: &[u8; 32]) -> Result<()> {
  let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
  let existing = std::fs::read_to_string(path).unwrap_or_default();
  for line in existing.lines() {
    if let Some((l, k)) = line.split_once(' ') &&
      l == label
    {
      if k.trim() == hex {
        return Ok(());
      }
      bail!(
        "host key for {label} changed (now {}); remove its line from {} if this is expected",
        fingerprint(key),
        path.display()
      );
    }
  }
  if let Some(dir) = path.parent() {
    std::fs::create_dir_all(dir)?;
  }
  std::fs::write(path, format!("{existing}{label} {hex}\n"))?;
  log::info!("pinned new host {label} ({})", fingerprint(key));
  Ok(())
}

impl Ctx {
  fn run(self, mut handler: impl Handler) {
    let _rt = continuum_core::sched::promote("network");
    handler.state(State::Connecting, &self.host_label);
    match self.session_loop(&mut handler) {
      Ok(msg) => handler.state(State::Disconnected, &msg),
      Err(e) => handler.state(State::Failed, &format!("{e:#}"))
    }
  }

  fn handshake(&self) -> Result<(Session, Vec<u8>)> {
    let socket = &self.inner.socket;
    let mut buf = vec![0u8; 2048];
    for attempt in 0..HANDSHAKE_ATTEMPTS {
      if self.inner.stop.load(Ordering::Relaxed) {
        bail!("cancelled");
      }
      let (init, hello) = Initiator::start(&self.identity)?;
      socket.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
      // A host that isn't listening yet answers with ICMP port-unreachable,
      // which surfaces on the next send/recv of a connected UDP socket
      // (ECONNREFUSED, or EPIPE on macOS). Treat every error here as "retry".
      let n = match socket.send(&hello).and_then(|_| socket.recv(&mut buf)) {
        Ok(n) => n,
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
          log::debug!("handshake attempt {} timed out", attempt + 1);
          continue;
        }
        Err(e) => {
          log::debug!("handshake attempt {}: {e}", attempt + 1);
          std::thread::sleep(HANDSHAKE_TIMEOUT);
          continue;
        }
      };
      if buf[0] != kind::HS_RESP {
        continue;
      }
      let (finish, transport) = init.finish(&buf[..n])?;
      check_pin(
        &self.known_hosts,
        &self.host_label,
        transport.remote_static()
      )?;
      socket.send(&finish)?;
      return Ok((Session::new(transport, now_us()), finish));
    }
    bail!("no response from host after {HANDSHAKE_ATTEMPTS} attempts")
  }

  /// Frame `frame_id` moves content: shift the tiles drawn there (the host
  /// keeps the same tiles by the same rule).
  fn apply_move(
    &self, handler: &mut impl Handler, tile_in: &mut TileAssembler, m: &tiles::Move, frame_id: u32
  ) {
    match tile_in.moved(m, frame_id) {
      Some(tiles) if handler.moves_tiles() => {
        let keep: Vec<(u8, u8)> = tiles.iter().filter(|t| t.1).map(|t| t.0).collect();
        let lose: Vec<(u8, u8)> = tiles.iter().filter(|t| !t.1).map(|t| t.0).collect();
        log::trace!("frame {frame_id}: {m:?} keeps {}", keep.len());
        {
          let mut drops = self.inner.tile_drops.lock().unwrap();
          drops.moved += keep.len() as u32;
          drops.tiles += lose.len() as u32;
        }
        handler.move_tiles(m, &keep, &lose);
      }
      Some(tiles) => {
        // Never asked for (the host only moves tiles for viewers that can):
        // drop what it covers.
        let list: Vec<(u8, u8)> = tiles.iter().map(|t| t.0).collect();
        for t in &list {
          tile_in.held.remove(t);
        }
        self.inner.tile_drops.lock().unwrap().tiles += list.len() as u32;
        handler.drop_tiles(Some(&list));
      }
      None => {
        log::warn!("frame {frame_id}: tile move {m:?} doesn't fit the stream");
        self.inner.tile_drops.lock().unwrap().all_host += 1;
        tile_in.lost(frame_id);
        tile_in.held.clear();
        handler.drop_tiles(None);
      }
    }
  }

  fn session_loop(&self, handler: &mut impl Handler) -> Result<String> {
    let (session, finish) = self.handshake()?;
    let host_fp = fingerprint(session.remote_static());
    *self.inner.session.lock().unwrap() = Some(session);
    let socket = &self.inner.socket;
    socket.set_read_timeout(Some(Duration::from_millis(2)))?;

    let mut buf = vec![0u8; 65536];
    let mut plain = Vec::with_capacity(2048);
    let mut replies = Vec::new();
    let mut events = Vec::new();
    let mut ready = Vec::new();
    let mut cursor = CursorAssembler::default();
    let mut tile_in = TileAssembler::default();
    // RFI stream lost this frame (the oldest, if several): tiles stay until
    // the frame it resumes at says which the lost frames changed.
    let mut tiles_lost_at: Option<u32> = None;
    let mut tiles_ready: Vec<(TileChunk, Vec<u8>)> = Vec::new();
    // Region reports waiting for their frame.
    let mut regions: VecDeque<FrameRegions> = VecDeque::new();
    let wants_tiles = handler.wants_tiles();
    let mut clip_in = ClipboardAssembler::default();
    let mut reasm = Reassembler::default();
    let mut au = AccessUnit::default();
    let mut confirmed = false;
    let mut last_finish_us = now_us();
    let mut last_keyframe_req_us = 0u64;
    let mut last_refresh_req_us = 0u64;
    let test_drop = test_drop_schedule();
    let mut window = Window::new(now_us());
    let mut fb = FeedbackWindow::new(now_us(), &reasm);
    // Tile chunks received (for the host's tile rate).
    let mut tile_chunks: u32 = 0;

    loop {
      if self.inner.stop.load(Ordering::Relaxed) {
        return Ok("closed".into());
      }
      let received = socket.recv(&mut buf);
      let now = now_us();
      let mut config = None;
      let mut displays = None;
      let mut cursor_shape = None;
      let mut cursor_state = None;
      let mut clipboard_in = None;
      let mut disconnected = false;
      let mut ready_drop_all = false;

      {
        let mut guard = self.inner.session.lock().unwrap();
        let session = guard.as_mut().unwrap();
        replies.clear();
        match received {
          Ok(n) => match session.handle(&buf[..n], now, &mut plain, &mut replies) {
            Ok(incoming) => {
              if !confirmed {
                confirmed = true;
                handler.state(State::Connected, &host_fp);
                if wants_tiles {
                  let mut dg = Vec::new();
                  let moves = handler.moves_tiles();
                  if session
                    .send_control(
                      Control::LosslessTiles { enabled: true, moves },
                      true,
                      now,
                      &mut dg
                    )
                    .is_ok()
                  {
                    replies.push(dg);
                  }
                }
                if self.inner.debug_regions.load(Ordering::Relaxed) {
                  let mut dg = Vec::new();
                  if session
                    .send_control(Control::DebugRegions { enabled: true }, true, now, &mut dg)
                    .is_ok()
                  {
                    replies.push(dg);
                  }
                }
              }
              match incoming {
                Some(Incoming::Video(shard)) => {
                  window.bytes += n as u64;
                  // Fault injection for testing loss recovery.
                  let dropped = test_drop.is_some_and(|(every, len)| now % every < len);
                  if !dropped {
                    reasm.push(&shard, now, &mut events);
                  }
                }
                Some(Incoming::Audio(a)) => {
                  let dropped = test_drop.is_some_and(|(every, len)| now % every < len);
                  if !dropped && self.inner.audio_enabled.load(Ordering::Relaxed) {
                    let mut audio = self.inner.audio.lock().unwrap();
                    if audio.is_none() {
                      match AudioReceiver::new() {
                        Ok(rx) => *audio = Some(rx),
                        Err(e) => log::warn!("audio decoder: {e}")
                      }
                    }
                    if let Some(rx) = audio.as_mut() {
                      rx.push(a.seq, a.data, a.prev, now);
                    }
                  }
                }
                Some(Incoming::Control(Control::StreamConfig(c))) => config = Some(c),
                Some(Incoming::Control(Control::DisplayList(l))) => displays = Some(l),
                Some(Incoming::Control(Control::CursorShape(c))) => {
                  if let Some(shape) = cursor.push(c) {
                    cursor_shape = Some(shape);
                  }
                }
                Some(Incoming::Control(Control::CursorState(s))) => cursor_state = Some(s),
                Some(Incoming::Control(Control::Tile(t))) if wants_tiles => {
                  tile_chunks = tile_chunks.wrapping_add(1);
                  if let Some(done) = tile_in.push(t, now) {
                    tiles_ready.push(done);
                  }
                }
                Some(Incoming::Control(Control::TargetBitrate { bps })) => {
                  self.inner.target_bps.store(bps, Ordering::Relaxed);
                }
                Some(Incoming::Control(Control::FrameRegions(r))) => {
                  if self.inner.debug_regions.load(Ordering::Relaxed) {
                    // Frames that never arrive leave theirs behind.
                    if regions.len() >= 32 {
                      regions.pop_front();
                    }
                    regions.push_back(r);
                  }
                }
                Some(Incoming::Control(Control::HostStats(h))) => {
                  *self.inner.host_stats.lock().unwrap() = Some((h, now));
                }
                Some(Incoming::Control(Control::Clipboard(c))) => {
                  if let Some(content) = clip_in.push(c) &&
                    self.inner.clipboard_enabled.load(Ordering::Relaxed)
                  {
                    clipboard_in = Some(content);
                  }
                }
                Some(Incoming::Control(Control::Disconnect)) => disconnected = true,
                _ => {}
              }
            }
            Err(e) => log::debug!("dropped datagram: {e}")
          },
          Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
          // Transient ICMP errors (host restarting, route flaps): the idle
          // timeout below decides when the session is really gone.
          Err(e) => log::debug!("recv: {e}")
        }

        reasm.tick(now, &mut events);
        if let Err(e) = session.poll(now, &mut replies) {
          log::warn!("session poll: {e}");
        }

        // Ask for a keyframe on loss, and keep asking while blocked.
        // RFI stream that hasn't recovered in 400 ms (the host may not have
        // the references any more): fall back to a keyframe.
        let rfi_stuck = reasm
          .recovering_since()
          .is_some_and(|t| now.saturating_sub(t) > 400_000);
        let need_key = events
          .iter()
          .any(|e| matches!(e, ReassemblyEvent::NeedKeyframe)) ||
          ((rfi_stuck || (confirmed && reasm.awaiting_keyframe())) &&
            now - last_keyframe_req_us > 250_000);
        if need_key {
          last_keyframe_req_us = now;
          let mut dg = Vec::new();
          if session
            .send_control(Control::KeyframeRequest, true, now, &mut dg)
            .is_ok()
          {
            replies.push(dg);
          }
        }
        // RFI stream lost a frame: have the host drop it (and everything
        // after it) from its references.
        if let Some(from) = events
          .iter()
          .filter_map(|e| match e {
            ReassemblyEvent::NeedInvalidate(id) => Some(*id),
            _ => None
          })
          .min()
        {
          let mut dg = Vec::new();
          if session
            .send_control(Control::InvalidateFrames { from }, true, now, &mut dg)
            .is_ok()
          {
            replies.push(dg);
          }
        }
        // Self-healing stream lost a frame: ask for a refresh wave (cheap).
        if events
          .iter()
          .any(|e| matches!(e, ReassemblyEvent::NeedRefresh)) &&
          now - last_refresh_req_us > 100_000
        {
          last_refresh_req_us = now;
          let mut dg = Vec::new();
          if session
            .send_control(Control::RefreshRequest, true, now, &mut dg)
            .is_ok()
          {
            replies.push(dg);
          }
        }

        // Feedback every 200 ms drives the host's adaptive bitrate.
        if now - fb.start_us >= 200_000 {
          let mut dg = Vec::new();
          let mut report = fb.feedback(now, &reasm, &self.inner.decode_us);
          report.tile_chunks = wants_tiles.then_some(tile_chunks);
          if session
            .send_control(Control::Feedback(report), false, now, &mut dg)
            .is_ok()
          {
            replies.push(dg);
          }
          fb = FeedbackWindow::new(now, &reasm);
        }
        if now - window.start_us >= 1_000_000 {
          *self.inner.stats.lock().unwrap() = window.stats(now, &reasm, session);
          window = Window::new(now);
        }

        if !confirmed && now - last_finish_us > 100_000 {
          // HS_FINAL may have been lost; resend until the host talks to us.
          last_finish_us = now;
          replies.push(finish.clone());
        }
        if session.idle_us(now) > IDLE_TIMEOUT_US {
          bail!("host stopped responding");
        }
        for r in &replies {
          let _ = socket.send(r);
        }

        let rfi_lost: Vec<u32> = events
          .iter()
          .filter_map(|e| match e {
            ReassemblyEvent::NeedInvalidate(id) => Some(*id),
            _ => None
          })
          .collect();
        for ev in events.drain(..) {
          match ev {
            ReassemblyEvent::Frame(f) => {
              let capture_local_us = session.clock.remote_to_local(f.capture_us);
              window.record(&f, capture_local_us);
              fb.record(&f, capture_local_us);
              ready.push((f, capture_local_us));
            }
            ReassemblyEvent::Lost(id) => {
              log::debug!("frame {id} lost");
              // It may have changed tiles we draw. On an RFI stream the
              // picture holds still until the host resumes, and the frame
              // it resumes at lists what the lost ones changed. Otherwise
              // drop them all, and any tile older than it still in flight.
              if wants_tiles && rfi_lost.contains(&id) {
                if tiles_lost_at.is_none_or(|l| at_or_after(l, id)) {
                  tiles_lost_at = Some(id);
                }
              } else if wants_tiles {
                tile_in.lost(id);
                ready_drop_all = true;
              }
            }
            ReassemblyEvent::NeedKeyframe |
            ReassemblyEvent::NeedRefresh |
            ReassemblyEvent::NeedInvalidate(_) => {}
          }
        }
      }

      // Outside the session lock: decoding must never block input sends.
      if ready_drop_all {
        self.inner.tile_drops.lock().unwrap().all_lost += 1;
        tile_in.held.clear();
        handler.drop_tiles(None);
      }
      if let Some(c) = config &&
        wants_tiles
      {
        // New stream (size, display): no tile applies any more.
        self.inner.tile_drops.lock().unwrap().all_stream += 1;
        tile_in.reset();
        tile_in.size = Some((c.width as u32, c.height as u32));
        tiles_lost_at = None;
        handler.drop_tiles(None);
      }
      for (f, capture_local_us) in ready.drain(..) {
        let mut data = &f.data[..];
        if let Some(lost) = tiles_lost_at &&
          f.frame_id != lost &&
          at_or_after(f.frame_id, lost)
        {
          // The frame it resumes at. An older host doesn't list what the
          // lost frames changed (nor does a keyframe with no tiles held).
          tiles_lost_at = None;
          if f.flags & frame_flags::TILES == 0 {
            self.inner.tile_drops.lock().unwrap().all_lost += 1;
            tile_in.lost(f.frame_id);
            tile_in.held.clear();
            handler.drop_tiles(None);
          }
        }
        if f.flags & frame_flags::TILES != 0 {
          match tiles::decode(data) {
            Ok((moves, inv, rest)) => {
              data = rest;
              if wants_tiles {
                // Moves first: the list is of tiles changed after them.
                for m in &moves {
                  self.apply_move(handler, &mut tile_in, m, f.frame_id);
                }
                log::debug!("frame {}: drop tiles {inv:?}", f.frame_id);
                {
                  let mut drops = self.inner.tile_drops.lock().unwrap();
                  match &inv {
                    tiles::Invalidate::All => drops.all_host += 1,
                    tiles::Invalidate::Tiles(list) => drops.tiles += list.len() as u32
                  }
                }
                match &inv {
                  tiles::Invalidate::All => handler.drop_tiles(None),
                  tiles::Invalidate::Tiles(list) => handler.drop_tiles(Some(list))
                }
                tile_in.invalidated(&inv, f.frame_id);
              }
            }
            Err(e) => {
              log::warn!("frame {}: bad tile list: {e}", f.frame_id);
              continue;
            }
          }
        }
        // This frame's regions; older ones belong to frames that were lost.
        while let Some(r) = regions.front() {
          let age = f.frame_id.wrapping_sub(r.frame_id) as i32;
          if age < 0 {
            break;
          }
          let r = regions.pop_front().unwrap();
          if age == 0 {
            handler.regions(&r);
          }
        }
        deliver(handler, &f, data, capture_local_us, &mut au);
      }
      for (t, bgra) in tiles_ready.drain(..) {
        if tile_in.current(&t) {
          log::trace!("tile ({}, {}) of frame {}", t.col, t.row, t.frame_id);
          let (x, y) = (t.col as u32 * tiles::SIZE, t.row as u32 * tiles::SIZE);
          tile_in.held.insert((t.col, t.row));
          handler.tile(x, y, t.width as u32, t.height as u32, &bgra);
        }
      }
      if let Some(l) = displays {
        handler.displays(&l);
      }
      if let Some(s) = cursor_shape {
        handler.cursor_shape(&s);
      }
      if let Some((kind, data)) = clipboard_in.take() {
        handler.clipboard(kind, &data);
      }
      if let Some(s) = cursor_state {
        handler.cursor_state(s);
      }
      if let Some(c) = config {
        handler.stream_config(c);
      }
      if disconnected {
        return Ok("host closed the session".into());
      }
    }
  }
}

/// Reassembles lossless tiles and decides which may still be drawn: a tile
/// shows the content of its frame, so it's stale if a later frame changed
/// it (an invalidation strictly after its frame) or if a frame since it was
/// lost.
#[derive(Default)]
struct TileAssembler {
  /// (frame, col, row) → (bytes, received, first chunk time).
  partial: HashMap<(u32, u8, u8), (Vec<u8>, usize, u64)>,
  /// Per tile: the last frame that changed it.
  changed_at: HashMap<(u8, u8), u32>,
  /// Every tile changed at this frame (an `All` invalidation or a loss).
  all_changed_at: Option<u32>,
  /// Tiles handed to the handler and not dropped since: what a move keeps
  /// depends on them.
  held: HashSet<(u8, u8)>,
  /// The stream's size (moves are checked against it).
  size: Option<(u32, u32)>
}

/// Frame `a` is at or after frame `b` (ids wrap).
fn at_or_after(a: u32, b: u32) -> bool {
  a.wrapping_sub(b) as i32 >= 0
}

impl TileAssembler {
  /// Add a chunk; returns the tile and its pixels (BGRA) once complete.
  fn push(&mut self, t: TileChunk, now: u64) -> Option<(TileChunk, Vec<u8>)> {
    // Forget tiles that never completed (lost chunks).
    self
      .partial
      .retain(|_, (_, _, t0)| now.saturating_sub(*t0) < 2_000_000);
    if !self.current(&t) {
      return None;
    }
    let key = (t.frame_id, t.col, t.row);
    let entry = self
      .partial
      .entry(key)
      .or_insert_with(|| (vec![0; t.total as usize], 0, now));
    if entry.0.len() != t.total as usize {
      return None;
    }
    let end = t.offset as usize + t.data.len();
    entry.0[t.offset as usize..end].copy_from_slice(&t.data);
    entry.1 += t.data.len();
    if entry.1 < t.total as usize {
      return None;
    }
    let (data, ..) = self.partial.remove(&key)?;
    let px = t.width as usize * t.height as usize;
    let bgr = match zstd::bulk::decompress(&data, px * 3) {
      Ok(b) if b.len() == px * 3 => b,
      Ok(_) | Err(_) => {
        log::warn!("bad lossless tile ({}, {})", t.col, t.row);
        return None;
      }
    };
    let mut bgra = Vec::with_capacity(px * 4);
    for p in bgr.chunks_exact(3) {
      bgra.extend_from_slice(&[p[0], p[1], p[2], 255]);
    }
    Some((t, bgra))
  }

  /// No frame after the tile's has changed it (as far as we know).
  fn current(&self, t: &TileChunk) -> bool {
    let after = |at: u32| at_or_after(at, t.frame_id) && at != t.frame_id;
    !self.all_changed_at.is_some_and(after) &&
      !self
        .changed_at
        .get(&(t.col, t.row))
        .copied()
        .is_some_and(after)
  }

  fn invalidated(&mut self, inv: &tiles::Invalidate, frame_id: u32) {
    match inv {
      tiles::Invalidate::All => {
        self.all_changed_at = Some(frame_id);
        self.held.clear();
      }
      tiles::Invalidate::Tiles(list) => {
        for &t in list {
          self.changed_at.insert(t, frame_id);
          self.held.remove(&t);
        }
      }
    }
  }

  /// Frame `frame_id` moves content ([`tiles::Move`]): the tiles its
  /// destination overlaps, each with whether it stays drawn (the host
  /// applies the same rule), or None if it doesn't fit the stream. Copies
  /// of those tiles from older frames no longer apply.
  fn moved(&mut self, m: &tiles::Move, frame_id: u32) -> Option<Vec<((u8, u8), bool)>> {
    let (w, h) = self.size?;
    let held = &self.held;
    let tiles = m.apply(w, h, |c, r| held.contains(&(c, r)))?;
    for &(t, keep) in &tiles {
      self.changed_at.insert(t, frame_id);
      if keep {
        self.held.insert(t);
      } else {
        self.held.remove(&t);
      }
    }
    Some(tiles)
  }

  /// Frame `id` was lost: it may have changed any tile.
  fn lost(&mut self, id: u32) {
    if self.all_changed_at.is_none_or(|a| at_or_after(id, a)) {
      self.all_changed_at = Some(id);
    }
  }

  fn reset(&mut self) {
    *self = Self { size: self.size, ..Self::default() };
  }
}

pub struct CursorShape {
  pub serial: u32,
  pub width: u16,
  pub height: u16,
  pub hot_x: u16,
  pub hot_y: u16,
  pub bgra: Vec<u8>
}

/// Reassembles chunked cursor images; only the newest serial is kept.
#[derive(Default)]
struct CursorAssembler {
  current: Option<(CursorShape, Vec<bool>)>,
  /// Last shape delivered: late duplicate chunks of it are ignored.
  done: Option<u32>
}

impl CursorAssembler {
  fn push(&mut self, c: CursorShapeChunk) -> Option<CursorShape> {
    if self.done == Some(c.serial) {
      return None;
    }
    let total = c.width as usize * c.height as usize * 4;
    if self
      .current
      .as_ref()
      .is_none_or(|(s, _)| s.serial != c.serial)
    {
      let chunks = total.div_ceil(continuum_core::wire::CURSOR_CHUNK);
      let shape = CursorShape {
        serial: c.serial,
        width: c.width,
        height: c.height,
        hot_x: c.hot_x,
        hot_y: c.hot_y,
        bgra: vec![0; total]
      };
      self.current = Some((shape, vec![false; chunks]));
    }
    let (shape, got) = self.current.as_mut()?;
    let off = c.offset as usize;
    if off + c.data.len() > shape.bgra.len() {
      return None;
    }
    shape.bgra[off..off + c.data.len()].copy_from_slice(&c.data);
    if let Some(slot) = got.get_mut(off / continuum_core::wire::CURSOR_CHUNK) {
      *slot = true;
    }
    if !got.iter().all(|&g| g) {
      return None;
    }
    let (shape, _) = self.current.take()?;
    self.done = Some(shape.serial);
    Some(shape)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn tile_chunk(frame_id: u32, col: u8, data: &[u8], offset: usize, total: usize) -> TileChunk {
    TileChunk {
      frame_id,
      col,
      row: 0,
      width: 2,
      height: 1,
      total: total as u32,
      offset: offset as u32,
      data: data.to_vec()
    }
  }

  #[test]
  fn tiles_assemble_and_go_stale() {
    let z = zstd::bulk::compress(&[1, 2, 3, 4, 5, 6], 1).unwrap();
    let (a, b) = z.split_at(z.len() / 2);
    let mut t = TileAssembler::default();
    assert!(t.push(tile_chunk(10, 0, b, a.len(), z.len()), 0).is_none());
    let (chunk, bgra) = t.push(tile_chunk(10, 0, a, 0, z.len()), 0).unwrap();
    assert_eq!(bgra, [1, 2, 3, 255, 4, 5, 6, 255]);
    assert!(t.current(&chunk));
    // changed at its own frame: still the same content
    t.invalidated(&tiles::Invalidate::Tiles(vec![(0, 0)]), 10);
    assert!(t.current(&chunk));
    // changed later: stale, and a late arrival of an old copy is ignored
    t.invalidated(&tiles::Invalidate::Tiles(vec![(0, 0)]), 11);
    assert!(!t.current(&chunk));
    assert!(t.push(tile_chunk(10, 0, &z, 0, z.len()), 0).is_none());
    // other tiles unaffected; a loss makes everything older stale
    assert!(t.current(&tile_chunk(10, 1, &z, 0, z.len())));
    t.lost(12);
    assert!(!t.current(&tile_chunk(11, 1, &z, 0, z.len())));
    assert!(t.current(&tile_chunk(12, 1, &z, 0, z.len())));
    assert!(t.push(tile_chunk(13, 1, &z, 0, z.len()), 0).is_some());
  }

  #[test]
  fn moves_keep_drawn_tiles_and_reject_older_copies() {
    let z = zstd::bulk::compress(&[1, 2, 3, 4, 5, 6], 1).unwrap();
    let mut t = TileAssembler { size: Some((64, 256)), ..TileAssembler::default() };
    for r in 0..3u8 {
      t.held.insert((0, r));
    }
    // Rows 0..192 show 64..256: tile 0 comes from tile 1, 1 from 2, and 2
    // from 3 (not drawn).
    let m = tiles::Move { x: 0, y: 0, w: 64, h: 192, dy: -64 };
    assert_eq!(
      t.moved(&m, 20),
      Some(vec![((0, 0), true), ((0, 1), true), ((0, 2), false)])
    );
    assert!(t.held.contains(&(0, 0)) && !t.held.contains(&(0, 2)));
    // A copy of a moved tile from before the move is stale.
    let mut c = tile_chunk(19, 0, &z, 0, z.len());
    c.row = 1;
    assert!(!t.current(&c));
    // A move that doesn't fit the stream applies nothing.
    assert_eq!(t.moved(&tiles::Move { dy: 70, ..m }, 21), None);
  }

  #[test]
  fn feedback_loss_counts_video_only() {
    assert_eq!(video_loss_ppm((100, 90), (200, 180)), 100_000);
    assert_eq!(video_loss_ppm((0, 0), (10, 5)), 0, "too few to tell");
    assert_eq!(video_loss_ppm((0, 0), (100, 120)), 0, "late shards");
    assert_eq!(video_loss_ppm((u32::MAX - 9, 0), (90, 100)), 0);
  }

  #[test]
  fn cursor_chunks_assemble_in_any_order() {
    let mut a = CursorAssembler::default();
    let img: Vec<u8> = (0..32u32 * 32 * 4).map(|i| i as u8).collect();
    let mut chunks: Vec<CursorShapeChunk> = img
      .chunks(continuum_core::wire::CURSOR_CHUNK)
      .enumerate()
      .map(|(i, d)| CursorShapeChunk {
        serial: 7,
        width: 32,
        height: 32,
        hot_x: 1,
        hot_y: 2,
        offset: (i * continuum_core::wire::CURSOR_CHUNK) as u32,
        data: d.to_vec()
      })
      .collect();
    chunks.reverse();
    let dup = chunks[0].clone();
    let mut out = None;
    for c in chunks {
      if let Some(s) = a.push(c) {
        out = Some(s);
      }
    }
    let s = out.expect("complete");
    assert_eq!(s.bgra, img);
    assert_eq!((s.hot_x, s.hot_y), (1, 2));
    assert!(a.push(dup).is_none(), "late duplicate ignored");
  }
}

/// `CONTINUUM_TEST_DROP=<every_ms>:<for_ms>`: drop every video packet for
/// `for_ms` once per `every_ms` (testing loss recovery).
fn test_drop_schedule() -> Option<(u64, u64)> {
  let v = std::env::var("CONTINUUM_TEST_DROP").ok()?;
  let (every, len) = v.split_once(':')?;
  let every: u64 = every.parse().ok()?;
  let len: u64 = len.parse().ok()?;
  (every > 0 && len < every).then(|| {
    log::warn!("test loss injection: dropping {len} ms of video every {every} ms");
    (every * 1000, len * 1000)
  })
}

fn deliver(
  handler: &mut impl Handler, f: &CompleteFrame, data: &[u8], capture_local_us: Option<u64>,
  au: &mut AccessUnit
) {
  let Some(codec) = frame_flags::codec(f.flags) else {
    log::warn!("frame {} has no codec", f.frame_id);
    return;
  };
  AccessUnit::convert(codec, data, au);
  handler.frame(&Frame {
    codec,
    keyframe: f.is_keyframe(),
    recovered: f.recovered,
    refresh: frame_flags::is_refresh(f.flags),
    frame_id: f.frame_id,
    au,
    capture_local_us,
    first_shard_us: f.first_shard_us,
    completed_us: f.completed_us
  });
}

/// Adaptive-bitrate feedback window (~200 ms).
struct FeedbackWindow {
  start_us: u64,
  /// Video shards (expected, received) at the window start.
  video0: (u32, u32),
  /// Lowest capture → received of the window's frames.
  delay_min: Option<u64>
}

impl FeedbackWindow {
  fn new(start_us: u64, reasm: &Reassembler) -> Self {
    let s = reasm.stats;
    Self {
      start_us,
      video0: (s.shards_expected, s.shards_received),
      delay_min: None
    }
  }

  fn record(&mut self, f: &CompleteFrame, capture_local_us: Option<u64>) {
    if let Some(c) = capture_local_us {
      let d = f.completed_us.saturating_sub(c);
      self.delay_min = Some(self.delay_min.map_or(d, |m| m.min(d)));
    }
  }

  fn feedback(&self, now: u64, reasm: &Reassembler, decode: &Mutex<(u64, u32)>) -> Feedback {
    let s = reasm.stats;
    let mut d = decode.lock().unwrap();
    let decode_us = if d.1 > 0 {
      (d.0 / d.1 as u64) as u32
    } else {
      0
    };
    *d = (0, 0);
    Feedback {
      shards_received: s.shards_received,
      frames_delivered: s.frames_delivered,
      frames_recovered: s.frames_recovered,
      frames_lost: s.frames_lost,
      decode_us,
      interval_ms: ((now - self.start_us) / 1000) as u16,
      loss_ppm: video_loss_ppm(self.video0, (s.shards_expected, s.shards_received)),
      delay_us: self.delay_min.map_or(0, |d| d.min(u32::MAX as u64) as u32),
      tile_chunks: None
    }
  }
}

/// Video shard loss between two (expected, received) counts, in parts per
/// million. Only video counts: lossless tiles share the link, but losing
/// them must not lower the video bitrate (the host paces tiles on their own
/// loss). A part's shards count as expected at its first shard, and its
/// last ones may land in the next window, so a window can show more
/// received than expected: no loss then.
fn video_loss_ppm(from: (u32, u32), to: (u32, u32)) -> u32 {
  let expected = to.0.wrapping_sub(from.0) as u64;
  let got = to.1.wrapping_sub(from.1) as u64;
  // Too few shards make a meaningless percentage (2 of 12 lost is "17%"):
  // report loss only over enough traffic.
  if expected < 20 {
    return 0;
  }
  (expected.saturating_sub(got) * 1_000_000 / expected) as u32
}

/// One-second stats window.
struct Window {
  start_us: u64,
  bytes: u64,
  frames: u32,
  latency_sum: u64,
  latency_n: u32,
  assembly_sum: u64
}

impl Window {
  fn new(start_us: u64) -> Self {
    Self {
      start_us,
      bytes: 0,
      frames: 0,
      latency_sum: 0,
      latency_n: 0,
      assembly_sum: 0
    }
  }

  fn record(&mut self, f: &CompleteFrame, capture_local_us: Option<u64>) {
    self.frames += 1;
    self.assembly_sum += f.completed_us - f.first_shard_us;
    if let Some(c) = capture_local_us {
      self.latency_sum += f.completed_us.saturating_sub(c);
      self.latency_n += 1;
    }
  }

  fn stats(&self, now: u64, reasm: &Reassembler, session: &Session) -> Stats {
    let secs = (now - self.start_us) as f32 / 1e6;
    Stats {
      rtt_us: session.clock.rtt_us().unwrap_or(0),
      fps: self.frames as f32 / secs,
      mbps: self.bytes as f32 * 8.0 / secs / 1e6,
      frames_lost: reasm.stats.frames_lost,
      frames_recovered: reasm.stats.frames_recovered,
      frames_skipped: reasm.stats.frames_skipped,
      network_latency_us: self.latency_sum / self.latency_n.max(1) as u64,
      assembly_us: self.assembly_sum / self.frames.max(1) as u64
    }
  }
}
