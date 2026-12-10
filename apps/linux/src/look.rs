//! The desktop's look as KDE Plasma keeps it, for the windows and the
//! stream overlay to follow: the colour scheme (and accent colour), the UI
//! and fixed-width fonts and the icon theme, from `kdeglobals`. Without a
//! colour scheme there (a fresh Plasma, or another desktop), Breeze Light,
//! or Breeze Dark when the desktop prefers dark. Icons are looked up the
//! freedesktop way: the icon theme, the themes it inherits, Breeze,
//! hicolor.
//!
//! Reloaded when `kdeglobals` changes (see [`current`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime};

/// Straight sRGB, 0..1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgb(pub f32, pub f32, pub f32);

impl Rgb {
  fn from_u8(r: u8, g: u8, b: u8) -> Self {
    Self(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0)
  }

  /// `self` over `other`, `t` of the way (0: other, 1: self).
  pub fn mix(self, other: Rgb, t: f32) -> Rgb {
    Rgb(
      other.0 + (self.0 - other.0) * t,
      other.1 + (self.1 - other.1) * t,
      other.2 + (self.2 - other.2) * t
    )
  }

  /// Relative luminance (WCAG).
  pub fn luminance(self) -> f32 {
    let lin = |c: f32| {
      if c <= 0.04045 {
        c / 12.92
      } else {
        ((c + 0.055) / 1.055).powf(2.4)
      }
    };
    0.2126 * lin(self.0) + 0.7152 * lin(self.1) + 0.0722 * lin(self.2)
  }
}

/// One of a colour scheme's sets (Window, View, Button, Selection, ...).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Set {
  pub bg: Rgb,
  pub bg_alt: Rgb,
  pub fg: Rgb,
  pub fg_inactive: Rgb,
  pub link: Rgb,
  pub negative: Rgb,
  pub neutral: Rgb,
  pub positive: Rgb,
  pub focus: Rgb,
  pub hover: Rgb
}

#[derive(Clone, Debug, PartialEq)]
pub struct Palette {
  pub window: Set,
  pub view: Set,
  pub button: Set,
  pub selection: Set,
  pub tooltip: Set,
  /// Toolbars and headers (Plasma 5.20 and later; the Window set before).
  pub header: Set
}

impl Palette {
  pub fn dark(&self) -> bool {
    self.window.bg.luminance() < 0.18
  }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Look {
  pub palette: Palette,
  /// The UI font family and its size in pixels (Plasma's points at 96 dpi).
  pub font: String,
  pub font_px: f32,
  /// The fixed-width font family.
  pub mono: String,
  pub icon_theme: String
}

impl Look {
  pub fn dark(&self) -> bool {
    self.palette.dark()
  }
}

/// The current look, reloaded at most every 2 s when `kdeglobals` has
/// changed since. The second value counts reloads, so callers can tell a
/// new look from the one they have.
pub fn current() -> (Arc<Look>, u64) {
  struct Cached {
    look: Arc<Look>,
    stamp: Option<SystemTime>,
    checked: Instant,
    generation: u64
  }
  static CACHE: Mutex<Option<Cached>> = Mutex::new(None);
  let mut cache = CACHE.lock().unwrap();
  if let Some(c) = cache.as_mut() {
    if c.checked.elapsed().as_secs() < 2 {
      return (c.look.clone(), c.generation);
    }
    c.checked = Instant::now();
    let stamp = stamp();
    if stamp == c.stamp {
      return (c.look.clone(), c.generation);
    }
    c.stamp = stamp;
    let look = Arc::new(load());
    if *look != *c.look {
      log::info!("the desktop's look changed");
      c.look = look;
      c.generation += 1;
      ICONS.lock().unwrap().clear();
    }
    return (c.look.clone(), c.generation);
  }
  let look = Arc::new(load());
  *cache = Some(Cached {
    look: look.clone(),
    stamp: stamp(),
    checked: Instant::now(),
    generation: 0
  });
  (look, 0)
}

fn config_home() -> PathBuf {
  std::env::var_os("XDG_CONFIG_HOME")
    .map(PathBuf::from)
    .filter(|p| p.is_absolute())
    .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
    .unwrap_or_default()
}

fn config_dirs() -> Vec<PathBuf> {
  std::env::var("XDG_CONFIG_DIRS")
    .ok()
    .filter(|v| !v.is_empty())
    .unwrap_or_else(|| "/etc/xdg".into())
    .split(':')
    .map(PathBuf::from)
    .collect()
}

fn data_dirs() -> Vec<PathBuf> {
  let home = std::env::var_os("XDG_DATA_HOME")
    .map(PathBuf::from)
    .filter(|p| p.is_absolute())
    .or_else(|| dirs::home_dir().map(|h| h.join(".local/share")));
  let system = std::env::var("XDG_DATA_DIRS")
    .ok()
    .filter(|v| !v.is_empty())
    .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
  home
    .into_iter()
    .chain(system.split(':').map(PathBuf::from))
    .collect()
}

fn stamp() -> Option<SystemTime> {
  std::fs::metadata(config_home().join("kdeglobals"))
    .and_then(|m| m.modified())
    .ok()
}

/// An INI file as KConfig writes it: section → key → value. Keys lose
/// their `[$e]`/locale suffixes.
type Ini = HashMap<String, HashMap<String, String>>;

fn parse_ini(text: &str, into: &mut Ini) {
  let mut section = String::new();
  for line in text.lines() {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
      continue;
    }
    if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
      // KConfig nests groups as [A][B].
      section = name.replace("][", "/");
      continue;
    }
    if let Some((key, value)) = line.split_once('=') {
      let key = key.split('[').next().unwrap_or(key).trim();
      into
        .entry(section.clone())
        .or_default()
        .insert(key.to_string(), value.trim().to_string());
    }
  }
}

