//! The host's recent log lines, for troubleshooting.

use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::*;

use super::core;

pub struct LogView {
  scroll: UniformListScrollHandle,
  /// Lines shown last time: follow new ones to the bottom.
  shown: usize,
  _subscriptions: Vec<Subscription>
}

impl LogView {
  pub fn build(_: &mut Window, cx: &mut App) -> Entity<Self> {
    cx.new(|cx| Self {
      scroll: UniformListScrollHandle::new(),
      shown: 0,
      _subscriptions: vec![cx.observe(&core(cx).model.clone(), |_: &mut Self, _, cx| cx.notify())]
    })
  }
}

impl Render for LogView {
  fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let lines = core(cx).model.read(cx).host.log.clone();
    if lines.len() != self.shown {
      self.shown = lines.len();
      self
        .scroll
        .scroll_to_item(lines.len().saturating_sub(1), ScrollStrategy::Bottom);
    }
    let all = lines.join("\n");
    let count = lines.len();
    v_flex()
      .size_full()
      .bg(cx.theme().background)
      .p_2()
      .gap_2()
      .child(
        uniform_list("log", count, move |range, _, _| {
          range
            .map(|i| {
              div()
                .font_family("monospace")
                .text_xs()
                .whitespace_nowrap()
                .child(lines[i].clone())
            })
            .collect()
        })
        .track_scroll(&self.scroll)
        .flex_1()
      )
      .child(
        h_flex().justify_end().child(
          Button::new("copy-all")
            .label("Copy All")
            .on_click(move |_, _, _| super::copy(all.clone()))
        )
      )
  }
}
