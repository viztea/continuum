//! Zero-copy capture for NVIDIA:
//!
//! ```text
//! PipeWire DMA-BUF ──import──▶ VkImage ──vkCmdCopyImageToBuffer──▶ exportable VkBuffer
//!   ──(same memory, CUDA external memory)──▶ cuMemcpy2D ──▶ pooled CUDA frame ──▶ NVENC
//! ```
//!
//! Both copies are device-local; the CPU never touches pixels. NVENC converts
//! RGB→YUV itself. The import runs on the PipeWire thread so the DMA-BUF goes
//! back to the compositor as soon as the copy has finished.
//!
//! (FFmpeg can map DRM_PRIME→Vulkan, but its Vulkan→CUDA transfer needs
//! exportable semaphores that DMA-BUF-mapped frames don't have, hence our own
//! Vulkan copy.)

use std::ffi::{CStr, c_void};
use std::mem::zeroed;
use std::os::fd::RawFd;
use std::ptr;

use anyhow::{Context, Result, anyhow, bail};
use ash::vk;
use ffmpeg_next::{self as ff, ffi};

use crate::capture::PixelLayout;

// ---------------------------------------------------------------- CUDA (dlsym)

pub(crate) type CuResult = i32;
pub(crate) type CuCtx = *mut c_void;
pub(crate) type CuStream = *mut c_void;
type CuExtMem = *mut c_void;

#[repr(C)]
struct CuExtMemHandleDesc {
  type_: u32,
  handle: [u64; 2], // union { int fd; struct { void*, const void* } win32; ... }
  size: u64,
  flags: u32,
  reserved: [u32; 16]
}

#[repr(C)]
struct CuExtMemBufferDesc {
  offset: u64,
  size: u64,
  flags: u32,
  reserved: [u32; 16]
}

#[repr(C)]
struct CuMemcpy2D {
  src_x_in_bytes: usize,
  src_y: usize,
  src_memory_type: u32,
  src_host: *const c_void,
  src_device: u64,
  src_array: *mut c_void,
  src_pitch: usize,
  dst_x_in_bytes: usize,
  dst_y: usize,
  dst_memory_type: u32,
  dst_host: *mut c_void,
  dst_device: u64,
  dst_array: *mut c_void,
  dst_pitch: usize,
  width_in_bytes: usize,
  height: usize
}

const CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD: u32 = 1;
const CUDA_EXTERNAL_MEMORY_DEDICATED: u32 = 1;
const CU_MEMORYTYPE_HOST: u32 = 1;
const CU_MEMORYTYPE_DEVICE: u32 = 2;

pub(crate) struct Cuda {
  pub(crate) ctx_push: unsafe extern "C" fn(CuCtx) -> CuResult,
  pub(crate) ctx_pop: unsafe extern "C" fn(*mut CuCtx) -> CuResult,
  import_external_memory:
    unsafe extern "C" fn(*mut CuExtMem, *const CuExtMemHandleDesc) -> CuResult,
  get_mapped_buffer:
    unsafe extern "C" fn(*mut u64, CuExtMem, *const CuExtMemBufferDesc) -> CuResult,
  destroy_external_memory: unsafe extern "C" fn(CuExtMem) -> CuResult,
  pub(crate) mem_free: unsafe extern "C" fn(u64) -> CuResult,
  memcpy_2d_async: unsafe extern "C" fn(*const CuMemcpy2D, CuStream) -> CuResult,
  pub(crate) stream_synchronize: unsafe extern "C" fn(CuStream) -> CuResult,
  get_error_string: unsafe extern "C" fn(CuResult, *mut *const i8) -> CuResult
}