fn read_ini(paths: impl IntoIterator<Item = PathBuf>) -> Ini {
  let mut ini = Ini::new();
  for p in paths {
    if let Ok(text) = std::fs::read_to_string(&p) {
      parse_ini(&text, &mut ini);
    }
  }
  ini
}

/// "r,g,b", "r,g,b,a" or "#rrggbb".
fn parse_color(v: &str) -> Option<Rgb> {
  let v = v.trim();
  if let Some(hex) = v.strip_prefix('#') {
    let n = u32::from_str_radix(hex.get(hex.len().checked_sub(6)?..)?, 16).ok()?;
    return Some(Rgb::from_u8((n >> 16) as u8, (n >> 8) as u8, n as u8));
  }
  let mut parts = v.split(',').map(|p| p.trim().parse::<u8>());
  let (r, g, b) = (
    parts.next()?.ok()?,
    parts.next()?.ok()?,
    parts.next()?.ok()?
  );
  Some(Rgb::from_u8(r, g, b))
}

/// Breeze Light's and Breeze Dark's sets, for anything a scheme leaves out.
fn breeze(dark: bool) -> Palette {
  let c = |r, g, b| Rgb::from_u8(r, g, b);
  let common = |bg: Rgb, bg_alt: Rgb, fg: Rgb, fg_inactive: Rgb| Set {
    bg,
    bg_alt,
    fg,
    fg_inactive,
    link: if dark {
      c(29, 153, 243)
    } else {
      c(41, 128, 185)
    },
    negative: c(218, 68, 83),
    neutral: c(246, 116, 0),
    positive: c(39, 174, 96),
    focus: c(61, 174, 233),
    hover: c(61, 174, 233)
  };
  if dark {
    let window = common(
      c(32, 35, 38),
      c(41, 44, 48),
      c(252, 252, 252),
      c(161, 169, 177)
    );
    Palette {
      window,
      view: common(
        c(20, 22, 24),
        c(29, 31, 34),
        c(252, 252, 252),
        c(161, 169, 177)
      ),
      button: common(
        c(41, 44, 48),
        c(38, 41, 44),
        c(252, 252, 252),
        c(161, 169, 177)
      ),
      selection: common(
        c(61, 174, 233),
        c(30, 87, 116),
        c(252, 252, 252),
        c(161, 169, 177)
      ),
      tooltip: common(
        c(41, 44, 48),
        c(32, 35, 38),
        c(252, 252, 252),
        c(161, 169, 177)
      ),
      header: common(
        c(41, 44, 48),
        c(32, 35, 38),
        c(252, 252, 252),
        c(161, 169, 177)
      )
    }
  } else {
    let window = common(
      c(239, 240, 241),
      c(227, 229, 231),
      c(35, 38, 41),
      c(112, 125, 138)
    );
    Palette {
      window,
      view: common(
        c(255, 255, 255),
        c(247, 247, 247),
        c(35, 38, 41),
        c(112, 125, 138)
      ),
      button: common(
        c(252, 252, 252),
        c(163, 212, 250),
        c(35, 38, 41),
        c(112, 125, 138)
      ),
      selection: common(
        c(61, 174, 233),
        c(163, 212, 250),
        c(255, 255, 255),
        c(112, 125, 138)
      ),
      tooltip: common(
        c(247, 247, 247),
        c(239, 240, 241),
        c(35, 38, 41),
        c(112, 125, 138)
      ),
      header: common(
        c(222, 224, 226),
        c(239, 240, 241),
        c(35, 38, 41),
        c(112, 125, 138)
      )
    }
  }
}

