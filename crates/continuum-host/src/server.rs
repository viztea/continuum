//! Threads:
//! - **video** (caller's thread): take latest frame → encode → FEC → seal →
//!   paced send
//! - **net**: handshakes, control messages, acks/pings, peer timeout
//! - **input**: injects viewer input through the platform sink

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use continuum_core::crypto::{Identity, Responder, fingerprint};
use continuum_core::fec::{FecConfig, Fragmenter};
use continuum_core::input::InputEvent;
use continuum_core::session::{Incoming, Session};
use continuum_core::wire::{Control, StreamConfig, frame_flags, kind, shard_bytes_for};
use continuum_core::{net, now_us};

use crate::capture::{Frame, Source};
use crate::encode::{Encoder, EncoderConfig};
use crate::input::InputSink;
use crate::trust::TrustStore;

pub struct ServerConfig {
  pub bind: SocketAddr,
  pub max_datagram: usize,
  pub parity_ratio: f32,
  pub pace_bps: u64
}

const PEER_TIMEOUT_US: u64 = 5_000_000;
const SOCKET_BUFFER: usize = 8 << 20;

struct Peer {
  addr: SocketAddr,
  session: Session
}

#[derive(Default)]
struct Shared {
  peer: Mutex<Option<Peer>>,
  keyframe: AtomicBool,
  config: Mutex<Option<StreamConfig>>
}

impl Shared {
  fn peer_addr(&self) -> Option<SocketAddr> {
    self.peer.lock().unwrap().as_ref().map(|p| p.addr)
  }
}

pub fn run(
  cfg: ServerConfig, enc_cfg: EncoderConfig, identity: Arc<Identity>, trust: TrustStore,
  source: Source, mut sink: Box<dyn InputSink>
) -> Result<()> {
  let socket = Arc::new(net::bind_udp(cfg.bind, SOCKET_BUFFER).context("binding UDP socket")?);
  log::info!(
    "listening on {} ({})",
    socket.local_addr()?,
    source.description
  );
  let shared = Arc::new(Shared::default());

  let (input_tx, input_rx) = mpsc::channel::<InputEvent>();
  std::thread::Builder::new()
    .name("input".into())
    .spawn(move || {
      for ev in input_rx {
        sink.handle(ev);
      }
    })?;

  {
    let socket = socket.clone();
    let shared = shared.clone();
    std::thread::Builder::new()
      .name("net".into())
      .spawn(move || net_loop(&socket, &shared, &identity, trust, &input_tx))?;
  }

  video_loop(&cfg, &enc_cfg, &socket, &shared, &source)
}

// ---------------------------------------------------------------- net thread

fn send(socket: &UdpSocket, dg: &[u8], to: SocketAddr) {
  if let Err(e) = socket.send_to(dg, to) {
    log::debug!("send_to {to}: {e}");
  }
}

