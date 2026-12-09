//! The home window: hosts found on the network and recent ones; connect by
//! name or address; the hosting status.

use std::sync::OnceLock;
use std::time::Instant;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Escape, Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{HostRow, core};

pub struct HomeView {
  /// The window's own focus, so its shortcuts work with nothing else
  /// focused.
  focus: FocusHandle,
  input: Entity<InputState>,
  asking: bool,
  /// The host chosen with the arrow keys, by address (the list is rebuilt
  /// as hosts come and go).
  selected: Option<String>,
  _subscriptions: Vec<Subscription>
}

impl HomeView {
  pub fn build(window: &mut Window, cx: &mut App) -> Entity<Self> {
    window.on_window_should_close(cx, |_, cx| {
      super::home_closed(cx);
      true
    });
    cx.new(|cx| {
      let input = cx.new(|cx| {
        InputState::new(window, cx)
          .placeholder("Name or address, e.g. desk-pc or 192.168.1.20:9870")
      });
      let subscriptions = vec![
        cx.observe(&core(cx).model.clone(), |_: &mut Self, _, cx| cx.notify()),
        cx.subscribe_in(&input, window, |this, input, e: &InputEvent, _, cx| {
          if let InputEvent::PressEnter { .. } = e {
            let address = input.read(cx).value().to_string();
            this.asking = false;
            super::connect(&address, None, cx);
          }
        }),
      ];
      // The connecting indicator pulses: 15 frames a second is plenty.
      cx.spawn(async move |this, cx| {
        loop {
          cx.background_executor()
            .timer(std::time::Duration::from_millis(66))
            .await;
          let alive = this.update(cx, |_, cx| {
            if core(cx).phase == super::Phase::Connecting {
              cx.notify();
            }
          });
          if alive.is_err() {
            break;
          }
        }
      })
      .detach();
      let focus = cx.focus_handle();
      window.focus(&focus, cx);
      Self {
        focus,
        input,
        asking: false,
        selected: None,
        _subscriptions: subscriptions
      }
    })
  }
}

fn white(alpha: f32) -> Hsla {
  hsla(0., 0., 1., alpha)
}

/// A small monitor in the app icon's colours.
fn monitor() -> impl IntoElement {
  v_flex()
    .items_center()
    .gap(px(1.))
    .child(
      div()
        .w(px(34.))
        .h(px(21.))
        .rounded(px(5.))
        .p(px(3.))
        .bg(linear_gradient(
          135.,
          linear_color_stop(rgb(0x5b8cff), 0.),
          linear_color_stop(rgb(0xb05bff), 1.)
        ))
        .child(div().size_full().rounded(px(3.)).bg(rgb(0x111522)))
    )
    .child(div().w(px(12.)).h(px(4.)).rounded(px(2.)).bg(rgb(0x5b6ca0)))
}

fn host_card(ix: usize, row: &HostRow, enabled: bool, selected: bool) -> AnyElement {
  if row.header {
    return div()
      .pt_2()
      .pb_1()
      .px(px(6.))
      .text_xs()
      .font_weight(FontWeight::SEMIBOLD)
      .text_color(white(0.55))
      .child(row.name.clone())
      .into_any_element();
  }
  let (name, address) = (row.name.clone(), row.address.clone());
  let forget_address = row.address.clone();
  h_flex()
    .id(("host", ix))
    .gap_3()
    .px(px(14.))
    .h(px(64.))
    .rounded(px(12.))
    .bg(white(0.05))
    .border_1()
    .border_color(white(0.07))
    .when(selected, |el| {
      el.bg(hsla(0.62, 1., 0.62, 0.20))
        .border_color(hsla(0.62, 1., 0.70, 0.9))
    })
    .when(enabled, |el| {
      el.cursor_pointer()
        .hover(|s| s.bg(white(0.13)).border_color(white(0.19)))
        .on_click(move |_, _, cx| super::connect(&address, Some(&name), cx))
    })
    .child(monitor())
    .child(
      v_flex()
        .flex_1()
        .min_w_0()
        .gap(px(2.))
        .child(
          div()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(white(1.))
            .truncate()
            .child(row.name.clone())
        )
        .child(
          div()
            .text_xs()
            .text_color(white(0.55))
            .truncate()
            .child(row.detail.clone())
        )
    )
    .when(row.this_pc, |el| {
      el.child(
        div()
          .px_2()
          .py(px(2.))
          .rounded_full()
          .bg(white(0.10))
          .text_xs()
          .text_color(white(0.75))
          .child("This PC")
      )
    })
    .when(!row.recent && !row.this_pc, |el| {
      el.child(div().size(px(8.)).rounded_full().bg(rgb(0x3ddc84)))
    })
    .when(row.recent, |el| {
      el.child(
        Button::new(("forget", ix))
          .label("Forget")
          .on_click(move |_, _, cx| {
            cx.stop_propagation();
            super::forget_recent(&forget_address);
          })
      )
    })
    .child(div().text_xl().text_color(white(0.35)).child("›"))
    .into_any_element()
}