fn read_set(ini: &Ini, name: &str, fallback: Set) -> Option<Set> {
  let s = ini.get(&format!("Colors:{name}"))?;
  let get = |k: &str, d: Rgb| s.get(k).and_then(|v| parse_color(v)).unwrap_or(d);
  let bg = get("BackgroundNormal", fallback.bg);
  Some(Set {
    bg,
    bg_alt: get("BackgroundAlternate", bg),
    fg: get("ForegroundNormal", fallback.fg),
    fg_inactive: get("ForegroundInactive", fallback.fg_inactive),
    link: get("ForegroundLink", fallback.link),
    negative: get("ForegroundNegative", fallback.negative),
    neutral: get("ForegroundNeutral", fallback.neutral),
    positive: get("ForegroundPositive", fallback.positive),
    focus: get("DecorationFocus", fallback.focus),
    hover: get("DecorationHover", fallback.hover)
  })
}

/// The desktop asks for dark (the portal's `color-scheme` preference, as
/// GNOME and Plasma both set it).
fn prefers_dark() -> bool {
  std::process::Command::new("gdbus")
    .args([
      "call",
      "--session",
      "--timeout",
      "1",
      "--dest",
      "org.freedesktop.portal.Desktop",
      "--object-path",
      "/org/freedesktop/portal/desktop",
      "--method",
      "org.freedesktop.portal.Settings.ReadOne",
      "org.freedesktop.appearance",
      "color-scheme"
    ])
    .output()
    .ok()
    .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("uint32 1"))
}

fn palette(ini: &Ini) -> Palette {
  // A scheme named but not written out: read its file.
  let mut ini = ini.clone();
  if !ini.contains_key("Colors:Window") &&
    let Some(name) = ini
      .get("General")
      .and_then(|g| g.get("ColorScheme"))
      .cloned()
  {
    let file = data_dirs()
      .into_iter()
      .map(|d| d.join("color-schemes").join(format!("{name}.colors")))
      .find(|p| p.exists());
    if let Some(file) = file {
      parse_ini(&std::fs::read_to_string(file).unwrap_or_default(), &mut ini);
    }
  }
  let base = if ini.contains_key("Colors:Window") {
    let window_bg = ini
      .get("Colors:Window")
      .and_then(|s| s.get("BackgroundNormal"))
      .and_then(|v| parse_color(v));
    breeze(window_bg.is_some_and(|c| c.luminance() < 0.18))
  } else {
    breeze(prefers_dark())
  };
  let window = read_set(&ini, "Window", base.window).unwrap_or(base.window);
  let mut p = Palette {
    window,
    view: read_set(&ini, "View", base.view).unwrap_or(base.view),
    button: read_set(&ini, "Button", base.button).unwrap_or(base.button),
    selection: read_set(&ini, "Selection", base.selection).unwrap_or(base.selection),
    tooltip: read_set(&ini, "Tooltip", base.tooltip).unwrap_or(base.tooltip),
    header: read_set(&ini, "Header", window).unwrap_or(window)
  };
  // An accent colour recolours the highlights, as Plasma does.
  if let Some(accent) = ini
    .get("General")
    .and_then(|g| g.get("AccentColor"))
    .and_then(|v| parse_color(v))
  {
    p.selection.bg = accent;
    p.selection.fg = if accent.luminance() > 0.45 {
      Rgb(0.0, 0.0, 0.0)
    } else {
      Rgb(1.0, 1.0, 1.0)
    };
    for set in [
      &mut p.window,
      &mut p.view,
      &mut p.button,
      &mut p.selection,
      &mut p.tooltip,
      &mut p.header
    ] {
      set.focus = accent;
      set.hover = accent;
    }
  }
  p
}

/// "Noto Sans,10,-1,5,400,0,0,0,0,0,0,0,0,0,0,1": the family and points.
fn parse_font(v: &str) -> Option<(String, f32)> {
  let mut parts = v.split(',');
  let family = parts.next()?.trim().to_string();
  let points = parts.next()?.trim().parse::<f32>().ok()?;
  (!family.is_empty() && points > 0.0).then_some((family, points))
}

