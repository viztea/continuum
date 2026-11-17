//! Wire format. All integers little-endian.
//!
//! Datagram: `[u8 kind][...]` — see [`kind`]. `Data` datagrams decrypt to a
//! [`Message`].

use thiserror::Error;

use crate::input::{InputEvent, MouseButton};

pub const PROTOCOL_VERSION: u16 = 1;

/// Conservative UDP payload that fits a 1500-byte Ethernet MTU with headroom
/// for VPN/PPPoE encapsulation.
pub const DEFAULT_MAX_DATAGRAM: usize = 1400;

/// kind (1) + nonce (8) + AEAD tag (16)
pub const DATA_OVERHEAD: usize = 1 + 8 + 16;

/// Encoded size of a [`VideoShard`] header (including the message type byte).
pub const VIDEO_SHARD_HEADER: usize = 1 + 4 + 2 + 2 + 2 + 4 + 1 + 8;

/// Largest (even, as Reed-Solomon requires) shard payload for a datagram
/// budget.
pub const fn shard_bytes_for(max_datagram: usize) -> usize {
  (max_datagram - DATA_OVERHEAD - VIDEO_SHARD_HEADER) & !1
}

pub mod kind {
  pub const HS_INIT: u8 = 0x01;
  pub const HS_RESP: u8 = 0x02;
  pub const HS_FINAL: u8 = 0x03;
  pub const DATA: u8 = 0x10;
}

mod msg {
  pub const VIDEO: u8 = 0x01;
  pub const CONTROL: u8 = 0x02;
  pub const CONTROL_RELIABLE: u8 = 0x03;
  pub const ACK: u8 = 0x04;
  pub const PING: u8 = 0x05;
  pub const PONG: u8 = 0x06;
}

mod ctl {
  pub const STREAM_CONFIG: u8 = 1;
  pub const KEYFRAME_REQUEST: u8 = 2;
  pub const INPUT: u8 = 3;
  pub const FEEDBACK: u8 = 4;
  pub const DISCONNECT: u8 = 5;
}

mod inp {
  pub const KEY: u8 = 1;
  pub const BUTTON: u8 = 2;
  pub const MOVE_ABS: u8 = 3;
  pub const MOVE_REL: u8 = 4;
  pub const SCROLL: u8 = 5;
  pub const RELEASE_ALL: u8 = 6;
}

/// `VideoShard::flags`: bit 0 keyframe, bits 4..=7 codec. Carrying the codec
/// on every shard lets the viewer decode without waiting for a reliable
/// `StreamConfig`.
pub mod frame_flags {
  use super::Codec;

  pub const KEYFRAME: u8 = 1 << 0;
  const CODEC_SHIFT: u8 = 4;

  pub fn new(codec: Codec, keyframe: bool) -> u8 {
    ((codec as u8) << CODEC_SHIFT) | if keyframe { KEYFRAME } else { 0 }
  }

  pub fn codec(flags: u8) -> Option<Codec> {
    Codec::from_u8(flags >> CODEC_SHIFT)
  }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum WireError {
  #[error("truncated message")]
  Truncated,
  #[error("unknown message type {0:#04x}")]
  UnknownType(u8),
  #[error("invalid field value")]
  Invalid
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
  H264 = 1,
  Hevc = 2,
  Av1  = 3
}

impl Codec {
  pub fn from_u8(v: u8) -> Option<Self> {
    Some(match v {
      1 => Self::H264,
      2 => Self::Hevc,
      3 => Self::Av1,
      _ => return None
    })
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamConfig {
  pub codec: Codec,
  pub width: u16,
  pub height: u16,
  pub fps: u16
}

/// Periodic viewer → host report, drives bitrate/FEC adaptation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Feedback {
  pub shards_received: u32,
  pub frames_delivered: u32,
  pub frames_recovered: u32,
  pub frames_lost: u32,
  /// Mean decode time over the report interval.
  pub decode_us: u32
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Control {
  StreamConfig(StreamConfig),
  KeyframeRequest,
  Input(InputEvent),
  Feedback(Feedback),
  Disconnect
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoShard<'a> {
  pub frame_id: u32,
  pub shard_index: u16,
  pub data_shards: u16,
  pub parity_shards: u16,
  pub frame_len: u32,
  pub flags: u8,
  /// Host monotonic clock at capture.
  pub capture_us: u64,
  pub payload: &'a [u8]
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Message<'a> {
  Video(VideoShard<'a>),
  Control {
    reliable_seq: Option<u32>,
    control: Control
  },
  Ack {
    seq: u32
  },
  Ping {
    id: u32,
    t0: u64
  },
  Pong {
    id: u32,
    t0: u64,
    t1: u64
  }
}

// ---------------------------------------------------------------- encoding

trait Put {
  fn u8(&mut self, v: u8);
  fn u16(&mut self, v: u16);
  fn u32(&mut self, v: u32);
  fn u64(&mut self, v: u64);
  fn f32(&mut self, v: f32);
}

impl Put for Vec<u8> {
  fn u8(&mut self, v: u8) {
    self.push(v)
  }

  fn u16(&mut self, v: u16) {
    self.extend_from_slice(&v.to_le_bytes())
  }

  fn u32(&mut self, v: u32) {
    self.extend_from_slice(&v.to_le_bytes())
  }

  fn u64(&mut self, v: u64) {
    self.extend_from_slice(&v.to_le_bytes())
  }

  fn f32(&mut self, v: f32) {
    self.extend_from_slice(&v.to_le_bytes())
  }
}

struct Reader<'a> {
  buf: &'a [u8]
}

impl<'a> Reader<'a> {
  fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
    if self.buf.len() < n {
      return Err(WireError::Truncated);
    }
    let (h, t) = self.buf.split_at(n);
    self.buf = t;
    Ok(h)
  }

  fn u8(&mut self) -> Result<u8, WireError> {
    Ok(self.take(1)?[0])
  }

  fn u16(&mut self) -> Result<u16, WireError> {
    Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
  }

  fn u32(&mut self) -> Result<u32, WireError> {
    Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
  }

  fn u64(&mut self) -> Result<u64, WireError> {
    Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
  }

  fn f32(&mut self) -> Result<f32, WireError> {
    let v = f32::from_le_bytes(self.take(4)?.try_into().unwrap());
    if v.is_finite() {
      Ok(v)
    } else {
      Err(WireError::Invalid)
    }
  }

  fn rest(&mut self) -> &'a [u8] {
    std::mem::take(&mut self.buf)
  }
}

impl VideoShard<'_> {
  pub fn encode_header(&self, out: &mut Vec<u8>) {
    out.u8(msg::VIDEO);
    out.u32(self.frame_id);
    out.u16(self.shard_index);
    out.u16(self.data_shards);
    out.u16(self.parity_shards);
    out.u32(self.frame_len);
    out.u8(self.flags);
    out.u64(self.capture_us);
  }