impl HomeView {
  /// Move the arrow-key choice by `step` hosts (headers skipped).
  fn step(&mut self, step: isize, cx: &mut Context<Self>) {
    let hosts: Vec<String> = core(cx)
      .model
      .read(cx)
      .hosts
      .iter()
      .filter(|r| !r.header)
      .map(|r| r.address.clone())
      .collect();
    if hosts.is_empty() {
      return;
    }
    let at = self
      .selected
      .as_ref()
      .and_then(|a| hosts.iter().position(|h| h == a));
    let next = match at {
      Some(i) => (i as isize + step).clamp(0, hosts.len() as isize - 1) as usize,
      None if step > 0 => 0,
      None => hosts.len() - 1
    };
    self.selected = Some(hosts[next].clone());
    cx.notify();
  }

  fn connect_selected(&mut self, cx: &mut Context<Self>) {
    let Some(address) = &self.selected else {
      return;
    };
    let row = core(cx)
      .model
      .read(cx)
      .hosts
      .iter()
      .find(|r| !r.header && &r.address == address)
      .map(|r| (r.address.clone(), r.name.clone()));
    if let Some((address, name)) = row {
      super::connect(&address, Some(&name), cx);
    }
  }

  fn ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.asking = true;
    self.input.update(cx, |i, cx| i.focus(window, cx));
    cx.notify();
  }
}

impl Render for HomeView {
  fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let m = core(cx).model.read(cx);
    let (hosts, subtitle, error, status, hosting, hosting_state) = (
      m.hosts.clone(),
      m.subtitle.clone(),
      m.error.clone(),
      m.status.clone(),
      m.hosting.clone(),
      m.hosting_state
    );
    let idle = status.is_empty();

    let header = h_flex()
      .gap_2()
      .child(
        v_flex()
          .flex_1()
          .child(
            div()
              .text_2xl()
              .font_weight(FontWeight::BOLD)
              .text_color(white(1.))
              .child("Continuum")
          )
          .child(div().text_xs().text_color(white(0.55)).child(subtitle))
      )
      .child(
        Button::new("connect")
          .primary()
          .label("Connect…")
          .on_click(cx.listener(|this, _, window, cx| {
            if this.asking {
              this.asking = false;
              window.focus(&this.focus, cx);
              cx.notify();
            } else {
              this.ask(window, cx);
            }
          }))
      )
      .child(
        Button::new("refresh")
          .label("Refresh")
          .on_click(|_, _, cx| super::refresh_hosts(cx))
      )
      .child(
        Button::new("settings")
          .label("Settings")
          .on_click(|_, _, cx| super::open_settings(None, cx))
      )
      .child(
        Button::new("quit")
          .label("Quit")
          .on_click(|_, _, cx| super::quit(cx))
      );

    let address_row = self.asking.then(|| {
      h_flex()
        .gap_2()
        .p_2()
        .rounded(px(12.))
        .bg(white(0.07))
        .border_1()
        .border_color(white(0.10))
        .child(div().flex_1().child(Input::new(&self.input)))
        .child(
          Button::new("go")
            .primary()
            .label("Connect")
            .on_click(cx.listener(|this, _, _, cx| {
              let address = this.input.read(cx).value().to_string();
              this.asking = false;
              super::connect(&address, None, cx);
            }))
        )
    });