impl Cuda {
  pub(crate) fn load() -> Result<Self> {
    unsafe {
      let lib = libc::dlopen(c"libcuda.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
      if lib.is_null() {
        bail!("libcuda.so.1 not found");
      }
      macro_rules! sym {
        ($name:literal) => {{
          let p = libc::dlsym(lib, concat!($name, "\0").as_ptr().cast());
          if p.is_null() {
            bail!(concat!("libcuda is missing ", $name));
          }
          std::mem::transmute(p)
        }};
      }
      Ok(Self {
        ctx_push: sym!("cuCtxPushCurrent_v2"),
        ctx_pop: sym!("cuCtxPopCurrent_v2"),
        import_external_memory: sym!("cuImportExternalMemory"),
        get_mapped_buffer: sym!("cuExternalMemoryGetMappedBuffer"),
        destroy_external_memory: sym!("cuDestroyExternalMemory"),
        mem_free: sym!("cuMemFree_v2"),
        memcpy_2d_async: sym!("cuMemcpy2DAsync_v2"),
        stream_synchronize: sym!("cuStreamSynchronize"),
        get_error_string: sym!("cuGetErrorString")
      })
    }
  }

  pub(crate) fn check(&self, r: CuResult, what: &str) -> Result<()> {
    if r == 0 {
      return Ok(());
    }
    let mut s: *const i8 = ptr::null();
    let msg = unsafe {
      (self.get_error_string)(r, &mut s);
      if s.is_null() {
        format!("error {r}")
      } else {
        CStr::from_ptr(s).to_string_lossy().into_owned()
      }
    };
    Err(anyhow!("{what}: {msg}"))
  }
}

// ---------------------------------------------------------------- Vulkan

struct Vulkan {
  _entry: ash::Entry,
  instance: ash::Instance,
  device: ash::Device,
  memory_fd: ash::khr::external_memory_fd::Device,
  memory_props: vk::PhysicalDeviceMemoryProperties,
  queue: vk::Queue,
  queue_family: u32,
  pool: vk::CommandPool,
  cmd: vk::CommandBuffer,
  fence: vk::Fence,
  modifiers: Vec<u64>
}

impl Vulkan {
  fn new() -> Result<Self> {
    unsafe {
      let entry = ash::Entry::load().context("loading libvulkan")?;
      let app = vk::ApplicationInfo::default()
        .application_name(c"continuum")
        .api_version(vk::API_VERSION_1_2);
      let instance = entry
        .create_instance(
          &vk::InstanceCreateInfo::default().application_info(&app),
          None
        )
        .context("vkCreateInstance")?;
      match Self::with_instance(entry.clone(), instance.clone()) {
        Ok(v) => Ok(v),
        Err(e) => {
          instance.destroy_instance(None);
          Err(e)
        }
      }
    }
  }

  unsafe fn with_instance(entry: ash::Entry, instance: ash::Instance) -> Result<Self> {
    unsafe {
      let pdev = instance
        .enumerate_physical_devices()?
        .into_iter()
        .find(|&d| instance.get_physical_device_properties(d).vendor_id == 0x10de)
        .ok_or_else(|| anyhow!("no NVIDIA Vulkan device"))?;
      let modifiers = query_modifiers(&instance, pdev)?;

      let queue_family = instance
        .get_physical_device_queue_family_properties(pdev)
        .iter()
        .position(|q| {
          q.queue_flags
            .intersects(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
        })
        .ok_or_else(|| anyhow!("no transfer-capable queue"))? as u32;
      let priorities = [1.0f32];
      let queues = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(queue_family)
        .queue_priorities(&priorities)];
      let extensions = [
        ash::khr::external_memory_fd::NAME.as_ptr(),
        ash::ext::external_memory_dma_buf::NAME.as_ptr(),
        ash::ext::image_drm_format_modifier::NAME.as_ptr(),
        ash::ext::queue_family_foreign::NAME.as_ptr()
      ];
      let device = instance
        .create_device(
          pdev,
          &vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&extensions),
          None
        )
        .context("vkCreateDevice")?;
      let memory_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
      let queue = device.get_device_queue(queue_family, 0);
      let pool = device.create_command_pool(
        &vk::CommandPoolCreateInfo::default()
          .queue_family_index(queue_family)
          .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
        None
      )?;
      let cmd = device.allocate_command_buffers(
        &vk::CommandBufferAllocateInfo::default()
          .command_pool(pool)
          .level(vk::CommandBufferLevel::PRIMARY)
          .command_buffer_count(1)
      )?[0];
      let fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
      Ok(Self {
        _entry: entry,
        memory_props: instance.get_physical_device_memory_properties(pdev),
        instance,
        device,
        memory_fd,
        queue,
        queue_family,
        pool,
        cmd,
        fence,
        modifiers
      })
    }
  }