  pub fn is_keyframe(&self) -> bool {
    self.flags & frame_flags::KEYFRAME != 0
  }
}

fn encode_input(e: &InputEvent, out: &mut Vec<u8>) {
  match *e {
    InputEvent::Key { usage, down } => {
      out.u8(inp::KEY);
      out.u16(usage);
      out.u8(down as u8);
    }
    InputEvent::Button { button, down } => {
      out.u8(inp::BUTTON);
      out.u8(button as u8);
      out.u8(down as u8);
    }
    InputEvent::MoveAbs { x, y } => {
      out.u8(inp::MOVE_ABS);
      out.f32(x);
      out.f32(y);
    }
    InputEvent::MoveRel { dx, dy } => {
      out.u8(inp::MOVE_REL);
      out.f32(dx);
      out.f32(dy);
    }
    InputEvent::Scroll { dx, dy, precise } => {
      out.u8(inp::SCROLL);
      out.f32(dx);
      out.f32(dy);
      out.u8(precise as u8);
    }
    InputEvent::ReleaseAll => out.u8(inp::RELEASE_ALL)
  }
}

fn decode_input(r: &mut Reader) -> Result<InputEvent, WireError> {
  Ok(match r.u8()? {
    inp::KEY => InputEvent::Key { usage: r.u16()?, down: r.u8()? != 0 },
    inp::BUTTON => InputEvent::Button {
      button: MouseButton::from_u8(r.u8()?).ok_or(WireError::Invalid)?,
      down: r.u8()? != 0
    },
    inp::MOVE_ABS => InputEvent::MoveAbs { x: r.f32()?, y: r.f32()? },
    inp::MOVE_REL => InputEvent::MoveRel { dx: r.f32()?, dy: r.f32()? },
    inp::SCROLL => InputEvent::Scroll { dx: r.f32()?, dy: r.f32()?, precise: r.u8()? != 0 },
    inp::RELEASE_ALL => InputEvent::ReleaseAll,
    t => return Err(WireError::UnknownType(t))
  })
}

fn encode_control(c: &Control, out: &mut Vec<u8>) {
  match c {
    Control::StreamConfig(s) => {
      out.u8(ctl::STREAM_CONFIG);
      out.u8(s.codec as u8);
      out.u16(s.width);
      out.u16(s.height);
      out.u16(s.fps);
    }
    Control::KeyframeRequest => out.u8(ctl::KEYFRAME_REQUEST),
    Control::Input(e) => {
      out.u8(ctl::INPUT);
      encode_input(e, out);
    }
    Control::Feedback(f) => {
      out.u8(ctl::FEEDBACK);
      out.u32(f.shards_received);
      out.u32(f.frames_delivered);
      out.u32(f.frames_recovered);
      out.u32(f.frames_lost);
      out.u32(f.decode_us);
    }
    Control::Disconnect => out.u8(ctl::DISCONNECT)
  }
}

