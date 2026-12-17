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
  CVPixelBuffer, CVPixelBufferPool, kCVImageBufferCGColorSpaceKey,
  kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferColorPrimariesKey,
  kCVImageBufferICCProfileKey, kCVImageBufferTransferFunction_ITU_R_709_2,
  kCVImageBufferTransferFunctionKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
  kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey,
  kCVPixelBufferWidthKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
};
use objc2_video_toolbox::{
  VTCompressionSession, VTEncodeInfoFlags, VTPixelTransferSession, VTSessionSetProperty,
  kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
  kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_ExpectedFrameRate,
  kVTCompressionPropertyKey_MaxFrameDelayCount, kVTCompressionPropertyKey_MaxKeyFrameInterval,
  kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
  kVTCompressionPropertyKey_MinAllowedFrameQP,
  kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
  kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_Quality,
  kVTCompressionPropertyKey_RealTime, kVTCompressionPropertyKey_TransferFunction,
  kVTCompressionPropertyKey_YCbCrMatrix, kVTEncodeFrameOptionKey_ForceKeyFrame,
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
  stage: Option<Stage>,
  /// Constant-quality rate control (not with low-latency rate control).
  quality: Option<QualityControl>,
  /// Take refinement passes (`--refine-ms`; needs constant-quality mode).
  refine: bool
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
    // BT.709 matrix only, as the encoder signals: the viewer undoes exactly
    // this and treats the result as sRGB (what the capture is). No
    // destination transfer function or primaries, and an untagged source
    // (`strip_color`), so nothing is colour-matched.
    unsafe {
      VTSessionSetProperty(
        &session,
        kVTPixelTransferPropertyKey_DestinationYCbCrMatrix,
        Some(kCVImageBufferYCbCrMatrix_ITU_R_709_2)
      );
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

/// Remove a capture buffer's colour-space tags (ScreenCaptureKit tags its
/// frames sRGB). With them, VideoToolbox colour-matched sRGB into Apple's
/// BT.709 (gamma ~1.96) on the way to the encoder: darks 4 levels brighter,
/// mid-tones 10–14 darker than the lossless tiles drawn over the video,
/// which showed as rectangles of a different colour. Untagged, the video
/// matches the tiles to within compression noise, in both capture formats.
fn strip_color(buf: &CVPixelBuffer) {
  unsafe {
    for key in [
      kCVImageBufferColorPrimariesKey,
      kCVImageBufferTransferFunctionKey,
      kCVImageBufferCGColorSpaceKey,
      kCVImageBufferICCProfileKey
    ] {
      buf.remove_attachment(key);
    }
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
      stage,
      quality: (!low_latency).then(|| QualityControl::new(cfg.bitrate)),
      refine: cfg.region_qp && !low_latency
    };
    if let Some(qc) = &e.quality {
      unsafe {
        e.set(
          kVTCompressionPropertyKey_Quality,
          &CFNumber::new_f64(qc.quality)
        )
      };
    }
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
        "constant-quality"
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
  fn name(&self, codec: Codec) -> String {
    format!("VideoToolbox {}", codec.label())
  }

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
    match &mut self.quality {
      // Quality mode ignores AverageBitRate: the control loop keeps under it.
      Some(qc) => {
        qc.target_bps = bps as f64;
        true
      }
      // Low-latency rate control budgets each frame from the average. No
      // DataRateLimits: with them VideoToolbox held the stream to about an
      // eighth of the target (2.3 of 20 Mbps, measured).
      None => unsafe {
        self.set(
          kVTCompressionPropertyKey_AverageBitRate,
          &CFNumber::new_i64(bps as i64)
        )
      }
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

  /// Static refinement (the server's `--refine-ms` passes): VideoToolbox
  /// takes no per-region QP, so a refinement frame is the whole frame
  /// re-encoded at [`QualityControl::REFINE`]. Only the areas that are
  /// still differ from the reference, so the rest costs little.
  fn region_qp(&self) -> bool {
    self.refine
  }

  fn encode(
    &mut self, frame: &Frame, force_keyframe: bool, hint: Option<&QpHint<'_>>,
    emit: &mut dyn FnMut(EncodedPart<'_>)
  ) -> Result<()> {
    let src = frame
      .native
      .as_ref()
      .ok_or_else(|| anyhow!("VideoToolbox needs a pixel buffer"))?;
    strip_color(src.buffer());
    let staged;
    let image = match &self.stage {
      Some(st) => {
        staged = st.convert(src.buffer())?;
        &*staged
      }
      None => src.buffer()
    };
    let first = self.last_pts == 0;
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
    // Keyframes (the first frame, and on request) at capped quality: at 0.95
    // a detailed 2560×1664 picture was ~2.5 MB, a burst the network has to
    // take at once. The following frames refine still areas anyway.
    let keyframe = force_keyframe || first;
    // Refinement: the screen has settled, so sharpen it. Without this a
    // still screen kept the quality it had when motion stopped (down to
    // 0.3 after a burst): no frames are sent while nothing changes, so
    // the control loop never raised it again.
    // VideoToolbox sets quality per frame, not per region: while something
    // else on screen keeps moving, each pass re-encodes that at REFINE
    // too. A budget of half the target bitrate bounds what passes cost.
    let now = continuum_core::now_us();
    let refining = !keyframe &&
      hint.is_some_and(|h| h.inside < 0) &&
      self
        .quality
        .as_mut()
        .is_some_and(|qc| qc.refine_allowed(now));
    let special = if keyframe {
      Some(QualityControl::KEYFRAME_MAX)
    } else if refining {
      Some(QualityControl::REFINE)
    } else {
      None
    };
    // The steady quality to go back to, if this frame uses another.
    let capped = self.quality.as_ref().and_then(|qc| {
      let q = special?;
      ((keyframe && qc.quality > q) || (refining && qc.quality < q)).then_some(qc.quality)
    });
    if capped.is_some() {
      let q = special.unwrap();
      unsafe { self.set(kVTCompressionPropertyKey_Quality, &CFNumber::new_f64(q)) };
    }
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
    let bytes = o.data.len();
    drop(o);
    if let Some(q) = capped {
      unsafe { self.set(kVTCompressionPropertyKey_Quality, &CFNumber::new_f64(q)) };
    }
    if refining {
      log::debug!("VideoToolbox refinement: {} KiB", bytes / 1024);
      if let Some(qc) = &mut self.quality {
        qc.refined(bytes);
      }
      // A one-off at its own quality: not a rate the loop should react to.
      return Ok(());
    }
    if let Some(q) = self
      .quality
      .as_mut()
      .and_then(|qc| qc.frame(continuum_core::now_us(), bytes))
    {
      log::debug!("VideoToolbox quality {q:.2}");
      unsafe { self.set(kVTCompressionPropertyKey_Quality, &CFNumber::new_f64(q)) };
    }
    Ok(())
  }
}

/// Steers VideoToolbox's constant-quality mode (`Quality`) so the output
/// stays under the target bitrate.
///
/// Why not its bitrate modes, measured at 2560×1664, 20 Mbps, 60 fps, on a
/// desktop screenshot held still, scrolled, then still (luma PSNR against a
/// near-lossless encode of the same frames):
///
/// | Mode | Bitrate | PSNR still / scrolling / settled |
/// |---|---|---|
/// | AverageBitRate + DataRateLimits | 2.3 Mbps | 46.8 / 46.3 / 46.1 dB |
/// | AverageBitRate | 6.1 Mbps | 48.9 / 51.0 / 54.5 dB |
/// | ConstantBitRate | 35 Mbps | 46.8 / 46.5 / 46.3 dB |
/// | Quality 0.95 | 4.3 Mbps | 56.6 / 56.5 / 56.4 dB |
///
/// Quality ignores AverageBitRate (25 Mbps on heavy content with an 8 Mbps
/// target), hence this loop: down fast while over the target, up slowly
/// while well under it.
struct QualityControl {
  target_bps: f64,
  quality: f64,
  /// (time, bytes) of frames since the last change, within 1 s.
  window: std::collections::VecDeque<(u64, usize)>,
  changed_us: u64,
  /// Bytes refinement may still spend, and when it was last topped up.
  refine_budget: f64,
  refine_at_us: u64
}

impl QualityControl {
  const KEYFRAME_MAX: f64 = 0.75;
  const MAX: f64 = 0.95;
  const MIN: f64 = 0.3;
  /// Refinement frames (still areas, after motion stops). Measured on a
  /// 2560×1664 screenshot left at MIN: 33.6 → 42.8 dB (RGB PSNR, which
  /// 4:2:0 caps near 45 here) with one 353 KiB frame; the second, 24 KiB.
  const REFINE: f64 = 0.95;
  /// Refinement may average this share of the target bitrate, saving up
  /// at most a second of the full target.
  const REFINE_SHARE: f64 = 0.5;

  /// Whether a refinement pass fits the budget now.
  fn refine_allowed(&mut self, now_us: u64) -> bool {
    let full = self.target_bps / 8.0;
    let dt = now_us.saturating_sub(self.refine_at_us) as f64 / 1e6;
    self.refine_budget = (self.refine_budget + full * Self::REFINE_SHARE * dt).min(full);
    self.refine_at_us = now_us;
    self.refine_budget > 0.0
  }

  fn refined(&mut self, bytes: usize) {
    self.refine_budget -= bytes as f64;
  }

  fn new(target_bps: u64) -> Self {
    Self {
      target_bps: target_bps as f64,
      quality: Self::MAX,
      window: Default::default(),
      changed_us: 0,
      // Full on first use (refilled from time 0).
      refine_budget: 0.0,
      refine_at_us: 0
    }
  }

  /// Record an encoded frame; returns the quality to switch to, if any.
  fn frame(&mut self, now_us: u64, bytes: usize) -> Option<f64> {
    self.window.push_back((now_us, bytes));
    while self
      .window
      .front()
      .is_some_and(|&(t, _)| now_us.saturating_sub(t) > 1_000_000)
    {
      self.window.pop_front();
    }
    let since_change = now_us.saturating_sub(self.changed_us);
    // One frame worth a quarter second of budget: back off at once.
    let burst = bytes as f64 * 8.0 > self.target_bps * 0.25;
    if since_change < 100_000 && !burst {
      return None;
    }
    // Over at least 250 ms, so a single frame doesn't read as a rate.
    let span = now_us.saturating_sub(self.window.front()?.0).max(250_000) as f64 / 1e6;
    let rate = self.window.iter().map(|&(_, b)| b).sum::<usize>() as f64 * 8.0 / span;
    let q = if rate > self.target_bps || burst {
      let over = (rate / self.target_bps).max(if burst { 1.5 } else { 1.0 });
      self.quality - 0.05 * over.min(3.0)
    } else if rate < self.target_bps * 0.6 && since_change >= 250_000 {
      self.quality + 0.02
    } else {
      return None;
    }
    .clamp(Self::MIN, Self::MAX);
    if (q - self.quality).abs() < 0.004 {
      return None;
    }
    self.quality = q;
    self.changed_us = now_us;
    // Measure the new setting on its own frames.
    self.window.clear();
    Some(q)
  }
}

#[cfg(test)]
pub(super) mod tests {
  use objc2_core_video::kCVPixelFormatType_32BGRA;

  use super::*;
  use crate::macos::sys::PixelBuffer;

  fn buffer(w: u32, h: u32, format: u32) -> PixelBuffer {
    crate::macos::sys::test_buffer(w, h, format, |_, _| {})
  }

  pub fn cfg_pub() -> EncoderConfig {
    cfg(false)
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
  fn quality_backs_off_over_target_and_recovers() {
    let mut qc = QualityControl::new(8_000_000);
    let frame_us = 16_667;
    // 60 fps at 16 Mbps (twice the target): quality drops.
    let mut t = 1_000_000;
    for _ in 0..60 {
      t += frame_us;
      qc.frame(t, 33_000);
    }
    let low = qc.quality;
    assert!(low < QualityControl::MAX - 0.1, "{low}");
    assert!(low >= QualityControl::MIN);
    // Then 1 Mbps: it climbs back, slowly.
    for _ in 0..600 {
      t += frame_us;
      qc.frame(t, 2_000);
    }
    assert!(qc.quality > low + 0.05, "{} vs {low}", qc.quality);
    // Under the target but not far under: holds.
    let held = qc.quality;
    for _ in 0..120 {
      t += frame_us;
      assert_eq!(qc.frame(t, 12_500), None); // 6 Mbps of 8
    }
    assert_eq!(qc.quality, held);
  }

  #[test]
  fn one_huge_frame_backs_off_at_once() {
    let mut qc = QualityControl::new(8_000_000);
    qc.frame(1_000_000, 1_000);
    // 300 KB = 2.4 Mbit, over a quarter second of an 8 Mbps budget.
    assert!(qc.frame(1_010_000, 300_000).is_some());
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

/// Rate-control bench on real desktop content (see ARCHITECTURE.md, "Rate
/// control"); `BENCH_BPS` sets the target.
/// `CONTINUUM_VT_BENCH=<src.bgra>,<w>,<h>,<out.hevc>` (raw BGRA from
/// `ffmpeg -i shot.png -f rawvideo -pix_fmt bgra`): 30 still frames, 60
/// scrolled 8 px each, 60 still, at 60 fps and 20 Mbps. Writes the stream
/// and source frames 29, 60 and 149 (`<out.hevc>.src<n>.bgra`) for PSNR.
#[cfg(test)]
mod rc_bench {
  use std::io::Write;

  use super::*;
  use crate::encode::RegionMask;

  /// `CONTINUUM_VT_REFINE=<src.bgra>,<w>,<h>,<out.hevc>`: a still picture
  /// encoded at the lowest steady quality (as after a burst of motion),
  /// then two refinement frames, then two ordinary ones. Prints each
  /// frame's size; decode `<out.hevc>` to compare each frame with the source.
  #[test]
  #[ignore]
  fn refine_bench() {
    let spec = std::env::var("CONTINUUM_VT_REFINE").expect("CONTINUUM_VT_REFINE");
    let p: Vec<&str> = spec.split(',').collect();
    let (w, h): (u32, u32) = (p[1].parse().unwrap(), p[2].parse().unwrap());
    let src = std::fs::read(p[0]).unwrap();
    let row = w as usize * 4;
    let mut out = std::fs::File::create(p[3]).unwrap();
    let mut cfg = super::tests::cfg_pub();
    cfg.bitrate = 20_000_000;
    cfg.region_qp = true;
    let mut mask = RegionMask::new(w, h);
    mask.fill();
    let hint = QpHint { mask: &mask, inside: -12, outside: 0 };
    let mut enc: Option<VtEncoder> = None;
    for i in 0..7u32 {
      let pb = crate::macos::sys::test_buffer(
        w,
        h,
        objc2_core_video::kCVPixelFormatType_32BGRA,
        |px, stride| {
          for y in 0..h as usize {
            px[y * stride..y * stride + row].copy_from_slice(&src[y * row..y * row + row]);
          }
        }
      );
      let frame = Frame {
        width: w,
        height: h,
        stride: pb.stride(),
        layout: PixelLayout::Bgra,
        capture_us: 0,
        data: Vec::new(),
        gpu: None,
        native: Some(pb),
        damage: None
      };
      let e = enc.get_or_insert_with(|| {
        let mut e = VtEncoder::open(&cfg, &frame).unwrap();
        let qc = e.quality.as_mut().unwrap();
        qc.quality = QualityControl::MIN;
        unsafe {
          e.set(
            kVTCompressionPropertyKey_Quality,
            &CFNumber::new_f64(QualityControl::MIN)
          )
        };
        e
      });
      let refine = matches!(i, 3 | 4);
      let mut bytes = 0;
      e.encode(&frame, false, refine.then_some(&hint), &mut |part| {
        bytes += part.data.len();
        out.write_all(part.data).unwrap();
      })
      .unwrap();
      eprintln!(
        "REFINE frame {i}{}: {} KiB",
        if refine { " (refinement)" } else { "" },
        bytes / 1024
      );
      std::thread::sleep(std::time::Duration::from_millis(16));
    }
  }

  #[test]
  #[ignore]
  fn rc_bench() {
    let _ = env_logger::builder().is_test(true).try_init();
    let spec = std::env::var("CONTINUUM_VT_BENCH").expect("CONTINUUM_VT_BENCH");
    let p: Vec<&str> = spec.split(',').collect();
    let (w, h): (u32, u32) = (p[1].parse().unwrap(), p[2].parse().unwrap());
    let src = std::fs::read(p[0]).unwrap();
    let row = w as usize * 4;
    let mut out = std::fs::File::create(p[3]).unwrap();
    let mut cfg = super::tests::cfg_pub();
    cfg.bitrate = std::env::var("BENCH_BPS")
      .ok()
      .and_then(|v| v.parse().ok())
      .unwrap_or(20_000_000);
    cfg.fps = 60;
    let mut enc: Option<VtEncoder> = None;
    let (mut bytes, mut times) = (0usize, Vec::new());
    let mut seg = [0usize; 3];
    for i in 0..150u32 {
      let shift = match i {
        0..30 => 0,
        30..90 => (i - 29) * 8,
        _ => 60 * 8
      } as usize;
      let pb = crate::macos::sys::test_buffer(
        w,
        h,
        objc2_core_video::kCVPixelFormatType_32BGRA,
        |px, stride| {
          for y in 0..h as usize {
            let sy = (y + shift) % h as usize;
            px[y * stride..y * stride + row].copy_from_slice(&src[sy * row..sy * row + row]);
          }
        }
      );
      if [29, 60, 149].contains(&i) {
        let mut f = std::fs::File::create(format!("{}.src{i}.bgra", p[3])).unwrap();
        for y in 0..h as usize {
          let sy = (y + shift) % h as usize;
          f.write_all(&src[sy * row..sy * row + row]).unwrap();
        }
      }
      let frame = Frame {
        width: w,
        height: h,
        stride: pb.stride(),
        layout: PixelLayout::Bgra,
        capture_us: 0,
        data: Vec::new(),
        gpu: None,
        native: Some(pb),
        damage: None
      };
      let e = enc.get_or_insert_with(|| VtEncoder::open(&cfg, &frame).unwrap());
      let t = std::time::Instant::now();
      let si = match i {
        0..30 => 0,
        30..90 => 1,
        _ => 2
      };
      e.encode(&frame, false, None, &mut |part| {
        bytes += part.data.len();
        seg[si] += part.data.len();
        out.write_all(part.data).unwrap();
      })
      .unwrap();
      times.push(t.elapsed().as_secs_f64() * 1e3);
      std::thread::sleep(std::time::Duration::from_millis(16));
    }
    times.sort_by(f64::total_cmp);
    eprintln!(
      "BENCH {} Mbps target: {:.1} Mbps, encode median {:.2} ms",
      cfg.bitrate / 1_000_000,
      bytes as f64 * 8.0 / 2.5 / 1e6,
      times[75]
    );
    eprintln!(
      "BENCH segments: still {:.1} Mbps, scrolling {:.1} Mbps, settled {:.1} Mbps",
      seg[0] as f64 * 8.0 / 0.5 / 1e6,
      seg[1] as f64 * 8.0 / 1.0 / 1e6,
      seg[2] as f64 * 8.0 / 1.0 / 1e6
    );
  }
}