  fn memory_type(&self, bits: u32, want: vk::MemoryPropertyFlags) -> Option<u32> {
    (0..self.memory_props.memory_type_count).find(|&i| {
      bits & (1 << i) != 0 &&
        self.memory_props.memory_types[i as usize]
          .property_flags
          .contains(want)
    })
  }
}

impl Drop for Vulkan {
  fn drop(&mut self) {
    unsafe {
      let _ = self.device.device_wait_idle();
      self.device.destroy_fence(self.fence, None);
      self.device.destroy_command_pool(self.pool, None);
      self.device.destroy_device(None);
      self.instance.destroy_instance(None);
    }
  }
}

/// DRM format modifiers the driver can import B8G8R8A8 with as a single-plane
/// image usable as a copy source. Advertised to the compositor so it
/// allocates buffers we can import.
unsafe fn query_modifiers(instance: &ash::Instance, pdev: vk::PhysicalDevice) -> Result<Vec<u64>> {
  unsafe {
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut props = vk::FormatProperties2::default().push_next(&mut list);
    instance.get_physical_device_format_properties2(pdev, vk::Format::B8G8R8A8_UNORM, &mut props);
    let mut mods =
      vec![vk::DrmFormatModifierPropertiesEXT::default(); list.drm_format_modifier_count as usize];
    let mut list =
      vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut mods);
    let mut props = vk::FormatProperties2::default().push_next(&mut list);
    instance.get_physical_device_format_properties2(pdev, vk::Format::B8G8R8A8_UNORM, &mut props);
    let mods: Vec<u64> = mods
      .iter()
      .filter(|m| {
        m.drm_format_modifier_plane_count == 1 &&
          m.drm_format_modifier_tiling_features
            .contains(vk::FormatFeatureFlags::TRANSFER_SRC)
      })
      .map(|m| m.drm_format_modifier)
      .collect();
    if mods.is_empty() {
      bail!("driver reports no importable modifiers for B8G8R8A8");
    }
    Ok(mods)
  }
}

/// A compositor buffer imported once and reused (PipeWire cycles a few).
struct Imported {
  key: (u64, u64, u64, u32, u32, u32, u32),
  image: vk::Image,
  memory: vk::DeviceMemory,
  last_used: u64
}

/// Exportable device-local buffer, mapped into CUDA.
struct Staging {
  size: u64,
  buffer: vk::Buffer,
  memory: vk::DeviceMemory,
  cu_mem: CuExtMem,
  cu_ptr: u64
}

pub struct DmaBuf {
  pub fd: RawFd,
  pub offset: u32,
  pub stride: u32,
  pub modifier: u64,
  pub width: u32,
  pub height: u32,
  pub layout: PixelLayout
}

fn check(ret: i32, what: &str) -> Result<()> {
  if ret < 0 {
    Err(anyhow!("{what}: {}", ff::Error::from(ret)))
  } else {
    Ok(())
  }
}

fn sw_format(layout: PixelLayout) -> ffi::AVPixelFormat {
  use ffi::AVPixelFormat::*;
  match layout {
    PixelLayout::Bgrx => AV_PIX_FMT_BGR0,
    PixelLayout::Bgra => AV_PIX_FMT_BGRA,
    PixelLayout::Rgbx => AV_PIX_FMT_RGB0,
    PixelLayout::Rgba => AV_PIX_FMT_RGBA
  }
}

fn vk_format(layout: PixelLayout) -> vk::Format {
  match layout {
    PixelLayout::Bgrx | PixelLayout::Bgra => vk::Format::B8G8R8A8_UNORM,
    PixelLayout::Rgbx | PixelLayout::Rgba => vk::Format::R8G8B8A8_UNORM
  }
}

pub struct NvImporter {
  cuda: Cuda,
  /// FFmpeg CUDA device; NVENC shares its context and stream.
  cuda_device: *mut ffi::AVBufferRef,
  cuda_ctx: CuCtx,
  cuda_stream: CuStream,
  frames: Vec<((u32, u32, PixelLayout), *mut ffi::AVBufferRef)>,
  vk: Vulkan,
  imported: Vec<Imported>,
  staging: Option<Staging>,
  tick: u64
}

// Used only from the PipeWire thread after construction.
unsafe impl Send for NvImporter {}

