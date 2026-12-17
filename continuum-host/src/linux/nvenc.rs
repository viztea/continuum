//! Direct NVENC encoder with sub-frame readback.
//!
//! FFmpeg's NVENC wrapper only hands back whole frames. Driving NVENC
//! ourselves lets us split each frame into slices and read every slice the
//! moment the hardware finishes it (`enableSubFrameWrite`), so the network
//! send overlaps the rest of the encode.
//!
//! Input is the zero-copy path's pooled CUDA frames (BGR0/BGRA), registered
//! once per buffer; NVENC converts RGB→YUV itself. Bindings are generated
//! from the vendored `nvenc/nvEncodeAPI.h` (API 13.0); the library is loaded
//! at runtime.

#[allow(
  non_camel_case_types,
  non_snake_case,
  non_upper_case_globals,
  dead_code,
  unused_imports,
  unnecessary_transmutes,
  clippy::all
)]
mod sys {
  include!(concat!(env!("OUT_DIR"), "/nvenc.rs"));
}

use std::ffi::c_void;
use std::ptr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use continuum_core::wire::Codec;
use ffmpeg_next::ffi;
use sys::*;

use crate::capture::{Frame, PixelLayout};
use crate::encode::{EncodedPart, EncoderConfig, QpHint, VideoEncoder};
use crate::linux::gpu::Cuda;

const API_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);
/// ~2 frames (at 60 fps) of VBV, as for the FFmpeg path.
fn vbv_size(bps: u64, fps: u32) -> u32 {
  (bps / fps.clamp(1, 60) as u64 * 2) as u32
}

/// Reference frames kept for invalidation (frames back a loss can reach).
const DPB_FRAMES: u32 = 16;

const fn struct_version(v: u32) -> u32 {
  API_VERSION | (v << 16) | (0x7 << 28)
}
const FUNCTION_LIST_VER: u32 = struct_version(2);
const OPEN_SESSION_VER: u32 = struct_version(1);
const CAPS_PARAM_VER: u32 = struct_version(1);
const PRESET_CONFIG_VER: u32 = struct_version(5) | (1 << 31);
const CONFIG_VER: u32 = struct_version(9) | (1 << 31);
const INITIALIZE_PARAMS_VER: u32 = struct_version(7) | (1 << 31);
const CREATE_BITSTREAM_VER: u32 = struct_version(1);
const REGISTER_RESOURCE_VER: u32 = struct_version(5);
const MAP_INPUT_VER: u32 = struct_version(4);
const PIC_PARAMS_VER: u32 = struct_version(7) | (1 << 31);
const LOCK_BITSTREAM_VER: u32 = struct_version(2) | (1 << 31);
const RECONFIGURE_PARAMS_VER: u32 = struct_version(2) | (1 << 31);

const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> GUID {
  GUID { Data1: d1, Data2: d2, Data3: d3, Data4: d4 }
}
const CODEC_H264: GUID = guid(
  0x6bc82762,
  0x4e63,
  0x4ca4,
  [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf]
);
const CODEC_HEVC: GUID = guid(
  0x790cdc88,
  0x4522,
  0x4d7b,
  [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03]
);
const PROFILE_HEVC_FREXT: GUID = guid(
  0x51ec32b5,
  0x1b4c,
  0x453c,
  [0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41]
);
/// NVENC presets P1 (fastest) .. P7 (slowest, best quality).
const PRESETS: [GUID; 7] = [
  guid(
    0xfc0a8d3e,
    0x45f8,
    0x4cf8,
    [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf]
  ),
  guid(
    0xf581cfb8,
    0x88d6,
    0x4381,
    [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab]
  ),
  guid(
    0x36850110,
    0x3a07,
    0x441f,
    [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6]
  ),
  guid(
    0x90a7b826,
    0xdf06,
    0x4862,
    [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81]
  ),
  guid(
    0x21c6e6b4,
    0x297a,
    0x4cba,
    [0x99, 0x8f, 0xb6, 0xcb, 0xde, 0x72, 0xad, 0xe3]
  ),
  guid(
    0x8e75c279,
    0x6299,
    0x4ab6,
    [0x83, 0x02, 0x0b, 0x21, 0x5a, 0x33, 0x5c, 0xf5]
  ),
  guid(
    0x84848c12,
    0x6f71,
    0x4c13,
    [0x93, 0x1b, 0x53, 0xe2, 0x83, 0xf5, 0x79, 0x74]
  )
];

