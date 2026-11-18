//! VideoToolbox encoder driven directly: HEVC (or H.264) on the hardware
//! encoder, real time, no frame reordering, infinite GOP with keyframes on
//! request, live bitrate and frame-rate changes. Output is converted from
//! length-prefixed NAL units to Annex B, with the parameter sets in band
//! before every keyframe.
//!
//! Input is ScreenCaptureKit's IOSurface-backed pixel buffers, without a CPU
//! copy: 4:2:0 frames (`--capture-yuv`) are encoded as they are; BGRA frames
//! are converted to 4:2:0 on the GPU first (see [`Stage`]).

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use continuum_core::wire::Codec;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
  CMFormatDescription, CMSampleBuffer, CMTime, CMTimeFlags,
  CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
  CMVideoFormatDescriptionGetHEVCParameterSetAtIndex, kCMSampleAttachmentKey_NotSync,
  kCMTimeInvalid, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC
};
use objc2_core_video::{
  CVPixelBuffer, CVPixelBufferPool, kCVImageBufferColorPrimaries_ITU_R_709_2,
  kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
  kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey,
  kCVPixelBufferWidthKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
};
use objc2_video_toolbox::{
  VTCompressionSession, VTEncodeInfoFlags, VTPixelTransferSession, VTSessionSetProperty,
  kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
  kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_DataRateLimits,
  kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_MaxFrameDelayCount,
  kVTCompressionPropertyKey_MaxKeyFrameInterval,
  kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
  kVTCompressionPropertyKey_MinAllowedFrameQP,
  kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
  kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
  kVTCompressionPropertyKey_TransferFunction, kVTCompressionPropertyKey_YCbCrMatrix,
  kVTEncodeFrameOptionKey_ForceKeyFrame, kVTPixelTransferPropertyKey_DestinationColorPrimaries,
  kVTPixelTransferPropertyKey_DestinationTransferFunction,
  kVTPixelTransferPropertyKey_DestinationYCbCrMatrix, kVTPixelTransferPropertyKey_RealTime,
  kVTProfileLevel_H264_High_AutoLevel, kVTProfileLevel_HEVC_Main_AutoLevel,
  kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
  kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder
};

use super::sys::{cf_bool, dict};
use crate::capture::{Frame, PixelLayout};
use crate::encode::{EncodedPart, EncoderConfig, QpHint, VideoEncoder};

/// One encoded frame, filled by the output callback.
#[derive(Default)]
struct Output {
  data: Vec<u8>,
  keyframe: bool,
  status: i32,
  done: bool
}

/// The output plus a signal for when the callback has run.
#[derive(Default)]
struct Shared {
  out: Mutex<Output>,
  done: Condvar
}

pub struct VtEncoder {
  session: CFRetained<VTCompressionSession>,
  /// Boxed so the callback's refcon stays put.
  out: Box<Shared>,
  width: u32,
  height: u32,
  layout: PixelLayout,
  last_pts: i64,
  force_key: CFRetained<CFDictionary<CFString, CFType>>,
  /// Converts BGRA capture frames into the encoder's own 4:2:0 buffers.
  stage: Option<Stage>
}

// SAFETY: the session is used from one thread at a time (the encode loop);
// the callback only touches the Mutex-protected output.
unsafe impl Send for VtEncoder {}

unsafe extern "C-unwind" fn on_output(
  refcon: *mut c_void, _frame: *mut c_void, status: i32, _flags: VTEncodeInfoFlags,
  sample: *mut CMSampleBuffer
) {
  let shared = unsafe { &*(refcon as *const Shared) };
  let mut o = shared.out.lock().unwrap();
  o.done = true;
  if status != 0 {
    o.status = status;
  } else if let Some(sample) = unsafe { sample.as_ref() } &&
    let Err(e) = append_annexb(sample, &mut o)
  {
    log::warn!("VideoToolbox output: {e:#}");
    o.status = -1;
  }
  shared.done.notify_all();
}

fn is_keyframe(sample: &CMSampleBuffer) -> bool {
  let Some(attachments) = (unsafe { sample.sample_attachments_array(false) }) else {
    return true;
  };
  // SAFETY: one attachment dictionary per sample.
  let attachments: &objc2_core_foundation::CFArray<CFDictionary> =
    unsafe { attachments.cast_unchecked() };
  let Some(d) = attachments.get(0) else {
    return true;
  };
  super::sys::get(&d, unsafe { kCMSampleAttachmentKey_NotSync })
    .and_then(|v| v.downcast_ref::<CFBoolean>())
    .is_none_or(|b| !b.as_bool())
}

