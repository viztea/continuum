//! FFmpeg (libavcodec) encoder wrapper tuned for interactive streaming:
//! no B-frames, no lookahead, infinite GOP with on-demand IDR, in-band
//! parameter sets (Annex-B), BT.709 limited range.

use std::ffi::CString;
use std::ptr;

use anyhow::{Context, Result, anyhow, bail};
use continuum_core::wire::Codec;
use ffmpeg_next::format::Pixel;
use ffmpeg_next::{self as ff, Dictionary, Rational, ffi};

use crate::capture::{Frame, PixelLayout, Rect};

#[derive(Clone, Debug)]
pub struct EncoderConfig {
  pub codec: Codec,
  pub encoder: Option<String>,
  pub fps: u32,
  pub bitrate: u64,
  pub vaapi_device: Option<String>,
  /// Recover from loss with periodic intra refresh (a wave every this many
  /// frames) instead of keyframes, where the encoder supports it.
  pub refresh_period: Option<u32>,
  /// Recover from loss with reference-frame invalidation where the encoder
  /// supports it (direct NVENC).
  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  pub invalidation: bool,
  /// Full-resolution chroma (HEVC 4:4:4, direct NVENC): sharp colored text.
  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  pub yuv444: bool,
  /// Slices per frame for the direct NVENC encoder; each slice is sent as
  /// soon as it's encoded.
  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  pub slices: u32,
  /// Use the direct NVENC encoder (sub-frame output) for GPU frames.
  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  pub direct_nvenc: bool,
  /// Lowest QP allowed (0: no floor). Direct NVENC.
  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  pub min_qp: u8,
  /// Direct NVENC preset, 1 (fastest) to 7 (best quality).
  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  pub nvenc_preset: u8,
  /// Direct NVENC adaptive quantization: spatial, and also temporal.
  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  pub aq_spatial: bool,
  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  pub aq_temporal: bool,
  /// Accept per-region QP offsets ([`QpHint`]). Direct NVENC.
  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  pub region_qp: bool,
  /// VideoToolbox low-latency rate control (macOS).
  #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
  pub vt_low_latency: bool
}

/// Side of a [`RegionMask`] cell in pixels. Divides the encoders' block
/// sizes (16 px H.264 macroblocks, 32 px HEVC coding tree blocks).
pub const MASK_CELL: u32 = 16;

/// Which parts of a frame changed, on a 16 px grid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegionMask {
  cols: u32,
  rows: u32,
  cells: Vec<bool>
}

impl RegionMask {
  /// An empty mask for a `w`×`h` frame.
  pub fn new(w: u32, h: u32) -> Self {
    let (cols, rows) = (w.div_ceil(MASK_CELL), h.div_ceil(MASK_CELL));
    Self {
      cols,
      rows,
      cells: vec![false; (cols * rows) as usize]
    }
  }

  /// Covers a `w`×`h` frame.
  pub fn fits(&self, w: u32, h: u32) -> bool {
    self.cols == w.div_ceil(MASK_CELL) && self.rows == h.div_ceil(MASK_CELL)
  }

  pub fn clear(&mut self) {
    self.cells.fill(false);
  }

  pub fn fill(&mut self) {
    self.cells.fill(true);
  }

  pub fn add(&mut self, r: Rect) {
    if r.w == 0 || r.h == 0 {
      return;
    }
    let c0 = (r.x / MASK_CELL).min(self.cols);
    let c1 = (r.x + r.w).div_ceil(MASK_CELL).min(self.cols);
    let r0 = (r.y / MASK_CELL).min(self.rows);
    let r1 = (r.y + r.h).div_ceil(MASK_CELL).min(self.rows);
    for row in r0..r1 {
      let base = (row * self.cols) as usize;
      self.cells[base + c0 as usize..base + c1 as usize].fill(true);
    }
  }

  /// Columns and rows of cells.
  pub fn dims(&self) -> (u32, u32) {
    (self.cols, self.rows)
  }

  /// One flag per 16 px cell, row-major.
  pub fn cells(&self) -> &[bool] {
    &self.cells
  }

  pub fn cells_mut(&mut self) -> &mut [bool] {
    &mut self.cells
  }

  /// Unmark the cells marked in `o`.
  pub fn subtract(&mut self, o: &RegionMask) {
    for (a, b) in self.cells.iter_mut().zip(&o.cells) {
      *a &= !*b;
    }
  }