pub fn load() -> Look {
  let ini = read_ini(
    config_dirs()
      .into_iter()
      .rev()
      .map(|d| d.join("kdeglobals"))
      .chain([config_home().join("kdeglobals")])
  );
  let general = ini.get("General");
  let (font, points) = general
    .and_then(|g| g.get("font"))
    .and_then(|v| parse_font(v))
    .unwrap_or_else(|| ("Noto Sans".into(), 10.0));
  let mono = general
    .and_then(|g| g.get("fixed"))
    .and_then(|v| parse_font(v))
    .map_or_else(|| "monospace".to_string(), |f| f.0);
  let palette = palette(&ini);
  let icon_theme = ini
    .get("Icons")
    .and_then(|i| i.get("Theme"))
    .cloned()
    .unwrap_or_else(|| {
      if palette.dark() {
        "breeze-dark"
      } else {
        "breeze"
      }
      .into()
    });
  Look {
    font,
    font_px: points * 96.0 / 72.0,
    mono,
    palette,
    icon_theme
  }
}

// MARK: icons

/// A theme's directories: (path relative to the theme, nominal size,
/// scalable).
struct Theme {
  roots: Vec<PathBuf>,
  dirs: Vec<(String, u32, bool)>,
  inherits: Vec<String>
}

fn theme(name: &str) -> Option<Arc<Theme>> {
  static THEMES: OnceLock<Mutex<HashMap<String, Option<Arc<Theme>>>>> = OnceLock::new();
  let themes = THEMES.get_or_init(Default::default);
  if let Some(t) = themes.lock().unwrap().get(name) {
    return t.clone();
  }
  let mut bases: Vec<PathBuf> = data_dirs().into_iter().map(|d| d.join("icons")).collect();
  if let Some(home) = dirs::home_dir() {
    bases.insert(1, home.join(".icons"));
  }
  let roots: Vec<PathBuf> = bases
    .iter()
    .map(|b| b.join(name))
    .filter(|p| p.is_dir())
    .collect();
  let index = roots
    .iter()
    .map(|r| r.join("index.theme"))
    .find(|p| p.exists());
  let t = index.map(|index| {
    let ini = read_ini([index]);
    let main = ini.get("Icon Theme");
    let list = |k: &str| -> Vec<String> {
      main
        .and_then(|m| m.get(k))
        .map(|v| {
          v.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
        })
        .unwrap_or_default()
    };
    let mut dirs: Vec<(String, u32, bool)> = Vec::new();
    for d in list("Directories")
      .into_iter()
      .chain(list("ScaledDirectories"))
    {
      let Some(info) = ini.get(&d) else { continue };
      let scale: u32 = info.get("Scale").and_then(|s| s.parse().ok()).unwrap_or(1);
      if scale != 1 || dirs.iter().any(|(n, ..)| *n == d) {
        continue;
      }
      let size = info.get("Size").and_then(|s| s.parse().ok()).unwrap_or(16);
      let scalable = info.get("Type").is_some_and(|t| t == "Scalable");
      dirs.push((d, size, scalable));
    }
    Arc::new(Theme { roots, dirs, inherits: list("Inherits") })
  });
  themes.lock().unwrap().insert(name.to_string(), t.clone());
  t
}

/// The icon theme and everything it falls back to, in lookup order.
fn chain(look: &Look) -> Vec<Arc<Theme>> {
  let mut names = vec![look.icon_theme.clone()];
  let mut i = 0;
  while i < names.len() && i < 16 {
    if let Some(t) = theme(&names[i]) {
      for n in &t.inherits {
        if !names.contains(n) {
          names.push(n.clone());
        }
      }
    }
    i += 1;
  }
  for n in [
    if look.dark() { "breeze-dark" } else { "breeze" },
    "breeze",
    "hicolor"
  ] {
    if !names.iter().any(|x| x == n) {
      names.push(n.into());
    }
  }
  names.iter().filter_map(|n| theme(n)).collect()
}

/// An SVG drawn in the text colour (KDE's stylesheet class or CSS's
/// `currentColor`), so it can be tinted like text.
pub fn one_colour(svg: &[u8]) -> bool {
  let has = |needle: &[u8]| svg.windows(needle.len()).any(|w| w == needle);
  svg.starts_with(b"<") && (has(b"ColorScheme-Text") || has(b"currentColor"))
}

