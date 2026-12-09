//! H.264/HEVC decode through FFmpeg, in hardware where it can: Vulkan Video
//! on the renderer's device, then NVDEC (CUDA) on NVIDIA or VAAPI on
//! AMD/Intel, software otherwise (see [`candidates`]). Synchronous and real
//! time: one packet in, one picture out (the host never sends B-frames).
//!
//! With Vulkan Video on the renderer's own device (see `gpu`), pictures stay
//! in Vulkan images the renderer samples. Other decoders' pictures are
//! copied to system memory (`av_hwframe_transfer_data`) and uploaded.

use std::ptr;
use std::sync::Arc;

use anyhow::{Result, bail};
use continuum_core::wire::Codec;
use ffmpeg_next::ffi::*;

use super::gpu::{HwDevice, VkFrameRef};

/// A decoded picture in system memory.
pub struct Picture {
  frame: *mut AVFrame
}

// SAFETY: the frame is owned exclusively and only read after it moves.
unsafe impl Send for Picture {}

impl Drop for Picture {
  fn drop(&mut self) {
    // SAFETY: allocated by av_frame_alloc, freed once.
    unsafe { av_frame_free(&mut self.frame) };
  }
}

/// How the renderer reads a picture's planes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
  /// Y plane + interleaved CbCr at half size (NV12).
  Nv12,
  /// Y, Cb, Cr planes at half size.
  I420,
  /// Y, Cb, Cr planes at full size.
  I444
}

impl Picture {
  pub fn width(&self) -> u32 {
    unsafe { (*self.frame).width as u32 }
  }

  pub fn height(&self) -> u32 {
    unsafe { (*self.frame).height as u32 }
  }

  /// The frame's Vulkan images, when it was decoded on the renderer's
  /// device.
  pub fn vulkan(&self) -> Option<VkFrameRef> {
    unsafe {
      let f = &*self.frame;
      (f.format == AVPixelFormat::AV_PIX_FMT_VULKAN as i32 && !f.hw_frames_ctx.is_null()).then(
        || VkFrameRef {
          frame: f.data[0].cast(),
          frames: (*f.hw_frames_ctx).data.cast()
        }
      )
    }
  }

  /// Copy a GPU frame to system memory.
  pub fn download(&self) -> Result<Picture> {
    unsafe {
      let mut out = av_frame_alloc();
      let r = av_hwframe_transfer_data(out, self.frame, 0);
      if r < 0 {
        av_frame_free(&mut out);
        bail!(
          "copying the frame from the GPU: {}",
          ffmpeg_next::Error::from(r)
        );
      }
      av_frame_copy_props(out, self.frame);
      Ok(Picture { frame: out })
    }
  }

  pub fn layout(&self) -> Option<Layout> {
    let mut f = unsafe { (*self.frame).format };
    if let Some(v) = self.vulkan() {
      f = unsafe { (*v.frames).sw_format as i32 };
    }
    use AVPixelFormat::*;
    if f == AV_PIX_FMT_NV12 as i32 {
      Some(Layout::Nv12)
    } else if f == AV_PIX_FMT_YUV420P as i32 || f == AV_PIX_FMT_YUVJ420P as i32 {
      Some(Layout::I420)
    } else if f == AV_PIX_FMT_YUV444P as i32 || f == AV_PIX_FMT_YUVJ444P as i32 {
      Some(Layout::I444)
    } else {
      None
    }
  }

