//! Overlays drawn over the video: the stats panel (Ctrl+Alt+Shift+S), the
//! HUD bar (top edge, Ctrl+Alt+Shift+M) and notices ("Connecting to …"),
//! in the desktop's colours, fonts and icons (see `look`). They're
//! rasterized on the CPU (fontdue, with the fonts fontconfig names; icons
//! with resvg) into premultiplied RGBA images, and blended over the video
//! by their own pipeline. The window thread draws them, so the HUD's hit
//! areas are exactly what's on screen.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use ash::vk;

use super::{Snapshot, Stage};
use crate::look::{Look, Rgb};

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

/// The overlays' colours, from the desktop's palette (see `look`): panels
/// in the Window colours with Breeze's frame, tooltips in the Tooltip ones,
/// checked buttons in the selection colour.
#[derive(Clone, Copy, PartialEq)]
pub struct Style {
  panel: Color,
  frame: Color,
  fg: Color,
  muted: Color,
  hover: Color,
  checked: Color,
  checked_fg: Color,
  danger: Color,
  tip: Color,
  tip_fg: Color,
  /// Graphs: the link colour, which reads on light and dark backgrounds.
  accent: Color
}

impl Style {
  pub fn new(look: &Look) -> Self {
    let p = &look.palette;
    let c = |rgb: Rgb, a: f32| Color(rgb.0, rgb.1, rgb.2, a);
    let w = p.window;
    Self {
      panel: c(w.bg, 0.94),
      frame: c(w.fg.mix(w.bg, 0.22), 1.0),
      fg: c(w.fg, 1.0),
      muted: c(w.fg_inactive, 1.0),
      hover: c(w.hover, 0.28),
      checked: c(p.selection.bg, 0.9),
      checked_fg: c(p.selection.fg, 1.0),
      danger: c(w.negative, 1.0),
      tip: c(p.tooltip.bg, 0.97),
      tip_fg: c(p.tooltip.fg, 1.0),
      accent: c(w.link, 1.0)
    }
  }
}

impl Canvas {
  /// A panel at (x, y, w, h): the window colour, a one-pixel frame (at
  /// scale `s`), corners of radius `r`.
  fn panel(&mut self, (x, y, w, h): (f32, f32, f32, f32), r: f32, style: &Style, s: f32) {
    self.round_rect(x, y, w, h, r, style.frame);
    let b = s.max(1.0).round();
    let inner = (r - b).max(0.0);
    self.round_rect(x + b, y + b, w - 2.0 * b, h - 2.0 * b, inner, style.panel);
  }
}

/// An icon file's coverage at `size`×`size` px, for one-colour icons drawn
/// in a given colour (cached).
fn icon_mask(path: &Path, size: u32) -> Option<Arc<Vec<u8>>> {
  type Masks = Vec<(PathBuf, u32, Arc<Vec<u8>>)>;
  static CACHE: Mutex<Masks> = Mutex::new(Vec::new());
  let mut cache = CACHE.lock().unwrap();
  if let Some((.., m)) = cache.iter().find(|(p, s, _)| p == path && *s == size) {
    return Some(m.clone());
  }
  let bytes = crate::look::icon_bytes(path)?;
  let tree = resvg::usvg::Tree::from_data(&bytes, &resvg::usvg::Options::default()).ok()?;
  let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size)?;
  let view = tree.size();
  let k = size as f32 / view.width().max(view.height());
  resvg::render(
    &tree,
    resvg::tiny_skia::Transform::from_scale(k, k),
    &mut pixmap.as_mut()
  );
  let mask: Arc<Vec<u8>> = Arc::new(
    pixmap
      .data()
      .as_chunks::<4>()
      .0
      .iter()
      .map(|p| p[3])
      .collect()
  );
  if cache.len() > 64 {
    cache.clear();
  }
  cache.push((path.to_path_buf(), size, mask.clone()));
  Some(mask)
}

/// A one-colour icon from the desktop's theme: the first of `names`.
fn theme_icon(names: &[&str], size: u32) -> Option<Arc<Vec<u8>>> {
  let path = crate::look::first_icon(names, size, true)?;
  icon_mask(&path, size)
}