fn net_loop(
  socket: &UdpSocket, shared: &Shared, identity: &Identity, mut trust: TrustStore,
  input: &mpsc::Sender<InputEvent>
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
              .replace(Peer { addr: from, session });
            if let Some(old) = old {
              log::info!("viewer {} replaced by {from}", old.addr);
            }
            let _ = input.send(InputEvent::ReleaseAll);
            shared.keyframe.store(true, Ordering::Relaxed);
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
              Some(Incoming::Control(Control::KeyframeRequest)) => {
                log::debug!("keyframe requested");
                shared.keyframe.store(true, Ordering::Relaxed);
              }
              Some(Incoming::Control(Control::Input(ev))) => {
                let _ = input.send(ev);
              }
              Some(Incoming::Control(Control::Feedback(f))) => {
                log::debug!("feedback {f:?} rtt {:?}us", peer.session.clock.rtt_us());
              }
              Some(Incoming::Control(Control::Disconnect)) => disconnect = true,
              _ => {}
            }
            for dg in &out {
              send(socket, dg, from);
            }
            if disconnect {
              log::info!("viewer {from} disconnected");
              *guard = None;
              let _ = input.send(InputEvent::ReleaseAll);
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
    if let Some(peer) = guard.as_mut() {
      out.clear();
      if let Err(e) = peer.session.poll(now, &mut out) {
        log::warn!("session poll: {e}");
      }
      for dg in &out {
        send(socket, dg, peer.addr);
      }
      if peer.session.idle_us(now) > PEER_TIMEOUT_US {
        log::info!("viewer {} timed out", peer.addr);
        *guard = None;
        let _ = input.send(InputEvent::ReleaseAll);
      }
    }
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

impl Pacer {
  fn new(bps: u64) -> Self {
    Self {
      bytes_per_sec: bps as f64 / 8.0,
      burst: 64.0 * 1024.0,
      tokens: 0.0,
      last: Instant::now()
    }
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

#[derive(Default)]
struct Stats {
  frames: u32,
  bytes: u64,
  keyframes: u32,
  encode_us: u64,
  max_encode_us: u64,
  since: Option<Instant>
}

impl Stats {
  fn record(&mut self, bytes: usize, key: bool, encode_us: u64) {
    self.frames += 1;
    self.bytes += bytes as u64;
    self.keyframes += key as u32;
    self.encode_us += encode_us;
    self.max_encode_us = self.max_encode_us.max(encode_us);
    let since = *self.since.get_or_insert_with(Instant::now);
    let secs = since.elapsed().as_secs_f64();
    if secs >= 5.0 {
      log::info!(
        "{:.1} fps, {:.1} Mbps, encode avg {:.2} ms / max {:.2} ms, {} keyframes",
        self.frames as f64 / secs,
        self.bytes as f64 * 8.0 / secs / 1e6,
        self.encode_us as f64 / self.frames.max(1) as f64 / 1000.0,
        self.max_encode_us as f64 / 1000.0,
        self.keyframes
      );
      *self = Self::default();
    }
  }
}

fn video_loop(
  cfg: &ServerConfig, enc_cfg: &EncoderConfig, socket: &UdpSocket, shared: &Shared, source: &Source
) -> Result<()> {
  let mut fragmenter = Fragmenter::new(FecConfig {
    shard_bytes: shard_bytes_for(cfg.max_datagram),
    parity_ratio: cfg.parity_ratio,
    min_parity: 1
  });
  let mut pacer = Pacer::new(cfg.pace_bps);
  let mut encoder: Option<Encoder> = None;
  let mut last: Option<Frame> = None;
  let mut frame_id: u32 = 0;
  let mut datagrams: Vec<Vec<u8>> = Vec::new();
  let mut pool: Vec<Vec<u8>> = Vec::new();
  let mut stats = Stats::default();
  // Compositors deliver at display refresh (e.g. 144 Hz); encode at most
  // `fps`, but always encode the newest frame once its slot comes due so the
  // end of a burst (then a static screen) isn't left stale.
  let interval = Duration::from_secs_f64(1.0 / enc_cfg.fps as f64);
  let mut next_due = Instant::now();
  let mut pending = false;

  loop {
    let wait = if pending {
      next_due.saturating_duration_since(Instant::now())
    } else {
      Duration::from_millis(20)
    };
    let fresh = source.slot.take(wait.max(Duration::from_micros(200)));
    if let Some(f) = fresh {
      pending = true;
      if let Some(old) = last.replace(f) {
        source.slot.recycle(old.data);
      }
    }
    let Some(addr) = shared.peer_addr() else {
      continue;
    };
    let Some(frame) = &last else { continue };

    // A static desktop produces no new frames; re-encode the last one when the
    // viewer needs a keyframe so it can recover.
    let mut force_key = shared.keyframe.swap(false, Ordering::Relaxed);
    let now = Instant::now();
    if !force_key && (!pending || now < next_due) {
      continue;
    }
    pending = false;
    // Allow 10% early so frame timing jitter doesn't halve the rate.
    next_due = (next_due + interval).max(now + interval.mul_f32(0.9));

    if encoder.as_ref().is_none_or(|e| !e.matches(frame)) {
      drop(encoder.take()); // release the hardware session before opening a new one
      let e = Encoder::open(enc_cfg, frame)?;
      let sc = StreamConfig {
        codec: enc_cfg.codec,
        width: frame.width as u16,
        height: frame.height as u16,
        fps: enc_cfg.fps as u16
      };
      *shared.config.lock().unwrap() = Some(sc);
      if let Some(peer) = shared.peer.lock().unwrap().as_mut() {
        let mut dg = Vec::new();
        if peer
          .session
          .send_control(Control::StreamConfig(sc), true, now_us(), &mut dg)
          .is_ok()
        {
          send(socket, &dg, peer.addr);
        }
      }
      encoder = Some(e);
      force_key = true;
    }
    let enc = encoder.as_mut().unwrap();

    let t0 = now_us();
    let mut packets: Vec<(Vec<u8>, bool)> = Vec::with_capacity(1);
    enc.encode(frame, force_key, |data, key| {
      packets.push((data.to_vec(), key))
    })?;
    let encode_us = now_us() - t0;

    for (data, key) in packets {
      let flags = frame_flags::new(enc_cfg.codec, key);
      {
        let mut guard = shared.peer.lock().unwrap();
        let Some(peer) = guard.as_mut().filter(|p| p.addr == addr) else {
          break;
        };
        let session = &mut peer.session;
        let mut seal_err = None;
        fragmenter.fragment(frame_id, flags, frame.capture_us, &data, |shard| {
          let mut dg = pool.pop().unwrap_or_default();
          match session.seal_video(shard, &mut dg) {
            Ok(()) => datagrams.push(dg),
            Err(e) => seal_err = Some(e)
          }
        })?;
        if let Some(e) = seal_err {
          log::warn!("seal: {e}");
        }
      }
      for dg in datagrams.drain(..) {
        pacer.wait(dg.len() + 28);
        send_retrying(socket, &dg, addr);
        pool.push(dg);
      }
      if key {
        log::debug!("keyframe {frame_id}: {} KiB", data.len() / 1024);
      }
      frame_id = frame_id.wrapping_add(1);
      stats.record(data.len(), key, encode_us);
    }
  }
}