impl NvImporter {
  pub fn new() -> Result<Self> {
    let cuda = Cuda::load()?;
    let vk = Vulkan::new()?;
    unsafe {
      let mut cuda_device = ptr::null_mut();
      check(
        ffi::av_hwdevice_ctx_create(
          &mut cuda_device,
          ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
          ptr::null(),
          ptr::null_mut(),
          0
        ),
        "CUDA device"
      )?;
      let dev = (*cuda_device).data as *mut ffi::AVHWDeviceContext;
      let hw = (*dev).hwctx as *mut ffi::AVCUDADeviceContext;
      Ok(Self {
        cuda,
        cuda_device,
        cuda_ctx: (*hw).cuda_ctx as CuCtx,
        cuda_stream: (*hw).stream as CuStream,
        frames: Vec::new(),
        vk,
        imported: Vec::new(),
        staging: None,
        tick: 0
      })
    }
  }

  pub fn modifiers(&self) -> &[u64] {
    &self.vk.modifiers
  }

  /// One CUDA pool per frame geometry: each display keeps its own, so standby
  /// frames from other displays never thrash the active one's pool (and the
  /// encoder's frames context stays stable).
  fn frames(&mut self, w: u32, h: u32, layout: PixelLayout) -> Result<*mut ffi::AVBufferRef> {
    if let Some((_, f)) = self.frames.iter().find(|(k, _)| *k == (w, h, layout)) {
      return Ok(*f);
    }
    unsafe {
      let mut frames = ffi::av_hwframe_ctx_alloc(self.cuda_device);
      if frames.is_null() {
        bail!("av_hwframe_ctx_alloc failed");
      }
      let fc = (*frames).data as *mut ffi::AVHWFramesContext;
      (*fc).format = ffi::AVPixelFormat::AV_PIX_FMT_CUDA;
      (*fc).sw_format = sw_format(layout);
      (*fc).width = w as i32;
      (*fc).height = h as i32;
      if let Err(e) = check(ffi::av_hwframe_ctx_init(frames), "CUDA frames") {
        ffi::av_buffer_unref(&mut frames);
        return Err(e);
      }
      log::info!("zero-copy CUDA pool {w}x{h} {layout:?}");
      self.frames.push(((w, h, layout), frames));
      Ok(frames)
    }
  }

  fn import_image(&mut self, buf: &DmaBuf) -> Result<vk::Image> {
    let mut st: libc::stat = unsafe { zeroed() };
    if unsafe { libc::fstat(buf.fd, &mut st) } != 0 {
      bail!("fstat on DMA-BUF fd failed");
    }
    let key = (
      st.st_dev as u64,
      st.st_ino as u64,
      buf.modifier,
      buf.width,
      buf.height,
      buf.offset,
      buf.stride
    );
    self.tick += 1;
    if let Some(i) = self.imported.iter_mut().find(|i| i.key == key) {
      i.last_used = self.tick;
      return Ok(i.image);
    }

    let d = &self.vk.device;
    unsafe {
      let layouts = [vk::SubresourceLayout {
        offset: buf.offset as u64,
        size: 0,
        row_pitch: buf.stride as u64,
        array_pitch: 0,
        depth_pitch: 0
      }];
      let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(buf.modifier)
        .plane_layouts(&layouts);
      let mut external = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
      let image = d.create_image(
        &vk::ImageCreateInfo::default()
          .push_next(&mut external)
          .push_next(&mut modifier)
          .image_type(vk::ImageType::TYPE_2D)
          .format(vk_format(buf.layout))
          .extent(vk::Extent3D { width: buf.width, height: buf.height, depth: 1 })
          .mip_levels(1)
          .array_layers(1)
          .samples(vk::SampleCountFlags::TYPE_1)
          .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
          .usage(vk::ImageUsageFlags::TRANSFER_SRC)
          .sharing_mode(vk::SharingMode::EXCLUSIVE)
          .initial_layout(vk::ImageLayout::UNDEFINED),
        None
      )?;

      let result = (|| -> Result<vk::DeviceMemory> {
        let reqs = d.get_image_memory_requirements(image);
        let mut fd_props = vk::MemoryFdPropertiesKHR::default();
        self
          .vk
          .memory_fd
          .get_memory_fd_properties(
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
            buf.fd,
            &mut fd_props
          )
          .context("vkGetMemoryFdPropertiesKHR")?;
        let type_index = self
          .vk
          .memory_type(
            reqs.memory_type_bits & fd_props.memory_type_bits,
            vk::MemoryPropertyFlags::empty()
          )
          .ok_or_else(|| anyhow!("no memory type for DMA-BUF import"))?;
        // Vulkan takes ownership of the fd on success; PipeWire keeps its own.
        let fd = libc::dup(buf.fd);
        let mut import = vk::ImportMemoryFdInfoKHR::default()
          .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
          .fd(fd);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let memory = d
          .allocate_memory(
            &vk::MemoryAllocateInfo::default()
              .push_next(&mut import)
              .push_next(&mut dedicated)
              .allocation_size(reqs.size)
              .memory_type_index(type_index),
            None
          )
          .inspect_err(|_| {
            libc::close(fd);
          })
          .context("importing DMA-BUF memory")?;
        d.bind_image_memory(image, memory, 0)?;
        Ok(memory)
      })();
      let memory = match result {
        Ok(m) => m,
        Err(e) => {
          d.destroy_image(image, None);
          return Err(e);
        }
      };

      if self.imported.len() >= 16 {
        let oldest = (0..self.imported.len())
          .min_by_key(|&i| self.imported[i].last_used)
          .unwrap();
        let old = self.imported.swap_remove(oldest);
        d.destroy_image(old.image, None);
        d.free_memory(old.memory, None);
      }
      log::debug!("imported DMA-BUF ino {} as VkImage", key.1);
      self
        .imported
        .push(Imported { key, image, memory, last_used: self.tick });
      Ok(image)
    }
  }