impl Canvas {
  fn mask(&mut self, x: i32, y: i32, size: u32, mask: &[u8], color: Color) {
    let size = size as usize;
    for my in 0..size {
      for mx in 0..size {
        let a = mask[my * size + mx] as f32 / 255.0;
        self.blend(x + mx as i32, y + my as i32, color, a);
      }
    }
  }
}

/// The stats: `text` (lines) at 12 px × `scale`, on a panel.
pub fn stats(font: &Text, text: &str, style: &Style, scale: f32) -> Canvas {
  let text = font.ascii_fallbacks(text);
  let px = 12.0 * scale;
  let pad = (9.0 * scale).round();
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
  c.panel((0.0, 0.0, width, height), 6.0 * scale, style, scale);
  for (i, line) in lines.iter().enumerate() {
    font.draw(
      &mut c,
      pad,
      pad + i as f32 * line_h + ascent,
      line,
      px,
      style.fg
    );
  }
  c
}

/// A stage's colour in the latency bar (Breeze's palette, which reads on
/// light and dark).
fn stage_color(stage: Stage) -> Color {
  let hex = |v: u32| {
    Color(
      ((v >> 16) & 0xff) as f32 / 255.0,
      ((v >> 8) & 0xff) as f32 / 255.0,
      (v & 0xff) as f32 / 255.0,
      1.0
    )
  };
  match stage {
    Stage::HostWait => hex(0x95a5a6),
    Stage::Encode => hex(0xf67400),
    Stage::Network | Stage::HostAndNetwork => hex(0x3daee9),
    Stage::DecodeRender => hex(0x27ae60),
    Stage::Display => hex(0x9b59b6)
  }
}

/// The stats panel's width (logical pixels).
pub const STATS_WIDTH: f32 = 380.0;