/// `svg_only`: a one-colour SVG, to tint (themes like kora draw some
/// action icons in colour; those are passed over for the next theme's).
fn find_in(theme: &Theme, name: &str, size: u32, svg_only: bool) -> Option<PathBuf> {
  let exts: &[&str] = if svg_only { &["svg"] } else { &["svg", "png"] };
  // Closest size first (in colour, the closest at or above it: themes
  // often draw their small sizes in one colour); scalable directories count
  // as their nominal size.
  let mut dirs: Vec<&(String, u32, bool)> = theme.dirs.iter().collect();
  dirs.sort_by_key(|(_, s, scalable)| (!svg_only && *s < size, s.abs_diff(size), !*scalable));
  for (dir, ..) in dirs {
    for root in &theme.roots {
      for ext in exts {
        let p = root.join(dir).join(format!("{name}.{ext}"));
        if p.exists() && (!svg_only || icon_bytes(&p).is_some_and(|b| one_colour(&b))) {
          return Some(p);
        }
      }
    }
  }
  None
}

type IconCache = HashMap<(String, u32, bool), Option<PathBuf>>;
static ICONS: std::sync::LazyLock<Mutex<IconCache>> = std::sync::LazyLock::new(Default::default);

/// An icon's file for drawing at `size` px. `symbolic`: an SVG to tint
/// (the name as KDE applications ask for it, then `<name>-symbolic`);
/// otherwise SVG or PNG, in colour.
pub fn icon(name: &str, size: u32, symbolic: bool) -> Option<PathBuf> {
  let key = (name.to_string(), size, symbolic);
  if let Some(p) = ICONS.lock().unwrap().get(&key) {
    return p.clone();
  }
  let (look, _) = current();
  let themes = chain(&look);
  let names: Vec<String> = if symbolic {
    vec![name.to_string(), format!("{name}-symbolic")]
  } else {
    vec![name.to_string()]
  };
  let found = themes
    .iter()
    .find_map(|t| names.iter().find_map(|n| find_in(t, n, size, symbolic)));
  ICONS.lock().unwrap().insert(key, found.clone());
  found
}

/// The first of `names` the icon themes have.
pub fn first_icon(names: &[&str], size: u32, symbolic: bool) -> Option<PathBuf> {
  names.iter().find_map(|n| icon(n, size, symbolic))
}

/// An icon file's bytes.
pub fn icon_bytes(path: &Path) -> Option<Arc<[u8]>> {
  static BYTES: OnceLock<Mutex<HashMap<PathBuf, Arc<[u8]>>>> = OnceLock::new();
  let cache = BYTES.get_or_init(Default::default);
  if let Some(b) = cache.lock().unwrap().get(path) {
    return Some(b.clone());
  }
  let bytes: Arc<[u8]> = std::fs::read(path).ok()?.into();
  cache
    .lock()
    .unwrap()
    .insert(path.to_path_buf(), bytes.clone());
  Some(bytes)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn reads_kdeglobals() {
    let mut ini = Ini::new();
    parse_ini(
      r"[General]
font=Inter,11,-1,5,400,0,0,0,0,0
fixed=Hack,10,-1
AccentColor=255,0,0
[Colors:Window]
BackgroundNormal=51,50,48
ForegroundNormal=255,255,255
[Colors:View][Inactive]
BackgroundNormal=1,2,3
[Icons]
Theme[$e]=kora
",
      &mut ini
    );
    assert_eq!(ini["Icons"]["Theme"], "kora");
    assert!(ini.contains_key("Colors:View/Inactive"));
    let p = palette(&ini);
    assert!(p.dark());
    assert_eq!(p.window.bg, Rgb::from_u8(51, 50, 48));
    assert_eq!(p.selection.bg, Rgb::from_u8(255, 0, 0));
    assert_eq!(p.view.focus, Rgb::from_u8(255, 0, 0));
    // Header falls back to Window.
    assert_eq!(p.header.bg, p.window.bg);
    assert_eq!(
      parse_font(&ini["General"]["font"]),
      Some(("Inter".into(), 11.0))
    );
  }

  #[test]
  fn colours() {
    assert_eq!(parse_color("#3daee9"), Some(Rgb::from_u8(0x3d, 0xae, 0xe9)));
    assert_eq!(parse_color("1, 2, 3, 128"), Some(Rgb::from_u8(1, 2, 3)));
    assert_eq!(parse_color("nope"), None);
    assert!(breeze(true).dark());
    assert!(!breeze(false).dark());
  }
}
