//! H.264/HEVC/AV1 decode through FFmpeg, in hardware where it can: Vulkan
//! Video on the renderer's device, then NVDEC (CUDA) on NVIDIA or VAAPI on
//! AMD/Intel, software otherwise (see [`candidates`]); a hardware decoder
//! that turns out not to handle the stream hands it to the next one.
//! Synchronous and real time: one packet in, one picture out (the host
//! never sends B-frames).
//!
//! Pictures stay on the GPU when the decoder runs on the renderer's (see
//! `gpu`): Vulkan Video decodes into Vulkan images the renderer samples,
//! NVDEC's pictures are copied into Vulkan images by CUDA, and VAAPI's are
//! mapped into Vulkan as DMA-BUFs (see [`Interop`]). Otherwise they're
//! copied to system memory (`av_hwframe_transfer_data`) and uploaded.

use std::cell::Cell;
use std::ptr;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use ash::vk;
use continuum_core::wire::Codec;
use ffmpeg_next::ffi::*;

use super::gpu::{HwDevice, VkFrameRef};

/// A decoded picture, in system memory or in Vulkan images.
pub struct Picture {
  frame: *mut AVFrame,
  /// Mapped into Vulkan images of its own (VAAPI).
  mapped: bool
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
          frames: (*f.hw_frames_ctx).data.cast(),
          per_frame: self.mapped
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
      Ok(Picture { frame: out, mapped: false })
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
  /// Decoders to try next if this one can't decode the stream.
  next: Vec<Hw>,
  /// What `get_format` looks for (the context's `opaque`).
  hook: Box<Hook>,
  /// The decoder's device is on the renderer's GPU, so its pictures can
  /// be handed over there (NVDEC, VAAPI).
  same_gpu: bool,
  interop: Option<Interop>,
  /// Handing pictures over failed once: they're copied from now on.
  interop_failed: bool,
  /// Has seen a keyframe (P-frames before it can't decode).
  primed: bool,
  annexb: Vec<u8>,
  /// The renderer's Vulkan device: Vulkan Video decodes on it, and other
  /// decoders' pictures move to it (kept alive with the decoder).
  shared: Option<Arc<HwDevice>>
}

// SAFETY: used from one thread at a time.
unsafe impl Send for Decoder {}

/// The pixel format `get_format` should pick, and whether it was missing.
struct Hook {
  want: AVPixelFormat,
  missing: Cell<bool>
}

unsafe extern "C" fn get_format(
  ctx: *mut AVCodecContext, formats: *const AVPixelFormat
) -> AVPixelFormat {
  unsafe {
    let hook = &*((*ctx).opaque as *const Hook);
    let mut p = formats;
    while *p != AVPixelFormat::AV_PIX_FMT_NONE {
      if *p == hook.want {
        return *p;
      }
      p = p.add(1);
    }
    // The hardware can't decode this stream (FFmpeg offers its format,
    // and takes it away again if setting it up fails): fail, and `decode`
    // moves on to the next decoder.
    hook.missing.set(true);
    AVPixelFormat::AV_PIX_FMT_NONE
  }
}

impl Decoder {
  /// `shared`: the renderer's Vulkan device, if it shares one.
  pub fn new(codec: Codec, shared: Option<Arc<HwDevice>>) -> Result<Self> {
    ffmpeg_next::init()?;
    let mut next = candidates(shared.is_some());
    // SAFETY: FFmpeg C API; every pointer is checked.
    unsafe {
      let opened = Self::open_next(codec, &mut next, shared.as_deref())?;
      Ok(Self {
        ctx: opened.ctx,
        packet: av_packet_alloc(),
        frame: av_frame_alloc(),
        codec,
        hw: opened.hw,
        next,
        hook: opened.hook,
        same_gpu: opened.same_gpu,
        interop: None,
        interop_failed: false,
        primed: false,
        annexb: Vec::with_capacity(1 << 20),
        shared
      })
    }
  }

