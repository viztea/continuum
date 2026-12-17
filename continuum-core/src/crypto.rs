//! Noise_XX handshake + loss-tolerant transport.
//!
//! Viewer = initiator, host = responder. After the handshake each side knows
//! the peer's static public key, which the application pins / allow-lists.

use std::path::Path;

use snow::{Builder, HandshakeState, StatelessTransportState};
use thiserror::Error;

use crate::wire::kind;

pub const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"continuum/1";
const MAX_HS: usize = 512;

#[derive(Debug, Error)]
pub enum CryptoError {
  #[error("noise: {0}")]
  Noise(#[from] snow::Error),
  #[error("bad datagram")]
  BadDatagram,
  #[error("replayed or too-old packet")]
  Replay,
  #[error("io: {0}")]
  Io(#[from] std::io::Error)
}

fn params() -> snow::params::NoiseParams {
  NOISE_PARAMS.parse().expect("valid noise params")
}

/// Long-term X25519 static keypair.
#[derive(Clone)]
pub struct Identity {
  pub private: [u8; 32],
  pub public: [u8; 32]
}

impl Identity {
  pub fn generate() -> Self {
    let kp = Builder::new(params()).generate_keypair().expect("keygen");
    Self {
      private: kp.private.try_into().unwrap(),
      public: kp.public.try_into().unwrap()
    }
  }

  /// File format: 32 bytes private ‖ 32 bytes public. Created 0600.
  pub fn load_or_create(path: &Path) -> Result<Self, CryptoError> {
    if let Ok(bytes) = std::fs::read(path) {
      if bytes.len() == 64 {
        return Ok(Self {
          private: bytes[..32].try_into().unwrap(),
          public: bytes[32..].try_into().unwrap()
        });
      }
      log::warn!(
        "identity file {} is malformed; regenerating",
        path.display()
      );
    }
    let id = Self::generate();
    if let Some(dir) = path.parent() {
      std::fs::create_dir_all(dir)?;
    }
    let mut bytes = Vec::with_capacity(64);
    bytes.extend_from_slice(&id.private);
    bytes.extend_from_slice(&id.public);
    write_private(path, &bytes)?;
    Ok(id)
  }

  pub fn fingerprint(&self) -> String {
    fingerprint(&self.public)
  }
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
  use std::io::Write;
  use std::os::unix::fs::OpenOptionsExt;
  let mut f = std::fs::OpenOptions::new()
    .write(true)
    .create(true)
    .truncate(true)
    .mode(0o600)
    .open(path)?;
  f.write_all(bytes)
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
  std::fs::write(path, bytes)
}

/// Human-comparable short form of a public key: `ab12-cd34-ef56-7890`.
pub fn fingerprint(public: &[u8]) -> String {
  public[..8]
    .chunks(2)
    .map(|c| format!("{:02x}{:02x}", c[0], c[1]))
    .collect::<Vec<_>>()
    .join("-")
}

fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
  let mut v = Vec::with_capacity(1 + body.len());
  v.push(kind);
  v.extend_from_slice(body);
  v
}

/// Viewer side of the handshake.
pub struct Initiator {
  hs: HandshakeState
}

impl Initiator {
  /// Returns the initiator and the `HS_INIT` datagram to send.
  pub fn start(id: &Identity) -> Result<(Self, Vec<u8>), CryptoError> {
    let mut hs = Builder::new(params())
      .local_private_key(&id.private)?
      .prologue(PROLOGUE)?
      .build_initiator()?;
    let mut buf = [0u8; MAX_HS];
    let n = hs.write_message(&crate::wire::PROTOCOL_VERSION.to_le_bytes(), &mut buf)?;
    Ok((Self { hs }, frame(kind::HS_INIT, &buf[..n])))
  }

