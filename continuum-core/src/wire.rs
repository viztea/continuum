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
pub const VIDEO_SHARD_HEADER: usize = 1 + 4 + 1 + 2 + 2 + 2 + 4 + 1 + 8;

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
  pub const AUDIO: u8 = 0x07;
}

mod ctl {
  pub const STREAM_CONFIG: u8 = 1;
  pub const KEYFRAME_REQUEST: u8 = 2;
  pub const INPUT: u8 = 3;
  pub const FEEDBACK: u8 = 4;
  pub const DISCONNECT: u8 = 5;
  pub const DISPLAY_LIST: u8 = 6;
  pub const SELECT_DISPLAY: u8 = 7;
  pub const REFRESH_REQUEST: u8 = 8;
  pub const CURSOR_SHAPE: u8 = 9;
  pub const CURSOR_STATE: u8 = 10;
  pub const VIEWER_SIZE: u8 = 11;
  pub const AUDIO: u8 = 12;
  pub const RESET_ZOOM: u8 = 13;
  pub const CLIPBOARD: u8 = 14;
  pub const CLIPBOARD_SYNC: u8 = 15;
  pub const INVALIDATE_FRAMES: u8 = 16;
  pub const TARGET_BITRATE: u8 = 17;
  pub const TILE: u8 = 18;
  pub const LOSSLESS_TILES: u8 = 19;
  pub const DISPLAY_TIMING: u8 = 20;
  pub const SHARPEN_ALL: u8 = 21;
  pub const HOST_STATS: u8 = 22;
  pub const DEBUG_REGIONS: u8 = 23;
  pub const FRAME_REGIONS: u8 = 24;
}

mod inp {
  pub const KEY: u8 = 1;
  pub const BUTTON: u8 = 2;
  pub const MOVE_ABS: u8 = 3;
  pub const MOVE_REL: u8 = 4;
  pub const SCROLL: u8 = 5;
  pub const RELEASE_ALL: u8 = 6;
}

/// `VideoShard::flags`: bit 0 keyframe, bit 1 intra-refresh stream, bit 2
/// last part, bit 3 recovered (RFI), bits 4..=5 codec, bit 6 RFI stream.
/// Carrying the codec on every shard lets the viewer decode without waiting for
/// a reliable `StreamConfig`.
pub mod frame_flags {
  use super::Codec;

  pub const KEYFRAME: u8 = 1 << 0;
  /// The stream uses periodic intra refresh: after a loss the viewer keeps
  /// decoding and the picture heals within one refresh period, so no
  /// keyframe is needed.
  pub const REFRESH: u8 = 1 << 1;
  /// This part is the frame's last (frames can be sent progressively in
  /// parts, e.g. one per encoder slice, each with its own FEC block).
  pub const LAST_PART: u8 = 1 << 2;
  /// Reference-frame-invalidation stream: this frame references only frames
  /// the viewer has (it's the first one encoded after an
  /// `InvalidateFrames`), so decoding can resume here.
  pub const RECOVERED: u8 = 1 << 3;
  /// The stream recovers by reference-frame invalidation: after a loss the
  /// viewer skips frames until a `RECOVERED` one.
  pub const INVALIDATE: u8 = 1 << 6;
  /// The frame's data starts with a lossless-tile invalidation list
  /// ([`super::tiles`]) that comes before the bitstream.
  pub const TILES: u8 = 1 << 7;
  const CODEC_SHIFT: u8 = 4;
  const CODEC_MASK: u8 = 0b11;

  pub fn new(codec: Codec, keyframe: bool, refresh: bool) -> u8 {
    ((codec as u8) << CODEC_SHIFT) |
      if keyframe { KEYFRAME } else { 0 } |
      if refresh { REFRESH } else { 0 }
  }

  pub fn is_refresh(flags: u8) -> bool {
    flags & REFRESH != 0
  }

  pub fn codec(flags: u8) -> Option<Codec> {
    Codec::from_u8((flags >> CODEC_SHIFT) & CODEC_MASK)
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

  /// "H.264", "HEVC", "AV1".
  pub fn label(self) -> &'static str {
    match self {
      Self::H264 => "H.264",
      Self::Hevc => "HEVC",
      Self::Av1 => "AV1"
    }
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
  pub decode_us: u32,
  /// Length of the report interval.
  pub interval_ms: u16,
  /// Datagram loss over the interval (parts per million), from transport
  /// nonce gaps.
  pub loss_ppm: u32,
  /// Lowest host capture → frame received over the interval: a standing
  /// queue (host pacing, network) delays every frame, one big frame only
  /// itself. 0 when unknown (clocks not synced).
  pub delay_us: u32,
  /// Lossless tile chunks ([`Control::Tile`]) received so far (a running
  /// count, wrapping): the host compares it with what it sent and backs off
  /// tiles on their own loss. None from older viewers. Appended last, so
  /// older hosts ignore it.
  pub tile_chunks: Option<u32>
}

/// One capturable display on the host, in the host's desktop coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayInfo {
  pub id: u32,
  pub name: String,
  pub x: i32,
  pub y: i32,
  pub width: u32,
  pub height: u32,
  /// A host-side virtual output that follows the viewer's window size
  /// ([`Control::ViewerSize`]) instead of a physical monitor.
  pub is_virtual: bool
}

/// Viewer → host: the size of the viewer's video area in pixels and its
/// backing scale, so the host can size a virtual display to match.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewerSize {
  pub width: u32,
  pub height: u32,
  pub scale: f32,
  /// Refresh rate of the viewer's screen (Hz; 0 = unknown). A virtual
  /// display runs at this rate so frames land evenly on the viewer's
  /// refreshes.
  pub refresh_hz: u16
}