const SUCCESS: NVENCSTATUS = _NVENCSTATUS_NV_ENC_SUCCESS;
const LOCK_BUSY: NVENCSTATUS = _NVENCSTATUS_NV_ENC_ERR_LOCK_BUSY;

fn check(status: NVENCSTATUS, what: &str) -> Result<()> {
  if status == SUCCESS {
    Ok(())
  } else {
    Err(anyhow!("{what}: NVENC status {status}"))
  }
}

/// Call an entry from the function list (all are `Option<fn>`).
macro_rules! nv {
  ($api:expr, $f:ident ( $($arg:expr),* $(,)? )) => {
    ($api.$f.ok_or_else(|| anyhow!(concat!("NVENC is missing ", stringify!($f))))?)($($arg),*)
  };
}

struct Library {
  handle: *mut c_void
}

impl Drop for Library {
  fn drop(&mut self) {
    unsafe { libc::dlclose(self.handle) };
  }
}

fn load_api() -> Result<(Library, Box<NV_ENCODE_API_FUNCTION_LIST>)> {
  unsafe {
    let handle = libc::dlopen(
      c"libnvidia-encode.so.1".as_ptr(),
      libc::RTLD_NOW | libc::RTLD_LOCAL
    );
    if handle.is_null() {
      bail!("libnvidia-encode.so.1 not found");
    }
    let lib = Library { handle };
    let max_version = libc::dlsym(handle, c"NvEncodeAPIGetMaxSupportedVersion".as_ptr());
    let create = libc::dlsym(handle, c"NvEncodeAPICreateInstance".as_ptr());
    if max_version.is_null() || create.is_null() {
      bail!("libnvidia-encode is missing its entry points");
    }
    let max_version: unsafe extern "C" fn(*mut u32) -> NVENCSTATUS =
      std::mem::transmute(max_version);
    let create: unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS =
      std::mem::transmute(create);
    let mut v = 0u32;
    check(max_version(&mut v), "NvEncodeAPIGetMaxSupportedVersion")?;
    let ours = (NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION;
    if v < ours {
      bail!(
        "driver supports NVENC API {}.{}, need {}.{}",
        v >> 4,
        v & 0xf,
        ours >> 4,
        ours & 0xf
      );
    }
    let mut api: Box<NV_ENCODE_API_FUNCTION_LIST> = Box::default();
    api.version = FUNCTION_LIST_VER;
    check(create(&mut *api), "NvEncodeAPICreateInstance")?;
    Ok((lib, api))
  }
}

pub struct NvencEncoder {
  _lib: Library,
  api: Box<NV_ENCODE_API_FUNCTION_LIST>,
  cuda: Cuda,
  cu_ctx: *mut c_void,
  /// Keeps the CUDA device (owned by the frames pool) alive.
  frames_ref: *mut ffi::AVBufferRef,
  encoder: *mut c_void,
  bitstream: NV_ENC_OUTPUT_PTR,
  registered: Vec<(u64, NV_ENC_REGISTERED_PTR)>,
  slice_offsets: Vec<u32>,
  width: u32,
  height: u32,
  layout: PixelLayout,
  frames_id: usize,
  buffer_format: NV_ENC_BUFFER_FORMAT,
  refresh_period: Option<u32>,
  /// Reference-frame invalidation enabled (HEVC/H.264 with a large DPB).
  rfi: bool,
  /// HEVC 4:4:4 (Range Extensions profile).
  yuv444: bool,
  preset: GUID,
  /// Average QP over a stats window: (sum, frames, window start).
  qp: (u64, u32, Instant),
  /// "P1", "P4 + spatial AQ", ... for logs.
  quality_label: String,
  /// The session's configuration, kept to reconfigure the bitrate live.
  /// `init.encodeConfig` points into `config`.
  config: Box<NV_ENC_CONFIG>,
  init: NV_ENC_INITIALIZE_PARAMS,
  fps: u32,
  bitrate: u64,
  slices: u32,
  subframe: bool,
  frame_count: u64,
  /// Log the readback progression for the first few frames (diagnostics).
  trace_frames: u32,
  /// Per-block QP offsets enabled (`qpMapMode` DELTA); the block side in
  /// pixels (H.264 macroblock 16, HEVC CTB 32) and the map's storage.
  region_qp: bool,
  qp_block: u32,
  qp_map: Vec<i8>,
  last_qp: Option<u32>
}

// Used only from the video thread.
unsafe impl Send for NvencEncoder {}

/// A hardware frame's pool (`AVHWFramesContext` buffer).
fn frames_ctx(f: &ffmpeg_next::frame::Video) -> *mut ffi::AVBufferRef {
  unsafe { (*f.as_ptr()).hw_frames_ctx }
}

impl NvencEncoder {
  pub fn open(cfg: &EncoderConfig, frame: &Frame) -> Result<Self> {
    let gpu = frame
      .gpu
      .as_ref()
      .ok_or_else(|| anyhow!("direct NVENC needs GPU frames"))?;
    let codec = match cfg.codec {
      Codec::H264 => CODEC_H264,
      Codec::Hevc => CODEC_HEVC,
      c => bail!("direct NVENC doesn't do {c:?}")
    };
    let (lib, api) = load_api()?;
    let cuda = Cuda::load()?;
    let fref = frames_ctx(gpu);
    if fref.is_null() {
      bail!("GPU frame has no frames context");
    }
    unsafe {
      let fc = (*fref).data as *mut ffi::AVHWFramesContext;
      let hw = (*(*fc).device_ctx).hwctx as *mut ffi::AVCUDADeviceContext;
      let cu_ctx = (*hw).cuda_ctx as *mut c_void;
      let frames_ref = ffi::av_buffer_ref(fref);
      let mbs = (frame.width as usize).div_ceil(16) * (frame.height as usize).div_ceil(16);

      let mut enc = Self {
        _lib: lib,
        api,
        cuda,
        cu_ctx,
        frames_ref,
        encoder: ptr::null_mut(),
        bitstream: ptr::null_mut(),
        registered: Vec::new(),
        slice_offsets: vec![0; mbs.max(64)],
        width: frame.width,
        height: frame.height,
        layout: frame.layout,
        frames_id: (*fref).data as usize,
        buffer_format: match frame.layout {
          PixelLayout::Bgrx | PixelLayout::Bgra => _NV_ENC_BUFFER_FORMAT_NV_ENC_BUFFER_FORMAT_ARGB,
          PixelLayout::Rgbx | PixelLayout::Rgba => _NV_ENC_BUFFER_FORMAT_NV_ENC_BUFFER_FORMAT_ABGR
        },
        refresh_period: cfg
          .refresh_period
          .filter(|_| cfg.codec == Codec::H264 && !cfg.invalidation),
        rfi: false,
        yuv444: false,
        preset: PRESETS[cfg.nvenc_preset.clamp(1, 7) as usize - 1],
        qp: (0, 0, Instant::now()),
        quality_label: format!(
          "P{}{}",
          cfg.nvenc_preset.clamp(1, 7),
          match (cfg.aq_spatial || cfg.aq_temporal, cfg.aq_temporal) {
            (true, true) => " + spatial/temporal AQ",
            (true, false) => " + spatial AQ",
            _ => ""
          }
        ),
        config: Box::default(),
        init: NV_ENC_INITIALIZE_PARAMS::default(),
        fps: cfg.fps,
        bitrate: cfg.bitrate,
        slices: cfg.slices.max(1),
        subframe: false,
        frame_count: 0,
        trace_frames: 3,
        region_qp: cfg.region_qp,
        qp_block: if cfg.codec == Codec::Hevc { 32 } else { 16 },
        qp_map: Vec::new(),
        last_qp: None
      };
      enc.push()?;
      let r = enc.init(cfg, codec);
      enc.pop();
      r?;
      log::info!(
        "encoder direct NVENC {:?}{} {} {}x{}@{} {} Mbps, {} slices{}, zero-copy input, {}",
        cfg.codec,
        if enc.yuv444 { " 4:4:4" } else { "" },
        enc.quality_label,
        frame.width,
        frame.height,
        cfg.fps,
        cfg.bitrate / 1_000_000,
        enc.slices,
        if enc.subframe {
          " sent as encoded"
        } else {
          " (no sub-frame readback)"
        },
        match enc.refresh_period {
          Some(p) => format!("intra refresh every {p} frames"),
          None if enc.rfi => format!("reference-frame invalidation (DPB {DPB_FRAMES})"),
          None => "keyframe recovery".into()
        }
      );
      Ok(enc)
    }
  }

  fn push(&self) -> Result<()> {
    self.cuda.check(
      unsafe { (self.cuda.ctx_push)(self.cu_ctx) },
      "cuCtxPushCurrent"
    )
  }

  fn pop(&self) {
    let mut popped = ptr::null_mut();
    unsafe { (self.cuda.ctx_pop)(&mut popped) };
  }

  unsafe fn init(&mut self, cfg: &EncoderConfig, codec: GUID) -> Result<()> {
    unsafe {
      let mut open = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
        version: OPEN_SESSION_VER,
        deviceType: _NV_ENC_DEVICE_TYPE_NV_ENC_DEVICE_TYPE_CUDA,
        device: self.cu_ctx,
        apiVersion: API_VERSION,
        ..Default::default()
      };
      check(
        nv!(
          self.api,
          nvEncOpenEncodeSessionEx(&mut open, &mut self.encoder)
        ),
        "open session"
      )?;

      let mut caps = NV_ENC_CAPS_PARAM {
        version: CAPS_PARAM_VER,
        capsToQuery: _NV_ENC_CAPS_NV_ENC_CAPS_SUPPORT_SUBFRAME_READBACK,
        ..Default::default()
      };
      let mut subframe = 0i32;
      let _ = nv!(
        self.api,
        nvEncGetEncodeCaps(self.encoder, codec, &mut caps, &mut subframe)
      );
      self.subframe = subframe != 0 && self.slices > 1;
      if cfg.yuv444 && cfg.codec == Codec::Hevc {
        let mut caps = NV_ENC_CAPS_PARAM {
          version: CAPS_PARAM_VER,
          capsToQuery: _NV_ENC_CAPS_NV_ENC_CAPS_SUPPORT_YUV444_ENCODE,
          ..Default::default()
        };
        let mut yuv444 = 0i32;
        let _ = nv!(
          self.api,
          nvEncGetEncodeCaps(self.encoder, codec, &mut caps, &mut yuv444)
        );
        self.yuv444 = yuv444 != 0;
        if !self.yuv444 {
          log::warn!("this GPU can't encode HEVC 4:4:4; using 4:2:0");
        }
      }
      if cfg.invalidation {
        let mut caps = NV_ENC_CAPS_PARAM {
          version: CAPS_PARAM_VER,
          capsToQuery: _NV_ENC_CAPS_NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION,
          ..Default::default()
        };
        let mut rfi = 0i32;
        let _ = nv!(
          self.api,
          nvEncGetEncodeCaps(self.encoder, codec, &mut caps, &mut rfi)
        );
        self.rfi = rfi != 0;
        if !self.rfi {
          log::warn!("this GPU can't invalidate reference frames; using keyframe recovery");
        }
      }

      let tuning = NV_ENC_TUNING_INFO_NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
      let mut preset = NV_ENC_PRESET_CONFIG {
        version: PRESET_CONFIG_VER,
        presetCfg: NV_ENC_CONFIG { version: CONFIG_VER, ..Default::default() },
        ..Default::default()
      };
      check(
        nv!(
          self.api,
          nvEncGetEncodePresetConfigEx(self.encoder, codec, self.preset, tuning, &mut preset)
        ),
        "preset config"
      )?;
      *self.config = preset.presetCfg;
      let config = &mut *self.config;
      config.version = CONFIG_VER;
      if self.yuv444 {
        config.profileGUID = PROFILE_HEVC_FREXT;
      }
      config.gopLength = NVENC_INFINITE_GOPLENGTH;
      config.frameIntervalP = 1; // no B-frames

      let rc = &mut config.rcParams;
      rc.rateControlMode = _NV_ENC_PARAMS_RC_MODE_NV_ENC_PARAMS_RC_CBR;
      rc.averageBitRate = cfg.bitrate as u32;
      rc.maxBitRate = cfg.bitrate as u32;
      // ~2 frames (at 60 fps) of VBV, as for the FFmpeg path.
      rc.vbvBufferSize = vbv_size(cfg.bitrate, cfg.fps);
      rc.vbvInitialDelay = rc.vbvBufferSize;
      rc.multiPass = _NV_ENC_MULTI_PASS_NV_ENC_MULTI_PASS_DISABLED;
      rc.set_zeroReorderDelay(1);
      rc.set_enableLookahead(0);
      if cfg.min_qp > 0 {
        // Quality floor: frames can't get bigger than this QP allows.
        rc.set_enableMinQP(1);
        let q = cfg.min_qp as u32;
        rc.minQP = NV_ENC_QP { qpInterP: q, qpInterB: q, qpIntra: q };
      }
      if cfg.aq_spatial || cfg.aq_temporal {
        // Spend bits where the eye notices (flat areas, text edges) rather
        // than evenly; strength 0 = auto.
        rc.set_enableAQ(1);
        rc.set_aqStrength(0);
      }
      if cfg.aq_temporal {
        rc.set_enableTemporalAQ(1);
      }
      if self.region_qp {
        // Per-block offsets on top of rate control's QP (QpHint).
        rc.qpMapMode = _NV_ENC_QP_MAP_MODE_NV_ENC_QP_MAP_DELTA;
      }

      let slice_mode = 3; // fixed number of slices per picture
      let slice_data = self.slices;
      if cfg.codec == Codec::H264 {
        let h = &mut config.encodeCodecConfig.h264Config;
        h.idrPeriod = NVENC_INFINITE_GOPLENGTH;
        h.set_repeatSPSPPS(1);
        h.sliceMode = slice_mode;
        h.sliceModeData = slice_data;
        if self.rfi {
          h.maxNumRefFrames = DPB_FRAMES;
        }
        if let Some(p) = self.refresh_period {
          h.set_enableIntraRefresh(1);
          h.intraRefreshPeriod = p;
          h.intraRefreshCnt = p.saturating_sub(1).max(1);
          h.set_outputRecoveryPointSEI(1);
        }
        let vui = &mut h.h264VUIParameters;
        vui.videoSignalTypePresentFlag = 1;
        vui.videoFormat = _NV_ENC_VUI_VIDEO_FORMAT_NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
        vui.videoFullRangeFlag = 0;
        vui.colourDescriptionPresentFlag = 1;
        vui.colourPrimaries = _NV_ENC_VUI_COLOR_PRIMARIES_NV_ENC_VUI_COLOR_PRIMARIES_BT709;
        vui.transferCharacteristics =
          _NV_ENC_VUI_TRANSFER_CHARACTERISTIC_NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
        vui.colourMatrix = _NV_ENC_VUI_MATRIX_COEFFS_NV_ENC_VUI_MATRIX_COEFFS_BT709;
      } else {
        let h = &mut config.encodeCodecConfig.hevcConfig;
        h.idrPeriod = NVENC_INFINITE_GOPLENGTH;
        h.set_repeatSPSPPS(1);
        h.sliceMode = slice_mode;
        h.sliceModeData = slice_data;
        if self.rfi {
          // Older frames must still be around to reference once newer ones
          // are invalidated.
          h.maxNumRefFramesInDPB = DPB_FRAMES;
        }
        // Fixed 32×32 CTBs (the only size NVENC supports) for the QP map.
        h.maxCUSize = _NV_ENC_HEVC_CUSIZE_NV_ENC_HEVC_CUSIZE_32x32;
        if self.yuv444 {
          // NVENC converts the RGB input to full-resolution 4:4:4 itself.
          h.set_chromaFormatIDC(3);
        }
        let vui = &mut h.hevcVUIParameters;
        vui.videoSignalTypePresentFlag = 1;
        vui.videoFormat = _NV_ENC_VUI_VIDEO_FORMAT_NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
        vui.videoFullRangeFlag = 0;
        vui.colourDescriptionPresentFlag = 1;
        vui.colourPrimaries = _NV_ENC_VUI_COLOR_PRIMARIES_NV_ENC_VUI_COLOR_PRIMARIES_BT709;
        vui.transferCharacteristics =
          _NV_ENC_VUI_TRANSFER_CHARACTERISTIC_NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
        vui.colourMatrix = _NV_ENC_VUI_MATRIX_COEFFS_NV_ENC_VUI_MATRIX_COEFFS_BT709;
      }

      self.init = NV_ENC_INITIALIZE_PARAMS {
        version: INITIALIZE_PARAMS_VER,
        encodeGUID: codec,
        presetGUID: self.preset,
        encodeWidth: self.width,
        encodeHeight: self.height,
        darWidth: self.width,
        darHeight: self.height,
        frameRateNum: cfg.fps,
        frameRateDen: 1,
        enableEncodeAsync: 0,
        enablePTD: 1,
        encodeConfig: config,
        maxEncodeWidth: self.width,
        maxEncodeHeight: self.height,
        tuningInfo: tuning,
        ..Default::default()
      };
      self.init.set_reportSliceOffsets(1);
      self.init.set_enableSubFrameWrite(self.subframe as u32);
      check(
        nv!(
          self.api,
          nvEncInitializeEncoder(self.encoder, &mut self.init)
        ),
        "initialize encoder"
      )?;

      let mut bs = NV_ENC_CREATE_BITSTREAM_BUFFER {
        version: CREATE_BITSTREAM_VER,
        ..Default::default()
      };
      check(
        nv!(self.api, nvEncCreateBitstreamBuffer(self.encoder, &mut bs)),
        "bitstream buffer"
      )?;
      self.bitstream = bs.bitstreamBuffer;
      Ok(())
    }
  }

  /// Average QP per 5 s (quality at a given bitrate: lower is better).
  fn note_qp(&mut self, qp: u32) {
    self.qp.0 += qp as u64;
    self.qp.1 += 1;
    if self.qp.2.elapsed() >= Duration::from_secs(5) {
      log::info!(
        "NVENC {}: average QP {:.1} over {} frames",
        self.quality_label,
        self.qp.0 as f64 / self.qp.1.max(1) as f64,
        self.qp.1
      );
      self.qp = (0, 0, Instant::now());
    }
  }

  /// Registered NVENC handle for a pooled CUDA buffer (registered once).
  unsafe fn registered(&mut self, devptr: u64, pitch: u32) -> Result<NV_ENC_REGISTERED_PTR> {
    if let Some((_, r)) = self.registered.iter().find(|(p, _)| *p == devptr) {
      return Ok(*r);
    }
    unsafe {
      let mut reg = NV_ENC_REGISTER_RESOURCE {
        version: REGISTER_RESOURCE_VER,
        resourceType: _NV_ENC_INPUT_RESOURCE_TYPE_NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
        width: self.width,
        height: self.height,
        pitch,
        resourceToRegister: devptr as *mut c_void,
        bufferFormat: self.buffer_format,
        bufferUsage: _NV_ENC_BUFFER_USAGE_NV_ENC_INPUT_IMAGE,
        ..Default::default()
      };
      check(
        nv!(self.api, nvEncRegisterResource(self.encoder, &mut reg)),
        "register input"
      )?;
      if self.registered.len() >= 16 {
        let (_, old) = self.registered.remove(0);
        let _ = nv!(self.api, nvEncUnregisterResource(self.encoder, old));
      }
      self.registered.push((devptr, reg.registeredResource));
      Ok(reg.registeredResource)
    }
  }

  /// Fill `qp_map` from `hint`: one offset per block, raster order.
  fn build_qp_map(&mut self, hint: &QpHint<'_>) {
    let b = self.qp_block;
    let (cols, rows) = (self.width.div_ceil(b), self.height.div_ceil(b));
    self.qp_map.clear();
    for r in 0..rows {
      for c in 0..cols {
        self.qp_map.push(if hint.mask.touches(c * b, r * b, b) {
          hint.inside
        } else {
          hint.outside
        });
      }
    }
  }

  unsafe fn encode_inner(
    &mut self, frame: &Frame, force_keyframe: bool, hint: Option<&QpHint<'_>>,
    emit: &mut dyn FnMut(EncodedPart<'_>)
  ) -> Result<()> {
    unsafe {
      let gpu = frame
        .gpu
        .as_ref()
        .ok_or_else(|| anyhow!("expected a GPU frame"))?;
      let f = gpu.as_ptr();
      let devptr = (*f).data[0] as u64;
      let pitch = (*f).linesize[0] as u32;
      let reg = self.registered(devptr, pitch)?;

      let mut map = NV_ENC_MAP_INPUT_RESOURCE {
        version: MAP_INPUT_VER,
        registeredResource: reg,
        ..Default::default()
      };
      check(
        nv!(self.api, nvEncMapInputResource(self.encoder, &mut map)),
        "map input"
      )?;

      let keyframe = force_keyframe || self.frame_count == 0;
      let mut pic = NV_ENC_PIC_PARAMS {
        version: PIC_PARAMS_VER,
        inputWidth: self.width,
        inputHeight: self.height,
        inputPitch: pitch,
        encodePicFlags: if keyframe {
          _NV_ENC_PIC_FLAGS_NV_ENC_PIC_FLAG_FORCEIDR |
            _NV_ENC_PIC_FLAGS_NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
        } else {
          0
        },
        inputTimeStamp: self.frame_count,
        inputBuffer: map.mappedResource,
        outputBitstream: self.bitstream,
        bufferFmt: map.mappedBufferFmt,
        pictureStruct: _NV_ENC_PIC_STRUCT_NV_ENC_PIC_STRUCT_FRAME,
        ..Default::default()
      };
      if self.region_qp &&
        let Some(h) = hint
      {
        self.build_qp_map(h);
        pic.qpDeltaMap = self.qp_map.as_mut_ptr();
        pic.qpDeltaMapSize = self.qp_map.len() as u32;
      }
      self.frame_count += 1;
      let r = check(
        nv!(self.api, nvEncEncodePicture(self.encoder, &mut pic)),
        "encode picture"
      )
      .and_then(|_| self.read_back(keyframe, emit));
      let _ = nv!(
        self.api,
        nvEncUnmapInputResource(self.encoder, map.mappedResource)
      );
      r
    }
  }

  /// Emit the frame as it's produced: each poll that finds new completed
  /// slices sends their bytes as one part.
  unsafe fn read_back(
    &mut self, keyframe: bool, emit: &mut dyn FnMut(EncodedPart<'_>)
  ) -> Result<()> {
    unsafe {
      let start = Instant::now();
      let mut sent = 0usize;
      let mut blocking = !self.subframe;
      let trace = self.trace_frames > 0;
      if trace {
        self.trace_frames -= 1;
      }
      loop {
        let mut lock = NV_ENC_LOCK_BITSTREAM {
          version: LOCK_BITSTREAM_VER,
          outputBitstream: self.bitstream,
          sliceOffsets: self.slice_offsets.as_mut_ptr(),
          ..Default::default()
        };
        lock.set_doNotWait(!blocking as u32);
        let status = nv!(self.api, nvEncLockBitstream(self.encoder, &mut lock));
        if status == LOCK_BUSY {
          if start.elapsed() > Duration::from_millis(200) {
            log::warn!("NVENC sub-frame readback stalled; switching to whole-frame readback");
            self.subframe = false;
            blocking = true;
          }
          std::hint::spin_loop();
          continue;
        }
        check(status, "lock bitstream")?;
        let size = lock.bitstreamSizeInBytes as usize;
        let done = blocking || lock.numSlices >= self.slices;
        if done {
          self.last_qp = Some(lock.frameAvgQP);
          self.note_qp(lock.frameAvgQP);
        }
        if trace {
          log::debug!(
            "NVENC readback t={}us slices={} bytes={} hwStatus={} done={done}",
            start.elapsed().as_micros(),
            lock.numSlices,
            size,
            lock.hwEncodeStatus
          );
        }
        if size > sent || done {
          let data = std::slice::from_raw_parts(lock.bitstreamBufferPtr as *const u8, size);
          emit(EncodedPart {
            data: &data[sent.min(size)..],
            keyframe,
            last: done
          });
          sent = size.max(sent);
        }
        let _ = nv!(self.api, nvEncUnlockBitstream(self.encoder, self.bitstream));
        if done {
          return Ok(());
        }
        // Nothing new yet: poll again shortly (a slice takes well under 1 ms).
        std::hint::spin_loop();
      }
    }
  }
}

impl VideoEncoder for NvencEncoder {
  fn name(&self, codec: Codec) -> String {
    format!(
      "NVENC {}{}",
      codec.label(),
      if self.yuv444 { " 4:4:4" } else { "" }
    )
  }

  fn matches(&self, f: &Frame) -> bool {
    f.width == self.width &&
      f.height == self.height &&
      f.layout == self.layout &&
      f.gpu.as_ref().is_some_and(|g| {
        let r = frames_ctx(g);
        !r.is_null() && unsafe { (*r).data as usize } == self.frames_id
      })
  }

  fn refresh_period(&self) -> Option<u32> {
    self.refresh_period
  }

  fn invalidation(&self) -> bool {
    self.rfi
  }

  fn set_bitrate(&mut self, bps: u64) -> bool {
    if bps == self.bitrate {
      return true;
    }
    self.reconfigure(bps, self.fps)
  }

  fn set_frame_rate(&mut self, fps: u32) -> bool {
    if fps == self.fps {
      return true;
    }
    self.reconfigure(self.bitrate, fps)
  }

  fn region_qp(&self) -> bool {
    self.region_qp
  }

  fn last_qp(&self) -> Option<u32> {
    self.last_qp
  }

  fn invalidate(&mut self, from: u64, to: u64) -> bool {
    self.invalidate_refs(from, to)
  }

  fn encode(
    &mut self, frame: &Frame, force_keyframe: bool, hint: Option<&QpHint<'_>>,
    emit: &mut dyn FnMut(EncodedPart<'_>)
  ) -> Result<()> {
    self.push()?;
    let r = unsafe { self.encode_inner(frame, force_keyframe, hint, emit) };
    self.pop();
    r.context("direct NVENC")
  }
}

impl NvencEncoder {
  /// Change the bitrate and the frame rate rate control budgets for (bits
  /// per frame = bitrate / fps) live, without a keyframe.
  fn reconfigure(&mut self, bps: u64, fps: u32) -> bool {
    let rc = &mut self.config.rcParams;
    rc.averageBitRate = bps as u32;
    rc.maxBitRate = bps as u32;
    rc.vbvBufferSize = vbv_size(bps, fps);
    rc.vbvInitialDelay = rc.vbvBufferSize;
    self.init.frameRateNum = fps;
    self.init.frameRateDen = 1;
    self.init.encodeConfig = &mut *self.config;
    let mut p = NV_ENC_RECONFIGURE_PARAMS {
      version: RECONFIGURE_PARAMS_VER,
      reInitEncodeParams: self.init,
      ..Default::default()
    };
    p.set_resetEncoder(0);
    p.set_forceIDR(0);
    if self.push().is_err() {
      return false;
    }
    let reconfigure = |p: &mut NV_ENC_RECONFIGURE_PARAMS| -> Result<NVENCSTATUS> {
      Ok(unsafe { nv!(self.api, nvEncReconfigureEncoder(self.encoder, p)) })
    };
    let r = reconfigure(&mut p);
    self.pop();
    match r {
      Ok(SUCCESS) => {
        self.bitrate = bps;
        self.fps = fps;
        true
      }
      Ok(status) => {
        log::warn!("nvEncReconfigureEncoder({bps} bps, {fps} fps): {status}");
        false
      }
      Err(e) => {
        log::warn!("{e:#}");
        false
      }
    }
  }

  fn invalidate_refs(&mut self, from: u64, to: u64) -> bool {
    // Only the newest DPB_FRAMES frames can be references; if the loss is
    // older than that, nothing usable is left.
    if !self.rfi || to < from || to - from >= DPB_FRAMES as u64 || to >= self.frame_count {
      return false;
    }
    if self.push().is_err() {
      return false;
    }
    let invalidate = |ts: u64| -> Result<NVENCSTATUS> {
      Ok(unsafe { nv!(self.api, nvEncInvalidateRefFrames(self.encoder, ts)) })
    };
    let mut ok = true;
    for ts in from..=to {
      match invalidate(ts) {
        Ok(SUCCESS) => {}
        Ok(status) => {
          log::debug!("nvEncInvalidateRefFrames({ts}): {status}");
          ok = false;
        }
        Err(e) => {
          log::debug!("{e:#}");
          ok = false;
        }
      }
    }
    self.pop();
    ok
  }
}

impl Drop for NvencEncoder {
  fn drop(&mut self) {
    if self.push().is_err() {
      return;
    }
    unsafe {
      if let Some(f) = self.api.nvEncUnregisterResource {
        for (_, r) in self.registered.drain(..) {
          f(self.encoder, r);
        }
      }
      if !self.bitstream.is_null() &&
        let Some(f) = self.api.nvEncDestroyBitstreamBuffer
      {
        f(self.encoder, self.bitstream);
      }
      if !self.encoder.is_null() &&
        let Some(f) = self.api.nvEncDestroyEncoder
      {
        f(self.encoder);
      }
      ffi::av_buffer_unref(&mut self.frames_ref);
    }
    self.pop();
  }
}