  /// Open the first of `next` that opens, removing those tried.
  unsafe fn open_next(
    codec: Codec, next: &mut Vec<Hw>, shared: Option<&HwDevice>
  ) -> Result<Opened> {
    let id = match codec {
      Codec::H264 => AVCodecID::AV_CODEC_ID_H264,
      Codec::Hevc => AVCodecID::AV_CODEC_ID_HEVC,
      Codec::Av1 => AVCodecID::AV_CODEC_ID_AV1
    };
    unsafe {
      let dec = avcodec_find_decoder(id);
      if dec.is_null() {
        bail!("FFmpeg has no {codec:?} decoder");
      }
      // AV1: libdav1d (the default decoder) can't use hardware; FFmpeg's
      // own decoder can.
      let native_av1 = avcodec_find_decoder_by_name(c"av1".as_ptr());
      while !next.is_empty() {
        let hw = next.remove(0);
        let dec = if codec == Codec::Av1 && hw != Hw::Software && !native_av1.is_null() {
          native_av1
        } else {
          dec
        };
        match Self::open(dec, hw, shared) {
          Ok(opened) => {
            log::info!(
              "decoding {codec:?} with {}{}",
              hw.name(),
              if opened.same_gpu {
                " on the renderer's GPU"
              } else {
                ""
              }
            );
            return Ok(opened);
          }
          Err(e) => log::info!("{} decoder: {e}", hw.name())
        }
      }
      bail!("no usable {codec:?} decoder")
    }
  }

  unsafe fn open(dec: *const AVCodec, hw: Hw, shared: Option<&HwDevice>) -> Result<Opened> {
    unsafe {
      let mut ctx = avcodec_alloc_context3(dec);
      if ctx.is_null() {
        bail!("out of memory");
      }
      (*ctx).flags |= AV_CODEC_FLAG_LOW_DELAY as i32;
      let mut hook = Box::new(Hook {
        want: AVPixelFormat::AV_PIX_FMT_NONE,
        missing: Cell::new(false)
      });
      let mut same_gpu = false;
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
        let device = match device(hw, ty, shared) {
          Ok((device, same)) => {
            same_gpu = same;
            device
          }
          Err(e) => {
            avcodec_free_context(&mut ctx);
            return Err(e);
          }
        };
        (*ctx).hw_device_ctx = device;
        hook.want = pix;
        (*ctx).opaque = (&*hook as *const Hook).cast_mut().cast();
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
      Ok(Opened { ctx, hw, hook, same_gpu })
    }
  }

  pub fn codec(&self) -> Codec {
    self.codec
  }