/// Host → viewer: what can be streamed and what currently is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisplayList {
  pub active: u32,
  pub displays: Vec<DisplayInfo>
}

/// One chunk of a host cursor image (premultiplied BGRA, top-down rows).
/// Shapes are split into chunks small enough for one datagram and sent
/// reliably, only when the shape changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorShapeChunk {
  /// Identifies the shape; chunks of the same serial assemble into one image.
  pub serial: u32,
  pub width: u16,
  pub height: u16,
  pub hot_x: u16,
  pub hot_y: u16,
  /// Byte offset of `data` within the full `width * height * 4` image.
  pub offset: u32,
  pub data: Vec<u8>
}

/// Bytes of cursor image per chunk (fits a 1400-byte datagram with headers).
pub const CURSOR_CHUNK: usize = 1200;

/// Part of a clipboard's contents (see [`crate::clipboard`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardChunk {
  /// Identifies one clipboard change; chunks of a serial assemble together.
  pub serial: u32,
  /// Content type ([`crate::clipboard::KIND_TEXT`]).
  pub kind: u8,
  pub total: u32,
  pub offset: u32,
  pub data: Vec<u8>
}

/// Bytes of clipboard content per chunk.
pub const CLIPBOARD_CHUNK: usize = 1200;

/// Part of one lossless tile: exact pixels for a region that has stopped
/// changing, drawn over the video until a frame changes it again (see
/// [`tiles`]). Sent unreliably: a lost tile only means that region keeps
/// the video picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileChunk {
  /// The frame whose content these pixels match.
  pub frame_id: u32,
  /// Tile column and row ([`tiles::SIZE`] px tiles).
  pub col: u8,
  pub row: u8,
  /// Tile size in pixels (smaller at the right and bottom edges).
  pub width: u8,
  pub height: u8,
  /// Compressed tile ([`tiles`] format) total size, and this chunk's offset.
  pub total: u32,
  pub offset: u32,
  pub data: Vec<u8>
}

/// Bytes of compressed tile per chunk.
pub const TILE_CHUNK: usize = 1200;

/// Lossless tiles: geometry, and the moves and invalidation list a frame
/// carries.
///
/// A tile is `SIZE`×`SIZE` pixels of the stream, compressed as zstd over
/// rows of 3-byte BGR pixels. A frame flagged [`frame_flags::TILES`] starts
/// with `u16 count` and `count` × (`u8 col`, `u8 row`): tiles it changes,
/// which the viewer must stop drawing before it shows the frame. `count ==
/// ALL` means every tile (no list follows).
///
/// For a viewer that can shift its tiles (`Control::LosslessTiles { moves:
/// true }`), the prefix may instead start with `u16 MOVES`, `u8 n` and `n`
/// [`Move`]s (`u16 x, y, w, h`, `i16 dy`), followed by the list as above.
/// The viewer applies the moves, in order, before the list. Older viewers
/// never ask for moves, so they never see this form.
pub mod tiles {
  use super::{Put, Reader, WireError};

  pub const SIZE: u32 = 64;
  pub const ALL: u16 = u16::MAX;
  /// The prefix starts with moves.
  pub const MOVES: u16 = u16::MAX - 1;
  /// Most moves a frame carries.
  pub const MAX_MOVES: usize = 255;

  /// Which tiles a frame invalidates.
  #[derive(Clone, Debug, PartialEq, Eq)]
  pub enum Invalidate {
    All,
    Tiles(Vec<(u8, u8)>)
  }

  /// Content that moved vertically (scrolling): in this frame, rows `y ..
  /// y + h` of columns `x .. x + w` show what rows `y - dy .. y + h - dy`
  /// showed before it. `x` and `w` follow the tile columns (`w` may end at
  /// the frame's edge).
  ///
  /// Both sides apply the same rule ([`Move::apply`]): the viewer shifts the
  /// tile pixels it draws there, and of the tiles the destination overlaps,
  /// one stays drawn iff it lies wholly inside the destination and every
  /// tile its source covers was drawn; the others are dropped.
  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub struct Move {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub dy: i16
  }

  impl Move {
    /// First source row.
    pub fn src_y(&self) -> i32 {
      self.y as i32 - self.dy as i32
    }

    /// Fits a `width`×`height` frame (source included) and moves something.
    pub fn valid(&self, width: u32, height: u32) -> bool {
      let src = self.src_y();
      self.w > 0 &&
        self.h > 0 &&
        self.dy != 0 &&
        self.x as u32 + self.w as u32 <= width &&
        self.y as u32 + self.h as u32 <= height &&
        src >= 0 &&
        src as u32 + self.h as u32 <= height &&
        width.div_ceil(SIZE) <= 256 &&
        height.div_ceil(SIZE) <= 256
    }

    /// The tiles the destination overlaps, each with whether it stays drawn
    /// (`held`: whether a tile is drawn before the move). None if the move
    /// doesn't fit the frame.
    pub fn apply(
      &self, width: u32, height: u32, held: impl Fn(u8, u8) -> bool
    ) -> Option<Vec<((u8, u8), bool)>> {
      if !self.valid(width, height) {
        return None;
      }
      let (x0, x1) = (self.x as u32, self.x as u32 + self.w as u32);
      let (y0, y1) = (self.y as u32, self.y as u32 + self.h as u32);
      let dy = self.dy as i32;
      let mut out = Vec::new();
      for r in y0 / SIZE..y1.div_ceil(SIZE) {
        for c in x0 / SIZE..x1.div_ceil(SIZE) {
          let (ax0, ax1) = (c * SIZE, ((c + 1) * SIZE).min(width));
          let (ay0, ay1) = (r * SIZE, ((r + 1) * SIZE).min(height));
          let inside = ax0 >= x0 && ax1 <= x1 && ay0 >= y0 && ay1 <= y1;
          let keep = inside && {
            // Source rows of this tile, and the tiles they lie in.
            let (s0, s1) = (ay0 as i32 - dy, ay1 as i32 - dy);
            (s0 as u32 / SIZE..=(s1 - 1) as u32 / SIZE).all(|sr| held(c as u8, sr as u8))
          };
          out.push(((c as u8, r as u8), keep));
        }
      }
      Some(out)
    }
  }

