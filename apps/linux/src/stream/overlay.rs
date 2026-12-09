//! The stats overlay (Ctrl+Alt+Shift+S): lines of text in a system
//! monospace font (found with fontconfig), rasterized with fontdue into a
//! premultiplied RGBA image and blended over the top-left of the video by
//! its own pipeline.

use anyhow::{Result, anyhow};
use ash::vk;

pub struct Text {
  font: fontdue::Font
}

impl Text {
  /// The font `fc-match monospace` names.
  pub fn load() -> Result<Self> {
    let out = std::process::Command::new("fc-match")
      .args(["-f", "%{file}", "monospace"])
      .output()?;
    let path = String::from_utf8(out.stdout)?;
    let bytes = std::fs::read(path.trim())?;
    let font = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())
      .map_err(|e| anyhow!("{path}: {e}"))?;
    Ok(Self { font })
  }

  /// `text` (lines) at 12 px × `scale` on a translucent dark panel with
  /// rounded corners: (width, height, premultiplied RGBA).
  pub fn render(&self, text: &str, scale: f32) -> (u32, u32, Vec<u8>) {
    let text = self.ascii_fallbacks(text);
    let text = text.as_str();
    let px = 12.0 * scale;
    let pad = (8.0 * scale).round() as i32;
    let lm = self
      .font
      .horizontal_line_metrics(px)
      .expect("a horizontal font");
    let line_h = lm.new_line_size.ceil() as i32;
    let lines: Vec<&str> = text.lines().collect();
    let width = lines
      .iter()
      .map(|l| {
        l.chars()
          .map(|c| self.font.metrics(c, px).advance_width)
          .sum::<f32>()
      })
      .fold(0.0f32, f32::max)
      .ceil() as i32 +
      2 * pad;
    let height = line_h * lines.len() as i32 + 2 * pad;
    let (w, h) = (width.max(1) as usize, height.max(1) as usize);
    let mut px_buf = vec![0u8; w * h * 4];
    // Panel: black at 60%, corners rounded.
    let radius = 6.0 * scale;
    let bg = 153u8;
    for y in 0..h {
      for x in 0..w {
        let inside = corner_coverage(x as f32 + 0.5, y as f32 + 0.5, w as f32, h as f32, radius);
        px_buf[(y * w + x) * 4 + 3] = (bg as f32 * inside) as u8;
      }
    }
    for (i, line) in lines.iter().enumerate() {
      let baseline = pad as f32 + i as f32 * line_h as f32 + lm.ascent;
      let mut pen = pad as f32;
      for c in line.chars() {
        let (m, cov) = self.font.rasterize(c, px);
        let x0 = (pen + m.xmin as f32).round() as i32;
        let y0 = (baseline - m.height as f32 - m.ymin as f32).round() as i32;
        for gy in 0..m.height as i32 {
          for gx in 0..m.width as i32 {
            let (x, y) = (x0 + gx, y0 + gy);
            if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
              continue;
            }
            let a = cov[(gy * m.width as i32 + gx) as usize] as f32 / 255.0;
            let o = (y as usize * w + x as usize) * 4;
            // White text over the premultiplied panel.
            for ch in 0..3 {
              px_buf[o + ch] = (255.0 * a + px_buf[o + ch] as f32 * (1.0 - a)) as u8;
            }
            px_buf[o + 3] = (255.0 * a + px_buf[o + 3] as f32 * (1.0 - a)) as u8;
          }
        }
        pen += m.advance_width;
      }
    }
    (w as u32, h as u32, px_buf)
  }
}

impl Text {
  /// ASCII for the few symbols the stats use when the font lacks them
  /// (Noto Sans Mono has no arrows).
  fn ascii_fallbacks(&self, text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
      if c.is_ascii() || self.font.lookup_glyph_index(c) != 0 {
        out.push(c);
      } else {
        out.push_str(match c {
          '→' => "->",
          '–' | '—' => "-",
          '…' => "...",
          _ => "?"
        });
      }
    }
    out
  }
}

/// 1 inside a `w`×`h` rectangle with corners of radius `r`, 0 outside,
/// antialiased over a pixel.
fn corner_coverage(x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
  let cx = x.clamp(r, w - r);
  let cy = y.clamp(r, h - r);
  let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
  (r - d + 0.5).clamp(0.0, 1.0)
}

/// The overlay's pipeline (premultiplied alpha blending) and descriptor
/// set.
pub struct Pipeline {
  pub set_layout: vk::DescriptorSetLayout,
  pub layout: vk::PipelineLayout,
  pub pipeline: vk::Pipeline,
  pub pool: vk::DescriptorPool,
  pub set: vk::DescriptorSet
}

impl Pipeline {
  pub fn new(device: &ash::Device, render_pass: vk::RenderPass) -> Result<Self> {
    unsafe {
      let binding = [vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
      let set_layout = device.create_descriptor_set_layout(
        &vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding),
        None
      )?;
      let set_layouts = [set_layout];
      let layout = device.create_pipeline_layout(
        &vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts),
        None
      )?;
      let vs_code =
        super::render::spirv(include_bytes!(concat!(env!("OUT_DIR"), "/video.vert.spv")));
      let fs_code = super::render::spirv(include_bytes!(concat!(
        env!("OUT_DIR"),
        "/overlay.frag.spv"
      )));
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
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::ONE)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .alpha_blend_op(vk::BlendOp::ADD)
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
      let sizes = [vk::DescriptorPoolSize::default()
        .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(1)];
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
      Ok(Self { set_layout, layout, pipeline, pool, set })
    }
  }

  pub fn bind_image(&self, device: &ash::Device, sampler: vk::Sampler, view: vk::ImageView) {
    let info = [vk::DescriptorImageInfo::default()
      .sampler(sampler)
      .image_view(view)
      .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let write = [vk::WriteDescriptorSet::default()
      .dst_set(self.set)
      .dst_binding(0)
      .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
      .image_info(&info)];
    unsafe { device.update_descriptor_sets(&write, &[]) };
  }

  pub fn destroy(&self, device: &ash::Device) {
    unsafe {
      device.destroy_descriptor_pool(self.pool, None);
      device.destroy_pipeline(self.pipeline, None);
      device.destroy_pipeline_layout(self.layout, None);
      device.destroy_descriptor_set_layout(self.set_layout, None);
    }
  }
}