  pub fn union(&mut self, o: &RegionMask) {
    for (a, b) in self.cells.iter_mut().zip(&o.cells) {
      *a |= *b;
    }
  }

  pub fn is_empty(&self) -> bool {
    !self.cells.contains(&true)
  }

  /// Fraction of the frame marked.
  pub fn coverage(&self) -> f32 {
    self.cells.iter().filter(|&&c| c).count() as f32 / self.cells.len().max(1) as f32
  }

  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  /// Is any cell under the `block`-px square at pixel (`x`, `y`) marked?
  pub fn touches(&self, x: u32, y: u32, block: u32) -> bool {
    let c0 = x / MASK_CELL;
    let c1 = (x + block).div_ceil(MASK_CELL).min(self.cols);
    let r0 = y / MASK_CELL;
    let r1 = (y + block).div_ceil(MASK_CELL).min(self.rows);
    (r0..r1).any(|r| (c0..c1).any(|c| self.cells[(r * self.cols + c) as usize]))
  }
}

/// Per-region quality for one picture: a QP offset for blocks touching the
/// mask, another for the rest (negative = sharper).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct QpHint<'a> {
  pub mask: &'a RegionMask,
  pub inside: i8,
  pub outside: i8
}

/// A piece of an encoded frame, handed out as soon as it exists.
pub struct EncodedPart<'a> {
  pub data: &'a [u8],
  pub keyframe: bool,
  /// Final part of the frame.
  pub last: bool
}

pub trait VideoEncoder: Send {
  /// Can this encoder take `frame` (same size/format/pool)?
  fn matches(&self, frame: &Frame) -> bool;
  /// What the viewer's stats call it ("NVENC HEVC", "h264_vaapi"), given
  /// the stream's codec.
  fn name(&self, codec: Codec) -> String {
    codec.label().to_string()
  }
  /// Set when the stream heals by intra refresh.
  fn refresh_period(&self) -> Option<u32>;
  /// The stream recovers by reference-frame invalidation.
  fn invalidation(&self) -> bool {
    false
  }
  /// Stop using frames `from..=to` (encode indices since this encoder was
  /// opened) as references. Returns false if that isn't possible (a
  /// keyframe is needed instead).
  fn invalidate(&mut self, _from: u64, _to: u64) -> bool {
    false
  }
  /// Change the bitrate live, without a keyframe (adaptive bitrate).
  /// Returns false if this encoder can't.
  fn set_bitrate(&mut self, _bps: u64) -> bool {
    false
  }
  /// Change the frame rate rate control budgets for (bits per frame =
  /// bitrate / fps) live. Returns false if this encoder can't.
  fn set_frame_rate(&mut self, _fps: u32) -> bool {
    false
  }
  /// Takes [`QpHint`]s.
  fn region_qp(&self) -> bool {
    false
  }
  /// Average QP of the last encoded frame, where known.
  fn last_qp(&self) -> Option<u32> {
    None
  }
  /// Encode `frame`, calling `emit` for each part as it becomes available
  /// (the last one flagged). `hint` shifts quality between regions.
  fn encode(
    &mut self, frame: &Frame, force_keyframe: bool, hint: Option<&QpHint<'_>>,
    emit: &mut dyn FnMut(EncodedPart<'_>)
  ) -> Result<()>;
}

/// Best encoder for `frame`: direct NVENC (sub-frame output) for GPU frames
/// on Linux, otherwise FFmpeg.
pub fn open_encoder(cfg: &EncoderConfig, frame: &Frame) -> Result<Box<dyn VideoEncoder>> {
  #[cfg(target_os = "linux")]
  if cfg.direct_nvenc &&
    frame.gpu.is_some() &&
    cfg.encoder.as_deref().is_none_or(|e| e.ends_with("_nvenc")) &&
    matches!(cfg.codec, Codec::H264 | Codec::Hevc)
  {
    match crate::linux::nvenc::NvencEncoder::open(cfg, frame) {
      Ok(e) => return Ok(Box::new(e)),
      Err(e) => log::warn!("direct NVENC unavailable, using FFmpeg: {e:#}")
    }
  }
  // macOS: VideoToolbox directly for capture pixel buffers, unless an
  // FFmpeg encoder was asked for by name.
  #[cfg(target_os = "macos")]
  if frame.native.is_some() &&
    cfg.encoder.is_none() &&
    matches!(cfg.codec, Codec::H264 | Codec::Hevc)
  {
    match crate::macos::vt::VtEncoder::open(cfg, frame) {
      Ok(e) => return Ok(Box::new(e)),
      Err(e) => log::warn!("direct VideoToolbox unavailable, using FFmpeg: {e:#}")
    }
  }
  Ok(Box::new(Encoder::open(cfg, frame)?))
}

impl VideoEncoder for Encoder {
  fn matches(&self, frame: &Frame) -> bool {
    Encoder::matches(self, frame)
  }

