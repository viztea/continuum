//! Annex-B (start-code delimited) → what VideoToolbox wants: parameter sets
//! separately (to build a `CMVideoFormatDescription`) and the remaining NAL
//! units as 4-byte big-endian length-prefixed samples.

use continuum_core::wire::Codec;

/// Iterate NAL units (without start codes) in an Annex-B buffer.
pub fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
  let mut starts = Vec::new();
  let mut i = 0;
  while i + 3 <= data.len() {
    if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
      starts.push((i, i + 3));
      i += 3;
    } else {
      i += 1;
    }
  }
  (0..starts.len()).filter_map(move |k| {
    let begin = starts[k].1;
    let mut end = starts.get(k + 1).map_or(data.len(), |s| s.0);
    // Trailing zero bytes belong to the next 4-byte start code.
    while end > begin && data[end - 1] == 0 {
      end -= 1;
    }
    (end > begin).then(|| &data[begin..end])
  })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NalKind {
  ParameterSet,
  Skip,
  Slice
}

fn classify(codec: Codec, nal: &[u8]) -> NalKind {
  match codec {
    Codec::H264 => match nal[0] & 0x1f {
      7 | 8 => NalKind::ParameterSet, // SPS, PPS
      9 => NalKind::Skip,             // AUD
      _ => NalKind::Slice
    },
    Codec::Hevc => match (nal[0] >> 1) & 0x3f {
      32..=34 => NalKind::ParameterSet, // VPS, SPS, PPS
      35 => NalKind::Skip,              // AUD
      _ => NalKind::Slice
    },
    Codec::Av1 => NalKind::Slice
  }
}

#[derive(Debug, Default)]
pub struct AccessUnit {
  /// Raw parameter set NAL units in bitstream order (VPS, SPS, PPS / SPS, PPS).
  pub params: Vec<Vec<u8>>,
  /// Length-prefixed (4-byte BE) NAL units; for AV1, the frame's OBUs as
  /// they came (no start codes, nothing to split out).
  pub sample: Vec<u8>,
  /// AV1: `sample` is the raw OBU stream.
  pub obu: bool
}

impl AccessUnit {
  pub fn convert(codec: Codec, annexb: &[u8], out: &mut AccessUnit) {
    out.params.clear();
    out.sample.clear();
    out.obu = codec == Codec::Av1;
    if out.obu {
      out.sample.extend_from_slice(annexb);
      return;
    }
    for nal in nal_units(annexb) {
      match classify(codec, nal) {
        NalKind::ParameterSet => out.params.push(nal.to_vec()),
        NalKind::Skip => {}
        NalKind::Slice => {
          out
            .sample
            .extend_from_slice(&(nal.len() as u32).to_be_bytes());
          out.sample.extend_from_slice(nal);
        }
      }
    }
  }

  /// Back to Annex-B (for dumping to a file, or a decoder that wants it);
  /// AV1 as is.
  pub fn to_annexb(&self) -> Vec<u8> {
    if self.obu {
      return self.sample.clone();
    }
    let mut v = Vec::new();
    for p in &self.params {
      v.extend_from_slice(&[0, 0, 0, 1]);
      v.extend_from_slice(p);
    }
    let mut s = &self.sample[..];
    while s.len() >= 4 {
      let n = u32::from_be_bytes(s[..4].try_into().unwrap()) as usize;
      v.extend_from_slice(&[0, 0, 0, 1]);
      v.extend_from_slice(&s[4..4 + n]);
      s = &s[4 + n..];
    }
    v
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn splits_hevc_access_unit() {
    let au = [
      0, 0, 0, 1, 0x46, 0x01, 0x10, // AUD (type 35)
      0, 0, 0, 1, 0x40, 0x01, 0xaa, // VPS
      0, 0, 0, 1, 0x42, 0x01, 0xbb, // SPS
      0, 0, 1, 0x44, 0x01, 0xcc, // PPS (3-byte start code)
      0, 0, 0, 1, 0x26, 0x01, 0xdd, 0xee // IDR slice
    ];
    let mut out = AccessUnit::default();
    AccessUnit::convert(Codec::Hevc, &au, &mut out);
    assert_eq!(
      out.params,
      vec![
        vec![0x40, 0x01, 0xaa],
        vec![0x42, 0x01, 0xbb],
        vec![0x44, 0x01, 0xcc]
      ]
    );
    assert_eq!(out.sample, vec![0, 0, 0, 4, 0x26, 0x01, 0xdd, 0xee]);
    let back = out.to_annexb();
    let mut again = AccessUnit::default();
    AccessUnit::convert(Codec::Hevc, &back, &mut again);
    assert_eq!(again.params, out.params);
    assert_eq!(again.sample, out.sample);
  }

  #[test]
  fn av1_passes_through() {
    // A temporal delimiter OBU then a frame OBU; 0 0 1 inside must not
    // be taken for a start code.
    let obus = [0x12, 0x00, 0x32, 0x04, 0x00, 0x00, 0x01, 0xff];
    let mut out = AccessUnit::default();
    AccessUnit::convert(Codec::Av1, &obus, &mut out);
    assert!(out.params.is_empty());
    assert_eq!(out.to_annexb(), obus);
  }

  #[test]
  fn h264_params() {
    let au = [
      0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3, 4
    ];
    let mut out = AccessUnit::default();
    AccessUnit::convert(Codec::H264, &au, &mut out);
    assert_eq!(out.params.len(), 2);
    assert_eq!(out.sample, vec![0, 0, 0, 3, 0x65, 3, 4]);
  }
}
