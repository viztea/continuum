//! The Vulkan device a stream presents with, shared with FFmpeg when it
//! can be: FFmpeg creates it (with the WSI extensions added) and decodes
//! with Vulkan Video into images the renderer samples directly, so decoded
//! frames never leave the GPU. Otherwise the renderer makes its own device
//! and decoded pictures are uploaded.
//!
//! Every Vulkan instance and device in the process is created under
//! [`INIT`]: the loader crashed (a null call in
//! `vkEnumerateInstanceExtensionProperties`) when FFmpeg created its device
//! while the renderer created its instance on another thread.

use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use ash::vk::{self, Handle};
use ffmpeg_next::ffi::*;

use super::render::SurfaceHandles;

/// Serializes Vulkan instance and device creation (see the module docs).
pub static INIT: Mutex<()> = Mutex::new(());

/// Vulkan objects made once per process: libvulkan, FFmpeg's shared device
/// (unless `CONTINUUM_HWDEC` picks software decoding) and an instance of
/// our own for when it can't be used. Streams only create surfaces and
/// devices on these, never instances: the loader also crashed creating an
/// instance on a stream's render thread while GPUI's wgpu created its own
/// on the UI thread, which our lock can't cover. GPUI makes one instance,
/// with its first window (and again only after losing its device), so
/// these are made once that window is open (in the background, as the home
/// window opens), or before GPUI opens any (a connection at startup, on the
/// UI thread).
struct Early {
  entry: ash::Entry,
  instance: ash::Instance,
  shared: Option<Arc<HwDevice>>
}

static EARLY: OnceLock<Result<Early, String>> = OnceLock::new();

/// Make the process's Vulkan objects, at a time GPUI isn't making its
/// instance (see [`Early`]); waits if another thread is making them.
pub fn init_early() {
  let _ = early();
}

fn early() -> Result<&'static Early> {
  EARLY
    .get_or_init(|| {
      let _init = INIT.lock().unwrap();
      let entry = unsafe { ash::Entry::load() }.map_err(|e| format!("loading libvulkan: {e}"))?;
      let instance = unsafe {
        let app = vk::ApplicationInfo::default()
          .application_name(c"Continuum")
          .api_version(vk::API_VERSION_1_1);
        let exts = [
          ash::khr::surface::NAME.as_ptr(),
          ash::khr::wayland_surface::NAME.as_ptr()
        ];
        entry
          .create_instance(
            &vk::InstanceCreateInfo::default()
              .application_info(&app)
              .enabled_extension_names(&exts),
            None
          )
          .map_err(|e| format!("creating the Vulkan instance: {e}"))?
      };
      // Every hardware decoder uses it: Vulkan Video decodes on it, NVDEC
      // and VAAPI pass their pictures to it.
      let want_shared = !matches!(
        std::env::var("CONTINUUM_HWDEC").as_deref(),
        Ok("none") | Ok("software")
      );
      let shared = want_shared
        .then(|| {
          Gpu::create_shared(&entry, &instance)
            .map_err(|e| log::info!("not sharing the GPU with the decoder: {e:#}"))
            .ok()
        })
        .flatten();
      Ok(Early { entry, instance, shared })
    })
    .as_ref()
    .map_err(|e| anyhow!("{e}"))
}

/// A reference to FFmpeg's Vulkan device (`AVHWDeviceContext`).
pub struct HwDevice {
  buf: *mut AVBufferRef,
  /// Its GPU's DRM render node, for a VAAPI decoder on the same GPU.
  render_node: Option<CString>,
  /// An NVIDIA GPU (NVDEC can decode for it).
  nvidia: bool
}

// SAFETY: FFmpeg device contexts are thread-safe to reference; queue access
// goes through its lock_queue/unlock_queue.
unsafe impl Send for HwDevice {}
unsafe impl Sync for HwDevice {}

impl HwDevice {
  /// A new reference for an `AVCodecContext`.
  pub fn new_ref(&self) -> *mut AVBufferRef {
    unsafe { av_buffer_ref(self.buf) }
  }

  /// The device's buffer, for FFmpeg calls that take their own reference.
  pub fn as_ptr(&self) -> *mut AVBufferRef {
    self.buf
  }

  pub fn render_node(&self) -> Option<&CStr> {
    self.render_node.as_deref()
  }

  pub fn nvidia(&self) -> bool {
    self.nvidia
  }

  fn device_ctx(&self) -> *mut AVHWDeviceContext {
    unsafe { (*self.buf).data.cast() }
  }

  fn vk(&self) -> &AVVulkanDeviceContext {
    unsafe { &*(*self.device_ctx()).hwctx.cast::<AVVulkanDeviceContext>() }
  }
}