  fn name(&self, _: Codec) -> String {
    self.name.clone()
  }

  fn refresh_period(&self) -> Option<u32> {
    self.refresh_period
  }

  fn encode(
    &mut self, frame: &Frame, force_keyframe: bool, _hint: Option<&QpHint<'_>>,
    emit: &mut dyn FnMut(EncodedPart<'_>)
  ) -> Result<()> {
    // FFmpeg hands out whole frames: one part each.
    self.encode_packets(frame, force_keyframe, |data, keyframe| {
      emit(EncodedPart { data, keyframe, last: true })
    })
  }
}

/// Encoders whose FFmpeg wrappers implement periodic intra refresh.
fn supports_intra_refresh(name: &str) -> bool {
  name.ends_with("_nvenc") || name == "libx264" || name == "libx265"
}

/// First DRM render node driven by a VAAPI-capable kernel driver.
fn find_vaapi_device() -> Option<String> {
  let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
    .ok()?
    .filter_map(|e| e.ok())
    .map(|e| e.file_name().to_string_lossy().into_owned())
    .filter(|n| n.starts_with("renderD"))
    .collect();
  nodes.sort();
  nodes.into_iter().find_map(|n| {
    let driver = std::fs::read_link(format!("/sys/class/drm/{n}/device/driver")).ok()?;
    let driver = driver.file_name()?.to_string_lossy().into_owned();
    matches!(driver.as_str(), "amdgpu" | "i915" | "xe" | "radeon").then(|| format!("/dev/dri/{n}"))
  })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
  VideoToolbox,
  Vaapi,
  Nvenc,
  Software
}

impl Family {
  fn of(name: &str) -> Self {
    if name.ends_with("_videotoolbox") {
      Self::VideoToolbox
    } else if name.ends_with("_vaapi") {
      Self::Vaapi
    } else if name.ends_with("_nvenc") {
      Self::Nvenc
    } else {
      Self::Software
    }
  }
}

fn candidates(codec: Codec) -> &'static [&'static str] {
  match (codec, cfg!(target_os = "macos")) {
    (Codec::H264, true) => &["h264_videotoolbox", "libx264"],
    (Codec::Hevc, true) => &["hevc_videotoolbox", "libx265"],
    (Codec::Av1, true) => &["libsvtav1"],
    (Codec::H264, false) => &["h264_nvenc", "h264_vaapi", "libx264"],
    (Codec::Hevc, false) => &["hevc_nvenc", "hevc_vaapi", "libx265"],
    (Codec::Av1, false) => &["av1_nvenc", "av1_vaapi", "libsvtav1"]
  }
}

/// Owned VAAPI device + frames pool.
struct HwFrames {
  device: *mut ffi::AVBufferRef,
  frames: *mut ffi::AVBufferRef
}

unsafe impl Send for HwFrames {}

impl Drop for HwFrames {
  fn drop(&mut self) {
    unsafe {
      ffi::av_buffer_unref(&mut self.frames);
      ffi::av_buffer_unref(&mut self.device);
    }
  }
}

fn check(ret: i32, what: &str) -> Result<()> {
  if ret < 0 {
    Err(anyhow!("{what}: {}", ff::Error::from(ret)))
  } else {
    Ok(())
  }
}

impl HwFrames {
  fn vaapi(device_path: &str, width: u32, height: u32) -> Result<Self> {
    let path = CString::new(device_path)?;
    unsafe {
      let mut device = ptr::null_mut();
      check(
        ffi::av_hwdevice_ctx_create(
          &mut device,
          ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
          path.as_ptr(),
          ptr::null_mut(),
          0
        ),
        "av_hwdevice_ctx_create(vaapi)"
      )?;
      let mut frames = ffi::av_hwframe_ctx_alloc(device);
      if frames.is_null() {
        ffi::av_buffer_unref(&mut device);
        bail!("av_hwframe_ctx_alloc failed");
      }
      let fc = (*frames).data as *mut ffi::AVHWFramesContext;
      (*fc).format = ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
      (*fc).sw_format = ffi::AVPixelFormat::AV_PIX_FMT_NV12;
      (*fc).width = width as i32;
      (*fc).height = height as i32;
      (*fc).initial_pool_size = 4;
      if let Err(e) = check(ffi::av_hwframe_ctx_init(frames), "av_hwframe_ctx_init") {
        ffi::av_buffer_unref(&mut frames);
        ffi::av_buffer_unref(&mut device);
        return Err(e);
      }
      Ok(Self { device, frames })
    }
  }
}

/// RGB → YUV conversion with explicit BT.709 coefficients (swscale defaults
/// to BT.601, which shifts colors).
struct Scaler(*mut ffi::SwsContext);

unsafe impl Send for Scaler {}

impl Scaler {
  fn new(src: Pixel, dst: Pixel, w: u32, h: u32) -> Result<Self> {
    unsafe {
      let ctx = ffi::sws_getContext(
        w as i32,
        h as i32,
        src.into(),
        w as i32,
        h as i32,
        dst.into(),
        ffi::SwsFlags::SWS_POINT as i32,
        ptr::null_mut(),
        ptr::null_mut(),
        ptr::null()
      );
      if ctx.is_null() {
        bail!("sws_getContext {src:?} → {dst:?} failed");
      }
      let coeffs = ffi::sws_getCoefficients(ffi::SWS_CS_ITU709 as i32);
      ffi::sws_setColorspaceDetails(ctx, coeffs, 1, coeffs, 0, 0, 1 << 16, 1 << 16);
      Ok(Self(ctx))
    }
  }