fn decode_control(r: &mut Reader) -> Result<Control, WireError> {
  Ok(match r.u8()? {
    ctl::STREAM_CONFIG => Control::StreamConfig(StreamConfig {
      codec: Codec::from_u8(r.u8()?).ok_or(WireError::Invalid)?,
      width: r.u16()?,
      height: r.u16()?,
      fps: r.u16()?
    }),
    ctl::KEYFRAME_REQUEST => Control::KeyframeRequest,
    ctl::INPUT => Control::Input(decode_input(r)?),
    ctl::FEEDBACK => Control::Feedback(Feedback {
      shards_received: r.u32()?,
      frames_delivered: r.u32()?,
      frames_recovered: r.u32()?,
      frames_lost: r.u32()?,
      decode_us: r.u32()?
    }),
    ctl::DISCONNECT => Control::Disconnect,
    t => return Err(WireError::UnknownType(t))
  })
}

impl<'a> Message<'a> {
  pub fn encode(&self, out: &mut Vec<u8>) {
    match self {
      Message::Video(s) => {
        s.encode_header(out);
        out.extend_from_slice(s.payload);
      }
      Message::Control { reliable_seq: None, control } => {
        out.u8(msg::CONTROL);
        encode_control(control, out);
      }
      Message::Control { reliable_seq: Some(seq), control } => {
        out.u8(msg::CONTROL_RELIABLE);
        out.u32(*seq);
        encode_control(control, out);
      }
      Message::Ack { seq } => {
        out.u8(msg::ACK);
        out.u32(*seq);
      }
      Message::Ping { id, t0 } => {
        out.u8(msg::PING);
        out.u32(*id);
        out.u64(*t0);
      }
      Message::Pong { id, t0, t1 } => {
        out.u8(msg::PONG);
        out.u32(*id);
        out.u64(*t0);
        out.u64(*t1);
      }
    }
  }

  pub fn decode(buf: &'a [u8]) -> Result<Self, WireError> {
    let mut r = Reader { buf };
    Ok(match r.u8()? {
      msg::VIDEO => {
        let s = VideoShard {
          frame_id: r.u32()?,
          shard_index: r.u16()?,
          data_shards: r.u16()?,
          parity_shards: r.u16()?,
          frame_len: r.u32()?,
          flags: r.u8()?,
          capture_us: r.u64()?,
          payload: r.rest()
        };
        if s.data_shards == 0 ||
          s.shard_index as u32 >= s.data_shards as u32 + s.parity_shards as u32
        {
          return Err(WireError::Invalid);
        }
        Message::Video(s)
      }
      msg::CONTROL => Message::Control {
        reliable_seq: None,
        control: decode_control(&mut r)?
      },
      msg::CONTROL_RELIABLE => {
        let seq = r.u32()?;
        Message::Control {
          reliable_seq: Some(seq),
          control: decode_control(&mut r)?
        }
      }
      msg::ACK => Message::Ack { seq: r.u32()? },
      msg::PING => Message::Ping { id: r.u32()?, t0: r.u64()? },
      msg::PONG => Message::Pong { id: r.u32()?, t0: r.u64()?, t1: r.u64()? },
      t => return Err(WireError::UnknownType(t))
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn roundtrip(m: Message) {
    let mut buf = Vec::new();
    m.encode(&mut buf);
    assert_eq!(Message::decode(&buf).unwrap(), m);
  }

  #[test]
  fn roundtrips() {
    let payload = [1u8, 2, 3, 4];
    roundtrip(Message::Video(VideoShard {
      frame_id: 7,
      shard_index: 2,
      data_shards: 3,
      parity_shards: 1,
      frame_len: 4000,
      flags: frame_flags::KEYFRAME,
      capture_us: 123456789,
      payload: &payload
    }));
    roundtrip(Message::Control {
      reliable_seq: Some(9),
      control: Control::StreamConfig(StreamConfig {
        codec: Codec::Hevc,
        width: 3840,
        height: 2160,
        fps: 120
      })
    });
    roundtrip(Message::Control {
      reliable_seq: None,
      control: Control::Input(InputEvent::Scroll { dx: 0.0, dy: -120.0, precise: false })
    });
    roundtrip(Message::Control {
      reliable_seq: Some(1),
      control: Control::Input(InputEvent::Button { button: MouseButton::Right, down: true })
    });
    roundtrip(Message::Ack { seq: 42 });
    roundtrip(Message::Pong { id: 1, t0: 2, t1: 3 });
  }

  #[test]
  fn header_size_matches_constant() {
    let mut buf = Vec::new();
    VideoShard {
      frame_id: 0,
      shard_index: 0,
      data_shards: 1,
      parity_shards: 0,
      frame_len: 0,
      flags: 0,
      capture_us: 0,
      payload: &[]
    }
    .encode_header(&mut buf);
    assert_eq!(buf.len(), VIDEO_SHARD_HEADER);
    assert_eq!(shard_bytes_for(DEFAULT_MAX_DATAGRAM) % 2, 0);
  }

  #[test]
  fn rejects_garbage() {
    assert_eq!(Message::decode(&[]), Err(WireError::Truncated));
    assert_eq!(Message::decode(&[0xff]), Err(WireError::UnknownType(0xff)));
    assert!(Message::decode(&[msg::PING, 1]).is_err());
  }
}