impl Drop for HwDevice {
  fn drop(&mut self) {
    unsafe { av_buffer_unref(&mut self.buf) };
  }
}

pub struct Gpu {
  pub instance: ash::Instance,
  pub surface_fn: ash::khr::surface::Instance,
  pub surface: vk::SurfaceKHR,
  pub pdev: vk::PhysicalDevice,
  pub device: ash::Device,
  pub family: u32,
  pub queue: vk::Queue,
  /// FFmpeg's device, when shared (it owns the instance and device).
  pub hw: Option<Arc<HwDevice>>
}

/// Holds FFmpeg's lock on our queue while alive.
pub struct QueueGuard<'a>(Option<(&'a HwDevice, u32)>);

impl Drop for QueueGuard<'_> {
  fn drop(&mut self) {
    if let Some((hw, family)) = self.0 &&
      let Some(unlock) = hw.vk().unlock_queue
    {
      unsafe { unlock(hw.device_ctx(), family, 0) };
    }
  }
}

impl Gpu {
  /// FFmpeg's device if it can present here (unless `CONTINUUM_HWDEC` picks
  /// a non-Vulkan decoder), else our own.
  pub fn open(handles: SurfaceHandles) -> Result<Self> {
    let early = early()?;
    if let Some(hw) = &early.shared {
      match Self::shared(&early.entry, hw, handles) {
        Ok(g) => return Ok(g),
        Err(e) => log::info!("not sharing the GPU with the decoder: {e:#}")
      }
    }
    Self::own(&early.entry, &early.instance, handles)
  }