  fn run(&mut self, src: &[u8], stride: usize, height: u32, dst: &mut ff::frame::Video) {
    unsafe {
      let src_planes = [src.as_ptr(), ptr::null(), ptr::null(), ptr::null()];
      let src_strides = [stride as i32, 0, 0, 0];
      let d = dst.as_mut_ptr();
      ffi::sws_scale(
        self.0,
        src_planes.as_ptr(),
        src_strides.as_ptr(),
        0,
        height as i32,
        (*d).data.as_ptr() as *const *mut u8,
        (*d).linesize.as_ptr()
      );
    }
  }
}

impl Drop for Scaler {
  fn drop(&mut self) {
    unsafe { ffi::sws_freeContext(self.0) }
  }
}

fn rgb_pixel(layout: PixelLayout) -> Pixel {
  match layout {
    PixelLayout::Bgra => Pixel::BGRA,
    PixelLayout::Bgrx => Pixel::BGRZ,
    PixelLayout::Rgba => Pixel::RGBA,
    PixelLayout::Rgbx => Pixel::RGBZ,
    #[cfg(target_os = "macos")]
    PixelLayout::Nv12 => Pixel::NV12
  }
}

pub struct Encoder {
  pub name: String,
  pub width: u32,
  pub height: u32,
  layout: PixelLayout,
  enc: ff::encoder::Video,
  scaler: Option<Scaler>,
  staging: ff::frame::Video,
  hw: Option<HwFrames>,
  /// Frames arrive as hardware (CUDA) frames; no CPU conversion or upload.
  gpu_input: bool,
  /// Identity of the hardware frames pool the encoder was opened with.
  gpu_frames: usize,
  /// Set when the stream heals by intra refresh (frames flagged REFRESH).
  pub refresh_period: Option<u32>,
  pts: i64,
  packet: ff::Packet
}

impl Encoder {
  /// Open the configured encoder for `frame`, or the first candidate that
  /// works. GPU frames restrict the choice to NVENC.
  pub fn open(cfg: &EncoderConfig, frame: &Frame) -> Result<Self> {
    #[cfg(target_os = "macos")]
    if frame.layout == PixelLayout::Nv12 {
      bail!("the FFmpeg encoders take packed RGB frames (drop --capture-yuv)");
    }
    ff::init().context("ffmpeg init")?;
    let (width, height, layout) = (frame.width, frame.height, frame.layout);
    let names: Vec<&str> = match &cfg.encoder {
      Some(n) => vec![n.as_str()],
      None => candidates(cfg.codec).to_vec()
    };
    let names: Vec<&str> = if frame.gpu.is_some() {
      names
        .into_iter()
        .filter(|n| Family::of(n) == Family::Nvenc)
        .collect()
    } else {
      names
    };
    let mut last_err = anyhow!("no encoder candidates for {:?}", cfg.codec);
    for name in names {
      match Self::open_named(name, cfg, width, height, layout, frame.gpu.as_ref()) {
        Ok(e) => {
          log::info!(
            "encoder {name} {width}x{height}@{} {} Mbps{}{}",
            cfg.fps,
            cfg.bitrate / 1_000_000,
            if e.gpu_input { ", zero-copy input" } else { "" },
            match e.refresh_period {
              Some(p) => format!(", intra refresh every {p} frames"),
              None => ", keyframe recovery".into()
            }
          );
          return Ok(e);
        }
        Err(e) => {
          log::info!("encoder {name} unavailable: {e:#}");
          last_err = e;
        }
      }
    }
    Err(last_err)
  }

