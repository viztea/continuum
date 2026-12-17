//! Vulkan presentation on the stream window's Wayland surface.
//!
//! Runs on its own thread: it waits for the newest decoded picture (older
//! ones are dropped), uploads its planes, converts YCbCr → RGB in a
//! fragment shader with lossless tiles drawn over it, and presents with
//! MAILBOX (IMMEDIATE, then FIFO, as fallbacks), or FIFO when "Smooth
//! presentation" is on. One frame in flight: the GPU work per frame is a
//! fraction of a millisecond, and waiting for it keeps the upload buffer
//! simple.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use ash::vk::{self, Handle};
use continuum_core::now_us;

use super::decode::{Layout, Picture};
use super::gpu::{Gpu, HwDevice, VkFrameRef};
use super::overlay;

const TILE: u32 = continuum_core::wire::tiles::SIZE;

/// Wayland handles for `vkCreateWaylandSurfaceKHR`.
#[derive(Clone, Copy)]
pub struct SurfaceHandles {
  pub display: *mut c_void,
  pub surface: *mut c_void
}

// SAFETY: libwayland objects may be used from any thread.
unsafe impl Send for SurfaceHandles {}

pub enum TileOp {
  Set {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    bgra: Vec<u8>
  },
  /// (column, row) tiles; empty = all.
  Drop(Vec<(u8, u8)>)
}

/// What the render thread draws next. Producers fill it and notify.
/// An overlay layer's pixels (premultiplied RGBA) and where they go.
pub struct LayerImage {
  pub w: u32,
  pub h: u32,
  pub rgba: Vec<u8>,
  pub x: i32,
  pub y: i32
}

#[derive(Default)]
pub struct Pending {
  pub picture: Option<(Picture, u64, u64)>,
  /// Pictures replaced before they were drawn.
  pub skipped: u32,
  pub tiles: Vec<TileOp>,
  /// Stream size changed: reset the tile layer.
  pub stream_size: Option<(u32, u32)>,
  /// Surface size in pixels (from the window thread).
  pub size: Option<(u32, u32)>,
  pub redraw: bool,
  pub smooth: Option<bool>,
  /// Present immediately (tearing allowed): full screen.
  pub tearing: Option<bool>,
  /// Overlay layers to show (an image at a position in pixels) or hide.
  pub layers: Vec<(usize, Option<LayerImage>)>,
  pub stop: bool
}

#[derive(Default)]
pub struct Shared {
  pub pending: Mutex<Pending>,
  pub wake: Condvar,
  /// Capture → presented (µs) of recent frames; drained by the stats.
  pub latencies: Mutex<Vec<u64>>,
  /// (capture → on screen, decoded → on screen) of recent frames, from the
  /// compositor's presentation feedback; drained by the stats.
  pub shown: Mutex<Vec<(u64, u64)>>,
  /// The display's last refresh that showed a frame (local clock) and its
  /// period, from presentation feedback: for frame timing.
  pub vsync: Mutex<Option<(u64, u32)>>,
  /// Capture → decoded of recent frames (µs), for frame timing.
  pub ready: Mutex<Vec<u64>>,
  pub failed: AtomicBool,
  /// The renderer's device, for the decoder: `None` until the renderer has
  /// started, then `Some(None)` if it isn't shared.
  device: Mutex<Option<Option<Arc<HwDevice>>>>,
  device_set: Condvar
}

impl Shared {
  fn publish_device(&self, d: Option<Arc<HwDevice>>) {
    *self.device.lock().unwrap() = Some(d);
    self.device_set.notify_all();
  }

  /// The renderer's Vulkan device if it shares one, waiting up to `timeout`
  /// for the renderer to start.
  pub fn device(&self, timeout: Duration) -> Option<Arc<HwDevice>> {
    let g = self.device.lock().unwrap();
    let (g, _) = self
      .device_set
      .wait_timeout_while(g, timeout, |d| d.is_none())
      .unwrap();
    g.clone().flatten()
  }

  pub fn update(&self, f: impl FnOnce(&mut Pending)) {
    f(&mut self.pending.lock().unwrap());
    self.wake.notify_one();
  }
}

/// Run the render loop until `stop`. `size`: the surface's first size.
/// Called just before a new picture is presented, with its capture and
/// decode times: the window asks the compositor when it reaches the screen.
pub type OnPresent = Box<dyn Fn(u64, u64) + Send>;

pub fn run(
  shared: Arc<Shared>, handles: SurfaceHandles, size: (u32, u32), smooth: bool,
  on_present: Option<OnPresent>
) {
  let mut r = match Renderer::new(handles, size, smooth) {
    Ok(r) => r,
    Err(e) => {
      log::error!("Vulkan: {e:#}");
      shared.publish_device(None);
      shared.failed.store(true, Ordering::Relaxed);
      return;
    }
  };
  shared.publish_device(r.gpu.hw.clone());
  r.on_present = on_present;
  // Logged once: with the app's "connecting to" line, how long a
  // connection takes to show something.
  let mut first_shown = false;
  loop {
    let (picture, tiles, reset, resize, smooth, tearing, layers) = {
      let mut p = shared.pending.lock().unwrap();
      while !(p.stop ||
        p.picture.is_some() ||
        !p.tiles.is_empty() ||
        p.size.is_some() ||
        p.redraw ||
        p.smooth.is_some() ||
        p.tearing.is_some() ||
        !p.layers.is_empty() ||
        p.stream_size.is_some())
      {
        p = shared
          .wake
          .wait_timeout(p, Duration::from_millis(500))
          .unwrap()
          .0;
      }
      if p.stop {
        break;
      }
      p.redraw = false;
      (
        p.picture.take(),
        std::mem::take(&mut p.tiles),
        p.stream_size.take(),
        p.size.take(),
        p.smooth.take(),
        p.tearing.take(),
        std::mem::take(&mut p.layers)
      )
    };
    for (i, image) in layers {
      r.set_layer(i, image);
    }
    if let Some(t) = tearing &&
      t != r.tearing
    {
      r.tearing = t;
      r.dirty = true;
    }
    if let Some(s) = smooth &&
      s != r.smooth
    {
      r.smooth = s;
      r.dirty = true;
    }
    if let Some(s) = resize &&
      s != r.size
    {
      r.size = s;
      r.dirty = true;
    }
    let capture = picture.as_ref().map(|p| p.1).unwrap_or(0);
    r.next_present = picture.as_ref().map(|p| (p.1, p.2));
    match r.draw(picture.map(|p| p.0), tiles, reset) {
      Ok(true) if !first_shown => {
        first_shown = true;
        log::info!("first picture presented");
      }
      Ok(true) if capture > 0 => {
        let now = now_us();
        if now > capture {
          let mut l = shared.latencies.lock().unwrap();
          l.push(now - capture);
          if l.len() > 1000 {
            l.drain(..500);
          }
        }
      }
      Ok(_) => {}
      Err(e) => {
        log::error!("render: {e:#}");
        shared.failed.store(true, Ordering::Relaxed);
        break;
      }
    }
  }
  r.destroy();
}

struct Image {
  image: vk::Image,
  memory: vk::DeviceMemory,
  view: vk::ImageView,
  width: u32,
  height: u32,
  /// Bytes per texel.
  bpp: u32
}

struct Swapchain {
  handle: vk::SwapchainKHR,
  views: Vec<vk::ImageView>,
  framebuffers: Vec<vk::Framebuffer>,
  /// Signalled when rendering to image i finishes (waited by present).
  done: Vec<vk::Semaphore>,
  images: Vec<vk::Image>,
  extent: vk::Extent2D,
  /// Images can be copied from (for `CONTINUUM_DEBUG_CAPTURE`).
  readable: bool
}