/// Parameter sets (VPS/SPS/PPS or SPS/PPS) of an encoded stream.
fn parameter_sets(fmt: &CMFormatDescription, hevc: bool) -> Vec<&[u8]> {
  let mut sets = Vec::new();
  let mut count = 1;
  let mut i = 0;
  while i < count {
    let (mut p, mut size): (*const u8, usize) = (ptr::null(), 0);
    let st = unsafe {
      if hevc {
        CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
          fmt,
          i,
          &mut p,
          &mut size,
          &mut count,
          ptr::null_mut()
        )
      } else {
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
          fmt,
          i,
          &mut p,
          &mut size,
          &mut count,
          ptr::null_mut()
        )
      }
    };
    if st != 0 || p.is_null() {
      break;
    }
    sets.push(unsafe { std::slice::from_raw_parts(p, size) });
    i += 1;
  }
  sets
}

/// Append `sample`'s NAL units as Annex B; parameter sets first on keyframes.
fn append_annexb(sample: &CMSampleBuffer, o: &mut Output) -> Result<()> {
  let keyframe = is_keyframe(sample);
  o.keyframe |= keyframe;
  if keyframe && let Some(fmt) = unsafe { sample.format_description() } {
    let hevc = unsafe { fmt.media_sub_type() } == kCMVideoCodecType_HEVC;
    for set in parameter_sets(&fmt, hevc) {
      o.data.extend_from_slice(&[0, 0, 0, 1]);
      o.data.extend_from_slice(set);
    }
  }
  let block = unsafe { sample.data_buffer() }.ok_or_else(|| anyhow!("no data buffer"))?;
  let len = unsafe { block.data_length() };
  let mut buf = vec![0u8; len];
  if len > 0 {
    let dst = NonNull::new(buf.as_mut_ptr().cast()).unwrap();
    if unsafe { block.copy_data_bytes(0, len, dst) } != 0 {
      bail!("CMBlockBufferCopyDataBytes failed");
    }
  }
  // 4-byte big-endian lengths → start codes.
  let mut i = 0;
  while i + 4 <= len {
    let n = u32::from_be_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]) as usize;
    i += 4;
    if i + n > len {
      bail!("truncated NAL unit");
    }
    o.data.extend_from_slice(&[0, 0, 0, 1]);
    o.data.extend_from_slice(&buf[i..i + n]);
    i += n;
  }
  Ok(())
}

/// GPU conversion of BGRA capture frames into 4:2:0 buffers from the
/// encoder's pool (VTPixelTransferSession), so the encoder doesn't read the
/// capture surface itself. Measured at 2560×1664 (M5): the encoder took
/// 9–12 ms per frame on ScreenCaptureKit's BGRA surfaces vs ~4.5 ms on its
/// own 4:2:0 buffers; the transfer takes ~4 ms, most of it the capture
/// surface becoming ready, which any first reader waits for.
struct Stage {
  session: CFRetained<VTPixelTransferSession>,
  pool: CFRetained<CVPixelBufferPool>
}

impl Stage {
  fn new(pool: CFRetained<CVPixelBufferPool>) -> Result<Self> {
    let mut s: *mut VTPixelTransferSession = ptr::null_mut();
    let st = unsafe { VTPixelTransferSession::create(None, NonNull::from(&mut s)) };
    let session = NonNull::new(s)
      .filter(|_| st == 0)
      .map(|s| unsafe { CFRetained::from_raw(s) })
      .ok_or_else(|| anyhow!("VTPixelTransferSessionCreate: OSStatus {st}"))?;
    // BT.709 matrix, as the encoder signals: the viewer undoes exactly this
    // and treats the result as sRGB (what the desktop is).
    unsafe {
      for (k, v) in [
        (
          kVTPixelTransferPropertyKey_DestinationYCbCrMatrix,
          kCVImageBufferYCbCrMatrix_ITU_R_709_2
        ),
        (
          kVTPixelTransferPropertyKey_DestinationColorPrimaries,
          kCVImageBufferColorPrimaries_ITU_R_709_2
        ),
        (
          kVTPixelTransferPropertyKey_DestinationTransferFunction,
          kCVImageBufferTransferFunction_ITU_R_709_2
        )
      ] {
        VTSessionSetProperty(&session, k, Some(v));
      }
      VTSessionSetProperty(
        &session,
        kVTPixelTransferPropertyKey_RealTime,
        Some(cf_bool(true))
      );
    }
    Ok(Self { session, pool })
  }