  fn open_named(
    name: &str, cfg: &EncoderConfig, width: u32, height: u32, layout: PixelLayout,
    gpu: Option<&ff::frame::Video>
  ) -> Result<Self> {
    let codec = ff::encoder::find_by_name(name).ok_or_else(|| anyhow!("not built into ffmpeg"))?;
    let family = Family::of(name);

    // What we hand the encoder, and whether we convert first.
    let rgb = rgb_pixel(layout);
    let (enc_fmt, staging_fmt) = match family {
      // NVENC converts RGB→YUV on the GPU from the CUDA frame directly.
      Family::Nvenc if gpu.is_some() => (Pixel::CUDA, None),
      // Only the HEVC VideoToolbox encoder takes BGRA directly.
      Family::VideoToolbox
        if name == "hevc_videotoolbox" &&
          matches!(layout, PixelLayout::Bgra | PixelLayout::Bgrx) =>
      {
        (Pixel::BGRA, None)
      }
      Family::Nvenc => (rgb, None),
      Family::Vaapi => (Pixel::VAAPI, Some(Pixel::NV12)),
      Family::VideoToolbox => (Pixel::NV12, Some(Pixel::NV12)),
      Family::Software => (Pixel::YUV420P, Some(Pixel::YUV420P))
    };

    let mut enc = ff::codec::context::Context::new_with_codec(codec)
      .encoder()
      .video()?;
    enc.set_width(width);
    enc.set_height(height);
    enc.set_format(enc_fmt);
    enc.set_time_base(Rational::new(1, cfg.fps as i32));
    enc.set_frame_rate(Some(Rational::new(cfg.fps as i32, 1)));
    enc.set_bit_rate(cfg.bitrate as usize);
    enc.set_max_bit_rate(cfg.bitrate as usize);
    let refresh_period = cfg.refresh_period.filter(|_| supports_intra_refresh(name));
    // With intra refresh the "GOP" is the refresh period (the wrappers turn
    // the real GOP infinite); otherwise effectively no periodic keyframes.
    enc.set_gop(refresh_period.unwrap_or(cfg.fps * 3600));
    enc.set_max_b_frames(0);
    enc.set_colorspace(ff::color::Space::BT709);
    // VideoToolbox only takes RGB input as full range (and signals it in the
    // VUI); everything we convert ourselves is limited range.
    enc.set_color_range(if family == Family::VideoToolbox && staging_fmt.is_none() {
      ff::color::Range::JPEG
    } else {
      ff::color::Range::MPEG
    });
    enc.set_flags(ff::codec::Flags::LOW_DELAY);
    unsafe {
      let c = enc.as_mut_ptr();
      (*c).color_primaries = ffi::AVColorPrimaries::AVCOL_PRI_BT709;
      (*c).color_trc = ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
      // ~2 frames (at 60 fps) of VBV: bounded per-frame size without starving
      // IDRs, even when the frame rate is high.
      (*c).rc_buffer_size = (cfg.bitrate / cfg.fps.min(60) as u64 * 2) as i32;
    }

    let hw = if family == Family::Vaapi {
      let device = cfg
        .vaapi_device
        .clone()
        .or_else(find_vaapi_device)
        .ok_or_else(|| anyhow!("no VAAPI-capable render node"))?;
      log::debug!("VAAPI device {device}");
      let hw = HwFrames::vaapi(&device, width, height)?;
      unsafe { (*enc.as_mut_ptr()).hw_frames_ctx = ffi::av_buffer_ref(hw.frames) };
      Some(hw)
    } else {
      None
    };
    if let Some(g) = gpu {
      unsafe {
        let frames = (*g.as_ptr()).hw_frames_ctx;
        if frames.is_null() {
          bail!("GPU frame has no hw_frames_ctx");
        }
        (*enc.as_mut_ptr()).hw_frames_ctx = ffi::av_buffer_ref(frames);
      }
    }

    let mut opts = Dictionary::new();
    match family {
      Family::VideoToolbox => {
        opts.set("realtime", "1");
        opts.set("prio_speed", "1");
      }
      Family::Nvenc => {
        opts.set("preset", "p1");
        opts.set("tune", "ull");
        opts.set("zerolatency", "1");
        opts.set("delay", "0");
        opts.set("rc", "cbr");
        opts.set("forced-idr", "1");
        opts.set("rc-lookahead", "0");
        if refresh_period.is_some() {
          opts.set("intra-refresh", "1");
        }
      }
      Family::Vaapi => {
        opts.set("async_depth", "1");
        opts.set("rc_mode", "CBR");
      }
      Family::Software => {
        opts.set(
          "preset",
          if name == "libsvtav1" {
            "12"
          } else {
            "superfast"
          }
        );
        opts.set("tune", "zerolatency");
        opts.set("forced-idr", "1");
        if name == "libsvtav1" {
          // Low-delay prediction: real-time, and SVT-AV1 (4.x) refuses the
          // capped rate control in its default random-access structure.
          // Closed-GOP key frames (`irefresh-type=2`): its default forward
          // key frames force 4 hierarchical levels, which low-delay CBR
          // can't do ("Unexpected temporal_layer - RPS for LD CBR"), and the
          // encoder stalled after the first key frame. `rtc=1`: its
          // real-time mode, 1.7 ms less from capture to delivery at 1080p144.
          opts.set("svtav1-params", "pred-struct=1:irefresh-type=2:rtc=1");
        }
        if let Some(p) = refresh_period {
          match name {
            "libx264" => opts.set("intra-refresh", "1"),
            "libx265" => opts.set("x265-params", &format!("intra-refresh=1:keyint={p}")),
            _ => {}
          }
        }
      }
    }
    let enc = enc.open_as_with(codec, opts)?;

    let scaler = staging_fmt
      .map(|f| Scaler::new(rgb, f, width, height))
      .transpose()?;
    let staging = match staging_fmt {
      Some(f) => ff::frame::Video::new(f, width, height),
      None if gpu.is_some() => ff::frame::Video::empty(),
      None => ff::frame::Video::new(enc_fmt, width, height)
    };

    Ok(Self {
      name: name.to_string(),
      width,
      height,
      layout,
      enc,
      scaler,
      staging,
      hw,
      gpu_input: gpu.is_some(),
      gpu_frames: gpu.map_or(0, frames_ctx_id),
      refresh_period,
      pts: 0,
      packet: ff::Packet::empty()
    })
  }