struct Renderer {
  gpu: Gpu,
  device: ash::Device,
  swapchain_fn: ash::khr::swapchain::Device,
  mem: vk::PhysicalDeviceMemoryProperties,
  format: vk::SurfaceFormatKHR,
  render_pass: vk::RenderPass,
  set_layout: vk::DescriptorSetLayout,
  layout: vk::PipelineLayout,
  pipeline: vk::Pipeline,
  sampler: vk::Sampler,
  pool: vk::DescriptorPool,
  set: vk::DescriptorSet,
  cmd_pool: vk::CommandPool,
  cmd: vk::CommandBuffer,
  fence: vk::Fence,
  acquired: vk::Semaphore,
  swapchain: Option<Swapchain>,
  /// Video planes for the current layout and size.
  planes: Vec<Image>,
  plane_layout: Option<(Layout, u32, u32)>,
  /// The picture being shown, when it's sampled in FFmpeg's images.
  gpu_frame: Option<Picture>,
  /// Views of FFmpeg's images, by (image, aspect), for its frame pool
  /// `views_key`.
  views: HashMap<(vk::Image, vk::ImageAspectFlags), vk::ImageView>,
  views_key: usize,
  /// What's on screen: layout and size.
  shown: Option<(Layout, u32, u32)>,
  /// The part of the planes' images the picture covers (FFmpeg's images
  /// can be larger: H.264 1080p decodes into 1088 rows).
  crop: [f32; 2],
  /// Lossless tiles (BGRA, alpha 1 where set) at the stream's size.
  tiles: Option<Image>,
  tiles_used: bool,
  /// 1×1 placeholder for unused bindings.
  blank: Image,
  staging: vk::Buffer,
  staging_mem: vk::DeviceMemory,
  staging_ptr: *mut u8,
  staging_size: usize,
  /// Colour conversion for the current picture.
  params: [f32; 12],
  size: (u32, u32),
  smooth: bool,
  /// IMMEDIATE first (full screen, tearing allowed).
  tearing: bool,
  dirty: bool,
  overlay: overlay::Pipeline,
  layers: Vec<Layer>,
  /// Presentation feedback request (see [`OnPresent`]), and the (capture,
  /// decoded) times of the picture about to be presented.
  on_present: Option<OnPresent>,
  next_present: Option<(u64, u64)>,
  /// `CONTINUUM_DEBUG_CAPTURE=<file.ppm>`: save the presented image once
  /// this many pictures have been shown.
  capture: Option<(std::path::PathBuf, u32)>
}

// SAFETY: used only on the render thread after creation.
unsafe impl Send for Renderer {}

pub fn spirv(bytes: &[u8]) -> Vec<u32> {
  bytes
    .as_chunks::<4>()
    .0
    .iter()
    .map(|c| u32::from_le_bytes(*c))
    .collect()
}

