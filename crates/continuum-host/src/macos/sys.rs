//! Small helpers over the objc2 framework crates: CoreFoundation
//! dictionaries and attachment values, the captured pixel buffer type and
//! the mach clock.

use std::ptr::NonNull;

use objc2_core_foundation::{
  CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGRect
};
use objc2_core_video::{
  CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
  CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
  CVPixelBufferUnlockBaseAddress
};

/// A `{CFString: CFType}` dictionary.
pub fn dict(pairs: &[(&CFString, &CFType)]) -> CFRetained<CFDictionary<CFString, CFType>> {
  let keys: Vec<&CFString> = pairs.iter().map(|p| p.0).collect();
  let values: Vec<&CFType> = pairs.iter().map(|p| p.1).collect();
  CFDictionary::from_slices(&keys, &values)
}

pub fn cf_bool(v: bool) -> &'static CFType {
  CFBoolean::new(v)
}

/// Value of `key` in an untyped attachments dictionary.
pub fn get<'a>(d: &'a CFDictionary, key: &CFString) -> Option<&'a CFType> {
  // SAFETY: attachment dictionaries hold CF objects keyed by CFStrings.
  let d: &CFDictionary<CFString, CFType> = unsafe { d.cast_unchecked() };
  unsafe { d.get_unchecked(key) }
}

pub fn as_f64(v: &CFType) -> Option<f64> {
  if let Some(b) = v.downcast_ref::<CFBoolean>() {
    return Some(b.as_bool() as u8 as f64);
  }
  v.downcast_ref::<CFNumber>()?.as_f64()
}

pub fn as_i64(v: &CFType) -> Option<i64> {
  v.downcast_ref::<CFNumber>()?.as_i64()
}

pub fn as_rect(v: &CFType) -> Option<CGRect> {
  let d = v.downcast_ref::<CFDictionary>()?;
  let mut r = CGRect::default();
  unsafe { objc2_core_graphics::CGRectMakeWithDictionaryRepresentation(Some(d), &mut r) }
    .then_some(r)
}

/// A retained `CVPixelBuffer` (an IOSurface-backed frame from
/// ScreenCaptureKit), handed to VideoToolbox without copying.
#[derive(Clone)]
pub struct PixelBuffer(CFRetained<CVPixelBuffer>);

// SAFETY: CVPixelBuffers are thread-safe refcounted objects; we only read
// them (encode, or lock read-only to copy pixels out).
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

impl PixelBuffer {
  pub fn new(b: CFRetained<CVPixelBuffer>) -> Self {
    Self(b)
  }

  pub fn buffer(&self) -> &CVPixelBuffer {
    &self.0
  }

  pub fn width(&self) -> u32 {
    CVPixelBufferGetWidth(&self.0) as u32
  }

  pub fn height(&self) -> u32 {
    CVPixelBufferGetHeight(&self.0) as u32
  }

  pub fn stride(&self) -> usize {
    CVPixelBufferGetBytesPerRow(&self.0)
  }

  /// Run `f` on the pixels (read-only; `stride` bytes per row). IOSurface
  /// memory is shared with the GPU, so this needs no transfer.
  pub fn with_pixels<R>(&self, f: impl FnOnce(&[u8], usize) -> R) -> Option<R> {
    let flags = CVPixelBufferLockFlags::ReadOnly;
    unsafe {
      if CVPixelBufferLockBaseAddress(&self.0, flags) != 0 {
        return None;
      }
      let base = NonNull::new(CVPixelBufferGetBaseAddress(&self.0) as *mut u8);
      let stride = self.stride();
      let r = base.map(|b| {
        f(
          std::slice::from_raw_parts(b.as_ptr(), stride * self.height() as usize),
          stride
        )
      });
      CVPixelBufferUnlockBaseAddress(&self.0, flags);
      r
    }
  }
}

/// `mach_absolute_time` ticks → microseconds.
#[allow(deprecated)] // libc points at the mach2 crate; these two calls suffice
pub fn mach_ticks_to_us(ticks: u64) -> u64 {
  static TIMEBASE: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
  let (numer, denom) = *TIMEBASE.get_or_init(|| {
    let mut tb = libc::mach_timebase_info { numer: 0, denom: 0 };
    unsafe { libc::mach_timebase_info(&mut tb) };
    (tb.numer.max(1), tb.denom.max(1))
  });
  (ticks as u128 * numer as u128 / denom as u128 / 1000) as u64
}

#[allow(deprecated)]
pub fn mach_now() -> u64 {
  unsafe { libc::mach_absolute_time() }
}

/// An IOSurface-backed pixel buffer for tests, filled by `fill(bytes, stride)`.
#[cfg(test)]
pub fn test_buffer(
  w: u32, h: u32, format: u32, fill: impl FnOnce(&mut [u8], usize)
) -> PixelBuffer {
  use objc2_core_video::{CVPixelBufferCreate, kCVPixelBufferIOSurfacePropertiesKey};
  let empty = dict(&[]);
  let attrs = unsafe { dict(&[(kCVPixelBufferIOSurfacePropertiesKey, &empty)]) };
  let mut pb = std::ptr::null_mut();
  let st = unsafe {
    CVPixelBufferCreate(
      None,
      w as usize,
      h as usize,
      format,
      Some(attrs.as_opaque()),
      NonNull::from(&mut pb)
    )
  };
  assert_eq!(st, 0);
  let pb = PixelBuffer::new(unsafe { CFRetained::from_raw(NonNull::new(pb).unwrap()) });
  let flags = CVPixelBufferLockFlags(0);
  unsafe {
    assert_eq!(CVPixelBufferLockBaseAddress(pb.buffer(), flags), 0);
    let base = CVPixelBufferGetBaseAddress(pb.buffer()) as *mut u8;
    if !base.is_null() {
      let len = pb.stride() * h as usize;
      fill(std::slice::from_raw_parts_mut(base, len), pb.stride());
    }
    CVPixelBufferUnlockBaseAddress(pb.buffer(), flags);
  }
  pb
}