/// The stats panel: the headline figures (frame rate, bitrate, latency),
/// where the time goes from capture to the screen, a minute of latency,
/// and the details. In the UI font, at `scale`.
pub fn stats_panel(font: &Text, snap: &Snapshot, style: &Style, scale: f32) -> Canvas {
  let s = scale;
  let width = (STATS_WIDTH * s).round();
  let pad = (14.0 * s).round();
  let inner = width - 2.0 * pad;
  let (big_px, unit_px, small_px, text_px) = (22.0 * s, 12.0 * s, 11.0 * s, 12.0 * s);
  let (big_a, big_h) = font.line(big_px);
  let (small_a, small_h) = font.line(small_px);
  let (text_a, text_h) = font.line(text_px);
  let row_h = (text_h + 4.0 * s).round();
  let section_gap = (12.0 * s).round();
  let fmt_ms = |v: f32| {
    if v < 10.0 {
      format!("{v:.1}")
    } else {
      format!("{v:.0}")
    }
  };

  // The details, (label, value).
  let mut details: Vec<(&str, String)> = vec![("Round trip", format!("{:.1} ms", snap.rtt_ms))];
  let mut loss = format!("{:.0}/s · {} in all", snap.lost_per_s, snap.lost_total);
  if let Some(h) = &snap.host {
    loss.push_str(&format!(" · FEC {:.0}%", h.fec_permille as f32 / 10.0));
  }
  details.push(("Loss", loss));
  details.push((
    "Decoder",
    if snap.decoder.starts_with("Vulkan") {
      snap.decoder.to_string()
    } else {
      format!("{} · {:.1} ms", snap.decoder, snap.decode_ms)
    }
  ));
  if let Some(h) = &snap.host {
    details.push((
      "Host encoder",
      if h.fps_x10 == 0 {
        format!("{} · idle", h.encoder)
      } else {
        format!(
          "{} · {:.0} fps · max {} ms",
          h.encoder,
          h.fps_x10 as f32 / 10.0,
          fmt_ms(h.encode_max_us as f32 / 1000.0)
        )
      }
    ));
  }
  if let Some(a) = &snap.audio {
    details.push((
      "Audio buffer",
      format!(
        "{:.0} ms (target {:.0}) · {} underruns",
        a.buffered_ms, a.target_ms, a.underruns
      )
    ));
  }
  details.push((
    "Frames",
    format!(
      "{} skipped · {} replaced · {} errors",
      snap.skipped, snap.replaced, snap.decode_errors
    )
  ));
  let details: Vec<(String, String)> = details
    .into_iter()
    .map(|(l, v)| (font.ascii_fallbacks(l), font.ascii_fallbacks(&v)))
    .collect();

  let stages = snap.stages();
  let total: f32 = stages.iter().map(|s| s.1).sum();
  let legend_rows = stages.len().div_ceil(2);
  let chart_h = (40.0 * s).round();
  let bar_h = (10.0 * s).round();

  // Height: headline, stages (bar and legend), graph, details.
  let headline_h = big_h + small_h;
  let stages_h = small_h + 6.0 * s + bar_h + 6.0 * s + legend_rows as f32 * row_h;
  let graph_h = small_h + 4.0 * s + chart_h;
  let details_h = details.len() as f32 * row_h;
  let height = (pad +
    headline_h +
    section_gap +
    stages_h +
    section_gap +
    graph_h +
    section_gap +
    1.0 +
    section_gap +
    details_h +
    pad -
    4.0 * s)
    .ceil();
  let mut c = Canvas::new(width as usize, height as usize);
  c.panel((0.0, 0.0, width, height), 8.0 * s, style, s);

  // Headline: three figures, each a big number, its unit and a caption.
  let latency = snap.latency_ms();
  let figures = [
    (
      format!("{:.0}", snap.fps),
      "fps",
      "frames received".to_string()
    ),
    (
      format!("{:.1}", snap.mbps),
      "Mbps",
      snap
        .target_mbps
        .map_or("bitrate".to_string(), |t| format!("target {t:.0}"))
    ),
    (
      latency.map_or("–".into(), fmt_ms),
      "ms",
      if snap.shown_ms.is_some() {
        "capture to screen".into()
      } else {
        "capture to present".into()
      }
    )
  ];
  let col = inner / 3.0;
  let mut y = pad;
  for (i, (value, unit, caption)) in figures.iter().enumerate() {
    let x = pad + i as f32 * col;
    let value = font.ascii_fallbacks(value);
    font.draw(&mut c, x, y + big_a, &value, big_px, style.fg);
    let vw = font.width(&value, big_px);
    font.draw(
      &mut c,
      x + vw + 4.0 * s,
      y + big_a,
      unit,
      unit_px,
      style.muted
    );
    font.draw(
      &mut c,
      x,
      y + big_h + small_a,
      &font.ascii_fallbacks(caption),
      small_px,
      style.muted
    );
  }
  y += headline_h + section_gap;

  // Where the time goes: a bar of the stages, then their legend.
  font.draw(
    &mut c,
    pad,
    y + small_a,
    "Where the time goes",
    small_px,
    style.muted
  );
  if total > 0.0 {
    let t = format!("{} ms", fmt_ms(total));
    font.draw(
      &mut c,
      width - pad - font.width(&t, small_px),
      y + small_a,
      &t,
      small_px,
      style.muted
    );
  }
  y += small_h + 6.0 * s;
  c.round_rect(pad, y, inner, bar_h, bar_h / 2.0, style.frame);
  if total > 0.0 {
    let mut x = pad;
    for (i, (stage, v)) in stages.iter().enumerate() {
      let w = if i + 1 == stages.len() {
        pad + inner - x
      } else {
        (v / total * inner).round()
      };
      if w >= 1.0 {
        // Rounded ends only at the bar's ends.
        let r = if i == 0 || i + 1 == stages.len() {
          bar_h / 2.0
        } else {
          0.0
        };
        c.round_rect(x, y, w, bar_h, r.min(w / 2.0), stage_color(*stage));
        if r > 0.0 && stages.len() > 1 {
          // Square off the inner side.
          let (sx, sw) = if i == 0 {
            (x + w / 2.0, w / 2.0)
          } else {
            (x, w / 2.0)
          };
          c.round_rect(sx, y, sw, bar_h, 0.0, stage_color(*stage));
        }
      }
      x += w;
    }
  }
  y += bar_h + 6.0 * s;
  let half = inner / 2.0;
  for (i, (stage, v)) in stages.iter().enumerate() {
    let x = pad + (i % 2) as f32 * half;
    let ry = y + (i / 2) as f32 * row_h;
    let dot = (8.0 * s).round();
    c.round_rect(
      x,
      ry + (text_h - dot) / 2.0,
      dot,
      dot,
      dot / 2.0,
      stage_color(*stage)
    );
    font.draw(
      &mut c,
      x + dot + 6.0 * s,
      ry + text_a,
      stage.label(),
      text_px,
      style.fg
    );
    let value = format!("{} ms", fmt_ms(*v));
    let right = x + half - if i % 2 == 0 { 12.0 * s } else { 0.0 };
    font.draw(
      &mut c,
      right - font.width(&value, text_px),
      ry + text_a,
      &value,
      text_px,
      style.muted
    );
  }
  y += legend_rows as f32 * row_h + section_gap - 4.0 * s;

  // A minute of latency.
  font.draw(
    &mut c,
    pad,
    y + small_a,
    "Latency, last minute",
    small_px,
    style.muted
  );
  let max = snap.history.iter().copied().fold(0.0f32, f32::max);
  if max > 0.0 {
    let t = format!("peak {} ms", fmt_ms(max));
    font.draw(
      &mut c,
      width - pad - font.width(&t, small_px),
      y + small_a,
      &t,
      small_px,
      style.muted
    );
  }
  y += small_h + 4.0 * s;
  // The baseline, then the area under the line and the line itself.
  c.round_rect(pad, y + chart_h - 1.0, inner, s.max(1.0), 0.0, style.frame);
  let n = snap.history.len();
  if n >= 2 && max > 0.0 {
    // Scaled to the usual values: a rare spike is clipped at the top
    // rather than flattening the rest (the peak is in the label).
    let mut sorted = snap.history.clone();
    sorted.sort_by(f32::total_cmp);
    let usual = sorted[(n - 1) * 9 / 10];
    let top = (usual * 1.6).min(max * 1.15).max(1.0);
    let accent = style.accent;
    let fill = Color(accent.0, accent.1, accent.2, 0.25);
    // Right-aligned: the newest second at the right edge, a minute across.
    let step = inner / (super::HISTORY - 1) as f32;
    let x0 = pad + inner - (n - 1) as f32 * step;
    let line = (1.5 * s).max(1.0);
    for px in x0.floor() as i32..(pad + inner).ceil() as i32 {
      let f = ((px as f32 + 0.5 - x0) / step).clamp(0.0, (n - 1) as f32);
      let i = (f.floor() as usize).min(n - 2);
      let t = f - i as f32;
      let v = (snap.history[i] * (1.0 - t) + snap.history[i + 1] * t).min(top);
      let vy = y + chart_h - (v / top * chart_h);
      c.round_rect(px as f32, vy, 1.0, y + chart_h - vy, 0.0, fill);
      c.round_rect(px as f32, vy - line / 2.0, 1.0, line, 0.0, accent);
    }
  }
  y += chart_h + section_gap;

  // Details.
  c.round_rect(pad, y, inner, s.max(1.0), 0.0, style.frame);
  y += 1.0 + section_gap;
  for (label, value) in &details {
    font.draw(&mut c, pad, y + text_a, label, text_px, style.muted);
    let max_w = inner - font.width(label, text_px) - 12.0 * s;
    let value = fit(font, value, text_px, max_w);
    font.draw(
      &mut c,
      width - pad - font.width(&value, text_px),
      y + text_a,
      &value,
      text_px,
      style.fg
    );
    y += row_h;
  }
  c
}