  fn staging(&mut self, size: u64) -> Result<&Staging> {
    if self.staging.as_ref().is_some_and(|s| s.size >= size) {
      return Ok(self.staging.as_ref().unwrap());
    }
    self.free_staging();
    let d = &self.vk.device;
    unsafe {
      let mut external = vk::ExternalMemoryBufferCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
      let buffer = d.create_buffer(
        &vk::BufferCreateInfo::default()
          .push_next(&mut external)
          .size(size)
          .usage(vk::BufferUsageFlags::TRANSFER_DST)
          .sharing_mode(vk::SharingMode::EXCLUSIVE),
        None
      )?;
      let reqs = d.get_buffer_memory_requirements(buffer);
      let type_index = self
        .vk
        .memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
        .ok_or_else(|| anyhow!("no device-local memory type"))?;
      let mut export = vk::ExportMemoryAllocateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
      let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer);
      let memory = d.allocate_memory(
        &vk::MemoryAllocateInfo::default()
          .push_next(&mut export)
          .push_next(&mut dedicated)
          .allocation_size(reqs.size)
          .memory_type_index(type_index),
        None
      )?;
      d.bind_buffer_memory(buffer, memory, 0)?;
      let fd = self.vk.memory_fd.get_memory_fd(
        &vk::MemoryGetFdInfoKHR::default()
          .memory(memory)
          .handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD)
      )?;