  /// The decoder and where its pictures go, for the stats.
  pub fn label(&self) -> &'static str {
    let gpu = self.same_gpu && !self.interop_failed;
    match self.hw {
      Hw::Vulkan => "Vulkan, zero-copy",
      Hw::Cuda if gpu => "NVDEC, copied on the GPU",
      Hw::Vaapi if gpu => "VAAPI, zero-copy",
      Hw::Cuda => "NVDEC + copy",
      Hw::Vaapi => "VAAPI + copy",
      Hw::Software => "software"
    }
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
    loop {
      match self.send(annexb.len(), keyframe) {
        Err(e) if self.hook.missing.get() => {
          // This hardware can't decode the stream: the next decoder takes
          // the same packet (the keyframe that started the stream).
          log::info!("{} can't decode this stream ({e:#})", self.hw.name());
          // SAFETY: the context is replaced, never used after it's freed.
          unsafe {
            let opened = Self::open_next(self.codec, &mut self.next, self.shared.as_deref())?;
            avcodec_free_context(&mut self.ctx);
            self.ctx = opened.ctx;
            self.hw = opened.hw;
            self.hook = opened.hook;
            self.same_gpu = opened.same_gpu;
          }
          self.interop = None;
          self.interop_failed = false;
        }
        r => return r
      }
    }
  }

  /// Decode `annexb[..len]` (padded).
  fn send(&mut self, len: usize, keyframe: bool) -> Result<Option<Picture>> {
    // SAFETY: FFmpeg C API; the packet borrows `annexb` (padded) only for
    // avcodec_send_packet, which copies what it keeps.
    unsafe {
      (*self.packet).data = self.annexb.as_mut_ptr();
      (*self.packet).size = len as i32;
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
        return Ok(Some(Picture { frame: out, mapped: false }));
      }
      if let Some(p) = self.onto_renderer_gpu() {
        av_frame_unref(self.frame);
        return Ok(Some(p));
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
      Ok(Some(Picture { frame: out, mapped: false }))
    }
  }

  /// The decoded NVDEC or VAAPI picture, moved onto the renderer's GPU, if
  /// the decoder runs there and it can be.
  unsafe fn onto_renderer_gpu(&mut self) -> Option<Picture> {
    if !self.same_gpu || self.interop_failed {
      return None;
    }
    if std::env::var_os("CONTINUUM_DEBUG_DOWNLOAD").is_some() {
      self.interop_failed = true;
      return None;
    }
    let shared = self.shared.as_ref()?;
    unsafe {
      let source = (*self.frame).hw_frames_ctx;
      if self
        .interop
        .as_ref()
        .is_none_or(|i| i.source != (*source).data)
      {
        // The first picture, or a new size.
        self.interop = None;
        match Interop::new(self.hw, shared, source) {
          Ok(i) => self.interop = Some(i),
          Err(e) => {
            log::info!(
              "{}: copying pictures through memory ({e:#})",
              self.hw.name()
            );
            self.interop_failed = true;
            return None;
          }
        }
      }
      let interop = self.interop.as_ref()?;
      match interop.picture(self.hw, self.frame) {
        Ok(p) => Some(p),
        Err(e) => {
          log::info!(
            "{}: copying pictures through memory ({e:#})",
            self.hw.name()
          );
          self.interop_failed = true;
          self.interop = None;
          None
        }
      }
    }
  }
}

/// A freshly opened decoder context.
struct Opened {
  ctx: *mut AVCodecContext,
  hw: Hw,
  hook: Box<Hook>,
  same_gpu: bool
}

/// The device a hardware decoder runs on, and whether it's the renderer's
/// GPU. NVDEC's is derived from the renderer's Vulkan device when that's
/// an NVIDIA GPU, VAAPI's opened on its render node when it isn't;
/// otherwise each takes the default device and its pictures are copied.
/// (VAAPI on NVIDIA is NVDEC behind nvidia-vaapi-driver, whose surfaces
/// took longer to map into Vulkan than to copy.)
unsafe fn device(
  hw: Hw, ty: AVHWDeviceType, shared: Option<&HwDevice>
) -> Result<(*mut AVBufferRef, bool)> {
  unsafe {
    if hw == Hw::Vulkan {
      // Never a device of its own: see `gpu::INIT`.
      return shared
        .map(|d| (d.new_ref(), true))
        .ok_or_else(|| anyhow!("no shared Vulkan device"));
    }
    let mut device = ptr::null_mut();
    if let Some(shared) = shared {
      // Only derived from an NVIDIA device: FFmpeg reports success when no
      // CUDA device matches (the context is then unusable).
      let r = match (hw, shared.render_node()) {
        (Hw::Cuda, _) if shared.nvidia() => {
          av_hwdevice_ctx_create_derived(&mut device, ty, shared.as_ptr(), 0)
        }
        (Hw::Vaapi, Some(node)) if !shared.nvidia() => {
          av_hwdevice_ctx_create(&mut device, ty, node.as_ptr(), ptr::null_mut(), 0)
        }
        _ => -1
      };
      if r >= 0 {
        return Ok((device, true));
      }
      device = ptr::null_mut();
    }
    let r = av_hwdevice_ctx_create(&mut device, ty, ptr::null(), ptr::null_mut(), 0);
    if r < 0 {
      bail!("no device ({})", ffmpeg_next::Error::from(r));
    }
    Ok((device, false))
  }
}