  /// Consumes `HS_RESP`, returns the `HS_FINAL` datagram and the transport.
  pub fn finish(mut self, datagram: &[u8]) -> Result<(Vec<u8>, Transport), CryptoError> {
    let body = match datagram.split_first() {
      Some((&kind::HS_RESP, b)) => b,
      _ => return Err(CryptoError::BadDatagram)
    };
    let mut payload = [0u8; MAX_HS];
    self.hs.read_message(body, &mut payload)?;
    let mut buf = [0u8; MAX_HS];
    let n = self.hs.write_message(&[], &mut buf)?;
    let t = Transport::from_handshake(self.hs)?;
    Ok((frame(kind::HS_FINAL, &buf[..n]), t))
  }
}

/// Host side of the handshake.
pub struct Responder {
  hs: HandshakeState
}

impl Responder {
  /// Consumes `HS_INIT`, returns the responder and the `HS_RESP` datagram.
  pub fn accept(id: &Identity, datagram: &[u8]) -> Result<(Self, Vec<u8>), CryptoError> {
    let body = match datagram.split_first() {
      Some((&kind::HS_INIT, b)) => b,
      _ => return Err(CryptoError::BadDatagram)
    };
    let mut hs = Builder::new(params())
      .local_private_key(&id.private)?
      .prologue(PROLOGUE)?
      .build_responder()?;
    let mut payload = [0u8; MAX_HS];
    let n = hs.read_message(body, &mut payload)?;
    if n < 2 || u16::from_le_bytes([payload[0], payload[1]]) != crate::wire::PROTOCOL_VERSION {
      return Err(CryptoError::BadDatagram);
    }
    let mut buf = [0u8; MAX_HS];
    let n = hs.write_message(&[], &mut buf)?;
    Ok((Self { hs }, frame(kind::HS_RESP, &buf[..n])))
  }

  /// Consumes `HS_FINAL`.
  pub fn finish(mut self, datagram: &[u8]) -> Result<Transport, CryptoError> {
    let body = match datagram.split_first() {
      Some((&kind::HS_FINAL, b)) => b,
      _ => return Err(CryptoError::BadDatagram)
    };
    let mut payload = [0u8; MAX_HS];
    self.hs.read_message(body, &mut payload)?;
    Transport::from_handshake(self.hs)
  }
}

/// Sliding-window replay protection over explicit 64-bit nonces.
#[derive(Debug, Default)]
pub struct ReplayWindow {
  highest: Option<u64>,
  bits: [u64; Self::WORDS]
}

impl ReplayWindow {
  pub const SIZE: u64 = (Self::WORDS * 64) as u64;
  const WORDS: usize = 16;

  fn bit(&self, n: u64) -> bool {
    let i = (n % Self::SIZE) as usize;
    self.bits[i / 64] & (1 << (i % 64)) != 0
  }

  fn set(&mut self, n: u64, v: bool) {
    let i = (n % Self::SIZE) as usize;
    if v {
      self.bits[i / 64] |= 1 << (i % 64);
    } else {
      self.bits[i / 64] &= !(1 << (i % 64));
    }
  }

  /// Would `n` be accepted? (Does not record it.)
  pub fn check(&self, n: u64) -> bool {
    match self.highest {
      None => true,
      Some(h) if n > h => true,
      Some(h) => h - n < Self::SIZE && !self.bit(n)
    }
  }

  /// Record `n` as seen. Call only after authentication succeeded.
  pub fn accept(&mut self, n: u64) {
    match self.highest {
      Some(h) if n <= h => self.set(n, true),
      prev => {
        let start = prev.map_or(0, |h| h + 1);
        if n - start >= Self::SIZE {
          self.bits = [0; Self::WORDS];
        } else {
          for k in start..n {
            self.set(k, false);
          }
        }
        self.set(n, true);
        self.highest = Some(n);
      }
    }
  }
}

/// Established encrypted channel. Each datagram: `[DATA][u64
/// nonce][ciphertext]`.
pub struct Transport {
  state: StatelessTransportState,
  send_nonce: u64,
  replay: ReplayWindow,
  remote_static: [u8; 32],
  /// Datagrams accepted, and one past the highest nonce seen: the gap
  /// between them over an interval is the loss (the sender's nonces count
  /// up by one per datagram).
  rx_count: u64,
  rx_end: u64
}

impl Transport {
  fn from_handshake(hs: HandshakeState) -> Result<Self, CryptoError> {
    let remote_static: [u8; 32] = hs
      .get_remote_static()
      .and_then(|k| k.try_into().ok())
      .ok_or(CryptoError::BadDatagram)?;
    Ok(Self {
      state: hs.into_stateless_transport_mode()?,
      send_nonce: 0,
      replay: ReplayWindow::default(),
      remote_static,
      rx_count: 0,
      rx_end: 0
    })
  }