      // CUDA takes ownership of the fd.
      let desc = CuExtMemHandleDesc {
        type_: CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD,
        handle: [fd as u32 as u64, 0],
        size: reqs.size,
        flags: CUDA_EXTERNAL_MEMORY_DEDICATED,
        reserved: [0; 16]
      };
      let mut cu_mem = ptr::null_mut();
      let mut cu_ptr = 0u64;
      let c = &self.cuda;
      c.check((c.ctx_push)(self.cuda_ctx), "cuCtxPushCurrent")?;
      let r = (|| {
        c.check(
          (c.import_external_memory)(&mut cu_mem, &desc),
          "cuImportExternalMemory"
        )?;
        let bdesc = CuExtMemBufferDesc {
          offset: 0,
          size: reqs.size,
          flags: 0,
          reserved: [0; 16]
        };
        c.check(
          (c.get_mapped_buffer)(&mut cu_ptr, cu_mem, &bdesc),
          "cuExternalMemoryGetMappedBuffer"
        )
      })();
      let mut popped = ptr::null_mut();
      (c.ctx_pop)(&mut popped);
      if let Err(e) = r {
        if !cu_mem.is_null() {
          (c.destroy_external_memory)(cu_mem);
        } else {
          libc::close(fd);
        }
        d.destroy_buffer(buffer, None);
        d.free_memory(memory, None);
        return Err(e);
      }
      log::info!(
        "zero-copy staging buffer {} MiB shared with CUDA",
        size >> 20
      );
      self.staging = Some(Staging { size, buffer, memory, cu_mem, cu_ptr });
      Ok(self.staging.as_ref().unwrap())
    }
  }

  fn free_staging(&mut self) {
    if let Some(s) = self.staging.take() {
      unsafe {
        let c = &self.cuda;
        (c.ctx_push)(self.cuda_ctx);
        (c.mem_free)(s.cu_ptr);
        (c.destroy_external_memory)(s.cu_mem);
        let mut popped = ptr::null_mut();
        (c.ctx_pop)(&mut popped);
        self.vk.device.destroy_buffer(s.buffer, None);
        self.vk.device.free_memory(s.memory, None);
      }
    }
  }

  /// Copy a DMA-BUF into a pooled CUDA frame. When this returns both GPU
  /// copies have completed, so the DMA-BUF can go back to the compositor.
  pub fn import(&mut self, buf: &DmaBuf) -> Result<ff::frame::Video> {
    let frames = self.frames(buf.width, buf.height, buf.layout)?;
    let image = self.import_image(buf)?;
    let row = buf.width as u64 * 4;
    let (staging_buffer, staging_ptr) = {
      let s = self.staging(row * buf.height as u64)?;
      (s.buffer, s.cu_ptr)
    };

    let v = &self.vk;
    let d = &v.device;
    unsafe {
      d.reset_fences(&[v.fence])?;
      d.reset_command_buffer(v.cmd, vk::CommandBufferResetFlags::empty())?;
      d.begin_command_buffer(
        v.cmd,
        &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)
      )?;
      let range = vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1
      };
      // Acquire the compositor's buffer from the foreign queue family.
      let acquire = vk::ImageMemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::empty())
        .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
        .old_layout(vk::ImageLayout::GENERAL)
        .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
        .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
        .dst_queue_family_index(v.queue_family)
        .image(image)
        .subresource_range(range);
      d.cmd_pipeline_barrier(
        v.cmd,
        vk::PipelineStageFlags::TOP_OF_PIPE,
        vk::PipelineStageFlags::TRANSFER,
        vk::DependencyFlags::empty(),
        &[],
        &[],
        &[acquire]
      );
      d.cmd_copy_image_to_buffer(
        v.cmd,
        image,
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
        staging_buffer,
        &[vk::BufferImageCopy {
          buffer_offset: 0,
          buffer_row_length: 0,
          buffer_image_height: 0,
          image_subresource: vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1
          },
          image_offset: vk::Offset3D::default(),
          image_extent: vk::Extent3D { width: buf.width, height: buf.height, depth: 1 }
        }]
      );
      // Hand the image back to the compositor and the buffer to CUDA.
      let release_image = vk::ImageMemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::TRANSFER_READ)
        .dst_access_mask(vk::AccessFlags::empty())
        .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
        .new_layout(vk::ImageLayout::GENERAL)
        .src_queue_family_index(v.queue_family)
        .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
        .image(image)
        .subresource_range(range);
      let release_buffer = vk::BufferMemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
        .dst_access_mask(vk::AccessFlags::empty())
        .src_queue_family_index(v.queue_family)
        .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
        .buffer(staging_buffer)
        .offset(0)
        .size(vk::WHOLE_SIZE);
      d.cmd_pipeline_barrier(
        v.cmd,
        vk::PipelineStageFlags::TRANSFER,
        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
        vk::DependencyFlags::empty(),
        &[],
        &[release_buffer],
        &[release_image]
      );
      d.end_command_buffer(v.cmd)?;
      let cmds = [v.cmd];
      d.queue_submit(
        v.queue,
        &[vk::SubmitInfo::default().command_buffers(&cmds)],
        v.fence
      )?;
      d.wait_for_fences(&[v.fence], true, 100_000_000)
        .context("waiting for Vulkan copy")?;

      // Same memory, now seen by CUDA: copy into an NVENC-ready pool frame.
      let mut frame = ff::frame::Video::empty();
      check(
        ffi::av_hwframe_get_buffer(frames, frame.as_mut_ptr(), 0),
        "CUDA frame"
      )?;
      let f = frame.as_ptr();
      let copy = CuMemcpy2D {
        src_x_in_bytes: 0,
        src_y: 0,
        src_memory_type: CU_MEMORYTYPE_DEVICE,
        src_host: ptr::null(),
        src_device: staging_ptr,
        src_array: ptr::null_mut(),
        src_pitch: row as usize,
        dst_x_in_bytes: 0,
        dst_y: 0,
        dst_memory_type: CU_MEMORYTYPE_DEVICE,
        dst_host: ptr::null_mut(),
        dst_device: (*f).data[0] as u64,
        dst_array: ptr::null_mut(),
        dst_pitch: (*f).linesize[0] as usize,
        width_in_bytes: row as usize,
        height: buf.height as usize
      };
      let c = &self.cuda;
      c.check((c.ctx_push)(self.cuda_ctx), "cuCtxPushCurrent")?;
      let r = c
        .check(
          (c.memcpy_2d_async)(&copy, self.cuda_stream),
          "cuMemcpy2DAsync"
        )
        .and_then(|_| {
          c.check(
            (c.stream_synchronize)(self.cuda_stream),
            "cuStreamSynchronize"
          )
        });
      let mut popped = ptr::null_mut();
      (c.ctx_pop)(&mut popped);
      r?;
      Ok(frame)
    }
  }
}