/// `text`, shortened with "..." to fit `max` px.
fn fit(font: &Text, text: &str, px: f32, max: f32) -> String {
  if font.width(text, px) <= max {
    return text.to_string();
  }
  let mut t: String = text.to_string();
  while !t.is_empty() && font.width(&format!("{t}..."), px) > max {
    t.pop();
  }
  format!("{t}...")
}

/// A message panel for the middle of the window ("Connecting to …"): the
/// first of `icon` the theme has, and `text` at 14 px × `scale`.
pub fn notice(font: &Text, icon: &[&str], text: &str, style: &Style, scale: f32) -> Canvas {
  let text = font.ascii_fallbacks(text);
  let px = 14.0 * scale;
  let icon_px = (22.0 * scale).round() as u32;
  let mask = theme_icon(icon, icon_px);
  let (pad_x, pad_y, gap) = ((18.0 * scale).round(), (14.0 * scale).round(), 12.0 * scale);
  let (ascent, line_h) = font.line(px);
  let icon_w = if mask.is_some() {
    icon_px as f32 + gap
  } else {
    0.0
  };
  let width = font.width(&text, px).ceil() + icon_w + 2.0 * pad_x;
  let height = line_h.max(icon_px as f32) + 2.0 * pad_y;
  let mut c = Canvas::new(width as usize, height as usize);
  c.panel((0.0, 0.0, width, height), 8.0 * scale, style, scale);
  if let Some(m) = &mask {
    let y = ((height - icon_px as f32) / 2.0).round() as i32;
    c.mask(pad_x as i32, y, icon_px, m, style.fg);
  }
  let base = (height - line_h) / 2.0 + ascent;
  font.draw(&mut c, pad_x + icon_w, base, &text, px, style.fg);
  c
}