  fn convert(&self, src: &CVPixelBuffer) -> Result<CFRetained<CVPixelBuffer>> {
    let mut out: *mut CVPixelBuffer = ptr::null_mut();
    let st =
      unsafe { CVPixelBufferPool::create_pixel_buffer(None, &self.pool, NonNull::from(&mut out)) };
    let dst = NonNull::new(out)
      .filter(|_| st == 0)
      .map(|b| unsafe { CFRetained::from_raw(b) })
      .ok_or_else(|| anyhow!("CVPixelBufferPoolCreatePixelBuffer: {st}"))?;
    let st = unsafe { self.session.transfer_image(src, &dst) };
    if st != 0 {
      bail!("VTPixelTransferSessionTransferImage: OSStatus {st}");
    }
    Ok(dst)
  }
}

impl VtEncoder {
  pub fn open(cfg: &EncoderConfig, frame: &Frame) -> Result<Self> {
    let codec_type = match cfg.codec {
      Codec::Hevc => kCMVideoCodecType_HEVC,
      Codec::H264 => kCMVideoCodecType_H264,
      c => bail!("VideoToolbox can't encode {c:?} here")
    };
    let out: Box<Shared> = Box::default();
    // Buffers the encoder allocates (the staging pool): 4:2:0, IOSurface.
    let empty = dict(&[]);
    let source_attrs = unsafe {
      dict(&[
        (
          kCVPixelBufferPixelFormatTypeKey,
          &CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32)
        ),
        (
          kCVPixelBufferWidthKey,
          &CFNumber::new_i32(frame.width as i32)
        ),
        (
          kCVPixelBufferHeightKey,
          &CFNumber::new_i32(frame.height as i32)
        ),
        (kCVPixelBufferIOSurfacePropertiesKey, &empty)
      ])
    };
    // Low-latency rate control (VideoToolbox's mode for video calls) holds
    // each frame to its share of the bitrate, but costs 3–4 ms per frame
    // here, so it's opt-in.
    let modes: &[bool] = if cfg.vt_low_latency {
      &[true, false]
    } else {
      &[false]
    };
    let mut created = None;
    for &low_latency in modes {
      let spec = unsafe {
        dict(&[
          (
            kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
            cf_bool(low_latency)
          ),
          (
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
            cf_bool(true)
          )
        ])
      };
      let mut session: *mut VTCompressionSession = ptr::null_mut();
      let st = unsafe {
        VTCompressionSession::create(
          None,
          frame.width as i32,
          frame.height as i32,
          codec_type,
          Some(spec.as_opaque()),
          Some(source_attrs.as_opaque()),
          None,
          Some(on_output),
          &*out as *const Shared as *mut c_void,
          NonNull::from(&mut session)
        )
      };
      match NonNull::new(session) {
        Some(s) if st == 0 => {
          created = Some((unsafe { CFRetained::from_raw(s) }, low_latency));
          break;
        }
        _ => log::info!("VideoToolbox session (low-latency {low_latency}) failed: OSStatus {st}")
      }
    }
    let Some((session, low_latency)) = created else {
      bail!("no hardware {:?} encoder", cfg.codec);
    };
    let stage = match frame.layout {
      PixelLayout::Nv12 => None,
      _ => match unsafe { session.pixel_buffer_pool() }.map(Stage::new) {
        Some(Ok(s)) => Some(s),
        Some(Err(e)) => {
          log::warn!("VideoToolbox staging unavailable, encoding capture frames directly: {e:#}");
          None
        }
        None => {
          log::warn!("VideoToolbox has no buffer pool; encoding capture frames directly");
          None
        }
      }
    };
    let staged = stage.is_some();
    let mut e = Self {
      session,
      out,
      width: frame.width,
      height: frame.height,
      layout: frame.layout,
      last_pts: 0,
      force_key: unsafe { dict(&[(kVTEncodeFrameOptionKey_ForceKeyFrame, cf_bool(true))]) },
      stage
    };
    let profile = unsafe {
      if cfg.codec == Codec::Hevc {
        kVTProfileLevel_HEVC_Main_AutoLevel
      } else {
        kVTProfileLevel_H264_High_AutoLevel
      }
    };
    unsafe {
      e.set(kVTCompressionPropertyKey_RealTime, cf_bool(true));
      e.set(
        kVTCompressionPropertyKey_AllowFrameReordering,
        cf_bool(false)
      );
      e.set(kVTCompressionPropertyKey_ProfileLevel, profile);
      // Infinite GOP: keyframes only on request.
      e.set(
        kVTCompressionPropertyKey_MaxKeyFrameInterval,
        &CFNumber::new_i32(i32::MAX)
      );
      e.set(
        kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
        &CFNumber::new_f64(1e9)
      );
      e.set(
        kVTCompressionPropertyKey_MaxFrameDelayCount,
        &CFNumber::new_i32(0)
      );
      e.set(
        kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
        cf_bool(true)
      );
      e.set(
        kVTCompressionPropertyKey_ColorPrimaries,
        kCVImageBufferColorPrimaries_ITU_R_709_2
      );
      e.set(
        kVTCompressionPropertyKey_TransferFunction,
        kCVImageBufferTransferFunction_ITU_R_709_2
      );
      e.set(
        kVTCompressionPropertyKey_YCbCrMatrix,
        kCVImageBufferYCbCrMatrix_ITU_R_709_2
      );
      if cfg.min_qp > 0 {
        e.set(
          kVTCompressionPropertyKey_MinAllowedFrameQP,
          &CFNumber::new_i32(cfg.min_qp as i32)
        );
      }
    }
    e.set_bitrate(cfg.bitrate);
    e.set_frame_rate(cfg.fps);
    let st = unsafe { e.session.prepare_to_encode_frames() };
    if st != 0 {
      log::warn!("VTCompressionSessionPrepareToEncodeFrames: OSStatus {st}");
    }
    log::info!(
      "encoder VideoToolbox {:?} {}x{}@{} {} Mbps, {} rate control, {} input, keyframe recovery",
      cfg.codec,
      frame.width,
      frame.height,
      cfg.fps,
      cfg.bitrate / 1_000_000,
      if low_latency {
        "low-latency"
      } else {
        "standard"
      },
      if staged {
        "BGRA → 4:2:0 on the GPU"
      } else {
        "4:2:0"
      }
    );
    Ok(e)
  }

  /// Set a session property; false (logged) if the encoder refuses it.
  unsafe fn set(&self, key: &CFString, value: &CFType) -> bool {
    let st = unsafe { VTSessionSetProperty(&self.session, key, Some(value)) };
    if st != 0 {
      log::debug!("VideoToolbox property {key}: OSStatus {st}");
    }
    st == 0
  }
}