/// Vulkan frames on the renderer's GPU for a decoder's pictures there:
/// NVDEC's are copied into a pool of them (by CUDA, on the GPU), VAAPI's
/// mapped through frames derived from VAAPI's (their DMA-BUFs imported as
/// Vulkan images, no copy).
struct Interop {
  /// The decoder's frames context these are for (a new stream size brings
  /// a new one).
  source: *mut u8,
  frames: *mut AVBufferRef
}

impl Interop {
  unsafe fn new(hw: Hw, shared: &HwDevice, source: *mut AVBufferRef) -> Result<Self> {
    unsafe {
      let src = (*source).data as *mut AVHWFramesContext;
      let mut frames = ptr::null_mut();
      if hw == Hw::Vaapi {
        let r = av_hwframe_ctx_create_derived(
          &mut frames,
          AVPixelFormat::AV_PIX_FMT_VULKAN,
          shared.as_ptr(),
          source,
          AV_HWFRAME_MAP_READ as i32
        );
        if r < 0 {
          bail!("Vulkan frames for VAAPI's: {}", ffmpeg_next::Error::from(r));
        }
      } else {
        frames = av_hwframe_ctx_alloc(shared.as_ptr());
        if frames.is_null() {
          bail!("out of memory");
        }
        let fc = (*frames).data as *mut AVHWFramesContext;
        (*fc).format = AVPixelFormat::AV_PIX_FMT_VULKAN;
        (*fc).sw_format = (*src).sw_format;
        (*fc).width = (*src).width;
        (*fc).height = (*src).height;
        // One image per plane: what CUDA writes into.
        let vk = (*fc).hwctx as *mut AVVulkanFramesContext;
        let formats: &[vk::Format] = match (*src).sw_format {
          AVPixelFormat::AV_PIX_FMT_NV12 => &[vk::Format::R8_UNORM, vk::Format::R8G8_UNORM],
          AVPixelFormat::AV_PIX_FMT_YUV420P | AVPixelFormat::AV_PIX_FMT_YUV444P => {
            &[vk::Format::R8_UNORM; 3]
          }
          f => {
            av_buffer_unref(&mut frames);
            bail!("no Vulkan images for {f:?} pictures");
          }
        };
        for (i, f) in formats.iter().enumerate() {
          (*vk).format[i] = f.as_raw();
        }
        let r = av_hwframe_ctx_init(frames);
        if r < 0 {
          av_buffer_unref(&mut frames);
          bail!("Vulkan frames for NVDEC's: {}", ffmpeg_next::Error::from(r));
        }
      }
      Ok(Self { source: (*source).data, frames })
    }
  }

  /// `frame` (the decoder's) in Vulkan images.
  unsafe fn picture(&self, hw: Hw, frame: *const AVFrame) -> Result<Picture> {
    unsafe {
      let mut out = av_frame_alloc();
      if out.is_null() {
        bail!("out of memory");
      }
      let r = if hw == Hw::Vaapi {
        (*out).format = AVPixelFormat::AV_PIX_FMT_VULKAN as i32;
        (*out).hw_frames_ctx = av_buffer_ref(self.frames);
        av_hwframe_map(out, frame, AV_HWFRAME_MAP_READ as i32)
      } else {
        match av_hwframe_get_buffer(self.frames, out, 0) {
          r if r < 0 => r,
          _ => av_hwframe_transfer_data(out, frame, 0)
        }
      };
      if r < 0 {
        av_frame_free(&mut out);
        bail!("{}", ffmpeg_next::Error::from(r));
      }
      av_frame_copy_props(out, frame);
      // The pool's frames have its (coded) size; the picture is the
      // decoder's.
      (*out).width = (*frame).width;
      (*out).height = (*frame).height;
      Ok(Picture { frame: out, mapped: hw == Hw::Vaapi })
    }
  }
}

impl Drop for Interop {
  fn drop(&mut self) {
    // SAFETY: created in `new`; frames still in use hold references.
    unsafe { av_buffer_unref(&mut self.frames) };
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
