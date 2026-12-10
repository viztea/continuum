//! Icons from the desktop's icon theme (see `look`), with gpui-kit's
//! bundled Lucide icons where the theme has none.

use gpui_kit::component::Icon;
use gpui_kit::*;

use crate::look;

/// A single-colour icon, tinted like text: the first of the freedesktop
/// `names` the icon themes have, else the bundled `fallback`.
pub fn icon(names: &[&str], fallback: &str) -> Icon {
  match look::first_icon(names, 16, true).and_then(|p| look::icon_bytes(&p)) {
    Some(bytes) => Icon::default().data(&bytes),
    None => Icon::default().path(format!("icons/{fallback}.svg"))
  }
}

/// A larger icon (list rows, placeholders) at `size` px: in colour when the
/// theme draws it in colour, tinted with `tint` when it draws it in the
/// text colour (as Breeze does its action icons), else the bundled
/// `fallback`.
pub fn picture(names: &[&str], size: f32, tint: Hsla, fallback: &str) -> AnyElement {
  let path = look::first_icon(names, size as u32, false);
  let bytes = path.as_deref().and_then(look::icon_bytes);
  match (path, bytes) {
    (Some(path), Some(bytes)) if !one_colour(&bytes) => {
      img(path).size(px(size)).flex_none().into_any_element()
    }
    (Some(_), Some(bytes)) => Icon::default()
      .data(&bytes)
      .size(px(size))
      .text_color(tint)
      .into_any_element(),
    _ => Icon::default()
      .path(format!("icons/{fallback}.svg"))
      .size(px(size * 0.85))
      .text_color(tint)
      .into_any_element()
  }
}

/// An SVG drawn in the text colour (KDE's stylesheet class or CSS's
/// `currentColor`).
fn one_colour(svg: &[u8]) -> bool {
  let has = |needle: &[u8]| svg.windows(needle.len()).any(|w| w == needle);
  svg.starts_with(b"<") && (has(b"ColorScheme-Text") || has(b"currentColor"))
}

pub fn connect() -> Icon {
  icon(&["network-connect", "list-add"], "plus")
}

pub fn refresh() -> Icon {
  icon(&["view-refresh"], "refresh-cw")
}

pub fn configure() -> Icon {
  icon(
    &["configure", "settings-configure", "preferences-system"],
    "settings"
  )
}

pub fn menu() -> Icon {
  icon(&["application-menu", "open-menu"], "menu")
}

pub fn forget() -> Icon {
  icon(
    &["edit-delete-remove", "edit-delete", "list-remove"],
    "trash-2"
  )
}

pub fn close() -> Icon {
  icon(&["window-close", "dialog-close"], "x")
}