impl Renderer {
  fn new(handles: SurfaceHandles, size: (u32, u32), smooth: bool) -> Result<Self> {
    // SAFETY: Vulkan calls with valid create infos; objects are destroyed in
    // `destroy`.
    unsafe {
      let gpu = Gpu::open(handles)?;
      let device = gpu.device.clone();
      let family = gpu.family;
      let swapchain_fn = ash::khr::swapchain::Device::new(&gpu.instance, &device);
      let mem = gpu.instance.get_physical_device_memory_properties(gpu.pdev);

      let formats = gpu
        .surface_fn
        .get_physical_device_surface_formats(gpu.pdev, gpu.surface)?;
      let format = formats
        .iter()
        .find(|f| {
          matches!(
            f.format,
            vk::Format::B8G8R8A8_UNORM | vk::Format::R8G8B8A8_UNORM
          )
        })
        .or(formats.first())
        .copied()
        .ok_or_else(|| anyhow!("the surface has no formats"))?;

      let attachment = [vk::AttachmentDescription::default()
        .format(format.format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::PRESENT_SRC_KHR)];
      let color_ref = [vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
      let subpass = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_ref)];
      let dependency = [vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL)
        .dst_subpass(0)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)];
      let render_pass = device.create_render_pass(
        &vk::RenderPassCreateInfo::default()
          .attachments(&attachment)
          .subpasses(&subpass)
          .dependencies(&dependency),
        None
      )?;

      let bindings: Vec<_> = (0..4)
        .map(|i| {
          vk::DescriptorSetLayoutBinding::default()
            .binding(i)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)
        })
        .collect();
      let set_layout = device.create_descriptor_set_layout(
        &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
        None
      )?;
      let push = [vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)
        .offset(0)
        .size(64)];
      let set_layouts = [set_layout];
      let layout = device.create_pipeline_layout(
        &vk::PipelineLayoutCreateInfo::default()
          .set_layouts(&set_layouts)
          .push_constant_ranges(&push),
        None
      )?;

      let vs_code = spirv(include_bytes!(concat!(env!("OUT_DIR"), "/video.vert.spv")));
      let fs_code = spirv(include_bytes!(concat!(env!("OUT_DIR"), "/video.frag.spv")));
      let vs =
        device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&vs_code), None)?;
      let fs =
        device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&fs_code), None)?;
      let stages = [
        vk::PipelineShaderStageCreateInfo::default()
          .stage(vk::ShaderStageFlags::VERTEX)
          .module(vs)
          .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
          .stage(vk::ShaderStageFlags::FRAGMENT)
          .module(fs)
          .name(c"main")
      ];
      let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
      let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
      let viewport = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
      let raster = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .line_width(1.0);
      let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
      let blend_attachment = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
      let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachment);
      let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
      let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
      let info = [vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&assembly)
        .viewport_state(&viewport)
        .rasterization_state(&raster)
        .multisample_state(&multisample)
        .color_blend_state(&blend)
        .dynamic_state(&dynamic)
        .layout(layout)
        .render_pass(render_pass)
        .subpass(0)];
      let pipeline = device
        .create_graphics_pipelines(vk::PipelineCache::null(), &info, None)
        .map_err(|(_, e)| e)?[0];
      device.destroy_shader_module(vs, None);
      device.destroy_shader_module(fs, None);

      let sampler = device.create_sampler(
        &vk::SamplerCreateInfo::default()
          .mag_filter(vk::Filter::LINEAR)
          .min_filter(vk::Filter::LINEAR)
          .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
          .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
          .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
        None
      )?;
      let sizes = [vk::DescriptorPoolSize::default()
        .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(4)];
      let pool = device.create_descriptor_pool(
        &vk::DescriptorPoolCreateInfo::default()
          .max_sets(1)
          .pool_sizes(&sizes),
        None
      )?;
      let set = device.allocate_descriptor_sets(
        &vk::DescriptorSetAllocateInfo::default()
          .descriptor_pool(pool)
          .set_layouts(&set_layouts)
      )?[0];

      let cmd_pool = device.create_command_pool(
        &vk::CommandPoolCreateInfo::default()
          .queue_family_index(family)
          .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
        None
      )?;
      let cmd = device.allocate_command_buffers(
        &vk::CommandBufferAllocateInfo::default()
          .command_pool(cmd_pool)
          .level(vk::CommandBufferLevel::PRIMARY)
          .command_buffer_count(1)
      )?[0];
      let fence = device.create_fence(
        &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
        None
      )?;
      let acquired = device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;

      let device_for_overlay = device.clone();
      let mut r = Self {
        gpu,
        device,
        swapchain_fn,
        mem,
        format,
        render_pass,
        set_layout,
        layout,
        pipeline,
        sampler,
        pool,
        set,
        cmd_pool,
        cmd,
        fence,
        acquired,
        swapchain: None,
        planes: Vec::new(),
        plane_layout: None,
        gpu_frame: None,
        views: HashMap::new(),
        views_key: 0,
        shown: None,
        crop: [1.0, 1.0],
        tiles: None,
        tiles_used: false,
        blank: Image {
          image: vk::Image::null(),
          memory: vk::DeviceMemory::null(),
          view: vk::ImageView::null(),
          width: 0,
          height: 0,
          bpp: 0
        },
        staging: vk::Buffer::null(),
        staging_mem: vk::DeviceMemory::null(),
        staging_ptr: std::ptr::null_mut(),
        staging_size: 0,
        params: [0.0; 12],
        size,
        smooth,
        tearing: false,
        dirty: true,
        overlay: overlay::Pipeline::new(&device_for_overlay, render_pass)?,
        layers: (0..overlay::LAYERS).map(|_| Layer::default()).collect(),
        on_present: None,
        next_present: None,
        capture: std::env::var_os("CONTINUUM_DEBUG_CAPTURE").map(|p| {
          let after = std::env::var("CONTINUUM_DEBUG_CAPTURE_AFTER")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(240);
          (p.into(), after)
        })
      };
      r.blank = r.create_image(1, 1, vk::Format::R8G8B8A8_UNORM, 4)?;
      r.ensure_staging(1 << 20)?;
      // The blank image starts cleared (transparent black), in shader layout.
      r.one_shot(|r, cmd| {
        r.transition(
          cmd,
          r.blank.image,
          vk::ImageLayout::UNDEFINED,
          vk::ImageLayout::TRANSFER_DST_OPTIMAL
        );
        r.device.cmd_clear_color_image(
          cmd,
          r.blank.image,
          vk::ImageLayout::TRANSFER_DST_OPTIMAL,
          &vk::ClearColorValue::default(),
          &[full_range()]
        );
        r.transition(
          cmd,
          r.blank.image,
          vk::ImageLayout::TRANSFER_DST_OPTIMAL,
          vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
        );
      })?;
      r.write_descriptors();
      Ok(r)
    }
  }

  fn memory_type(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> Result<u32> {
    (0..self.mem.memory_type_count)
      .find(|&i| {
        bits & (1 << i) != 0 &&
          self.mem.memory_types[i as usize]
            .property_flags
            .contains(flags)
      })
      .ok_or_else(|| anyhow!("no suitable GPU memory"))
  }

  fn create_image(&self, width: u32, height: u32, format: vk::Format, bpp: u32) -> Result<Image> {
    unsafe {
      let image = self.device.create_image(
        &vk::ImageCreateInfo::default()
          .image_type(vk::ImageType::TYPE_2D)
          .format(format)
          .extent(vk::Extent3D { width, height, depth: 1 })
          .mip_levels(1)
          .array_layers(1)
          .samples(vk::SampleCountFlags::TYPE_1)
          .tiling(vk::ImageTiling::OPTIMAL)
          .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
          .initial_layout(vk::ImageLayout::UNDEFINED),
        None
      )?;
      let req = self.device.get_image_memory_requirements(image);
      let memory = self.device.allocate_memory(
        &vk::MemoryAllocateInfo::default()
          .allocation_size(req.size)
          .memory_type_index(
            self.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?
          ),
        None
      )?;
      self.device.bind_image_memory(image, memory, 0)?;
      let view = self.device.create_image_view(
        &vk::ImageViewCreateInfo::default()
          .image(image)
          .view_type(vk::ImageViewType::TYPE_2D)
          .format(format)
          .subresource_range(full_range()),
        None
      )?;
      Ok(Image { image, memory, view, width, height, bpp })
    }
  }

  fn destroy_image(&self, img: &Image) {
    unsafe {
      self.device.destroy_image_view(img.view, None);
      self.device.destroy_image(img.image, None);
      self.device.free_memory(img.memory, None);
    }
  }

  fn ensure_staging(&mut self, size: usize) -> Result<()> {
    if size <= self.staging_size {
      return Ok(());
    }
    let size = size.next_power_of_two();
    unsafe {
      if self.staging != vk::Buffer::null() {
        self.device.destroy_buffer(self.staging, None);
        self.device.free_memory(self.staging_mem, None);
      }
      let buffer = self.device.create_buffer(
        &vk::BufferCreateInfo::default()
          .size(size as u64)
          .usage(vk::BufferUsageFlags::TRANSFER_SRC),
        None
      )?;
      let req = self.device.get_buffer_memory_requirements(buffer);
      let memory = self.device.allocate_memory(
        &vk::MemoryAllocateInfo::default()
          .allocation_size(req.size)
          .memory_type_index(self.memory_type(
            req.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT
          )?),
        None
      )?;
      self.device.bind_buffer_memory(buffer, memory, 0)?;
      let ptr = self
        .device
        .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())?;
      self.staging = buffer;
      self.staging_mem = memory;
      self.staging_ptr = ptr.cast();
      self.staging_size = size;
    }
    Ok(())
  }

  fn transition(
    &self, cmd: vk::CommandBuffer, image: vk::Image, from: vk::ImageLayout, to: vk::ImageLayout
  ) {
    let (src_access, src_stage) = match from {
      vk::ImageLayout::TRANSFER_DST_OPTIMAL => (
        vk::AccessFlags::TRANSFER_WRITE,
        vk::PipelineStageFlags::TRANSFER
      ),
      vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL => (
        vk::AccessFlags::SHADER_READ,
        vk::PipelineStageFlags::FRAGMENT_SHADER
      ),
      _ => (
        vk::AccessFlags::empty(),
        vk::PipelineStageFlags::TOP_OF_PIPE
      )
    };
    let (dst_access, dst_stage) = match to {
      vk::ImageLayout::TRANSFER_DST_OPTIMAL => (
        vk::AccessFlags::TRANSFER_WRITE,
        vk::PipelineStageFlags::TRANSFER
      ),
      _ => (
        vk::AccessFlags::SHADER_READ,
        vk::PipelineStageFlags::FRAGMENT_SHADER
      )
    };
    let barrier = [vk::ImageMemoryBarrier::default()
      .src_access_mask(src_access)
      .dst_access_mask(dst_access)
      .old_layout(from)
      .new_layout(to)
      .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
      .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
      .image(image)
      .subresource_range(full_range())];
    unsafe {
      self.device.cmd_pipeline_barrier(
        cmd,
        src_stage,
        dst_stage,
        vk::DependencyFlags::empty(),
        &[],
        &[],
        &barrier
      );
    }
  }

  /// Record and run commands now, waiting for them.
  fn one_shot(&mut self, f: impl FnOnce(&Self, vk::CommandBuffer)) -> Result<()> {
    unsafe {
      self.device.wait_for_fences(&[self.fence], true, u64::MAX)?;
      self
        .device
        .reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())?;
      self.device.begin_command_buffer(
        self.cmd,
        &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)
      )?;
      f(self, self.cmd);
      self.device.end_command_buffer(self.cmd)?;
      self.device.reset_fences(&[self.fence])?;
      let cmds = [self.cmd];
      {
        let _q = self.gpu.lock();
        self.device.queue_submit(
          self.gpu.queue,
          &[vk::SubmitInfo::default().command_buffers(&cmds)],
          self.fence
        )?;
      }
      self.device.wait_for_fences(&[self.fence], true, u64::MAX)?;
    }
    Ok(())
  }

  /// Bind the uploaded planes (and tiles).
  fn write_descriptors(&self) {
    let views: Vec<vk::ImageView> = self.planes.iter().map(|p| p.view).collect();
    self.write_views(&views);
  }

  /// Bind up to three plane views (blank for the rest) and the tiles.
  fn write_views(&self, planes: &[vk::ImageView]) {
    let views: Vec<vk::ImageView> = (0..3)
      .map(|i| planes.get(i).copied().unwrap_or(self.blank.view))
      .chain([self.tiles.as_ref().map_or(self.blank.view, |t| t.view)])
      .collect();
    let infos: Vec<[vk::DescriptorImageInfo; 1]> = views
      .iter()
      .map(|&v| {
        [vk::DescriptorImageInfo::default()
          .sampler(self.sampler)
          .image_view(v)
          .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)]
      })
      .collect();
    let writes: Vec<_> = infos
      .iter()
      .enumerate()
      .map(|(i, info)| {
        vk::WriteDescriptorSet::default()
          .dst_set(self.set)
          .dst_binding(i as u32)
          .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
          .image_info(info)
      })
      .collect();
    unsafe { self.device.update_descriptor_sets(&writes, &[]) };
  }

  /// Wait for everything on our queue. Not `vkDeviceWaitIdle`: FFmpeg
  /// submits to the shared device from other threads.
  fn idle(&self) -> Result<()> {
    let _q = self.gpu.lock();
    unsafe { self.device.queue_wait_idle(self.gpu.queue)? };
    Ok(())
  }

  fn present_mode(&self) -> vk::PresentModeKHR {
    let modes = unsafe {
      self
        .gpu
        .surface_fn
        .get_physical_device_surface_present_modes(self.gpu.pdev, self.gpu.surface)
        .unwrap_or_default()
    };
    let want: &[vk::PresentModeKHR] = if self.smooth {
      &[vk::PresentModeKHR::FIFO]
    } else if self.tearing {
      &[
        vk::PresentModeKHR::IMMEDIATE,
        vk::PresentModeKHR::MAILBOX,
        vk::PresentModeKHR::FIFO
      ]
    } else {
      &[
        vk::PresentModeKHR::MAILBOX,
        vk::PresentModeKHR::IMMEDIATE,
        vk::PresentModeKHR::FIFO
      ]
    };
    want
      .iter()
      .copied()
      .find(|m| modes.contains(m))
      .unwrap_or(vk::PresentModeKHR::FIFO)
  }

  fn recreate_swapchain(&mut self) -> Result<()> {
    unsafe {
      self.idle()?;
      let caps = self
        .gpu
        .surface_fn
        .get_physical_device_surface_capabilities(self.gpu.pdev, self.gpu.surface)?;
      let extent = if caps.current_extent.width != u32::MAX {
        caps.current_extent
      } else {
        vk::Extent2D {
          width: self.size.0.clamp(
            caps.min_image_extent.width.max(1),
            caps.max_image_extent.width.max(1)
          ),
          height: self.size.1.clamp(
            caps.min_image_extent.height.max(1),
            caps.max_image_extent.height.max(1)
          )
        }
      };
      let mut count = caps.min_image_count.max(2) + 1;
      if caps.max_image_count > 0 {
        count = count.min(caps.max_image_count);
      }
      let mode = self.present_mode();
      let readable = self.capture.is_some() &&
        caps
          .supported_usage_flags
          .contains(vk::ImageUsageFlags::TRANSFER_SRC);
      let usage = if readable {
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC
      } else {
        vk::ImageUsageFlags::COLOR_ATTACHMENT
      };
      let old = self.swapchain.take();
      let handle = self.swapchain_fn.create_swapchain(
        &vk::SwapchainCreateInfoKHR::default()
          .surface(self.gpu.surface)
          .min_image_count(count)
          .image_format(self.format.format)
          .image_color_space(self.format.color_space)
          .image_extent(extent)
          .image_array_layers(1)
          .image_usage(usage)
          .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
          .pre_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
          .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
          .present_mode(mode)
          .clipped(true)
          .old_swapchain(old.as_ref().map_or(vk::SwapchainKHR::null(), |s| s.handle)),
        None
      )?;
      if let Some(old) = old {
        self.destroy_swapchain(old);
      }
      let images = self.swapchain_fn.get_swapchain_images(handle)?;
      let mut views = Vec::new();
      let mut framebuffers = Vec::new();
      let mut done = Vec::new();
      for &image in &images {
        let view = self.device.create_image_view(
          &vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(self.format.format)
            .subresource_range(full_range()),
          None
        )?;
        let attachments = [view];
        framebuffers.push(
          self.device.create_framebuffer(
            &vk::FramebufferCreateInfo::default()
              .render_pass(self.render_pass)
              .attachments(&attachments)
              .width(extent.width)
              .height(extent.height)
              .layers(1),
            None
          )?
        );
        views.push(view);
        done.push(
          self
            .device
            .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?
        );
      }
      log::info!(
        "swapchain {}x{} {:?}, {} images",
        extent.width,
        extent.height,
        mode,
        images.len()
      );
      self.swapchain = Some(Swapchain {
        handle,
        views,
        framebuffers,
        done,
        images,
        extent,
        readable
      });
      self.dirty = false;
    }
    Ok(())
  }

  fn destroy_swapchain(&self, s: Swapchain) {
    unsafe {
      for fb in s.framebuffers {
        self.device.destroy_framebuffer(fb, None);
      }
      for v in s.views {
        self.device.destroy_image_view(v, None);
      }
      for sem in s.done {
        self.device.destroy_semaphore(sem, None);
      }
      self.swapchain_fn.destroy_swapchain(s.handle, None);
    }
  }

  /// Plane images for this layout and size.
  fn ensure_planes(&mut self, layout: Layout, w: u32, h: u32) -> Result<()> {
    if self.plane_layout == Some((layout, w, h)) {
      return Ok(());
    }
    for p in std::mem::take(&mut self.planes) {
      self.destroy_image(&p);
    }
    let (cw, ch) = match layout {
      Layout::I444 => (w, h),
      _ => (w.div_ceil(2), h.div_ceil(2))
    };
    self
      .planes
      .push(self.create_image(w, h, vk::Format::R8_UNORM, 1)?);
    if layout == Layout::Nv12 {
      self
        .planes
        .push(self.create_image(cw, ch, vk::Format::R8G8_UNORM, 2)?);
    } else {
      self
        .planes
        .push(self.create_image(cw, ch, vk::Format::R8_UNORM, 1)?);
      self
        .planes
        .push(self.create_image(cw, ch, vk::Format::R8_UNORM, 1)?);
    }
    log::info!("video {w}x{h} {layout:?}");
    self.plane_layout = Some((layout, w, h));
    self.write_descriptors();
    Ok(())
  }

  fn reset_tiles(&mut self, size: (u32, u32)) -> Result<()> {
    if let Some(t) = self.tiles.take() {
      self.destroy_image(&t);
    }
    self.tiles_used = false;
    if size.0 > 0 && size.1 > 0 {
      self.tiles = Some(self.create_image(size.0, size.1, vk::Format::B8G8R8A8_UNORM, 4)?);
      let image = self.tiles.as_ref().unwrap().image;
      self.one_shot(|r, cmd| {
        r.transition(
          cmd,
          image,
          vk::ImageLayout::UNDEFINED,
          vk::ImageLayout::TRANSFER_DST_OPTIMAL
        );
        unsafe {
          r.device.cmd_clear_color_image(
            cmd,
            image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &vk::ClearColorValue::default(),
            &[full_range()]
          )
        };
        r.transition(
          cmd,
          image,
          vk::ImageLayout::TRANSFER_DST_OPTIMAL,
          vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
        );
      })?;
    }
    self.write_descriptors();
    Ok(())
  }

  /// Draw (with a new picture and tile changes, if any) and present. True
  /// when a new picture was presented.
  fn draw(
    &mut self, picture: Option<Picture>, tiles: Vec<TileOp>, reset: Option<(u32, u32)>
  ) -> Result<bool> {
    unsafe {
      self.device.wait_for_fences(&[self.fence], true, u64::MAX)?;
    }
    if let Some(size) = reset {
      self.reset_tiles(size)?;
    }
    for i in 0..self.layers.len() {
      if let Some((w, h, px)) = self.layers[i].pending.take() {
        self.upload_layer(i, w, h, &px)?;
      }
    }
    if self.dirty || self.swapchain.is_none() {
      self.recreate_swapchain()?;
    }

    // A frame in FFmpeg's Vulkan images is sampled where it is, if its
    // planes can be viewed; otherwise it's downloaded and uploaded.
    let mut picture = picture;
    let mut gpu_picture = None;
    if let Some(p) = &picture &&
      p.vulkan().is_some()
    {
      if self.can_sample(p) {
        gpu_picture = picture.take();
      } else {
        picture = match p.download() {
          Ok(d) => Some(d),
          Err(e) => {
            log::warn!("{e:#}");
            None
          }
        };
      }
    }
    let new_picture = picture.is_some() || gpu_picture.is_some();

    // Stage an uploaded picture's planes and the tiles.
    let mut copies: Vec<(usize, vk::BufferImageCopy)> = Vec::new();
    let mut tile_clears: Vec<vk::BufferImageCopy> = Vec::new();
    let mut clear_all_tiles = false;
    let mut offset = 0usize;
    if let Some(pic) = &picture {
      match pic.layout() {
        Some(layout) => {
          if self.gpu_frame.is_some() {
            // Back from sampling FFmpeg's images.
            self.replace_gpu_frame(None);
            self.write_descriptors();
          }
          self.ensure_planes(layout, pic.width(), pic.height())?;
          self.params = color_params(pic.full_range(), pic.bt601());
          let mut need = 0;
          let rows: Vec<u32> = self.planes.iter().map(|p| p.height).collect();
          for (i, r) in rows.iter().enumerate() {
            need += pic.plane(i, *r).0.len() + 256;
          }
          // Room for the tiles too, so staging them can't reallocate the
          // buffer under the planes.
          self.ensure_staging(need + tile_bytes(&tiles) + 512)?;
          for (i, p) in self.planes.iter().enumerate() {
            let (bytes, stride) = pic.plane(i, p.height);
            // SAFETY: staging is at least `need` bytes.
            unsafe {
              std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.staging_ptr.add(offset),
                bytes.len()
              )
            };
            copies.push((
              i,
              vk::BufferImageCopy::default()
                .buffer_offset(offset as u64)
                .buffer_row_length(stride as u32 / p.bpp)
                .image_subresource(layers())
                .image_extent(vk::Extent3D { width: p.width, height: p.height, depth: 1 })
            ));
            offset = (offset + bytes.len()).next_multiple_of(256);
          }
          self.shown = Some((layout, pic.width(), pic.height()));
          self.crop = [1.0, 1.0];
        }
        None => log::warn!("can't show {} pictures", pic.format_name())
      }
    }
    drop(picture);
    if let Some(pic) = gpu_picture {
      self.params = color_params(pic.full_range(), pic.bt601());
      self.shown = pic.layout().map(|l| (l, pic.width(), pic.height()));
      // A pool's images have its (coded) size; mapped ones the picture's.
      self.crop = match pic.vulkan() {
        Some(f) if !f.per_frame => {
          let (w, h) = f.size();
          [
            pic.width() as f32 / w.max(1) as f32,
            pic.height() as f32 / h.max(1) as f32
          ]
        }
        _ => [1.0, 1.0]
      };
      // The one shown before is done with (the fence was waited for).
      self.replace_gpu_frame(Some(pic));
    }
    self.stage_tiles(tiles, offset, &mut tile_clears, &mut clear_all_tiles)?;

    // Sampling FFmpeg's images: bind their views, and (under the frame's
    // lock, from recording to submission) transition them and chain onto
    // their timeline semaphores.
    let frame = self.gpu_frame.as_ref().and_then(|p| p.vulkan());
    if let Some(f) = &frame {
      let layout = self.shown.map_or(Layout::Nv12, |s| s.0);
      let views = self.frame_views(f, layout)?;
      self.write_views(&views);
    }

    let Some(sc) = &self.swapchain else {
      return Ok(false);
    };
    let index = unsafe {
      match self.swapchain_fn.acquire_next_image(
        sc.handle,
        u64::MAX,
        self.acquired,
        vk::Fence::null()
      ) {
        Ok((i, _)) => i,
        Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
          self.dirty = true;
          return Ok(false);
        }
        Err(e) => bail!("acquiring a swapchain image: {e}")
      }
    };
    let extent = sc.extent;
    let framebuffer = sc.framebuffers[index as usize];
    let done = sc.done[index as usize];
    let cmd = self.cmd;
    let frame_lock = frame.as_ref().map(FrameLock::new);
    // (image, semaphore, value it's ready at) of the frame's images.
    let frame_images: Vec<(vk::Image, vk::Semaphore, u64)> = frame
      .as_ref()
      .map(|f| {
        f.images()
          .into_iter()
          .enumerate()
          .map(|(i, img)| unsafe {
            (
              img,
              vk::Semaphore::from_raw((*f.frame).sem[i]),
              (*f.frame).sem_value[i]
            )
          })
          .collect()
      })
      .unwrap_or_default();
    let readback = unsafe {
      self
        .device
        .reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
      self.device.begin_command_buffer(
        cmd,
        &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)
      )?;
      if let Some(f) = &frame {
        let barriers: Vec<_> = frame_images
          .iter()
          .enumerate()
          .map(|(i, (img, ..))| {
            vk::ImageMemoryBarrier::default()
              .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
              .dst_access_mask(vk::AccessFlags::SHADER_READ)
              .old_layout(vk::ImageLayout::from_raw((*f.frame).layout[i]))
              .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
              .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
              .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
              .image(*img)
              .subresource_range(full_range())
          })
          .collect();
        self.device.cmd_pipeline_barrier(
          cmd,
          vk::PipelineStageFlags::ALL_COMMANDS,
          vk::PipelineStageFlags::FRAGMENT_SHADER,
          vk::DependencyFlags::empty(),
          &[],
          &[],
          &barriers
        );
      }
      for (i, copy) in &copies {
        let img = self.planes[*i].image;
        self.transition(
          cmd,
          img,
          vk::ImageLayout::UNDEFINED,
          vk::ImageLayout::TRANSFER_DST_OPTIMAL
        );
        self.device.cmd_copy_buffer_to_image(
          cmd,
          self.staging,
          img,
          vk::ImageLayout::TRANSFER_DST_OPTIMAL,
          std::slice::from_ref(copy)
        );
        self.transition(
          cmd,
          img,
          vk::ImageLayout::TRANSFER_DST_OPTIMAL,
          vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
        );
      }
      if let Some(t) = &self.tiles &&
        (clear_all_tiles || !tile_clears.is_empty())
      {
        self.transition(
          cmd,
          t.image,
          vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
          vk::ImageLayout::TRANSFER_DST_OPTIMAL
        );
        if clear_all_tiles {
          self.device.cmd_clear_color_image(
            cmd,
            t.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &vk::ClearColorValue::default(),
            &[full_range()]
          );
        }
        if !tile_clears.is_empty() {
          self.device.cmd_copy_buffer_to_image(
            cmd,
            self.staging,
            t.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &tile_clears
          );
        }
        self.transition(
          cmd,
          t.image,
          vk::ImageLayout::TRANSFER_DST_OPTIMAL,
          vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
        );
      }
      let clear = [vk::ClearValue {
        color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] }
      }];
      self.device.cmd_begin_render_pass(
        cmd,
        &vk::RenderPassBeginInfo::default()
          .render_pass(self.render_pass)
          .framebuffer(framebuffer)
          .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent })
          .clear_values(&clear),
        vk::SubpassContents::INLINE
      );
      if let Some((layout, vw, vh)) = self.shown {
        let fit = fit_rect((vw, vh), (extent.width, extent.height));
        self.device.cmd_set_viewport(
          cmd,
          0,
          &[vk::Viewport {
            x: fit.0,
            y: fit.1,
            width: fit.2,
            height: fit.3,
            min_depth: 0.0,
            max_depth: 1.0
          }]
        );
        self.device.cmd_set_scissor(
          cmd,
          0,
          &[vk::Rect2D { offset: vk::Offset2D::default(), extent }]
        );
        self
          .device
          .cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
        self.device.cmd_bind_descriptor_sets(
          cmd,
          vk::PipelineBindPoint::GRAPHICS,
          self.layout,
          0,
          &[self.set],
          &[]
        );
        let mut push = [0u8; 64];
        for (i, v) in self.params.iter().enumerate() {
          push[i * 4..i * 4 + 4].copy_from_slice(&v.to_ne_bytes());
        }
        let interleaved = (layout == Layout::Nv12) as i32;
        let use_tiles = (self.tiles_used && self.tiles.is_some()) as i32;
        push[48..52].copy_from_slice(&interleaved.to_ne_bytes());
        push[52..56].copy_from_slice(&use_tiles.to_ne_bytes());
        push[56..60].copy_from_slice(&self.crop[0].to_ne_bytes());
        push[60..64].copy_from_slice(&self.crop[1].to_ne_bytes());
        self
          .device
          .cmd_push_constants(cmd, self.layout, vk::ShaderStageFlags::FRAGMENT, 0, &push);
        self.device.cmd_draw(cmd, 3, 1, 0, 0);
      }
      for (i, layer) in self.layers.iter().enumerate() {
        let Some(img) = layer.image.as_ref().filter(|_| layer.visible) else {
          continue;
        };
        self.device.cmd_set_viewport(
          cmd,
          0,
          &[vk::Viewport {
            x: layer.x as f32,
            y: layer.y as f32,
            width: img.width as f32,
            height: img.height as f32,
            min_depth: 0.0,
            max_depth: 1.0
          }]
        );
        self.device.cmd_set_scissor(
          cmd,
          0,
          &[vk::Rect2D { offset: vk::Offset2D::default(), extent }]
        );
        self
          .device
          .cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.overlay.pipeline);
        self.device.cmd_bind_descriptor_sets(
          cmd,
          vk::PipelineBindPoint::GRAPHICS,
          self.overlay.layout,
          0,
          &[self.overlay.sets[i]],
          &[]
        );
        self.device.cmd_draw(cmd, 3, 1, 0, 0);
      }
      self.device.cmd_end_render_pass(cmd);
      let readback = match &mut self.capture {
        Some((_, n)) if new_picture && self.shown.is_some() => {
          *n = n.saturating_sub(1);
          *n == 0
        }
        _ => false
      };
      let readback = if readback && self.swapchain.as_ref().is_some_and(|s| s.readable) {
        let image = self.swapchain.as_ref().unwrap().images[index as usize];
        Some(self.record_readback(cmd, image, extent)?)
      } else {
        None
      };
      self.device.end_command_buffer(cmd)?;
      self.device.reset_fences(&[self.fence])?;

      // Wait for the swapchain image and the frame's images; signal the
      // present and the frame's next timeline values.
      let mut wait = vec![self.acquired];
      let mut wait_values = vec![0];
      let mut stages = vec![vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
      let mut signal = vec![done];
      let mut signal_values = vec![0];
      for &(_, sem, value) in &frame_images {
        wait.push(sem);
        wait_values.push(value);
        stages.push(vk::PipelineStageFlags::ALL_COMMANDS);
        signal.push(sem);
        signal_values.push(value + 1);
      }
      let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
        .wait_semaphore_values(&wait_values)
        .signal_semaphore_values(&signal_values);
      let cmds = [cmd];
      let mut submit = vk::SubmitInfo::default()
        .wait_semaphores(&wait)
        .wait_dst_stage_mask(&stages)
        .command_buffers(&cmds)
        .signal_semaphores(&signal);
      if !frame_images.is_empty() {
        submit = submit.push_next(&mut timeline);
      }
      let swapchains = [self.swapchain.as_ref().unwrap().handle];
      let indices = [index];
      let present_wait = [done];
      let _q = self.gpu.lock();
      self
        .device
        .queue_submit(self.gpu.queue, &[submit], self.fence)?;
      if let Some(f) = &frame {
        // What FFmpeg sees next: our layout and the value we signal.
        for i in 0..frame_images.len() {
          (*f.frame).layout[i] = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL.as_raw();
          (*f.frame).access[i] = vk::AccessFlags2::SHADER_SAMPLED_READ.as_raw();
          (*f.frame).sem_value[i] += 1;
        }
      }
      drop(frame_lock);
      // Ask the compositor when this picture reaches the screen; the
      // request goes out with the swapchain's commit.
      if new_picture &&
        let (Some(hook), Some((capture, decoded))) = (&self.on_present, self.next_present.take())
      {
        hook(capture, decoded);
      }
      match self.swapchain_fn.queue_present(
        self.gpu.queue,
        &vk::PresentInfoKHR::default()
          .wait_semaphores(&present_wait)
          .swapchains(&swapchains)
          .image_indices(&indices)
      ) {
        Ok(false) => {}
        Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => self.dirty = true,
        Err(e) => bail!("presenting: {e}")
      }
      readback
    };
    if let Some((buffer, memory)) = readback {
      self.save_capture(buffer, memory, extent)?;
    }
    Ok(new_picture)
  }

  /// Copy the swapchain image into a host-visible buffer (debug capture).
  fn record_readback(
    &self, cmd: vk::CommandBuffer, image: vk::Image, extent: vk::Extent2D
  ) -> Result<(vk::Buffer, vk::DeviceMemory)> {
    unsafe {
      let size = extent.width as u64 * extent.height as u64 * 4;
      let buffer = self.device.create_buffer(
        &vk::BufferCreateInfo::default()
          .size(size)
          .usage(vk::BufferUsageFlags::TRANSFER_DST),
        None
      )?;
      let req = self.device.get_buffer_memory_requirements(buffer);
      let memory = self.device.allocate_memory(
        &vk::MemoryAllocateInfo::default()
          .allocation_size(req.size)
          .memory_type_index(self.memory_type(
            req.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT
          )?),
        None
      )?;
      self.device.bind_buffer_memory(buffer, memory, 0)?;
      let barrier = |from, to, src, dst| {
        [vk::ImageMemoryBarrier::default()
          .src_access_mask(src)
          .dst_access_mask(dst)
          .old_layout(from)
          .new_layout(to)
          .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
          .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
          .image(image)
          .subresource_range(full_range())]
      };
      self.device.cmd_pipeline_barrier(
        cmd,
        vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
        vk::PipelineStageFlags::TRANSFER,
        vk::DependencyFlags::empty(),
        &[],
        &[],
        &barrier(
          vk::ImageLayout::PRESENT_SRC_KHR,
          vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
          vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
          vk::AccessFlags::TRANSFER_READ
        )
      );
      self.device.cmd_copy_image_to_buffer(
        cmd,
        image,
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
        buffer,
        &[vk::BufferImageCopy::default()
          .image_subresource(layers())
          .image_extent(vk::Extent3D {
            width: extent.width,
            height: extent.height,
            depth: 1
          })]
      );
      self.device.cmd_pipeline_barrier(
        cmd,
        vk::PipelineStageFlags::TRANSFER,
        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
        vk::DependencyFlags::empty(),
        &[],
        &[],
        &barrier(
          vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
          vk::ImageLayout::PRESENT_SRC_KHR,
          vk::AccessFlags::TRANSFER_READ,
          vk::AccessFlags::empty()
        )
      );
      Ok((buffer, memory))
    }
  }

  /// Write the read-back image as a PPM, then stop capturing.
  fn save_capture(
    &mut self, buffer: vk::Buffer, memory: vk::DeviceMemory, extent: vk::Extent2D
  ) -> Result<()> {
    let Some((path, _)) = self.capture.take() else {
      return Ok(());
    };
    unsafe {
      self.device.wait_for_fences(&[self.fence], true, u64::MAX)?;
      let len = extent.width as usize * extent.height as usize * 4;
      let ptr = self
        .device
        .map_memory(memory, 0, len as u64, vk::MemoryMapFlags::empty())?;
      let px = std::slice::from_raw_parts(ptr.cast::<u8>(), len);
      let bgra = self.format.format == vk::Format::B8G8R8A8_UNORM;
      let mut out = format!("P6\n{} {}\n255\n", extent.width, extent.height).into_bytes();
      for p in px.as_chunks::<4>().0 {
        if bgra {
          out.extend_from_slice(&[p[2], p[1], p[0]]);
        } else {
          out.extend_from_slice(&p[..3]);
        }
      }
      self.device.unmap_memory(memory);
      self.device.destroy_buffer(buffer, None);
      self.device.free_memory(memory, None);
      std::fs::write(&path, out)?;
    }
    log::info!("captured the stream window to {}", path.display());
    Ok(())
  }

  /// Show (with new pixels) or hide an overlay layer.
  fn set_layer(&mut self, i: usize, image: Option<LayerImage>) {
    let Some(layer) = self.layers.get_mut(i) else {
      return;
    };
    match image {
      Some(img) => {
        layer.pending = Some((img.w, img.h, img.rgba));
        layer.x = img.x;
        layer.y = img.y;
        layer.visible = true;
      }
      None => layer.visible = false
    }
  }

  fn upload_layer(&mut self, i: usize, w: u32, h: u32, px: &[u8]) -> Result<()> {
    if self.layers[i]
      .image
      .as_ref()
      .is_none_or(|img| (img.width, img.height) != (w, h))
    {
      if let Some(old) = self.layers[i].image.take() {
        self.destroy_image(&old);
      }
      let img = self.create_image(w, h, vk::Format::R8G8B8A8_UNORM, 4)?;
      self
        .overlay
        .bind_image(&self.device, i, self.sampler, img.view);
      self.layers[i].image = Some(img);
    }
    self.ensure_staging(px.len())?;
    // SAFETY: staging holds at least px.len() bytes, and no GPU work uses
    // it (one_shot waits for the fence first).
    unsafe { std::ptr::copy_nonoverlapping(px.as_ptr(), self.staging_ptr, px.len()) };
    let image = self.layers[i].image.as_ref().unwrap().image;
    self.one_shot(|r, cmd| unsafe {
      r.transition(
        cmd,
        image,
        vk::ImageLayout::UNDEFINED,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL
      );
      r.device.cmd_copy_buffer_to_image(
        cmd,
        r.staging,
        image,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        &[vk::BufferImageCopy::default()
          .image_subresource(layers())
          .image_extent(vk::Extent3D { width: w, height: h, depth: 1 })]
      );
      r.transition(
        cmd,
        image,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
      );
    })
  }

  /// Can the planes of this frame in FFmpeg's images be viewed: one image
  /// per plane, or one multi-planar image whose planes can take their own
  /// formats.
  fn can_sample(&self, p: &Picture) -> bool {
    let Some(f) = p.vulkan() else { return false };
    if std::env::var_os("CONTINUUM_DEBUG_DOWNLOAD").is_some() {
      return false;
    }
    let ok = p.layout().is_some() && (f.images().len() > 1 || f.mutable_format());
    if !ok {
      log::info!(
        "decoded frames can't be sampled directly ({} image(s), {:?}, flags {:#x}); copying them",
        f.images().len(),
        f.format(0),
        f.frames_ctx().img_flags
      );
    }
    ok
  }

  /// Replace the frame being sampled. Views of images that go with the old
  /// frame (another pool, or a frame mapped into images of its own) are
  /// destroyed before it's released.
  fn replace_gpu_frame(&mut self, pic: Option<Picture>) {
    let key = pic.as_ref().and_then(|p| p.vulkan()).map(|f| f.key());
    if key != Some(self.views_key) {
      self.drop_views();
    }
    self.gpu_frame = pic;
  }

  fn drop_views(&mut self) {
    for (_, v) in self.views.drain() {
      unsafe { self.device.destroy_image_view(v, None) };
    }
    self.views_key = 0;
  }

  /// Views of a frame's planes, cached per image while its pool lasts.
  fn frame_views(&mut self, f: &VkFrameRef, layout: Layout) -> Result<Vec<vk::ImageView>> {
    if f.key() != self.views_key {
      self.drop_views();
      self.views_key = f.key();
      if !f.per_frame {
        let (w, h) = f.size();
        log::info!(
          "sampling decoded frames in place ({} image(s), {w}×{h})",
          f.images().len()
        );
      }
    }
    let images = f.images();
    let planes: Vec<(vk::Image, vk::ImageAspectFlags, vk::Format)> = if images.len() > 1 {
      // One image per plane, in the plane's own format.
      let chroma = if layout == Layout::Nv12 {
        vk::Format::R8G8_UNORM
      } else {
        vk::Format::R8_UNORM
      };
      images
        .iter()
        .enumerate()
        .map(|(i, &img)| {
          let format = if i == 0 { vk::Format::R8_UNORM } else { chroma };
          (img, vk::ImageAspectFlags::COLOR, format)
        })
        .collect()
    } else {
      // One multi-planar image: NV12 (2 planes) or three planes.
      let two = matches!(
        f.format(0),
        vk::Format::G8_B8R8_2PLANE_420_UNORM |
          vk::Format::G8_B8R8_2PLANE_422_UNORM |
          vk::Format::G8_B8R8_2PLANE_444_UNORM
      );
      let img = images[0];
      if two {
        vec![
          (img, vk::ImageAspectFlags::PLANE_0, vk::Format::R8_UNORM),
          (img, vk::ImageAspectFlags::PLANE_1, vk::Format::R8G8_UNORM),
        ]
      } else {
        vec![
          (img, vk::ImageAspectFlags::PLANE_0, vk::Format::R8_UNORM),
          (img, vk::ImageAspectFlags::PLANE_1, vk::Format::R8_UNORM),
          (img, vk::ImageAspectFlags::PLANE_2, vk::Format::R8_UNORM),
        ]
      }
    };
    let mut out = Vec::new();
    for (img, aspect, format) in planes {
      if let Some(&v) = self.views.get(&(img, aspect)) {
        out.push(v);
        continue;
      }
      // Sampling only: the image may have usages these formats lack.
      let mut usage = vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::SAMPLED);
      let v = unsafe {
        self.device.create_image_view(
          &vk::ImageViewCreateInfo::default()
            .push_next(&mut usage)
            .image(img)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
              aspect_mask: aspect,
              base_mip_level: 0,
              level_count: 1,
              base_array_layer: 0,
              layer_count: 1
            }),
          None
        )?
      };
      self.views.insert((img, aspect), v);
      out.push(v);
    }
    Ok(out)
  }

  /// Copy tile pixels (alpha forced to 1) and cleared tiles (zeros) into
  /// staging after `offset`.
  fn stage_tiles(
    &mut self, ops: Vec<TileOp>, mut offset: usize, copies: &mut Vec<vk::BufferImageCopy>,
    clear_all: &mut bool
  ) -> Result<()> {
    let Some((tw, th)) = self.tiles.as_ref().map(|t| (t.width, t.height)) else {
      return Ok(());
    };
    if ops.is_empty() {
      return Ok(());
    }
    self.ensure_staging(offset + tile_bytes(&ops) + 256)?;
    // A zeroed block for cleared tiles.
    let zero_len = (TILE * TILE * 4) as usize;
    offset = offset.next_multiple_of(256);
    let zero_at = offset;
    unsafe { std::ptr::write_bytes(self.staging_ptr.add(offset), 0, zero_len) };
    offset += zero_len;
    for op in ops {
      match op {
        TileOp::Set { x, y, w, h, bgra } => {
          if x + w > tw || y + h > th || bgra.len() < (w * h * 4) as usize {
            continue;
          }
          let dst =
            unsafe { std::slice::from_raw_parts_mut(self.staging_ptr.add(offset), bgra.len()) };
          dst.copy_from_slice(&bgra);
          for px in dst.as_chunks_mut::<4>().0 {
            px[3] = 255;
          }
          copies.push(
            vk::BufferImageCopy::default()
              .buffer_offset(offset as u64)
              .image_subresource(layers())
              .image_offset(vk::Offset3D { x: x as i32, y: y as i32, z: 0 })
              .image_extent(vk::Extent3D { width: w, height: h, depth: 1 })
          );
          offset = (offset + bgra.len()).next_multiple_of(16);
          self.tiles_used = true;
        }
        TileOp::Drop(list) if list.is_empty() => {
          // Everything before this is gone too.
          copies.clear();
          *clear_all = true;
        }
        TileOp::Drop(list) => {
          for (c, r) in list {
            let (x, y) = (c as u32 * TILE, r as u32 * TILE);
            if x >= tw || y >= th {
              continue;
            }
            copies.push(
              vk::BufferImageCopy::default()
                .buffer_offset(zero_at as u64)
                .buffer_row_length(TILE)
                .image_subresource(layers())
                .image_offset(vk::Offset3D { x: x as i32, y: y as i32, z: 0 })
                .image_extent(vk::Extent3D {
                  width: TILE.min(tw - x),
                  height: TILE.min(th - y),
                  depth: 1
                })
            );
          }
        }
      }
    }
    Ok(())
  }

  fn destroy(mut self) {
    unsafe {
      let _ = self.idle();
      self.replace_gpu_frame(None);
      if let Some(s) = self.swapchain.take() {
        self.destroy_swapchain(s);
      }
      for p in std::mem::take(&mut self.planes) {
        self.destroy_image(&p);
      }
      if let Some(t) = self.tiles.take() {
        self.destroy_image(&t);
      }
      for i in 0..self.layers.len() {
        if let Some(img) = self.layers[i].image.take() {
          self.destroy_image(&img);
        }
      }
      self.overlay.destroy(&self.device);
      self.destroy_image(&self.blank);
      self.device.destroy_buffer(self.staging, None);
      self.device.free_memory(self.staging_mem, None);
      self.device.destroy_semaphore(self.acquired, None);
      self.device.destroy_fence(self.fence, None);
      self.device.destroy_command_pool(self.cmd_pool, None);
      self.device.destroy_descriptor_pool(self.pool, None);
      self.device.destroy_sampler(self.sampler, None);
      self.device.destroy_pipeline(self.pipeline, None);
      self.device.destroy_pipeline_layout(self.layout, None);
      self
        .device
        .destroy_descriptor_set_layout(self.set_layout, None);
      self.device.destroy_render_pass(self.render_pass, None);
    }
    self.gpu.destroy();
  }
}

