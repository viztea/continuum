//! Clipboard sync: contents travel as reliable [`ClipboardChunk`]s (like
//! cursor shapes) and are reassembled on the other side: UTF-8 text or PNG
//! images. Bulk senders keep at most [`SEND_WINDOW`] chunks unacked.

use crate::wire::{CLIPBOARD_CHUNK, ClipboardChunk, Control};

/// UTF-8 text.
pub const KIND_TEXT: u8 = 1;
/// A PNG image.
pub const KIND_PNG: u8 = 2;
/// Largest text synced (bytes).
pub const MAX_TEXT: usize = 512 * 1024;
/// Largest image synced (bytes of PNG).
pub const MAX_IMAGE: usize = 16 * 1024 * 1024;
/// Chunks a sender may have in flight (unacked) before waiting.
pub const SEND_WINDOW: usize = 256;

/// Size cap for a content kind (0: unsupported kind).
pub fn max_size(kind: u8) -> usize {
  match kind {
    KIND_TEXT => MAX_TEXT,
    KIND_PNG => MAX_IMAGE,
    _ => 0
  }
}

/// Split content into control messages (empty content still sends one).
pub fn chunks(serial: u32, kind: u8, data: &[u8]) -> Vec<Control> {
  let total = data.len() as u32;
  let mut out: Vec<Control> = data
    .chunks(CLIPBOARD_CHUNK)
    .enumerate()
    .map(|(i, c)| {
      Control::Clipboard(ClipboardChunk {
        serial,
        kind,
        total,
        offset: (i * CLIPBOARD_CHUNK) as u32,
        data: c.to_vec()
      })
    })
    .collect();
  if out.is_empty() {
    out.push(Control::Clipboard(ClipboardChunk {
      serial,
      kind,
      total: 0,
      offset: 0,
      data: Vec::new()
    }));
  }
  out
}

/// Reassembles chunks (reliable, but possibly out of order) of the newest
/// serial; an older transfer still in flight is abandoned.
#[derive(Default)]
pub struct ClipboardAssembler {
  serial: Option<u32>,
  kind: u8,
  buf: Vec<u8>,
  received: usize
}

impl ClipboardAssembler {
  /// Returns `(kind, content)` once all of a serial's bytes arrived.
  pub fn push(&mut self, c: ClipboardChunk) -> Option<(u8, Vec<u8>)> {
    let total = c.total as usize;
    if total > max_size(c.kind) || c.offset as usize + c.data.len() > total {
      return None;
    }
    if self.serial != Some(c.serial) {
      if let Some(s) = self.serial &&
        (c.serial.wrapping_sub(s) as i32) < 0
      {
        return None; // older than the one being assembled
      }
      self.serial = Some(c.serial);
      self.kind = c.kind;
      self.buf = vec![0; total];
      self.received = 0;
    }
    let at = c.offset as usize;
    self.buf[at..at + c.data.len()].copy_from_slice(&c.data);
    self.received += c.data.len();
    (self.received >= total).then(|| (self.kind, std::mem::take(&mut self.buf)))
  }
}

/// Cheap content fingerprint, to avoid echoing back a change just applied.
pub fn fingerprint(kind: u8, data: &[u8]) -> u64 {
  // FNV-1a
  let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ kind as u64;
  for &b in data {
    h ^= b as u64;
    h = h.wrapping_mul(0x0100_0000_01b3);
  }
  h
}

#[cfg(test)]
mod tests {
  use super::*;

  fn unwrap(c: Control) -> ClipboardChunk {
    match c {
      Control::Clipboard(c) => c,
      _ => unreachable!()
    }
  }

  #[test]
  fn roundtrip_out_of_order() {
    let text: Vec<u8> = (0..3000u32).map(|i| b'a' + (i % 26) as u8).collect();
    let mut parts: Vec<_> = chunks(5, KIND_TEXT, &text)
      .into_iter()
      .map(unwrap)
      .collect();
    assert_eq!(parts.len(), 3);
    parts.reverse();
    let mut a = ClipboardAssembler::default();
    assert!(a.push(parts[0].clone()).is_none());
    assert!(a.push(parts[1].clone()).is_none());
    assert_eq!(a.push(parts[2].clone()), Some((KIND_TEXT, text)));
  }

  #[test]
  fn empty_and_newer_serial_wins() {
    let mut a = ClipboardAssembler::default();
    let old = unwrap(chunks(1, KIND_TEXT, &[1; 2000]).remove(0));
    assert!(a.push(old.clone()).is_none());
    let new = unwrap(chunks(2, KIND_TEXT, b"").remove(0));
    assert_eq!(a.push(new), Some((KIND_TEXT, Vec::new())));
    assert!(a.push(old).is_none(), "stale serial ignored");
  }
}
