//! Overlays drawn over the video: the stats panel (Ctrl+Alt+Shift+S) and
//! the HUD bar (top edge, Ctrl+Alt+Shift+M). They're rasterized on the CPU
//! (fontdue, with fonts fontconfig names) into premultiplied RGBA images,
//! and blended over the video by their own pipeline. The window thread
//! draws them, so the HUD's hit areas are exactly what's on screen.

use anyhow::{Result, anyhow};
use ash::vk;

pub struct Text {
  font: fontdue::Font
}

/// Straight (not premultiplied) colour, 0..1.
#[derive(Clone, Copy, PartialEq)]
pub struct Color(pub f32, pub f32, pub f32, pub f32);

impl Text {
  /// The font `fc-match <pattern>` names ("monospace", "sans-serif").
  pub fn load(pattern: &str) -> Result<Self> {
    let out = std::process::Command::new("fc-match")
      .args(["-f", "%{file}", pattern])
      .output()?;
    let path = String::from_utf8(out.stdout)?;
    let bytes = std::fs::read(path.trim())?;
    let font = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())
      .map_err(|e| anyhow!("{path}: {e}"))?;
    Ok(Self { font })
  }

  pub fn width(&self, s: &str, px: f32) -> f32 {
    s.chars()
      .map(|c| self.font.metrics(c, px).advance_width)
      .sum()
  }

  /// (ascent, line height) at `px`.
  fn line(&self, px: f32) -> (f32, f32) {
    let lm = self
      .font
      .horizontal_line_metrics(px)
      .expect("a horizontal font");
    (lm.ascent, lm.new_line_size.ceil())
  }

  /// Draw `s` with its baseline at `baseline`, starting at `x`.
  fn draw(&self, c: &mut Canvas, x: f32, baseline: f32, s: &str, px: f32, color: Color) {
    let mut pen = x;
    for ch in s.chars() {
      let (m, cov) = self.font.rasterize(ch, px);
      let x0 = (pen + m.xmin as f32).round() as i32;
      let y0 = (baseline - m.height as f32 - m.ymin as f32).round() as i32;
      for gy in 0..m.height {
        for gx in 0..m.width {
          let a = cov[gy * m.width + gx] as f32 / 255.0;
          c.blend(x0 + gx as i32, y0 + gy as i32, color, a);
        }
      }
      pen += m.advance_width;
    }
  }

  /// ASCII for the few symbols the stats use when the font lacks them.
  fn ascii_fallbacks(&self, text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
      if c.is_ascii() || self.font.lookup_glyph_index(c) != 0 {
        out.push(c);
      } else {
        out.push_str(match c {
          '▸' if self.font.lookup_glyph_index('›') != 0 => "›",
          '▸' => ">",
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

/// A premultiplied RGBA image being drawn.
pub struct Canvas {
  pub w: usize,
  pub h: usize,
  pub rgba: Vec<u8>
}

impl Canvas {
  pub fn new(w: usize, h: usize) -> Self {
    let (w, h) = (w.max(1), h.max(1));
    Self { w, h, rgba: vec![0; w * h * 4] }
  }

  /// `color` at `coverage` over what's there (premultiplied "over").
  fn blend(&mut self, x: i32, y: i32, color: Color, coverage: f32) {
    if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || coverage <= 0.0 {
      return;
    }
    let a = color.3 * coverage;
    let o = (y as usize * self.w + x as usize) * 4;
    let src = [color.0 * a, color.1 * a, color.2 * a, a];
    for (i, s) in src.iter().enumerate() {
      let d = self.rgba[o + i] as f32 / 255.0;
      self.rgba[o + i] = ((s + d * (1.0 - a)) * 255.0).round().clamp(0.0, 255.0) as u8;
    }
  }

  /// An antialiased rectangle with corners of radius `r`.
  fn round_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, color: Color) {
    let r = r.min(w / 2.0).min(h / 2.0);
    for py in y.floor() as i32..(y + h).ceil() as i32 {
      for px in x.floor() as i32..(x + w).ceil() as i32 {
        let (fx, fy) = (px as f32 + 0.5 - x, py as f32 + 0.5 - y);
        let cov = corner_coverage(fx, fy, w, h, r) *
          (fx + 0.5).clamp(0.0, 1.0) *
          (w - fx + 0.5).clamp(0.0, 1.0) *
          (fy + 0.5).clamp(0.0, 1.0) *
          (h - fy + 0.5).clamp(0.0, 1.0);
        self.blend(px, py, color, cov);
      }
    }
  }
}

const WHITE: Color = Color(1.0, 1.0, 1.0, 1.0);
const PANEL: Color = Color(0.06, 0.07, 0.09, 0.72);

/// The stats: `text` (lines) at 12 px × `scale` on a translucent panel.
pub fn stats(font: &Text, text: &str, scale: f32) -> Canvas {
  let text = font.ascii_fallbacks(text);
  let px = 12.0 * scale;
  let pad = (8.0 * scale).round();
  let (ascent, line_h) = font.line(px);
  let lines: Vec<&str> = text.lines().collect();
  let width = lines
    .iter()
    .map(|l| font.width(l, px))
    .fold(0.0f32, f32::max)
    .ceil() +
    2.0 * pad;
  let height = line_h * lines.len() as f32 + 2.0 * pad;
  let mut c = Canvas::new(width as usize, height as usize);
  c.round_rect(0.0, 0.0, width, height, 6.0 * scale, PANEL);
  for (i, line) in lines.iter().enumerate() {
    font.draw(
      &mut c,
      pad,
      pad + i as f32 * line_h + ascent,
      line,
      px,
      WHITE
    );
  }
  c
}

/// A message panel for the middle of the window ("Reconnecting…"):
/// `text` at 15 px × `scale`.
pub fn notice(font: &Text, text: &str, scale: f32) -> Canvas {
  let text = font.ascii_fallbacks(text);
  let px = 15.0 * scale;
  let (pad_x, pad_y) = ((20.0 * scale).round(), (13.0 * scale).round());
  let (ascent, line_h) = font.line(px);
  let width = font.width(&text, px).ceil() + 2.0 * pad_x;
  let height = line_h + 2.0 * pad_y;
  let mut c = Canvas::new(width as usize, height as usize);
  c.round_rect(0.0, 0.0, width, height, 12.0 * scale, PANEL);
  font.draw(&mut c, pad_x, pad_y + ascent, &text, px, WHITE);
  c
}

/// One HUD button.
#[derive(Clone, PartialEq)]
pub struct HudButton {
  pub label: String,
  /// Shown as active (accent).
  pub on: bool,
  /// Destructive (red).
  pub danger: bool
}

/// The HUD bar: `title` then the buttons, `hover` highlighted. Returns the
/// image and each button's (x, y, w, h) in its pixels.
pub fn hud(
  font: &Text, title: &str, buttons: &[HudButton], hover: Option<usize>, scale: f32
) -> (Canvas, Vec<(f32, f32, f32, f32)>) {
  let s = scale;
  let title = font.ascii_fallbacks(title);
  let title = title.as_str();
  let buttons: Vec<HudButton> = buttons
    .iter()
    .map(|b| HudButton { label: font.ascii_fallbacks(&b.label), ..b.clone() })
    .collect();
  let buttons = buttons.as_slice();
  let (title_px, px) = (13.0 * s, 12.0 * s);
  let (pad, gap, pill_h, pill_pad) = (10.0 * s, 6.0 * s, 26.0 * s, 11.0 * s);
  let height = 42.0 * s;
  let title_w = font.width(title, title_px).ceil();
  let widths: Vec<f32> = buttons
    .iter()
    .map(|b| font.width(&b.label, px).ceil() + 2.0 * pill_pad)
    .collect();
  let width = pad +
    title_w +
    2.0 * gap +
    widths.iter().sum::<f32>() +
    gap * buttons.len().saturating_sub(1) as f32 +
    pad;
  let mut c = Canvas::new(width.ceil() as usize, height.ceil() as usize);
  c.round_rect(0.0, 0.0, width, height, 12.0 * s, PANEL);
  let (title_ascent, title_line) = font.line(title_px);
  let title_base = (height - title_line) / 2.0 + title_ascent;
  font.draw(
    &mut c,
    pad,
    title_base,
    title,
    title_px,
    Color(1.0, 1.0, 1.0, 0.92)
  );
  let (ascent, line) = font.line(px);
  let mut x = pad + title_w + 2.0 * gap;
  let y = (height - pill_h) / 2.0;
  let mut rects = Vec::new();
  for (i, (b, w)) in buttons.iter().zip(&widths).enumerate() {
    let hovered = hover == Some(i);
    let fill = match (b.danger, b.on, hovered) {
      (true, _, true) => Color(0.86, 0.24, 0.24, 0.95),
      (true, _, false) => Color(0.86, 0.24, 0.24, 0.55),
      (false, true, true) => Color(0.36, 0.56, 1.0, 1.0),
      (false, true, false) => Color(0.30, 0.50, 0.98, 0.9),
      (false, false, true) => Color(1.0, 1.0, 1.0, 0.22),
      (false, false, false) => Color(1.0, 1.0, 1.0, 0.10)
    };
    c.round_rect(x, y, *w, pill_h, pill_h / 2.0, fill);
    let base = y + (pill_h - line) / 2.0 + ascent;
    font.draw(&mut c, x + pill_pad, base, &b.label, px, WHITE);
    rects.push((x, y, *w, pill_h));
    x += w + gap;
  }
  (c, rects)
}

/// 1 inside a `w`×`h` rectangle with corners of radius `r`, 0 outside,
/// antialiased over a pixel.
fn corner_coverage(x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
  let cx = x.clamp(r, w - r);
  let cy = y.clamp(r, h - r);
  let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
  (r - d + 0.5).clamp(0.0, 1.0)
}

/// Overlay layers: stats, HUD, notice.
pub const LAYERS: usize = 3;

/// The overlays' pipeline (premultiplied alpha blending) and a descriptor
/// set per layer.
pub struct Pipeline {
  pub set_layout: vk::DescriptorSetLayout,
  pub layout: vk::PipelineLayout,
  pub pipeline: vk::Pipeline,
  pub pool: vk::DescriptorPool,
  pub sets: Vec<vk::DescriptorSet>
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
        .descriptor_count(LAYERS as u32)];
      let pool = device.create_descriptor_pool(
        &vk::DescriptorPoolCreateInfo::default()
          .max_sets(LAYERS as u32)
          .pool_sizes(&sizes),
        None
      )?;
      let layouts = [set_layout; LAYERS];
      let sets = device.allocate_descriptor_sets(
        &vk::DescriptorSetAllocateInfo::default()
          .descriptor_pool(pool)
          .set_layouts(&layouts)
      )?;
      Ok(Self { set_layout, layout, pipeline, pool, sets })
    }
  }

  pub fn bind_image(
    &self, device: &ash::Device, layer: usize, sampler: vk::Sampler, view: vk::ImageView
  ) {
    let info = [vk::DescriptorImageInfo::default()
      .sampler(sampler)
      .image_view(view)
      .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let write = [vk::WriteDescriptorSet::default()
      .dst_set(self.sets[layer])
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