/// An overlay layer on the GPU.
#[derive(Default)]
struct Layer {
  image: Option<Image>,
  x: i32,
  y: i32,
  visible: bool,
  /// Pixels to upload before the next draw.
  pending: Option<(u32, u32, Vec<u8>)>
}

/// FFmpeg's lock on a frame's properties, held from reading them to
/// submitting the commands that use them.
struct FrameLock<'a>(&'a VkFrameRef);

impl<'a> FrameLock<'a> {
  fn new(f: &'a VkFrameRef) -> Self {
    f.lock();
    Self(f)
  }
}

impl Drop for FrameLock<'_> {
  fn drop(&mut self) {
    self.0.unlock();
  }
}

fn tile_bytes(ops: &[TileOp]) -> usize {
  (TILE * TILE * 4) as usize +
    ops
      .iter()
      .map(|o| match o {
        TileOp::Set { bgra, .. } => bgra.len() + 16,
        TileOp::Drop(_) => 0
      })
      .sum::<usize>()
}

fn full_range() -> vk::ImageSubresourceRange {
  vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1
  }
}

fn layers() -> vk::ImageSubresourceLayers {
  vk::ImageSubresourceLayers {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    mip_level: 0,
    base_array_layer: 0,
    layer_count: 1
  }
}

/// The video's rectangle (x, y, w, h) fitted inside `area`, centred.
pub fn fit_rect(video: (u32, u32), area: (u32, u32)) -> (f32, f32, f32, f32) {
  let (vw, vh) = (video.0.max(1) as f32, video.1.max(1) as f32);
  let (aw, ah) = (area.0 as f32, area.1 as f32);
  let s = (aw / vw).min(ah / vh);
  let (w, h) = ((vw * s).round(), (vh * s).round());
  (((aw - w) / 2.0).floor(), ((ah - h) / 2.0).floor(), w, h)
}