  pub fn remote_static(&self) -> &[u8; 32] {
    &self.remote_static
  }

  /// Encrypt `plaintext` into a complete datagram written to `out` (cleared
  /// first).
  pub fn seal(&mut self, plaintext: &[u8], out: &mut Vec<u8>) -> Result<(), CryptoError> {
    let nonce = self.send_nonce;
    self.send_nonce += 1;
    out.clear();
    out.push(kind::DATA);
    out.extend_from_slice(&nonce.to_le_bytes());
    let start = out.len();
    out.resize(start + plaintext.len() + 16, 0);
    let n = self
      .state
      .write_message(nonce, plaintext, &mut out[start..])?;
    out.truncate(start + n);
    Ok(())
  }

  /// Decrypt a `DATA` datagram into `out` (cleared first).
  /// (datagrams received, one past the highest nonce) for loss measurement.
  pub fn rx_counters(&self) -> (u64, u64) {
    (self.rx_count, self.rx_end)
  }

  pub fn open(&mut self, datagram: &[u8], out: &mut Vec<u8>) -> Result<(), CryptoError> {
    if datagram.len() < 1 + 8 + 16 || datagram[0] != kind::DATA {
      return Err(CryptoError::BadDatagram);
    }
    let nonce = u64::from_le_bytes(datagram[1..9].try_into().unwrap());
    if !self.replay.check(nonce) {
      return Err(CryptoError::Replay);
    }
    let ct = &datagram[9..];
    out.clear();
    out.resize(ct.len(), 0);
    let n = self.state.read_message(nonce, ct, out)?;
    out.truncate(n);
    self.replay.accept(nonce);
    self.rx_count += 1;
    self.rx_end = self.rx_end.max(nonce + 1);
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn pair() -> (Transport, Transport) {
    let host = Identity::generate();
    let viewer = Identity::generate();
    let (init, m1) = Initiator::start(&viewer).unwrap();
    let (resp, m2) = Responder::accept(&host, &m1).unwrap();
    let (m3, vt) = init.finish(&m2).unwrap();
    let ht = resp.finish(&m3).unwrap();
    assert_eq!(vt.remote_static(), &host.public);
    assert_eq!(ht.remote_static(), &viewer.public);
    (vt, ht)
  }

  #[test]
  fn handshake_and_transport() {
    let (mut v, mut h) = pair();
    let mut dg = Vec::new();
    let mut pt = Vec::new();
    v.seal(b"hello", &mut dg).unwrap();
    h.open(&dg, &mut pt).unwrap();
    assert_eq!(pt, b"hello");
    assert!(matches!(h.open(&dg, &mut pt), Err(CryptoError::Replay)));
    let mut a = Vec::new();
    let mut b = Vec::new();
    h.seal(b"a", &mut a).unwrap();
    h.seal(b"b", &mut b).unwrap();
    v.open(&b, &mut pt).unwrap();
    v.open(&a, &mut pt).unwrap();
    assert_eq!(pt, b"a");
  }

  #[test]
  fn tamper_detected() {
    let (mut v, mut h) = pair();
    let mut dg = Vec::new();
    let mut pt = Vec::new();
    v.seal(b"hello", &mut dg).unwrap();
    let last = dg.len() - 1;
    dg[last] ^= 1;
    assert!(h.open(&dg, &mut pt).is_err());
    // a forged packet must not burn its nonce
    dg[last] ^= 1;
    h.open(&dg, &mut pt).unwrap();
  }

  #[test]
  fn replay_window() {
    let mut w = ReplayWindow::default();
    for n in [0, 5, 3, 2000, 1999] {
      assert!(w.check(n));
      w.accept(n);
      assert!(!w.check(n));
    }
    assert!(!w.check(5)); // fell out of window
    assert!(w.check(1500));
  }

  #[test]
  fn identity_persists() {
    let dir = std::env::temp_dir().join(format!("continuum-test-{}", std::process::id()));
    let p = dir.join("id.key");
    let a = Identity::load_or_create(&p).unwrap();
    let b = Identity::load_or_create(&p).unwrap();
    assert_eq!(a.public, b.public);
    std::fs::remove_dir_all(dir).unwrap();
  }
}