/// One HUD button.
#[derive(Clone, PartialEq)]
pub struct HudButton {
  /// Freedesktop icon names, first found wins.
  pub icon: Vec<&'static str>,
  /// Text beside the icon (the display picker), if any.
  pub text: Option<String>,
  /// Its tooltip: what it does, and the shortcut.
  pub tooltip: String,
  /// Checked (a toggle that's on).
  pub on: bool,
  /// Destructive (drawn in the negative colour).
  pub danger: bool
}

/// The HUD as drawn.
pub struct HudImage {
  pub canvas: Canvas,
  /// The bar's height (a tooltip may hang below it).
  pub bar_h: f32,
  /// Each button's (x, y, w, h) in the image's pixels.
  pub buttons: Vec<(f32, f32, f32, f32)>
}

/// The HUD bar, like a KDE toolbar: `title` over `subtitle`, a separator,
/// the buttons (icons from the theme; checked ones highlighted, `hover`
/// tinted, its tooltip below the bar), another separator before the
/// destructive ones.
pub fn hud(
  font: &Text, title: &str, subtitle: &str, buttons: &[HudButton], hover: Option<usize>,
  style: &Style, scale: f32
) -> HudImage {
  let s = scale;
  let title = font.ascii_fallbacks(title);
  let subtitle = font.ascii_fallbacks(subtitle);
  let (title_px, sub_px, text_px) = (13.0 * s, 11.0 * s, 12.0 * s);
  let (pad, gap, btn_h, btn_w) = (8.0 * s, 2.0 * s, 30.0 * s, 32.0 * s);
  let icon_px = (18.0 * s).round() as u32;
  let bar_h = 44.0 * s;
  let sep = 17.0 * s;
  let title_w = font
    .width(&title, title_px)
    .max(font.width(&subtitle, sub_px))
    .ceil()
    .max(60.0 * s);
  let masks: Vec<Option<Arc<Vec<u8>>>> = buttons
    .iter()
    .map(|b| theme_icon(&b.icon, icon_px))
    .collect();
  // Buttons without an icon (none in the theme) show their tooltip text.
  let labels: Vec<Option<String>> = buttons
    .iter()
    .zip(&masks)
    .map(|(b, m)| {
      b.text
        .clone()
        .or_else(|| m.is_none().then(|| b.tooltip.clone()))
        .map(|t| font.ascii_fallbacks(&t))
    })
    .collect();
  let widths: Vec<f32> = labels
    .iter()
    .zip(&masks)
    .map(|(l, m)| match (l, m) {
      (Some(l), Some(_)) => (icon_px as f32 + 6.0 * s + font.width(l, text_px) + 20.0 * s).ceil(),
      (Some(l), None) => (font.width(l, text_px) + 20.0 * s).ceil(),
      _ => btn_w
    })
    .collect();
  let danger_from = buttons.iter().position(|b| b.danger);
  let mut width = pad + 4.0 * s + title_w + sep;
  for (i, w) in widths.iter().enumerate() {
    if Some(i) == danger_from && i > 0 {
      width += sep - gap;
    }
    width += w + gap;
  }
  width += pad - gap;

  // The tooltip, under its button.
  let tip = hover.and_then(|i| buttons.get(i)).map(|b| {
    let t = font.ascii_fallbacks(&b.tooltip);
    let w = (font.width(&t, text_px) + 16.0 * s).ceil();
    (t, w, (font.line(text_px).1 + 10.0 * s).ceil())
  });
  let height = bar_h + tip.as_ref().map_or(0.0, |t| 6.0 * s + t.2);
  let mut c = Canvas::new(width.ceil() as usize, height.ceil() as usize);
  c.panel((0.0, 0.0, width, bar_h), 6.0 * s, style, s);

  let (t_ascent, t_line) = font.line(title_px);
  let (s_ascent, s_line) = font.line(sub_px);
  let block = t_line + if subtitle.is_empty() { 0.0 } else { s_line };
  let top = (bar_h - block) / 2.0;
  let tx = pad + 4.0 * s;
  font.draw(&mut c, tx, top + t_ascent, &title, title_px, style.fg);
  if !subtitle.is_empty() {
    font.draw(
      &mut c,
      tx,
      top + t_line + s_ascent,
      &subtitle,
      sub_px,
      style.muted
    );
  }
  let separator = |c: &mut Canvas, x: f32| {
    c.round_rect(
      (x + sep / 2.0).round(),
      (bar_h * 0.25).round(),
      s.max(1.0).round(),
      (bar_h * 0.5).round(),
      0.0,
      style.frame
    );
  };
  let mut x = tx + title_w;
  separator(&mut c, x);
  x += sep;
  let y = ((bar_h - btn_h) / 2.0).round();
  let (ascent, line) = font.line(text_px);
  let mut rects = Vec::new();
  for (i, b) in buttons.iter().enumerate() {
    if Some(i) == danger_from && i > 0 {
      separator(&mut c, x - gap);
      x += sep - gap;
    }
    let w = widths[i];
    let hovered = hover == Some(i);
    let fg = if b.on {
      style.checked_fg
    } else if b.danger {
      style.danger
    } else {
      style.fg
    };
    if b.on {
      c.round_rect(x, y, w, btn_h, 4.0 * s, style.checked);
    }
    if hovered {
      let tint = if b.danger {
        Color(style.danger.0, style.danger.1, style.danger.2, 0.25)
      } else {
        style.hover
      };
      c.round_rect(x, y, w, btn_h, 4.0 * s, tint);
    }
    let mut cx = x + (w - widths_content(&labels[i], &masks[i], icon_px, font, text_px, s)) / 2.0;
    if let Some(m) = &masks[i] {
      let iy = (y + (btn_h - icon_px as f32) / 2.0).round() as i32;
      c.mask(cx.round() as i32, iy, icon_px, m, fg);
      cx += icon_px as f32 + 6.0 * s;
    }
    if let Some(l) = &labels[i] {
      font.draw(
        &mut c,
        cx,
        y + (btn_h - line) / 2.0 + ascent,
        l,
        text_px,
        fg
      );
    }
    rects.push((x, y, w, btn_h));
    x += w + gap;
  }

  if let (Some((t, tw, th)), Some(i)) = (tip, hover) {
    let (bx, _, bw, _) = rects[i];
    let tx = (bx + bw / 2.0 - tw / 2.0).clamp(0.0, (width - tw).max(0.0));
    let ty = bar_h + 6.0 * s;
    let tip_style = Style { panel: style.tip, ..*style };
    c.panel((tx, ty, tw, th), 4.0 * s, &tip_style, s);
    font.draw(
      &mut c,
      tx + 8.0 * s,
      ty + (th - line) / 2.0 + ascent,
      &t,
      text_px,
      style.tip_fg
    );
  }
  HudImage { canvas: c, bar_h, buttons: rects }
}

/// The width of a button's icon and text together.
fn widths_content(
  label: &Option<String>, mask: &Option<Arc<Vec<u8>>>, icon_px: u32, font: &Text, px: f32, s: f32
) -> f32 {
  match (label, mask) {
    (Some(l), Some(_)) => icon_px as f32 + 6.0 * s + font.width(l, px),
    (Some(l), None) => font.width(l, px),
    (None, _) => icon_px as f32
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
