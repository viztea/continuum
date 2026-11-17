//! Viewer network client: handshake, host-key pinning, reassembly, control.
//!
//! One background thread receives and reassembles; input is sent directly
//! from the caller's thread (no queue hop) under a short session lock.

use std::io::ErrorKind;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use continuum_core::crypto::{Identity, Initiator, fingerprint};
use continuum_core::fec::{CompleteFrame, Reassembler, ReassemblyEvent};
use continuum_core::input::InputEvent;
use continuum_core::session::{Incoming, Session};
use continuum_core::wire::{Codec, Control, Feedback, StreamConfig, frame_flags, kind};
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
  fn frame(&mut self, frame: &Frame<'_>);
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
    let mut reasm = Reassembler::default();
    let mut au = AccessUnit::default();
    let mut confirmed = false;
    let mut last_finish_us = now_us();
    let mut last_keyframe_req_us = 0u64;
    let mut window = Window::new(now_us());

    loop {
      if self.inner.stop.load(Ordering::Relaxed) {
        return Ok("closed".into());
      }
      let received = socket.recv(&mut buf);
      let now = now_us();
      let mut config = None;
      let mut disconnected = false;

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
              }
              match incoming {
                Some(Incoming::Video(shard)) => {
                  window.bytes += n as u64;
                  reasm.push(&shard, now, &mut events);
                }
                Some(Incoming::Control(Control::StreamConfig(c))) => config = Some(c),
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
        let need_key = events
          .iter()
          .any(|e| matches!(e, ReassemblyEvent::NeedKeyframe)) ||
          (confirmed && reasm.awaiting_keyframe() && now - last_keyframe_req_us > 250_000);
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

        if now - window.start_us >= 1_000_000 {
          let mut dg = Vec::new();
          let fb = window.feedback(&reasm, &self.inner.decode_us);
          if session
            .send_control(Control::Feedback(fb), false, now, &mut dg)
            .is_ok()
          {
            replies.push(dg);
          }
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

        for ev in events.drain(..) {
          match ev {
            ReassemblyEvent::Frame(f) => {
              let capture_local_us = session.clock.remote_to_local(f.capture_us);
              window.record(&f, capture_local_us);
              ready.push((f, capture_local_us));
            }
            ReassemblyEvent::Lost(id) => log::debug!("frame {id} lost"),
            ReassemblyEvent::NeedKeyframe => {}
          }
        }
      }

      // Outside the session lock: decoding must never block input sends.
      for (f, capture_local_us) in ready.drain(..) {
        deliver(handler, &f, capture_local_us, &mut au);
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

fn deliver(
  handler: &mut impl Handler, f: &CompleteFrame, capture_local_us: Option<u64>, au: &mut AccessUnit
) {
  let Some(codec) = frame_flags::codec(f.flags) else {
    log::warn!("frame {} has no codec", f.frame_id);
    return;
  };
  AccessUnit::convert(codec, &f.data, au);
  handler.frame(&Frame {
    codec,
    keyframe: f.is_keyframe(),
    recovered: f.recovered,
    frame_id: f.frame_id,
    au,
    capture_local_us,
    first_shard_us: f.first_shard_us,
    completed_us: f.completed_us
  });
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

  fn feedback(&self, reasm: &Reassembler, decode: &Mutex<(u64, u32)>) -> Feedback {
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
      decode_us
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