  pub fn format_name(&self) -> String {
    let f = unsafe { (*self.frame).format };
    // SAFETY: AVPixelFormat is i32-sized; av_get_pix_fmt_name accepts any
    // value and returns NULL for unknown ones.
    let name = unsafe { av_get_pix_fmt_name(std::mem::transmute::<i32, AVPixelFormat>(f)) };
    if name.is_null() {
      format!("#{f}")
    } else {
      unsafe { std::ffi::CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
    }
  }

  /// Plane `i`: bytes (`linesize * rows`) and the line size.
  pub fn plane(&self, i: usize, rows: u32) -> (&[u8], usize) {
    unsafe {
      let f = &*self.frame;
      let stride = f.linesize[i] as usize;
      (
        std::slice::from_raw_parts(f.data[i], stride * rows as usize),
        stride
      )
    }
  }

  /// Full ("JPEG") range rather than video range.
  pub fn full_range(&self) -> bool {
    unsafe { (*self.frame).color_range == AVColorRange::AVCOL_RANGE_JPEG }
  }

  /// BT.601 matrix (everything else is treated as BT.709).
  pub fn bt601(&self) -> bool {
    use AVColorSpace::*;
    matches!(
      unsafe { (*self.frame).colorspace },
      AVCOL_SPC_BT470BG | AVCOL_SPC_SMPTE170M
    )
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hw {
  Cuda,
  Vaapi,
  Vulkan,
  Software
}

impl Hw {
  fn device_type(self) -> Option<AVHWDeviceType> {
    Some(match self {
      Hw::Cuda => AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
      Hw::Vaapi => AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
      Hw::Vulkan => AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN,
      Hw::Software => return None
    })
  }

  pub fn name(self) -> &'static str {
    match self {
      Hw::Cuda => "NVDEC",
      Hw::Vaapi => "VAAPI",
      Hw::Vulkan => "Vulkan",
      Hw::Software => "software"
    }
  }
}

/// Which decoders to try, best first. `CONTINUUM_HWDEC=cuda|vaapi|vulkan|none`
/// picks one. Vulkan Video only runs on the renderer's device (`shared`),
/// where its frames are drawn without a copy.
fn candidates(shared: bool) -> Vec<Hw> {
  let vulkan = shared.then_some(Hw::Vulkan);
  match std::env::var("CONTINUUM_HWDEC").as_deref() {
    Ok("cuda") | Ok("nvdec") => return vec![Hw::Cuda, Hw::Software],
    Ok("vaapi") => return vec![Hw::Vaapi, Hw::Software],
    Ok("vulkan") => return vulkan.into_iter().chain([Hw::Software]).collect(),
    Ok("none") | Ok("software") => return vec![Hw::Software],
    _ => {}
  }
  let copying = if std::path::Path::new("/proc/driver/nvidia/version").exists() {
    [Hw::Cuda, Hw::Vaapi, Hw::Software]
  } else {
    [Hw::Vaapi, Hw::Cuda, Hw::Software]
  };
  vulkan.into_iter().chain(copying).collect()
}

pub struct Decoder {
  ctx: *mut AVCodecContext,
  packet: *mut AVPacket,
  frame: *mut AVFrame,
  codec: Codec,
  hw: Hw,
  /// Has seen a keyframe (P-frames before it can't decode).
  primed: bool,
  annexb: Vec<u8>,
  /// The renderer's Vulkan device, shared for zero-copy decoding (kept
  /// alive with the decoder).
  _shared: Option<Arc<HwDevice>>
}

// SAFETY: used from one thread at a time.
unsafe impl Send for Decoder {}

unsafe extern "C" fn get_format(
  ctx: *mut AVCodecContext, formats: *const AVPixelFormat
) -> AVPixelFormat {
  unsafe {
    let want = (*ctx).opaque as usize as i32;
    let mut p = formats;
    while *p != AVPixelFormat::AV_PIX_FMT_NONE {
      if *p as i32 == want {
        return *p;
      }
      p = p.add(1);
    }
    log::warn!("hardware decoding isn't available for this stream; decoding in software");
    avcodec_default_get_format(ctx, formats)
  }
}

impl Decoder {
  /// `shared`: the renderer's Vulkan device, if it shares one.
  pub fn new(codec: Codec, shared: Option<Arc<HwDevice>>) -> Result<Self> {
    ffmpeg_next::init()?;
    let id = match codec {
      Codec::H264 => AVCodecID::AV_CODEC_ID_H264,
      Codec::Hevc => AVCodecID::AV_CODEC_ID_HEVC,
      Codec::Av1 => AVCodecID::AV_CODEC_ID_AV1
    };
    // SAFETY: FFmpeg C API; every pointer is checked.
    unsafe {
      let dec = avcodec_find_decoder(id);
      if dec.is_null() {
        bail!("FFmpeg has no {codec:?} decoder");
      }
      // AV1: libdav1d (the default decoder) can't use hardware; FFmpeg's
      // own decoder can.
      let native_av1 = avcodec_find_decoder_by_name(c"av1".as_ptr());
      for hw in candidates(shared.is_some()) {
        let dec = if codec == Codec::Av1 && hw != Hw::Software && !native_av1.is_null() {
          native_av1
        } else {
          dec
        };
        match Self::open(dec, hw, shared.as_deref()) {
          Ok(ctx) => {
            log::info!("decoding {codec:?} with {}", hw.name());
            return Ok(Self {
              ctx,
              packet: av_packet_alloc(),
              frame: av_frame_alloc(),
              codec,
              hw,
              primed: false,
              annexb: Vec::with_capacity(1 << 20),
              _shared: shared.clone()
            });
          }
          Err(e) => log::info!("{} decoder: {e}", hw.name())
        }
      }
      bail!("no usable {codec:?} decoder")
    }
  }

  unsafe fn open(
    dec: *const AVCodec, hw: Hw, shared: Option<&HwDevice>
  ) -> Result<*mut AVCodecContext> {
    unsafe {
      let mut ctx = avcodec_alloc_context3(dec);
      if ctx.is_null() {
        bail!("out of memory");
      }
      (*ctx).flags |= AV_CODEC_FLAG_LOW_DELAY as i32;
      if let Some(ty) = hw.device_type() {
        let mut pix = None;
        for i in 0.. {
          let cfg = avcodec_get_hw_config(dec, i);
          if cfg.is_null() {
            break;
          }
          if (*cfg).device_type == ty &&
            (*cfg).methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32 != 0
          {
            pix = Some((*cfg).pix_fmt);
            break;
          }
        }
        let Some(pix) = pix else {
          avcodec_free_context(&mut ctx);
          bail!("not supported by this decoder");
        };
        let device = if hw == Hw::Vulkan {
          // Never a device of its own: see `gpu::INIT`.
          match shared {
            Some(d) => d.new_ref(),
            None => {
              avcodec_free_context(&mut ctx);
              bail!("no shared Vulkan device");
            }
          }
        } else {
          let mut device = ptr::null_mut();
          let r = av_hwdevice_ctx_create(&mut device, ty, ptr::null(), ptr::null_mut(), 0);
          if r < 0 {
            avcodec_free_context(&mut ctx);
            bail!("no device ({})", ffmpeg_next::Error::from(r));
          }
          device
        };
        (*ctx).hw_device_ctx = device;
        (*ctx).opaque = pix as i32 as usize as *mut _;
        (*ctx).get_format = Some(get_format);
        (*ctx).thread_count = 1;
      } else {
        // Slice threads only: frame threads add a frame of delay each.
        (*ctx).thread_type = FF_THREAD_SLICE;
        (*ctx).thread_count = 0;
      }
      let r = avcodec_open2(ctx, dec, ptr::null_mut());
      if r < 0 {
        avcodec_free_context(&mut ctx);
        bail!("opening the decoder ({})", ffmpeg_next::Error::from(r));
      }
      Ok(ctx)
    }
  }

  pub fn codec(&self) -> Codec {
    self.codec
  }

  pub fn hw(&self) -> Hw {
    self.hw
  }

  /// Can decode P-frames (has seen a keyframe).
  pub fn primed(&self) -> bool {
    self.primed
  }

  /// Decode one access unit (Annex-B). `Ok(None)`: nothing to show yet;
  /// `Err`: the frame couldn't be decoded (ask for a keyframe).
  pub fn decode(&mut self, annexb: &[u8], keyframe: bool) -> Result<Option<Picture>> {
    if keyframe {
      self.primed = true;
    }
    if !self.primed {
      bail!("waiting for a keyframe");
    }
    if let Some(path) = std::env::var_os("CONTINUUM_DEBUG_DUMP") {
      use std::io::Write;
      if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
      {
        let _ = f.write_all(annexb);
      }
    }
    self.annexb.clear();
    self.annexb.extend_from_slice(annexb);
    self
      .annexb
      .extend_from_slice(&[0; AV_INPUT_BUFFER_PADDING_SIZE as usize]);
    // SAFETY: FFmpeg C API; the packet borrows `annexb` (padded) only for
    // avcodec_send_packet, which copies what it keeps.
    unsafe {
      (*self.packet).data = self.annexb.as_mut_ptr();
      (*self.packet).size = annexb.len() as i32;
      if keyframe {
        (*self.packet).flags |= AV_PKT_FLAG_KEY;
      } else {
        (*self.packet).flags &= !(AV_PKT_FLAG_KEY);
      }
      let r = avcodec_send_packet(self.ctx, self.packet);
      (*self.packet).data = ptr::null_mut();
      (*self.packet).size = 0;
      if r < 0 {
        bail!("decode: {}", ffmpeg_next::Error::from(r));
      }
      let r = avcodec_receive_frame(self.ctx, self.frame);
      if r == AVERROR(libc::EAGAIN) {
        return Ok(None);
      }
      if r < 0 {
        bail!("decode: {}", ffmpeg_next::Error::from(r));
      }
      if (*self.frame).hw_frames_ctx.is_null() ||
        (*self.frame).format == AVPixelFormat::AV_PIX_FMT_VULKAN as i32
      {
        // Software frame, or a Vulkan one the renderer samples directly:
        // hand it over as is.
        let out = av_frame_alloc();
        av_frame_move_ref(out, self.frame);
        return Ok(Some(Picture { frame: out }));
      }
      let out = av_frame_alloc();
      let r = av_hwframe_transfer_data(out, self.frame, 0);
      if r < 0 {
        let mut out = out;
        av_frame_free(&mut out);
        av_frame_unref(self.frame);
        bail!(
          "copying the frame from the GPU: {}",
          ffmpeg_next::Error::from(r)
        );
      }
      av_frame_copy_props(out, self.frame);
      av_frame_unref(self.frame);
      Ok(Some(Picture { frame: out }))
    }
  }
}

impl Drop for Decoder {
  fn drop(&mut self) {
    // SAFETY: allocated in `new`, freed once.
    unsafe {
      av_packet_free(&mut self.packet);
      av_frame_free(&mut self.frame);
      avcodec_free_context(&mut self.ctx);
    }
  }
}

/// AVERROR(e) for a POSIX errno.
#[allow(non_snake_case)]
fn AVERROR(e: i32) -> i32 {
  -e
}