  /// Write the prefix for `moves` and `inv` (put it before the bitstream).
  /// Moves only for a viewer that asked for them.
  pub fn encode(moves: &[Move], inv: &Invalidate, out: &mut Vec<u8>) {
    if !moves.is_empty() {
      let n = moves.len().min(MAX_MOVES);
      out.u16(MOVES);
      out.u8(n as u8);
      for m in &moves[..n] {
        out.u16(m.x);
        out.u16(m.y);
        out.u16(m.w);
        out.u16(m.h);
        out.u16(m.dy as u16);
      }
    }
    match inv {
      Invalidate::All => out.u16(ALL),
      Invalidate::Tiles(t) => {
        let n = t.len().min(MOVES as usize - 1);
        out.u16(n as u16);
        for &(c, r) in &t[..n] {
          out.u8(c);
          out.u8(r);
        }
      }
    }
  }

  /// Split a `TILES`-flagged frame's data into the moves, the list and the
  /// bitstream.
  #[allow(clippy::type_complexity)]
  pub fn decode(data: &[u8]) -> Result<(Vec<Move>, Invalidate, &[u8]), WireError> {
    let mut r = Reader { buf: data };
    let mut n = r.u16()?;
    let mut moves = Vec::new();
    if n == MOVES {
      for _ in 0..r.u8()? {
        moves.push(Move {
          x: r.u16()?,
          y: r.u16()?,
          w: r.u16()?,
          h: r.u16()?,
          dy: r.u16()? as i16
        });
      }
      n = r.u16()?;
    }
    let inv = if n == ALL {
      Invalidate::All
    } else if n == MOVES {
      return Err(WireError::Invalid);
    } else {
      let list = r.take(n as usize * 2)?;
      Invalidate::Tiles(list.chunks_exact(2).map(|p| (p[0], p[1])).collect())
    };
    Ok((moves, inv, r.rest()))
  }
}

/// Why the host encoded part of a frame, for the viewer's debug overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RegionKind {
  /// The screen changed there.
  Changed  = 0,
  /// Re-encoded at higher quality once it stopped changing (refinement).
  Refine   = 1,
  /// Part of an intra-refresh wave (recovery from loss); the host doesn't
  /// know which part, so the whole frame.
  Refresh  = 2,
  /// A keyframe: the whole frame.
  Keyframe = 3
}

impl RegionKind {
  fn from_u8(v: u8) -> Option<Self> {
    Some(match v {
      0 => Self::Changed,
      1 => Self::Refine,
      2 => Self::Refresh,
      3 => Self::Keyframe,
      _ => return None
    })
  }
}

/// Most runs a [`FrameRegions`] carries (keeps it within one datagram).
pub const MAX_REGION_RUNS: usize = 200;

/// Host → viewer, while the viewer's debug overlay asks for it
/// (`Control::DebugRegions`): where and why a frame was encoded, on a grid
/// of `cell` px cells, as runs of cells along each row. Sent unreliably,
/// just before the frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameRegions {
  pub frame_id: u32,
  pub kind: RegionKind,
  /// Cell size in pixels.
  pub cell: u8,
  pub cols: u16,
  pub rows: u16,
  /// (row, first column, length) runs. Empty: the whole frame.
  pub runs: Vec<(u16, u16, u16)>
}

impl FrameRegions {
  /// Runs from a row-major grid of `cols` × `rows` cells. With more than
  /// [`MAX_REGION_RUNS`] runs, each row becomes one run over its extent;
  /// with more rows than that, the whole frame.
  pub fn from_cells(
    frame_id: u32, kind: RegionKind, cell: u8, cols: u16, rows: u16, cells: &[bool]
  ) -> Self {
    let (c, r) = (cols as usize, rows as usize);
    let mut runs = Vec::new();
    for row in 0..r.min(cells.len() / c.max(1)) {
      let line = &cells[row * c..(row + 1) * c];
      let mut col = 0;
      while col < c {
        if !line[col] {
          col += 1;
          continue;
        }
        let start = col;
        while col < c && line[col] {
          col += 1;
        }
        runs.push((row as u16, start as u16, (col - start) as u16));
      }
    }
    if runs.len() > MAX_REGION_RUNS {
      let mut rows_only: Vec<(u16, u16, u16)> = Vec::new();
      for &(row, start, len) in &runs {
        match rows_only.last_mut() {
          Some(last) if last.0 == row => last.2 = start + len - last.1,
          _ => rows_only.push((row, start, len))
        }
      }
      runs = if rows_only.len() > MAX_REGION_RUNS {
        Vec::new()
      } else {
        rows_only
      };
    }
    Self { frame_id, kind, cell, cols, rows, runs }
  }
}

/// Where the host cursor is and whether it's shown (hidden by apps, or on
/// another display). Position is normalized to the streamed display.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CursorState {
  pub serial: u32,
  pub visible: bool,
  pub x: f32,
  pub y: f32
}

/// Longest display name kept on the wire (bytes, UTF-8).
pub const MAX_DISPLAY_NAME: usize = 64;
/// Most displays a list may carry (keeps the message within one datagram).
pub const MAX_DISPLAYS: usize = 16;