  pub fn matches(&self, f: &Frame) -> bool {
    f.width == self.width &&
      f.height == self.height &&
      f.layout == self.layout &&
      f.gpu.is_some() == self.gpu_input &&
      f.gpu
        .as_ref()
        .is_none_or(|g| frames_ctx_id(g) == self.gpu_frames)
  }

  /// Encode one frame; `emit(data, is_keyframe)` is called for each packet
  /// produced (normally exactly one: the encoders are configured for zero
  /// delay).
  pub fn encode_packets(
    &mut self, frame: &Frame, force_keyframe: bool, mut emit: impl FnMut(&[u8], bool)
  ) -> Result<()> {
    debug_assert!(self.matches(frame));
    let kind = if force_keyframe {
      ff::picture::Type::I
    } else {
      ff::picture::Type::None
    };
    let pts = self.pts;
    self.pts += 1;

    if let Some(gpu) = &frame.gpu {
      // New reference to the same GPU surface; no pixel copy.
      let mut f = ff::frame::Video::empty();
      unsafe {
        check(
          ffi::av_frame_ref(f.as_mut_ptr(), gpu.as_ptr()),
          "av_frame_ref"
        )?
      };
      f.set_pts(Some(pts));
      f.set_kind(kind);
      self.enc.send_frame(&f)?;
      return self.drain(&mut emit);
    }

    #[cfg(target_os = "macos")]
    if frame.data.is_empty() &&
      let Some(pb) = &frame.native
    {
      // A capture pixel buffer: convert straight from its memory.
      let (scaler, staging) = (&mut self.scaler, &mut self.staging);
      pb.with_pixels(|px, stride| match scaler {
        Some(s) => s.run(px, stride, frame.height, staging),
        None => copy_packed(px, stride, frame.width, frame.height, staging)
      })
      .ok_or_else(|| anyhow!("can't lock the pixel buffer"))?;
      self.staging.set_pts(Some(pts));
      self.staging.set_kind(kind);
      self.enc.send_frame(&self.staging)?;
      return self.drain(&mut emit);
    }
    match &mut self.scaler {
      Some(s) => s.run(&frame.data, frame.stride, frame.height, &mut self.staging),
      None => copy_packed(
        &frame.data,
        frame.stride,
        frame.width,
        frame.height,
        &mut self.staging
      )
    }

    if let Some(hw) = &self.hw {
      let mut hwf = ff::frame::Video::empty();
      unsafe {
        check(
          ffi::av_hwframe_get_buffer(hw.frames, hwf.as_mut_ptr(), 0),
          "av_hwframe_get_buffer"
        )?;
        check(
          ffi::av_hwframe_transfer_data(hwf.as_mut_ptr(), self.staging.as_ptr(), 0),
          "av_hwframe_transfer_data"
        )?;
      }
      hwf.set_pts(Some(pts));
      hwf.set_kind(kind);
      self.enc.send_frame(&hwf)?;
    } else {
      self.staging.set_pts(Some(pts));
      self.staging.set_kind(kind);
      self.enc.send_frame(&self.staging)?;
    }
    self.drain(&mut emit)
  }