    let error_banner = (!error.is_empty()).then(|| {
      h_flex()
        .gap_3()
        .p_3()
        .rounded(px(12.))
        .bg(hsla(0., 0.66, 0.56, 0.20))
        .border_1()
        .border_color(hsla(0., 0.66, 0.56, 0.40))
        .child(div().flex_1().text_sm().text_color(white(1.)).child(error))
        .child(
          Button::new("dismiss")
            .label("Dismiss")
            .on_click(|_, _, cx| super::dismiss_error(cx))
        )
    });

    let status_line = (!idle).then(|| {
      static START: OnceLock<Instant> = OnceLock::new();
      let t = START.get_or_init(Instant::now).elapsed().as_secs_f32();
      h_flex()
        .gap_3()
        .px_3()
        .h(px(34.))
        .rounded(px(12.))
        .bg(hsla(0.62, 1., 0.62, 0.15))
        .child(
          div()
            .size(px(8.))
            .rounded_full()
            .bg(rgb(0x5b8cff))
            .opacity(0.4 + 0.6 * (t * std::f32::consts::PI).sin().abs())
        )
        .child(div().text_sm().text_color(white(1.)).child(status.clone()))
    });

    let list = if hosts.is_empty() {
      v_flex()
        .flex_1()
        .items_center()
        .justify_center()
        .gap_3()
        .px_8()
        .child(monitor())
        .child(
          div()
            .text_color(white(0.8))
            .child("Looking for hosts on this network…")
        )
        .child(div().text_sm().text_center().text_color(white(0.5)).child(
          "Hosts running Continuum appear here. Use Connect… to reach one by name or address."
        ))
        .into_any_element()
    } else {
      v_flex()
        .id("hosts")
        .flex_1()
        .overflow_y_scroll()
        .gap(px(6.))
        .children(hosts.iter().enumerate().map(|(ix, row)| {
          let selected = self.selected.as_ref() == Some(&row.address);
          host_card(ix, row, idle, selected && !row.header)
        }))
        .into_any_element()
    };

    let hosting_pill = (!hosting.is_empty()).then(|| {
      let dot = match hosting_state {
        1 => rgb(0x5b8cff),
        2 => rgb(0xf5b342),
        3 => rgb(0xe5484d),
        _ => rgb(0x3ddc84)
      };
      h_flex().child(
        h_flex()
          .gap_2()
          .px_3()
          .h(px(28.))
          .rounded_full()
          .bg(white(0.07))
          .border_1()
          .border_color(white(0.08))
          .child(div().size(px(8.)).rounded_full().bg(dot))
          .child(
            div()
              .text_xs()
              .text_color(white(0.8))
              .truncate()
              .child(hosting)
          )
      )
    });

    div()
      .track_focus(&self.focus)
      .key_context("Home")
      .on_action(cx.listener(|this, _: &super::SelectNext, _, cx| this.step(1, cx)))
      .on_action(cx.listener(|this, _: &super::SelectPrevious, _, cx| this.step(-1, cx)))
      .on_action(cx.listener(|this, _: &super::ConnectSelected, _, cx| this.connect_selected(cx)))
      .on_action(cx.listener(|this, _: &super::AskAddress, window, cx| this.ask(window, cx)))
      // The address field passes Escape on when it has nothing to dismiss.
      .on_action(cx.listener(|this, _: &Escape, window, cx| {
        if this.asking {
          this.asking = false;
          window.focus(&this.focus, cx);
          cx.notify();
        } else {
          cx.propagate();
        }
      }))
      .size_full()
      .relative()
      .bg(rgb(0x0c0e14))
      .child(
        v_flex()
          .absolute()
          .inset_0()
          .p_4()
          .gap_3()
          .child(header)
          .children(address_row)
          .children(error_banner)
          .children(status_line)
          .child(list)
          .children(hosting_pill)
      )
  }
}