  /// Lock our queue against FFmpeg's submissions (shared device only).
  pub fn lock(&self) -> QueueGuard<'_> {
    match &self.hw {
      Some(hw) => {
        if let Some(lock) = hw.vk().lock_queue {
          unsafe { lock(hw.device_ctx(), self.family, 0) };
        }
        QueueGuard(Some((hw, self.family)))
      }
      None => QueueGuard(None)
    }
  }

  /// The discrete GPU's name, else the first one's (for FFmpeg's device
  /// selection).
  fn preferred_device(instance: &ash::Instance) -> Result<String> {
    unsafe {
      let mut best: Option<(u8, String)> = None;
      for pdev in instance.enumerate_physical_devices().unwrap_or_default() {
        let props = instance.get_physical_device_properties(pdev);
        let rank = match props.device_type {
          vk::PhysicalDeviceType::DISCRETE_GPU => 0,
          vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
          _ => 2
        };
        let name = CStr::from_ptr(props.device_name.as_ptr())
          .to_string_lossy()
          .into_owned();
        if best.as_ref().is_none_or(|(r, _)| rank < *r) {
          best = Some((rank, name));
        }
      }
      best.map(|b| b.1).ok_or_else(|| anyhow!("no GPU"))
    }
  }

  /// FFmpeg's Vulkan device on the preferred GPU, with the WSI extensions.
  fn create_shared(entry: &ash::Entry, instance: &ash::Instance) -> Result<Arc<HwDevice>> {
    ffmpeg_next::init()?;
    let name = match std::env::var("CONTINUUM_VULKAN_DEVICE") {
      Ok(n) => n,
      Err(_) => Self::preferred_device(instance)?
    };
    let mut opts = ptr::null_mut();
    unsafe {
      av_dict_set(
        &mut opts,
        c"instance_extensions".as_ptr(),
        c"VK_KHR_surface+VK_KHR_wayland_surface".as_ptr(),
        0
      );
      av_dict_set(
        &mut opts,
        c"device_extensions".as_ptr(),
        c"VK_KHR_swapchain".as_ptr(),
        0
      );
    }
    let cname = CString::new(name.clone())?;
    let mut buf = ptr::null_mut();
    let r = unsafe {
      av_hwdevice_ctx_create(
        &mut buf,
        AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN,
        cname.as_ptr(),
        opts,
        0
      )
    };
    unsafe { av_dict_free(&mut opts) };
    if r < 0 {
      bail!("FFmpeg's Vulkan device: {}", ffmpeg_next::Error::from(r));
    }
    let mut hw = HwDevice { buf, render_node: None, nvidia: false };
    hw.render_node = render_node(entry, hw.vk());
    hw.nvidia = unsafe {
      let ctx = hw.vk();
      let instance =
        ash::Instance::load(entry.static_fn(), vk::Instance::from_raw(ctx.inst as u64));
      instance
        .get_physical_device_properties(vk::PhysicalDevice::from_raw(ctx.phys_dev as u64))
        .vendor_id ==
        0x10de
    };
    Ok(Arc::new(hw))
  }

  fn shared(entry: &ash::Entry, hw: &Arc<HwDevice>, handles: SurfaceHandles) -> Result<Self> {
    let ctx = hw.vk();
    let name = unsafe {
      let instance =
        ash::Instance::load(entry.static_fn(), vk::Instance::from_raw(ctx.inst as u64));
      let props =
        instance.get_physical_device_properties(vk::PhysicalDevice::from_raw(ctx.phys_dev as u64));
      CStr::from_ptr(props.device_name.as_ptr())
        .to_string_lossy()
        .into_owned()
    };

    unsafe {
      let raw_instance = vk::Instance::from_raw(ctx.inst as u64);
      let instance = ash::Instance::load(entry.static_fn(), raw_instance);
      let pdev = vk::PhysicalDevice::from_raw(ctx.phys_dev as u64);
      let device = ash::Device::load(instance.fp_v1_0(), vk::Device::from_raw(ctx.act_dev as u64));
      let surface_fn = ash::khr::surface::Instance::new(entry, &instance);
      let surface = ash::khr::wayland_surface::Instance::new(entry, &instance)
        .create_wayland_surface(
          &vk::WaylandSurfaceCreateInfoKHR::default()
            .display(handles.display.cast())
            .surface(handles.surface.cast()),
          None
        )
        .context("creating the Wayland surface")?;
      // A graphics queue family FFmpeg enabled that can present here.
      let family = ctx.qf[..ctx.nb_qf.max(0) as usize]
        .iter()
        .filter(|q| q.num > 0 && q.flags & vk::QueueFlags::GRAPHICS.as_raw() != 0)
        .map(|q| q.idx as u32)
        .find(|&f| {
          surface_fn
            .get_physical_device_surface_support(pdev, f, surface)
            .unwrap_or(false)
        });
      let Some(family) = family else {
        surface_fn.destroy_surface(surface, None);
        bail!("{name} can't present to this window");
      };
      if !features_include_timeline(&ctx.device_features) {
        surface_fn.destroy_surface(surface, None);
        bail!("timeline semaphores aren't enabled on FFmpeg's device");
      }
      // FFmpeg may create its queues with flags (internally synchronized):
      // they must be fetched with those flags.
      let queue = device.get_device_queue2(
        &vk::DeviceQueueInfo2::default()
          .flags(vk::DeviceQueueCreateFlags::from_raw(ctx.queue_flags))
          .queue_family_index(family)
          .queue_index(0)
      );
      log::info!("presenting with {name}, shared with the decoder");
      Ok(Self {
        instance,
        surface_fn,
        surface,
        pdev,
        device,
        family,
        queue,
        hw: Some(hw.clone())
      })
    }
  }

  fn own(entry: &ash::Entry, instance: &ash::Instance, handles: SurfaceHandles) -> Result<Self> {
    unsafe {
      let instance = instance.clone();
      let surface_fn = ash::khr::surface::Instance::new(entry, &instance);
      let surface = ash::khr::wayland_surface::Instance::new(entry, &instance)
        .create_wayland_surface(
          &vk::WaylandSurfaceCreateInfoKHR::default()
            .display(handles.display.cast())
            .surface(handles.surface.cast()),
          None
        )
        .context("creating the Wayland surface")?;

      // A GPU that can present here; discrete first.
      let mut best: Option<(u8, vk::PhysicalDevice, u32, String)> = None;
      for pdev in instance.enumerate_physical_devices()? {
        let props = instance.get_physical_device_properties(pdev);
        let families = instance.get_physical_device_queue_family_properties(pdev);
        for (i, f) in families.iter().enumerate() {
          if f.queue_flags.contains(vk::QueueFlags::GRAPHICS) &&
            surface_fn
              .get_physical_device_surface_support(pdev, i as u32, surface)
              .unwrap_or(false)
          {
            let rank = match props.device_type {
              vk::PhysicalDeviceType::DISCRETE_GPU => 0,
              vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
              _ => 2
            };
            if best.as_ref().is_none_or(|(r, ..)| rank < *r) {
              let name = CStr::from_ptr(props.device_name.as_ptr())
                .to_string_lossy()
                .into_owned();
              best = Some((rank, pdev, i as u32, name));
            }
            break;
          }
        }
      }
      let (_, pdev, family, name) = best.ok_or_else(|| anyhow!("no GPU can present here"))?;
      log::info!("presenting with {name}");
      let prio = [1.0];
      let queues = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(family)
        .queue_priorities(&prio)];
      let dev_exts = [ash::khr::swapchain::NAME.as_ptr()];
      let device = instance.create_device(
        pdev,
        &vk::DeviceCreateInfo::default()
          .queue_create_infos(&queues)
          .enabled_extension_names(&dev_exts),
        None
      )?;
      let queue = device.get_device_queue(family, 0);
      Ok(Self {
        instance,
        surface_fn,
        surface,
        pdev,
        device,
        family,
        queue,
        hw: None
      })
    }
  }

  /// Destroy the surface, and the device and instance if they're ours.
  /// Everything made from them must be gone.
  /// Destroy the surface, and the device if it's ours. The instances and
  /// FFmpeg's device stay for the next stream (see [`init_early`]).
  pub fn destroy(self) {
    unsafe {
      self.surface_fn.destroy_surface(self.surface, None);
      if self.hw.is_none() {
        self.device.destroy_device(None);
      }
    }
  }
}