#[derive(Clone, Debug, PartialEq)]
pub enum Control {
  StreamConfig(StreamConfig),
  KeyframeRequest,
  Input(InputEvent),
  Feedback(Feedback),
  Disconnect,
  DisplayList(DisplayList),
  SelectDisplay {
    id: u32
  },
  /// Soft recovery for self-healing streams: make sure a full intra-refresh
  /// wave goes out (even if the screen is static). Cheaper than a keyframe.
  RefreshRequest,
  /// Host cursor drawn by the viewer (host captures without the cursor).
  CursorShape(CursorShapeChunk),
  CursorState(CursorState),
  ViewerSize(ViewerSize),
  /// Viewer → host: stream the host's audio output (or stop: muted).
  Audio {
    enabled: bool
  },
  /// Viewer → host: undo the compositor's desktop zoom (KWin's Zoom effect,
  /// easy to trigger by accident: ⌘ arrives as Meta, and Meta+scroll zooms).
  ResetZoom,
  /// Either direction: the sender's clipboard changed.
  Clipboard(ClipboardChunk),
  /// Viewer → host: sync the clipboard (default) or not.
  ClipboardSync {
    enabled: bool
  },
  /// Viewer → host (RFI streams): frame `from` was lost, so it and every
  /// frame after it are unusable as references; encode the next frame from
  /// an older one the viewer still has.
  InvalidateFrames {
    from: u32
  },
  /// Host → viewer: the adaptive bitrate's current target (bits/s).
  TargetBitrate {
    bps: u32
  },
  /// Host → viewer: part of a lossless tile.
  Tile(TileChunk),
  /// Viewer → host: send lossless tiles (and flag frames with
  /// invalidations), or stop. `moves`: the viewer can shift the tiles it
  /// draws ([`tiles::Move`]), so the host may move them with scrolled
  /// content instead of dropping them (a byte older hosts ignore).
  LosslessTiles {
    enabled: bool,
    moves: bool
  },
  /// Viewer → host, a few times a second while frame timing is on: when
  /// the viewer's display refreshes, so the host can send each refresh the
  /// newest frame that still makes it (see `DisplayTiming`).
  DisplayTiming(DisplayTiming),
  /// Viewer → host (lossless tiles on): send exact pixels for the whole
  /// screen now, not only where it has gone still, and faster (a
  /// screenshot is waiting for them).
  SharpenAll,
  /// Host → viewer, about once a second (unreliable): the host's side of
  /// the pipeline, for the viewer's stats.
  HostStats(HostStats),
  /// Viewer → host: send [`FrameRegions`] with each frame (a debug
  /// overlay), or stop.
  DebugRegions {
    enabled: bool
  },
  /// Host → viewer: where and why the next frame was encoded.
  FrameRegions(FrameRegions)
}

/// The host's side of the pipeline over its last report window (about a
/// second). New fields go at the end: decoders skip what they don't know.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostStats {
  /// The encoder, e.g. "NVENC HEVC" or "h264_vaapi" (at most
  /// `MAX_ENCODER_NAME` bytes on the wire).
  pub encoder: String,
  /// Frames encoded per second, ×10 (0 while the screen is still).
  pub fps_x10: u16,
  /// Encode time per frame: average and maximum (µs).
  pub encode_avg_us: u32,
  pub encode_max_us: u32,
  /// New frames: capture → encode start, average (µs).
  pub wait_avg_us: u32,
  /// A frame's encode done → its last datagram out, maximum (µs).
  pub send_max_us: u32,
  /// FEC parity as a share of the data, ‰.
  pub fec_permille: u16,
  /// Keyframes sent in the window.
  pub keyframes: u16
}

pub const MAX_ENCODER_NAME: usize = 48;

/// The viewer's display refresh, in the host's clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayTiming {
  /// Refresh period.
  pub period_us: u32,
  /// A refresh (the next one when sent), host clock.
  pub vsync_us: u64,
  /// Capture → ready to present on the viewer (decoded), a high
  /// percentile: a frame captured at `t` can show at the first refresh
  /// after `t + ready_us`.
  pub ready_us: u32
}

/// One Opus frame of host audio (unreliable). `prev` repeats the previous
/// frame (`seq - 1`) so a single lost packet costs nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioPacket<'a> {
  pub seq: u32,
  /// Host monotonic clock at capture of the frame's first sample.
  pub capture_us: u64,
  pub data: &'a [u8],
  pub prev: &'a [u8]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoShard<'a> {
  pub frame_id: u32,
  /// Which part of the frame this FEC block carries (0-based).
  pub part: u8,
  pub shard_index: u16,
  pub data_shards: u16,
  pub parity_shards: u16,
  pub frame_len: u32,
  pub flags: u8,
  /// Host monotonic clock at capture.
  pub capture_us: u64,
  pub payload: &'a [u8]
}