  fn drain(&mut self, emit: &mut impl FnMut(&[u8], bool)) -> Result<()> {
    loop {
      match self.enc.receive_packet(&mut self.packet) {
        Ok(()) => {
          if let Some(data) = self.packet.data() {
            emit(data, self.packet.is_key());
          }
        }
        Err(ff::Error::Other { errno }) if errno == ff::util::error::EAGAIN => break,
        Err(ff::Error::Eof) => break,
        Err(e) => return Err(e.into())
      }
    }
    Ok(())
  }
}

/// Identity of a hardware frame's pool (its `AVHWFramesContext`).
fn frames_ctx_id(f: &ff::frame::Video) -> usize {
  unsafe {
    let r = (*f.as_ptr()).hw_frames_ctx;
    if r.is_null() { 0 } else { (*r).data as usize }
  }
}

/// Copy a packed RGB frame into an ffmpeg frame row by row (strides differ).
fn copy_packed(src: &[u8], stride: usize, width: u32, height: u32, dst: &mut ff::frame::Video) {
  let row = width as usize * 4;
  let dst_stride = dst.stride(0);
  let out = dst.data_mut(0);
  for y in 0..height as usize {
    out[y * dst_stride..y * dst_stride + row].copy_from_slice(&src[y * stride..y * stride + row]);
  }
}

#[cfg(test)]
mod region_tests {
  use super::*;

  #[test]
  fn mask_marks_cells_and_blocks() {
    let mut m = RegionMask::new(100, 40); // 7×3 cells
    assert!(m.is_empty());
    m.add(Rect { x: 17, y: 0, w: 2, h: 1 });
    assert!(!m.touches(0, 0, 16));
    assert!(m.touches(16, 0, 16));
    assert!(m.touches(0, 0, 32)); // a 32 px block spans cells 0 and 1
    assert!(!m.touches(32, 0, 32));
    // rects past the edge are clipped
    m.add(Rect { x: 90, y: 30, w: 500, h: 500 });
    assert!(m.touches(96, 32, 16));
    assert!(m.touches(96, 32, 32));
    let mut n = RegionMask::new(100, 40);
    n.union(&m);
    assert_eq!(n, m);
    n.fill();
    assert_eq!(n.coverage(), 1.0);
  }
}