/// Rows of the 3×4 matrix taking (Y, Cb, Cr, 1) (each 0..1) to RGB.
fn color_params(full_range: bool, bt601: bool) -> [f32; 12] {
  let (kr, kb) = if bt601 {
    (0.299, 0.114)
  } else {
    (0.2126, 0.0722)
  };
  let kg = 1.0 - kr - kb;
  // R = Y + a·Cr, G = Y − b·Cb − c·Cr, B = Y + d·Cb (Cb, Cr centred).
  let a = 2.0 * (1.0 - kr);
  let d = 2.0 * (1.0 - kb);
  let b = d * kb / kg;
  let c = a * kr / kg;
  let (ys, yo, cs) = if full_range {
    (1.0, 0.0, 1.0)
  } else {
    (255.0 / 219.0, 16.0 / 255.0, 255.0 / 224.0)
  };
  // Y' = ys·(Y − yo); C' = cs·(C − 0.5).
  let row = |cb: f32, cr: f32| [ys, cb * cs, cr * cs, -ys * yo - (cb + cr) * cs * 0.5];
  let (r, g, bl) = (row(0.0, a), row(-b, -c), row(d, 0.0));
  [
    r[0], r[1], r[2], r[3], g[0], g[1], g[2], g[3], bl[0], bl[1], bl[2], bl[3]
  ]
}

#[cfg(test)]
mod tests {
  use super::*;

  fn apply(m: &[f32; 12], y: f32, cb: f32, cr: f32) -> [f32; 3] {
    let v = [y, cb, cr, 1.0];
    let dot = |o: usize| (0..4).map(|i| m[o + i] * v[i]).sum::<f32>();
    [dot(0), dot(4), dot(8)]
  }

  #[test]
  fn video_range_white_and_black() {
    let m = color_params(false, false);
    let w = apply(&m, 235.0 / 255.0, 0.5 * 255.0 / 255.0 + 0.0, 0.5);
    assert!(w.iter().all(|c| (c - 1.0).abs() < 0.01), "{w:?}");
    let k = apply(&m, 16.0 / 255.0, 0.5, 0.5);
    assert!(k.iter().all(|c| c.abs() < 0.01), "{k:?}");
  }

  #[test]
  fn fit() {
    assert_eq!(
      fit_rect((1920, 1080), (1920, 1200)),
      (0.0, 60.0, 1920.0, 1080.0)
    );
  }
}
