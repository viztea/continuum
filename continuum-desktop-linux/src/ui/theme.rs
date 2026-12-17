//! The windows in the desktop's colours, font and corner style (see
//! `look`): gpui-kit's theme is rebuilt from the Plasma colour scheme, and
//! again when it changes.

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;

use crate::look::{Look, Rgb};

pub fn hsla(c: Rgb, alpha: f32) -> Hsla {
  Rgba { r: c.0, g: c.1, b: c.2, a: alpha }.into()
}

pub fn solid(c: Rgb) -> Hsla {
  hsla(c, 1.0)
}

/// Apply `look` to the theme every window draws with.
pub fn apply(look: &Look, cx: &mut App) {
  let mode = if look.dark() {
    ThemeMode::Dark
  } else {
    ThemeMode::Light
  };
  Theme::change(mode, None, cx);
  let p = look.palette.clone();
  let (font, font_px, mono) = (look.font.clone(), look.font_px, look.mono.clone());
  Theme::update(cx, move |t| {
    let (w, v, b, s, head) = (p.window, p.view, p.button, p.selection, p.header);
    // Frames and separators: Breeze draws them at about a fifth of the text
    // colour over the background.
    let frame = w.fg.mix(w.bg, 0.2);
    let hover = |base: Rgb| w.hover.mix(base, 0.18);

    t.font_family = font.into();
    t.font_size = px(font_px.round());
    t.mono_font_family = mono.into();
    t.mono_font_size = px((font_px * 0.95).round());
    t.radius = px(4.);
    t.radius_lg = px(6.);
    t.shadow = false;

    let c = &mut t.colors;
    c.background = solid(w.bg);
    c.foreground = solid(w.fg);
    c.muted = solid(w.bg_alt);
    c.muted_foreground = solid(w.fg_inactive);
    c.border = solid(frame);
    c.window_border = solid(frame);
    c.input = solid(frame);
    c.ring = solid(w.focus);
    c.caret = solid(v.fg);
    c.selection = hsla(s.bg, 0.45);
    c.link = solid(w.link);
    c.link_hover = solid(w.link.mix(w.fg, 0.75));
    c.link_active = solid(w.link);
    c.overlay = hsla(Rgb(0.0, 0.0, 0.0), 0.35);

    c.accent = solid(hover(w.bg));
    c.accent_foreground = solid(w.fg);
    c.popover = solid(v.bg);
    c.popover_foreground = solid(v.fg);

    c.primary = solid(s.bg);
    c.primary_hover = solid(s.bg.mix(s.fg, 0.88));
    c.primary_active = solid(s.bg.mix(Rgb(0.0, 0.0, 0.0), 0.85));
    c.primary_foreground = solid(s.fg);
    c.secondary = solid(b.bg);
    c.secondary_hover = solid(hover(b.bg));
    c.secondary_active = solid(w.hover.mix(b.bg, 0.3));
    c.secondary_foreground = solid(b.fg);
    c.button = solid(b.bg);
    c.button_hover = solid(hover(b.bg));
    c.button_active = solid(w.hover.mix(b.bg, 0.3));
    c.button_foreground = solid(b.fg);
    c.button_primary = solid(s.bg);
    c.button_primary_hover = solid(s.bg.mix(s.fg, 0.88));
    c.button_primary_active = solid(s.bg.mix(Rgb(0.0, 0.0, 0.0), 0.85));
    c.button_primary_foreground = solid(s.fg);

    c.danger = solid(w.negative);
    c.danger_hover = solid(w.negative.mix(w.fg, 0.85));
    c.danger_active = solid(w.negative.mix(Rgb(0.0, 0.0, 0.0), 0.85));
    c.danger_foreground = solid(Rgb(1.0, 1.0, 1.0));
    c.warning = solid(w.neutral);
    c.warning_foreground = solid(Rgb(0.0, 0.0, 0.0));
    c.success = solid(w.positive);
    c.success_foreground = solid(Rgb(1.0, 1.0, 1.0));
    c.info = solid(w.link);
    c.info_foreground = solid(Rgb(1.0, 1.0, 1.0));

    c.list = solid(v.bg);
    c.list_even = solid(v.bg_alt);
    c.list_head = solid(v.bg);
    c.list_hover = hsla(s.bg, 0.18);
    c.list_active = hsla(s.bg, 0.32);
    c.list_active_border = solid(s.bg);
    c.table = solid(v.bg);
    c.table_even = solid(v.bg_alt);
    c.table_hover = hsla(s.bg, 0.18);
    c.table_active = hsla(s.bg, 0.32);
    c.table_active_border = solid(s.bg);
    c.table_head = solid(head.bg);
    c.table_head_foreground = solid(head.fg);
    c.table_row_border = solid(v.fg.mix(v.bg, 0.1));

    // Settings: the sidebar on the window colour, groups as View cards.
    c.sidebar = solid(w.bg);
    c.sidebar_foreground = solid(w.fg);
    c.sidebar_border = solid(frame);
    c.sidebar_accent = solid(s.bg);
    c.sidebar_accent_foreground = solid(s.fg);
    c.sidebar_primary = solid(s.bg);
    c.sidebar_primary_foreground = solid(s.fg);
    c.group_box = solid(v.bg);
    c.group_box_foreground = solid(v.fg);
    c.description_list_label = solid(w.bg_alt);
    c.description_list_label_foreground = solid(w.fg_inactive);

    c.switch = solid(v.fg.mix(v.bg, 0.42));
    c.switch_thumb = solid(b.bg);
    c.slider_bar = solid(s.bg);
    c.slider_thumb = solid(b.bg);
    c.progress_bar = solid(s.bg);
    c.scrollbar = hsla(w.bg, 0.0);
    c.scrollbar_thumb = solid(w.fg.mix(w.bg, 0.35));
    c.scrollbar_thumb_hover = solid(w.fg.mix(w.bg, 0.55));
    c.skeleton = solid(w.bg_alt);
    c.drag_border = solid(s.bg);
    c.drop_target = hsla(s.bg, 0.25);

    c.title_bar = solid(head.bg);
    c.title_bar_border = solid(frame);
    c.status_bar = solid(w.bg);
    c.status_bar_border = solid(frame);
    c.tab_bar = solid(head.bg);
    c.tab = solid(head.bg);
    c.tab_active = solid(w.bg);
    c.tab_active_foreground = solid(w.fg);
    c.tab_foreground = solid(w.fg_inactive);
    c.accordion = solid(v.bg);
  });
  cx.refresh_windows();
}