impl Drop for VtEncoder {
  fn drop(&mut self) {
    unsafe {
      self.session.complete_frames(kCMTimeInvalid);
      self.session.invalidate();
    }
  }
}

impl VideoEncoder for VtEncoder {
  fn matches(&self, frame: &Frame) -> bool {
    frame.native.is_some() &&
      frame.width == self.width &&
      frame.height == self.height &&
      frame.layout == self.layout
  }

  fn refresh_period(&self) -> Option<u32> {
    None
  }

  fn set_bitrate(&mut self, bps: u64) -> bool {
    // Bytes over a window: at most 1.5× the average in any second, and at
    // most a second's worth in any quarter second (bounds bursts such as
    // keyframes without starving them).
    let bytes = bps as f64 / 8.0;
    let (b1, s1) = (CFNumber::new_f64(bytes * 1.5), CFNumber::new_f64(1.0));
    let (b2, s2) = (CFNumber::new_f64(bytes), CFNumber::new_f64(0.25));
    let limits = objc2_core_foundation::CFArray::<CFType>::from_objects(&[&*b1, &*s1, &*b2, &*s2]);
    unsafe {
      self.set(kVTCompressionPropertyKey_DataRateLimits, &limits);
      self.set(
        kVTCompressionPropertyKey_AverageBitRate,
        &CFNumber::new_i64(bps as i64)
      )
    }
  }

  fn set_frame_rate(&mut self, fps: u32) -> bool {
    unsafe {
      self.set(
        kVTCompressionPropertyKey_ExpectedFrameRate,
        &CFNumber::new_i32(fps.max(1) as i32)
      )
    }
  }