#[derive(Clone, Debug, PartialEq)]
pub enum Message<'a> {
  Video(VideoShard<'a>),
  Audio(AudioPacket<'a>),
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
  fn i32(&mut self, v: i32);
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

  fn i32(&mut self, v: i32) {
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

  fn i32(&mut self) -> Result<i32, WireError> {
    Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
  }

  fn rest(&mut self) -> &'a [u8] {
    std::mem::take(&mut self.buf)
  }
}

impl VideoShard<'_> {
  pub fn encode_header(&self, out: &mut Vec<u8>) {
    out.u8(msg::VIDEO);
    out.u32(self.frame_id);
    out.u8(self.part);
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
      out.u16(f.interval_ms);
      out.u32(f.loss_ppm);
      out.u32(f.delay_us);
      if let Some(n) = f.tile_chunks {
        out.u32(n);
      }
    }
    Control::Disconnect => out.u8(ctl::DISCONNECT),
    Control::DisplayList(l) => {
      out.u8(ctl::DISPLAY_LIST);
      out.u32(l.active);
      let n = l.displays.len().min(MAX_DISPLAYS);
      out.u8(n as u8);
      for d in &l.displays[..n] {
        out.u32(d.id);
        out.i32(d.x);
        out.i32(d.y);
        out.u32(d.width);
        out.u32(d.height);
        out.u8(d.is_virtual as u8);
        // Truncate on a char boundary.
        let mut end = d.name.len().min(MAX_DISPLAY_NAME);
        while !d.name.is_char_boundary(end) {
          end -= 1;
        }
        out.u8(end as u8);
        out.extend_from_slice(&d.name.as_bytes()[..end]);
      }
    }
    Control::SelectDisplay { id } => {
      out.u8(ctl::SELECT_DISPLAY);
      out.u32(*id);
    }
    Control::RefreshRequest => out.u8(ctl::REFRESH_REQUEST),
    Control::CursorShape(c) => {
      out.u8(ctl::CURSOR_SHAPE);
      out.u32(c.serial);
      out.u16(c.width);
      out.u16(c.height);
      out.u16(c.hot_x);
      out.u16(c.hot_y);
      out.u32(c.offset);
      out.u16(c.data.len() as u16);
      out.extend_from_slice(&c.data);
    }
    Control::CursorState(c) => {
      out.u8(ctl::CURSOR_STATE);
      out.u32(c.serial);
      out.u8(c.visible as u8);
      out.f32(c.x);
      out.f32(c.y);
    }
    Control::ViewerSize(v) => {
      out.u8(ctl::VIEWER_SIZE);
      out.u32(v.width);
      out.u32(v.height);
      out.f32(v.scale);
      out.u16(v.refresh_hz);
    }
    Control::Audio { enabled } => {
      out.u8(ctl::AUDIO);
      out.u8(*enabled as u8);
    }
    Control::ResetZoom => out.u8(ctl::RESET_ZOOM),
    Control::Clipboard(c) => {
      out.u8(ctl::CLIPBOARD);
      out.u32(c.serial);
      out.u8(c.kind);
      out.u32(c.total);
      out.u32(c.offset);
      out.u16(c.data.len() as u16);
      out.extend_from_slice(&c.data);
    }
    Control::ClipboardSync { enabled } => {
      out.u8(ctl::CLIPBOARD_SYNC);
      out.u8(*enabled as u8);
    }
    Control::InvalidateFrames { from } => {
      out.u8(ctl::INVALIDATE_FRAMES);
      out.u32(*from);
    }
    Control::TargetBitrate { bps } => {
      out.u8(ctl::TARGET_BITRATE);
      out.u32(*bps);
    }
    Control::Tile(t) => {
      out.u8(ctl::TILE);
      out.u32(t.frame_id);
      out.u8(t.col);
      out.u8(t.row);
      out.u8(t.width);
      out.u8(t.height);
      out.u32(t.total);
      out.u32(t.offset);
      out.u16(t.data.len() as u16);
      out.extend_from_slice(&t.data);
    }
    Control::LosslessTiles { enabled, moves } => {
      out.u8(ctl::LOSSLESS_TILES);
      out.u8(*enabled as u8);
      out.u8(*moves as u8);
    }
    Control::SharpenAll => out.u8(ctl::SHARPEN_ALL),
    Control::DisplayTiming(t) => {
      out.u8(ctl::DISPLAY_TIMING);
      out.u32(t.period_us);
      out.u64(t.vsync_us);
      out.u32(t.ready_us);
    }
    Control::HostStats(h) => {
      out.u8(ctl::HOST_STATS);
      // Truncate on a char boundary.
      let mut end = h.encoder.len().min(MAX_ENCODER_NAME);
      while !h.encoder.is_char_boundary(end) {
        end -= 1;
      }
      out.u8(end as u8);
      out.extend_from_slice(&h.encoder.as_bytes()[..end]);
      out.u16(h.fps_x10);
      out.u32(h.encode_avg_us);
      out.u32(h.encode_max_us);
      out.u32(h.wait_avg_us);
      out.u32(h.send_max_us);
      out.u16(h.fec_permille);
      out.u16(h.keyframes);
    }
    Control::DebugRegions { enabled } => {
      out.u8(ctl::DEBUG_REGIONS);
      out.u8(*enabled as u8);
    }
    Control::FrameRegions(f) => {
      out.u8(ctl::FRAME_REGIONS);
      out.u32(f.frame_id);
      out.u8(f.kind as u8);
      out.u8(f.cell);
      out.u16(f.cols);
      out.u16(f.rows);
      let n = f.runs.len().min(MAX_REGION_RUNS);
      out.u16(n as u16);
      for &(row, col, len) in &f.runs[..n] {
        out.u16(row);
        out.u16(col);
        out.u16(len);
      }
    }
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
      decode_us: r.u32()?,
      interval_ms: r.u16()?,
      loss_ppm: r.u32()?,
      delay_us: r.u32()?,
      // Older viewers end here.
      tile_chunks: if r.buf.is_empty() {
        None
      } else {
        Some(r.u32()?)
      }
    }),
    ctl::DISCONNECT => Control::Disconnect,
    ctl::DISPLAY_LIST => {
      let active = r.u32()?;
      let n = r.u8()? as usize;
      if n > MAX_DISPLAYS {
        return Err(WireError::Invalid);
      }
      let mut displays = Vec::with_capacity(n);
      for _ in 0..n {
        let id = r.u32()?;
        let x = r.i32()?;
        let y = r.i32()?;
        let width = r.u32()?;
        let height = r.u32()?;
        let is_virtual = r.u8()? != 0;
        let len = r.u8()? as usize;
        let name = std::str::from_utf8(r.take(len)?)
          .map_err(|_| WireError::Invalid)?
          .to_owned();
        displays.push(DisplayInfo { id, name, x, y, width, height, is_virtual });
      }
      Control::DisplayList(DisplayList { active, displays })
    }
    ctl::SELECT_DISPLAY => Control::SelectDisplay { id: r.u32()? },
    ctl::REFRESH_REQUEST => Control::RefreshRequest,
    ctl::CURSOR_SHAPE => {
      let serial = r.u32()?;
      let width = r.u16()?;
      let height = r.u16()?;
      let hot_x = r.u16()?;
      let hot_y = r.u16()?;
      let offset = r.u32()?;
      let len = r.u16()? as usize;
      let data = r.take(len)?.to_vec();
      let total = width as usize * height as usize * 4;
      if offset as usize + data.len() > total {
        return Err(WireError::Invalid);
      }
      Control::CursorShape(CursorShapeChunk { serial, width, height, hot_x, hot_y, offset, data })
    }
    ctl::CURSOR_STATE => Control::CursorState(CursorState {
      serial: r.u32()?,
      visible: r.u8()? != 0,
      x: r.f32()?,
      y: r.f32()?
    }),
    ctl::VIEWER_SIZE => Control::ViewerSize(ViewerSize {
      width: r.u32()?,
      height: r.u32()?,
      scale: r.f32()?,
      refresh_hz: r.u16()?
    }),
    ctl::AUDIO => Control::Audio { enabled: r.u8()? != 0 },
    ctl::RESET_ZOOM => Control::ResetZoom,
    ctl::CLIPBOARD => {
      let serial = r.u32()?;
      let kind = r.u8()?;
      let total = r.u32()?;
      let offset = r.u32()?;
      let n = r.u16()? as usize;
      let data = r.take(n)?.to_vec();
      if offset as usize + data.len() > total as usize {
        return Err(WireError::Invalid);
      }
      Control::Clipboard(ClipboardChunk { serial, kind, total, offset, data })
    }
    ctl::CLIPBOARD_SYNC => Control::ClipboardSync { enabled: r.u8()? != 0 },
    ctl::INVALIDATE_FRAMES => Control::InvalidateFrames { from: r.u32()? },
    ctl::TARGET_BITRATE => Control::TargetBitrate { bps: r.u32()? },
    ctl::TILE => {
      let frame_id = r.u32()?;
      let (col, row, width, height) = (r.u8()?, r.u8()?, r.u8()?, r.u8()?);
      let total = r.u32()?;
      let offset = r.u32()?;
      let n = r.u16()? as usize;
      let data = r.take(n)?.to_vec();
      if offset as usize + data.len() > total as usize ||
        width as u32 > tiles::SIZE ||
        height as u32 > tiles::SIZE
      {
        return Err(WireError::Invalid);
      }
      Control::Tile(TileChunk {
        frame_id,
        col,
        row,
        width,
        height,
        total,
        offset,
        data
      })
    }
    ctl::LOSSLESS_TILES => Control::LosslessTiles {
      enabled: r.u8()? != 0,
      // Older viewers send no capabilities.
      moves: !r.buf.is_empty() && (r.u8()? & 1) != 0
    },
    ctl::SHARPEN_ALL => Control::SharpenAll,
    ctl::DISPLAY_TIMING => {
      let period_us = r.u32()?;
      if period_us == 0 {
        return Err(WireError::Invalid);
      }
      Control::DisplayTiming(DisplayTiming { period_us, vsync_us: r.u64()?, ready_us: r.u32()? })
    }
    ctl::HOST_STATS => {
      let len = r.u8()? as usize;
      let encoder = std::str::from_utf8(r.take(len)?)
        .map_err(|_| WireError::Invalid)?
        .to_owned();
      let h = HostStats {
        encoder,
        fps_x10: r.u16()?,
        encode_avg_us: r.u32()?,
        encode_max_us: r.u32()?,
        wait_avg_us: r.u32()?,
        send_max_us: r.u32()?,
        fec_permille: r.u16()?,
        keyframes: r.u16()?
      };
      // Fields a newer host added.
      r.rest();
      Control::HostStats(h)
    }
    ctl::DEBUG_REGIONS => Control::DebugRegions { enabled: r.u8()? != 0 },
    ctl::FRAME_REGIONS => {
      let frame_id = r.u32()?;
      let kind = RegionKind::from_u8(r.u8()?).ok_or(WireError::Invalid)?;
      let cell = r.u8()?;
      let cols = r.u16()?;
      let rows = r.u16()?;
      let n = r.u16()? as usize;
      if cell == 0 || n > MAX_REGION_RUNS {
        return Err(WireError::Invalid);
      }
      let mut runs = Vec::with_capacity(n);
      for _ in 0..n {
        let (row, col, len) = (r.u16()?, r.u16()?, r.u16()?);
        if row >= rows || len == 0 || col as u32 + len as u32 > cols as u32 {
          return Err(WireError::Invalid);
        }
        runs.push((row, col, len));
      }
      Control::FrameRegions(FrameRegions { frame_id, kind, cell, cols, rows, runs })
    }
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
      Message::Audio(a) => {
        out.u8(msg::AUDIO);
        out.u32(a.seq);
        out.u64(a.capture_us);
        out.u16(a.data.len() as u16);
        out.extend_from_slice(a.data);
        out.u16(a.prev.len() as u16);
        out.extend_from_slice(a.prev);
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
          part: r.u8()?,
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
      msg::AUDIO => {
        let seq = r.u32()?;
        let capture_us = r.u64()?;
        let n = r.u16()? as usize;
        let data = r.take(n)?;
        let n = r.u16()? as usize;
        let prev = r.take(n)?;
        Message::Audio(AudioPacket { seq, capture_us, data, prev })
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
  fn tile_messages_roundtrip() {
    roundtrip(Message::Control {
      reliable_seq: None,
      control: Control::Tile(TileChunk {
        frame_id: 42,
        col: 3,
        row: 9,
        width: 64,
        height: 17,
        total: 3000,
        offset: 1200,
        data: vec![7; 1200]
      })
    });
    roundtrip(Message::Control {
      reliable_seq: Some(4),
      control: Control::LosslessTiles { enabled: true, moves: true }
    });
    roundtrip(Message::Control {
      reliable_seq: Some(5),
      control: Control::SharpenAll
    });
    roundtrip(Message::Control {
      reliable_seq: Some(6),
      control: Control::DebugRegions { enabled: true }
    });
    roundtrip(Message::Control {
      reliable_seq: None,
      control: Control::FrameRegions(FrameRegions {
        frame_id: 77,
        kind: RegionKind::Refine,
        cell: 16,
        cols: 160,
        rows: 90,
        runs: vec![(0, 0, 3), (89, 150, 10)]
      })
    });
    roundtrip(Message::Control {
      reliable_seq: None,
      control: Control::DisplayTiming(DisplayTiming {
        period_us: 16_667,
        vsync_us: 123_456_789,
        ready_us: 9_000
      })
    });
    let stats = HostStats {
      encoder: "NVENC HEVC".into(),
      fps_x10: 1438,
      encode_avg_us: 2_480,
      encode_max_us: 4_100,
      wait_avg_us: 30,
      send_max_us: 210,
      fec_permille: 100,
      keyframes: 1
    };
    roundtrip(Message::Control {
      reliable_seq: None,
      control: Control::HostStats(stats.clone())
    });
    // A newer host's extra fields are skipped.
    let mut buf = Vec::new();
    Message::Control {
      reliable_seq: None,
      control: Control::HostStats(stats.clone())
    }
    .encode(&mut buf);
    buf.extend_from_slice(&[1, 2, 3, 4]);
    assert_eq!(
      Message::decode(&buf),
      Ok(Message::Control {
        reliable_seq: None,
        control: Control::HostStats(stats)
      })
    );
    let mv = tiles::Move { x: 64, y: 100, w: 128, h: 300, dy: -37 };
    for (moves, inv) in [
      (vec![], tiles::Invalidate::All),
      (vec![], tiles::Invalidate::Tiles(vec![(1, 2), (40, 22)])),
      (vec![mv], tiles::Invalidate::Tiles(vec![])),
      (vec![mv, mv], tiles::Invalidate::All)
    ] {
      let mut buf = Vec::new();
      tiles::encode(&moves, &inv, &mut buf);
      buf.extend_from_slice(b"\0\0\0\x01bitstream");
      let (got_moves, got, rest) = tiles::decode(&buf).unwrap();
      assert_eq!(got_moves, moves);
      assert_eq!(got, inv);
      assert_eq!(rest, b"\0\0\0\x01bitstream");
    }
    assert_eq!(tiles::decode(&[2, 0, 1]), Err(WireError::Truncated));
  }

  #[test]
  fn older_peers_decode_and_are_decoded() {
    // A viewer's tile count is appended to its feedback: older hosts skip
    // it, older viewers don't send it.
    let f = Feedback {
      loss_ppm: 7,
      tile_chunks: Some(9),
      ..Feedback::default()
    };
    let mut buf = Vec::new();
    Message::Control { reliable_seq: None, control: Control::Feedback(f) }.encode(&mut buf);
    let old = &buf[..buf.len() - 4];
    assert_eq!(
      Message::decode(old),
      Ok(Message::Control {
        reliable_seq: None,
        control: Control::Feedback(Feedback { tile_chunks: None, ..f })
      })
    );
    roundtrip(Message::Control { reliable_seq: None, control: Control::Feedback(f) });
    // An older viewer asks for tiles without moves.
    let mut buf = Vec::new();
    Message::Control {
      reliable_seq: Some(1),
      control: Control::LosslessTiles { enabled: true, moves: true }
    }
    .encode(&mut buf);
    buf.pop();
    assert_eq!(
      Message::decode(&buf),
      Ok(Message::Control {
        reliable_seq: Some(1),
        control: Control::LosslessTiles { enabled: true, moves: false }
      })
    );
  }

  #[test]
  fn tile_moves_keep_tiles_whose_source_was_held() {
    // 3 columns × 4 rows of tiles; the middle column scrolls up by 70 rows:
    // rows 0..186 now show what rows 70..256 showed.
    let (w, h) = (192, 256);
    let m = tiles::Move { x: 64, y: 0, w: 64, h: 186, dy: -70 };
    assert!(m.valid(w, h));
    let all = m.apply(w, h, |_, _| true).unwrap();
    // Destination rows 0..186 overlap tile rows 0..=2; tile row 2 (128..192)
    // isn't wholly inside it.
    assert_eq!(all, vec![((1, 0), true), ((1, 1), true), ((1, 2), false)]);
    // Tile (1, 0) comes from rows 70..134 (tile rows 1 and 2 of the
    // column), (1, 1) from 134..198 (rows 2 and 3).
    let some = m.apply(w, h, |c, r| (c, r) != (1, 3)).unwrap();
    assert_eq!(some, vec![((1, 0), true), ((1, 1), false), ((1, 2), false)]);
    // Out of the frame: nothing applies.
    assert!(
      tiles::Move { dy: 1, ..m }
        .apply(w, h, |_, _| true)
        .is_none()
    );
    assert!(
      tiles::Move { w: 200, ..m }
        .apply(w, h, |_, _| true)
        .is_none()
    );
    assert!(
      tiles::Move { dy: 0, ..m }
        .apply(w, h, |_, _| true)
        .is_none()
    );
    // Moving down, with a partial last row (height 230: tile row 3 is 38
    // rows): rows 100..230 show 0..130.
    let down = tiles::Move { x: 0, y: 100, w: 192, h: 130, dy: 100 };
    let r = down.apply(192, 230, |_, _| true).unwrap();
    let kept: Vec<_> = r.iter().filter(|t| t.1).map(|t| t.0).collect();
    assert_eq!(kept, vec![(0, 2), (1, 2), (2, 2), (0, 3), (1, 3), (2, 3)]);
  }

  #[test]
  fn region_runs() {
    // 4×3 grid: row 0 has two runs, row 2 one.
    #[rustfmt::skip]
    let cells = [
      true, true, false, true,
      false, false, false, false,
      false, true, true, true,
    ];
    let f = FrameRegions::from_cells(1, RegionKind::Changed, 16, 4, 3, &cells);
    assert_eq!(f.runs, vec![(0, 0, 2), (0, 3, 1), (2, 1, 3)]);

    // A checkerboard has too many runs: one per row, over its extent.
    let (cols, rows) = (40u16, 20u16);
    let board: Vec<bool> = (0..cols as usize * rows as usize)
      .map(|i| (i % cols as usize + i / cols as usize) % 2 == 0)
      .collect();
    let f = FrameRegions::from_cells(1, RegionKind::Changed, 16, cols, rows, &board);
    assert_eq!(f.runs.len(), rows as usize);
    assert_eq!(f.runs[0], (0, 0, 39));
    assert_eq!(f.runs[1], (1, 1, 39));

    // Too many rows for that too: the whole frame.
    let (cols, rows) = (2u16, 300u16);
    let tall: Vec<bool> = (0..cols as usize * rows as usize)
      .map(|i| i % 2 == 0)
      .collect();
    let f = FrameRegions::from_cells(1, RegionKind::Changed, 16, cols, rows, &tall);
    assert!(f.runs.is_empty());
  }

  #[test]
  fn region_runs_outside_the_grid_are_rejected() {
    let mut out = Vec::new();
    encode_control(
      &Control::FrameRegions(FrameRegions {
        frame_id: 1,
        kind: RegionKind::Changed,
        cell: 16,
        cols: 10,
        rows: 10,
        runs: vec![(0, 8, 5)]
      }),
      &mut out
    );
    assert_eq!(
      decode_control(&mut Reader { buf: &out }),
      Err(WireError::Invalid)
    );
  }

  #[test]
  fn roundtrips() {
    let payload = [1u8, 2, 3, 4];
    roundtrip(Message::Video(VideoShard {
      frame_id: 7,
      part: 1,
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
    roundtrip(Message::Control {
      reliable_seq: Some(2),
      control: Control::DisplayList(DisplayList {
        active: 1,
        displays: vec![
          DisplayInfo {
            id: 0,
            name: "DP-1".into(),
            x: 0,
            y: 1953,
            width: 2560,
            height: 1440,
            is_virtual: false
          },
          DisplayInfo {
            id: 1,
            name: "Écran ✓".into(),
            x: 2560,
            y: 0,
            width: 2160,
            height: 3840,
            is_virtual: true
          },
        ]
      })
    });
    roundtrip(Message::Control {
      reliable_seq: Some(3),
      control: Control::SelectDisplay { id: 1 }
    });
    roundtrip(Message::Control {
      reliable_seq: Some(4),
      control: Control::RefreshRequest
    });
    roundtrip(Message::Control {
      reliable_seq: Some(5),
      control: Control::CursorShape(CursorShapeChunk {
        serial: 3,
        width: 2,
        height: 2,
        hot_x: 1,
        hot_y: 0,
        offset: 8,
        data: vec![1, 2, 3, 4, 5, 6, 7, 8]
      })
    });
    roundtrip(Message::Control {
      reliable_seq: None,
      control: Control::CursorState(CursorState { serial: 3, visible: true, x: 0.25, y: 0.75 })
    });
    roundtrip(Message::Audio(AudioPacket {
      seq: 7,
      capture_us: 123_456,
      data: &[1, 2, 3],
      prev: &[]
    }));
    roundtrip(Message::Control {
      reliable_seq: Some(7),
      control: Control::Audio { enabled: false }
    });
    roundtrip(Message::Control { reliable_seq: Some(8), control: Control::ResetZoom });
    roundtrip(Message::Control {
      reliable_seq: Some(9),
      control: Control::Clipboard(ClipboardChunk {
        serial: 2,
        kind: 1,
        total: 10,
        offset: 4,
        data: b"hello".to_vec()
      })
    });
    roundtrip(Message::Control {
      reliable_seq: Some(10),
      control: Control::ClipboardSync { enabled: true }
    });
    roundtrip(Message::Control {
      reliable_seq: Some(11),
      control: Control::InvalidateFrames { from: 77 }
    });
    roundtrip(Message::Control {
      reliable_seq: None,
      control: Control::TargetBitrate { bps: 18_000_000 }
    });
    roundtrip(Message::Control {
      reliable_seq: Some(6),
      control: Control::ViewerSize(ViewerSize {
        width: 3024,
        height: 1890,
        scale: 2.0,
        refresh_hz: 120
      })
    });
    roundtrip(Message::Ack { seq: 42 });
    roundtrip(Message::Pong { id: 1, t0: 2, t1: 3 });
  }

  #[test]
  fn header_size_matches_constant() {
    let mut buf = Vec::new();
    VideoShard {
      frame_id: 0,
      part: 0,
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