impl Drop for NvImporter {
  fn drop(&mut self) {
    self.free_staging();
    unsafe {
      let _ = self.vk.device.device_wait_idle();
      for i in self.imported.drain(..) {
        self.vk.device.destroy_image(i.image, None);
        self.vk.device.free_memory(i.memory, None);
      }
      for (_, mut f) in self.frames.drain(..) {
        ffi::av_buffer_unref(&mut f);
      }
      ffi::av_buffer_unref(&mut self.cuda_device);
    }
  }
}

/// Copy a CUDA frame's packed pixels to host memory as tightly packed rows
/// (`width * 4` bytes each). For lossless tiles: one copy per settled
/// screen, about a millisecond at 1440p.
pub fn download(frame: &ff::frame::Video, out: &mut Vec<u8>) -> Result<()> {
  static CUDA: std::sync::OnceLock<Result<Cuda, String>> = std::sync::OnceLock::new();
  let c = CUDA
    .get_or_init(|| Cuda::load().map_err(|e| format!("{e:#}")))
    .as_ref()
    .map_err(|e| anyhow!("{e}"))?;
  unsafe {
    let f = frame.as_ptr();
    let fref = (*f).hw_frames_ctx;
    if fref.is_null() {
      bail!("not a hardware frame");
    }
    let fc = (*fref).data as *mut ffi::AVHWFramesContext;
    let hw = (*(*fc).device_ctx).hwctx as *mut ffi::AVCUDADeviceContext;
    let ctx = (*hw).cuda_ctx as CuCtx;
    let (w, h) = ((*f).width as usize, (*f).height as usize);
    out.resize(w * h * 4, 0);
    let copy = CuMemcpy2D {
      src_x_in_bytes: 0,
      src_y: 0,
      src_memory_type: CU_MEMORYTYPE_DEVICE,
      src_host: ptr::null(),
      src_device: (*f).data[0] as u64,
      src_array: ptr::null_mut(),
      src_pitch: (*f).linesize[0] as usize,
      dst_x_in_bytes: 0,
      dst_y: 0,
      dst_memory_type: CU_MEMORYTYPE_HOST,
      dst_host: out.as_mut_ptr().cast(),
      dst_device: 0,
      dst_array: ptr::null_mut(),
      dst_pitch: w * 4,
      width_in_bytes: w * 4,
      height: h
    };
    c.check((c.ctx_push)(ctx), "cuCtxPushCurrent")?;
    let r = c
      .check(
        (c.memcpy_2d_async)(&copy, ptr::null_mut()),
        "cuMemcpy2DAsync"
      )
      .and_then(|_| {
        c.check(
          (c.stream_synchronize)(ptr::null_mut()),
          "cuStreamSynchronize"
        )
      });
    let mut popped = ptr::null_mut();
    (c.ctx_pop)(&mut popped);
    r
  }
}