/// The DRM render node of FFmpeg's GPU (`VK_EXT_physical_device_drm`).
fn render_node(entry: &ash::Entry, ctx: &AVVulkanDeviceContext) -> Option<CString> {
  unsafe {
    let instance = ash::Instance::load(entry.static_fn(), vk::Instance::from_raw(ctx.inst as u64));
    let pdev = vk::PhysicalDevice::from_raw(ctx.phys_dev as u64);
    let has = instance
      .enumerate_device_extension_properties(pdev)
      .unwrap_or_default()
      .iter()
      .any(|e| e.extension_name_as_c_str() == Ok(ash::ext::physical_device_drm::NAME));
    if !has {
      return None;
    }
    let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
    let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
    instance.get_physical_device_properties2(pdev, &mut props);
    (drm.has_render == vk::TRUE)
      .then(|| CString::new(format!("/dev/dri/renderD{}", drm.render_minor)).ok())
      .flatten()
  }
}

/// `VkPhysicalDeviceVulkan12Features::timelineSemaphore` in FFmpeg's
/// enabled-features chain.
fn features_include_timeline(f: &VkPhysicalDeviceFeatures2) -> bool {
  let mut next = f.pNext as *const vk::BaseOutStructure;
  while !next.is_null() {
    let s = unsafe { &*next };
    if s.s_type == vk::StructureType::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES {
      let v12 = unsafe { &*(next as *const vk::PhysicalDeviceVulkan12Features) };
      return v12.timeline_semaphore == vk::TRUE;
    }
    if s.s_type == vk::StructureType::PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES {
      let t = unsafe { &*(next as *const vk::PhysicalDeviceTimelineSemaphoreFeatures) };
      return t.timeline_semaphore == vk::TRUE;
    }
    next = s.p_next;
  }
  false
}

/// A decoded frame in FFmpeg's Vulkan images.
pub struct VkFrameRef {
  pub frame: *mut AVVkFrame,
  pub frames: *mut AVHWFramesContext,
  /// Mapped into images of its own (VAAPI), rather than one of a pool's.
  pub per_frame: bool
}

impl VkFrameRef {
  pub fn frames_ctx(&self) -> &AVVulkanFramesContext {
    unsafe { &*(*self.frames).hwctx.cast::<AVVulkanFramesContext>() }
  }

  pub fn lock(&self) {
    if let Some(f) = self.frames_ctx().lock_frame {
      unsafe { f(self.frames, self.frame) };
    }
  }

  pub fn unlock(&self) {
    if let Some(f) = self.frames_ctx().unlock_frame {
      unsafe { f(self.frames, self.frame) };
    }
  }

  /// Images (one, or one per plane).
  pub fn images(&self) -> Vec<vk::Image> {
    unsafe {
      (*self.frame)
        .img
        .iter()
        .take_while(|&&i| i != 0)
        .map(|&i| vk::Image::from_raw(i))
        .collect()
    }
  }

  pub fn format(&self, i: usize) -> vk::Format {
    vk::Format::from_raw(self.frames_ctx().format[i])
  }

  pub fn mutable_format(&self) -> bool {
    self.frames_ctx().img_flags & vk::ImageCreateFlags::MUTABLE_FORMAT.as_raw() != 0
  }

  /// The pool's image size (the picture can be smaller). Mapped frames'
  /// images are the picture's size.
  pub fn size(&self) -> (u32, u32) {
    unsafe { ((*self.frames).width as u32, (*self.frames).height as u32) }
  }

  /// What views of the images can be cached by: the pool, or the frame
  /// itself when it has images of its own.
  pub fn key(&self) -> usize {
    if self.per_frame {
      self.frame as usize
    } else {
      self.frames as usize
    }
  }
}
