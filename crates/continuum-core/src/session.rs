//! Established-session logic on top of [`Transport`]: reliable control
//! messages (seq + ack + retransmit), ping/pong RTT and clock-offset tracking.
//! Sans-IO: callers move datagrams in and out.

use std::collections::VecDeque;

use crate::clock::ClockSync;
use crate::crypto::{CryptoError, ReplayWindow, Transport};
use crate::wire::{AudioPacket, Control, Message, VideoShard};

pub enum Incoming<'a> {
  Video(VideoShard<'a>),
  Audio(AudioPacket<'a>),
  Control(Control)
}

struct Pending {
  seq: u32,
  plaintext: Vec<u8>,
  last_sent_us: u64,
  attempts: u32
}

pub struct Session {
  transport: Transport,
  next_seq: u32,
  unacked: VecDeque<Pending>,
  reliable_seen: ReplayWindow,
  next_ping_id: u32,
  last_ping_us: Option<u64>,
  last_recv_us: u64,
  scratch: Vec<u8>,
  pub clock: ClockSync,
  pub ping_interval_us: u64,
  /// Give up on a reliable message after this many sends.
  pub max_attempts: u32
}

impl Session {
  pub fn new(transport: Transport, now_us: u64) -> Self {
    Self {
      transport,
      next_seq: 0,
      unacked: VecDeque::new(),
      reliable_seen: ReplayWindow::default(),
      next_ping_id: 0,
      last_ping_us: None,
      last_recv_us: now_us,
      scratch: Vec::with_capacity(2048),
      clock: ClockSync::default(),
      ping_interval_us: 250_000,
      max_attempts: 50
    }
  }

  pub fn remote_static(&self) -> &[u8; 32] {
    self.transport.remote_static()
  }

  /// (datagrams received, one past the highest nonce): over an interval,
  /// `1 - Δreceived / Δend` is the datagram loss.
  pub fn rx_counters(&self) -> (u64, u64) {
    self.transport.rx_counters()
  }

  /// Reliable messages sent but not acked yet (for pacing bulk transfers).
  pub fn unacked(&self) -> usize {
    self.unacked.len()
  }

  /// Microseconds since anything authentic was received.
  pub fn idle_us(&self, now_us: u64) -> u64 {
    now_us.saturating_sub(self.last_recv_us)
  }

  pub fn seal(&mut self, msg: &Message<'_>, out: &mut Vec<u8>) -> Result<(), CryptoError> {
    self.scratch.clear();
    msg.encode(&mut self.scratch);
    self.transport.seal(&self.scratch, out)
  }

  pub fn seal_video(
    &mut self, shard: &VideoShard<'_>, out: &mut Vec<u8>
  ) -> Result<(), CryptoError> {
    self.seal(&Message::Video(*shard), out)
  }

  pub fn seal_audio(
    &mut self, packet: &AudioPacket<'_>, out: &mut Vec<u8>
  ) -> Result<(), CryptoError> {
    self.seal(&Message::Audio(*packet), out)
  }

  /// Encode a control message into a datagram. Reliable messages are kept
  /// and retransmitted from [`poll`](Self::poll) until acked.
  pub fn send_control(
    &mut self, control: Control, reliable: bool, now_us: u64, out: &mut Vec<u8>
  ) -> Result<(), CryptoError> {
    if !reliable {
      return self.seal(&Message::Control { reliable_seq: None, control }, out);
    }
    let seq = self.next_seq;
    self.next_seq = self.next_seq.wrapping_add(1);
    let mut plaintext = Vec::with_capacity(32);
    Message::Control { reliable_seq: Some(seq), control }.encode(&mut plaintext);
    self.transport.seal(&plaintext, out)?;
    self
      .unacked
      .push_back(Pending { seq, plaintext, last_sent_us: now_us, attempts: 1 });
    Ok(())
  }

  /// Decrypt and dispatch one datagram. Protocol replies (acks, pongs) are
  /// appended to `replies`; application-level content is returned.
  pub fn handle<'p>(
    &mut self, datagram: &[u8], now_us: u64, plain: &'p mut Vec<u8>, replies: &mut Vec<Vec<u8>>
  ) -> Result<Option<Incoming<'p>>, CryptoError> {
    self.transport.open(datagram, plain)?;
    self.last_recv_us = now_us;
    let plain: &'p Vec<u8> = plain;
    let msg = match Message::decode(plain) {
      Ok(m) => m,
      Err(e) => {
        log::debug!("undecodable message: {e}");
        return Ok(None);
      }
    };
    Ok(match msg {
      Message::Video(s) => Some(Incoming::Video(s)),
      Message::Audio(a) => Some(Incoming::Audio(a)),
      Message::Control { reliable_seq: None, control } => Some(Incoming::Control(control)),
      Message::Control { reliable_seq: Some(seq), control } => {
        let mut ack = Vec::new();
        self.seal(&Message::Ack { seq }, &mut ack)?;
        replies.push(ack);
        if self.reliable_seen.check(seq as u64) {
          self.reliable_seen.accept(seq as u64);
          Some(Incoming::Control(control))
        } else {
          None
        }
      }
      Message::Ack { seq } => {
        self.unacked.retain(|p| p.seq != seq);
        None
      }
      Message::Ping { id, t0 } => {
        let mut pong = Vec::new();
        self.seal(&Message::Pong { id, t0, t1: now_us }, &mut pong)?;
        replies.push(pong);
        None
      }
      Message::Pong { t0, t1, .. } => {
        self.clock.add_sample(t0, t1, now_us);
        None
      }
    })
  }

  fn rto_us(&self) -> u64 {
    self
      .clock
      .rtt_us()
      .map_or(50_000, |r| (r * 2).clamp(10_000, 500_000))
  }

  /// Timers: retransmits and pings. Appends datagrams to `out`.
  pub fn poll(&mut self, now_us: u64, out: &mut Vec<Vec<u8>>) -> Result<(), CryptoError> {
    let rto = self.rto_us();
    let max = self.max_attempts;
    self.unacked.retain(|p| {
      if p.attempts >= max {
        log::warn!(
          "dropping reliable message {} after {} attempts",
          p.seq,
          p.attempts
        );
      }
      p.attempts < max
    });
    for p in self.unacked.iter_mut() {
      if now_us.saturating_sub(p.last_sent_us) >= rto {
        let mut dg = Vec::new();
        self.transport.seal(&p.plaintext, &mut dg)?;
        out.push(dg);
        p.last_sent_us = now_us;
        p.attempts += 1;
      }
    }
    if self
      .last_ping_us
      .is_none_or(|t| now_us.saturating_sub(t) >= self.ping_interval_us)
    {
      self.last_ping_us = Some(now_us);
      let id = self.next_ping_id;
      self.next_ping_id = id.wrapping_add(1);
      let mut dg = Vec::new();
      self.seal(&Message::Ping { id, t0: now_us }, &mut dg)?;
      out.push(dg);
    }
    Ok(())
  }

  /// Microseconds until [`poll`](Self::poll) has work to do.
  pub fn poll_timeout_us(&self, now_us: u64) -> u64 {
    let rto = self.rto_us();
    let ping = self
      .last_ping_us
      .map_or(0, |t| (t + self.ping_interval_us).saturating_sub(now_us));
    self
      .unacked
      .iter()
      .map(|p| (p.last_sent_us + rto).saturating_sub(now_us))
      .min()
      .unwrap_or(u64::MAX)
      .min(ping)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::crypto::{Identity, Initiator, Responder};
  use crate::input::InputEvent;

  fn pair() -> (Session, Session) {
    let (init, m1) = Initiator::start(&Identity::generate()).unwrap();
    let (resp, m2) = Responder::accept(&Identity::generate(), &m1).unwrap();
    let (m3, vt) = init.finish(&m2).unwrap();
    let ht = resp.finish(&m3).unwrap();
    (Session::new(vt, 0), Session::new(ht, 0))
  }

  #[test]
  fn reliable_retransmit_and_dedupe() {
    let (mut v, mut h) = pair();
    let key = Control::Input(InputEvent::Key { usage: 4, down: true });
    let mut dg = Vec::new();
    v.send_control(key.clone(), true, 0, &mut dg).unwrap();
    // first transmission lost; retransmit after RTO
    let mut out = Vec::new();
    v.poll(1_000, &mut out).unwrap(); // only a ping
    assert_eq!(out.len(), 1);
    out.clear();
    v.poll(60_000, &mut out).unwrap();
    assert_eq!(out.len(), 1);
    let mut plain = Vec::new();
    let mut replies = Vec::new();
    assert!(
      matches!(h.handle(&out[0], 60_000, &mut plain, &mut replies).unwrap(), Some(Incoming::Control(c)) if c == key)
    );
    // duplicate (original arrives late) is acked but not delivered twice
    assert!(
      h.handle(&dg, 60_100, &mut plain, &mut replies)
        .unwrap()
        .is_none()
    );
    assert_eq!(replies.len(), 2);
    for r in &replies {
      assert!(
        v.handle(r, 61_000, &mut plain, &mut Vec::new())
          .unwrap()
          .is_none()
      );
    }
    out.clear();
    v.poll(500_000, &mut out).unwrap();
    assert_eq!(out.len(), 1); // ping only, nothing left to retransmit
  }

  #[test]
  fn ping_measures_rtt() {
    let (mut v, mut h) = pair();
    let mut out = Vec::new();
    v.poll(1_000, &mut out).unwrap();
    let mut plain = Vec::new();
    let mut replies = Vec::new();
    h.handle(&out[0], 1_400, &mut plain, &mut replies).unwrap();
    v.handle(&replies[0], 1_800, &mut plain, &mut Vec::new())
      .unwrap();
    assert_eq!(v.clock.rtt_us(), Some(800));
  }
}