  fn encode(
    &mut self, frame: &Frame, force_keyframe: bool, _hint: Option<&QpHint<'_>>,
    emit: &mut dyn FnMut(EncodedPart<'_>)
  ) -> Result<()> {
    let src = frame
      .native
      .as_ref()
      .ok_or_else(|| anyhow!("VideoToolbox needs a pixel buffer"))?;
    let staged;
    let image = match &self.stage {
      Some(st) => {
        staged = st.convert(src.buffer())?;
        &*staged
      }
      None => src.buffer()
    };
    // Presentation times must increase, also when a frame is re-encoded.
    let pts = (continuum_core::now_us() as i64).max(self.last_pts + 1);
    self.last_pts = pts;
    let time = CMTime {
      value: pts,
      timescale: 1_000_000,
      flags: CMTimeFlags::Valid,
      epoch: 0
    };
    *self.out.out.lock().unwrap() = Output::default();
    let props = force_keyframe.then(|| self.force_key.as_opaque());
    let st = unsafe {
      self.session.encode_frame(
        image,
        time,
        kCMTimeInvalid,
        props,
        ptr::null_mut(),
        ptr::null_mut()
      )
    };
    if st != 0 {
      bail!("VTCompressionSessionEncodeFrame: OSStatus {st}");
    }
    // With no reordering and no frame delay each frame comes out on its own:
    // wait for the callback.
    let o = self.out.out.lock().unwrap();
    let (o, timeout) = self
      .out
      .done
      .wait_timeout_while(o, Duration::from_secs(1), |o| !o.done)
      .unwrap();
    if timeout.timed_out() {
      bail!("VideoToolbox produced no frame within 1 s");
    }
    if o.status != 0 {
      bail!("VideoToolbox encode failed: OSStatus {}", o.status);
    }
    if !o.data.is_empty() {
      emit(EncodedPart { data: &o.data, keyframe: o.keyframe, last: true });
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use objc2_core_video::kCVPixelFormatType_32BGRA;

  use super::*;
  use crate::macos::sys::PixelBuffer;

  fn buffer(w: u32, h: u32, format: u32) -> PixelBuffer {
    crate::macos::sys::test_buffer(w, h, format, |_, _| {})
  }

  fn cfg(low_latency: bool) -> EncoderConfig {
    EncoderConfig {
      codec: Codec::Hevc,
      encoder: None,
      fps: 60,
      bitrate: 10_000_000,
      vaapi_device: None,
      refresh_period: None,
      invalidation: false,
      yuv444: false,
      slices: 1,
      direct_nvenc: false,
      min_qp: 5,
      nvenc_preset: 1,
      aq_spatial: false,
      aq_temporal: false,
      region_qp: false,
      vt_low_latency: low_latency
    }
  }

  fn encodes(layout: PixelLayout, format: u32, low_latency: bool) {
    let (w, h) = (640u32, 360u32);
    let pb = buffer(w, h, format);
    let frame = Frame {
      width: w,
      height: h,
      stride: pb.stride(),
      layout,
      capture_us: 0,
      data: Vec::new(),
      gpu: None,
      native: Some(pb),
      damage: None
    };
    let mut e = VtEncoder::open(&cfg(low_latency), &frame).expect("open");
    assert!(e.matches(&frame));
    let mut parts = Vec::new();
    for i in 0..3 {
      e.encode(&frame, i == 2, None, &mut |p| {
        parts.push((p.data.to_vec(), p.keyframe))
      })
      .expect("encode");
    }
    assert_eq!(parts.len(), 3);
    assert!(parts[0].1, "first frame is a keyframe");
    assert!(!parts[1].1);
    assert!(parts[2].1, "forced keyframe");
    // Annex B, VPS (NAL type 32) first on keyframes.
    assert_eq!(&parts[0].0[..4], &[0, 0, 0, 1]);
    assert_eq!((parts[0].0[4] >> 1) & 0x3f, 32);
    assert!(e.set_bitrate(5_000_000));
    assert!(e.set_frame_rate(30));
  }

  #[test]
  fn encodes_bgra_through_the_gpu_stage() {
    encodes(PixelLayout::Bgra, kCVPixelFormatType_32BGRA, false);
  }

  #[test]
  fn encodes_yuv_directly() {
    encodes(
      PixelLayout::Nv12,
      kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
      false
    );
  }

  #[test]
  fn low_latency_rate_control() {
    encodes(PixelLayout::Bgra, kCVPixelFormatType_32BGRA, true);
  }
}
