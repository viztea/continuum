//! The home window, laid out like a KDE application: a toolbar (Connect…,
//! Refresh, Settings and the menu), inline messages, the hosts found on the
//! network and the recent ones as a list, and a status bar with the
//! hosting state. Colours, font and icons follow the desktop (see `look`).

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Escape, Input, InputEvent, InputState};
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{HostRow, core, icons};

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

  fn stop_asking(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.asking = false;
    window.focus(&self.focus, cx);
    cx.notify();
  }

  fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
    let theme = cx.theme();
    h_flex()
      .flex_none()
      .h(px(44.))
      .px_2()
      .gap_1()
      .bg(theme.title_bar)
      .border_b_1()
      .border_color(theme.title_bar_border)
      .child(
        Button::new("connect")
          .ghost()
          .icon(icons::connect())
          .label("Connect…")
          .tooltip("Connect to a host by name or address (Ctrl+L)")
          .on_click(cx.listener(|this, _, window, cx| {
            if this.asking {
              this.stop_asking(window, cx);
            } else {
              this.ask(window, cx);
            }
          }))
      )
      .child(
        Button::new("refresh")
          .ghost()
          .icon(icons::refresh())
          .label("Refresh")
          .tooltip("Look for hosts again (F5)")
          .on_click(|_, _, cx| super::refresh_hosts(cx))
      )
      .child(div().flex_1())
      .child(
        Button::new("settings")
          .ghost()
          .icon(icons::configure())
          .tooltip("Configure Continuum… (Ctrl+,)")
          .on_click(|_, _, cx| super::open_settings(None, cx))
      )
      .child(
        Button::new("menu")
          .ghost()
          .icon(icons::menu())
          .tooltip("Menu")
          .dropdown_menu_with_anchor(Anchor::TopRight, |menu, _, _| {
            menu
              .menu("Connect…", Box::new(super::AskAddress))
              .menu("Refresh", Box::new(super::RefreshHosts))
              .separator()
              .menu("Configure Continuum…", Box::new(super::OpenSettings))
              .separator()
              .menu("Quit", Box::new(super::QuitApp))
          })
      )
  }

  fn address_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
    let theme = cx.theme();
    h_flex()
      .flex_none()
      .px_3()
      .py_2()
      .gap_2()
      .bg(theme.background)
      .border_b_1()
      .border_color(theme.border)
      .child(div().text_color(theme.foreground).child("Address:"))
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
      .child(
        Button::new("cancel")
          .ghost()
          .label("Cancel")
          .on_click(cx.listener(|this, _, window, cx| this.stop_asking(window, cx)))
      )
  }

  fn row(&self, ix: usize, row: &HostRow, enabled: bool, cx: &App) -> AnyElement {
    let theme = cx.theme();
    if row.header {
      // Like Kirigami's list section headers: the title, then a rule.
      return h_flex()
        .px_3()
        .pt_3()
        .pb_1()
        .gap_2()
        .child(
          div()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.muted_foreground)
            .child(row.name.clone())
        )
        .child(div().flex_1().h(px(1.)).bg(theme.border))
        .into_any_element();
    }
    let selected = self.selected.as_ref() == Some(&row.address);
    let (fg, detail_fg) = if selected {
      (
        theme.primary_foreground,
        theme.primary_foreground.opacity(0.75)
      )
    } else {
      (theme.foreground, theme.muted_foreground)
    };
    let names: &[&str] = if row.recent {
      &["document-open-recent", "computer"]
    } else if row.this_pc {
      &["computer-laptop", "computer"]
    } else {
      &["computer", "video-display"]
    };
    let picture = icons::picture(names, 32., fg, "monitor");
    let (name, address) = (row.name.clone(), row.address.clone());
    let forget_address = row.address.clone();
    let group: SharedString = format!("host-{ix}").into();
    h_flex()
      .id(("host", ix))
      .group(group.clone())
      .mx_1()
      .px_2()
      .h(px(48.))
      .gap_3()
      .rounded(theme.radius)
      .when(selected, |el| el.bg(theme.primary))
      .when(enabled, |el| {
        el.cursor_pointer()
          .when(!selected, |el| el.hover(|s| s.bg(theme.list_hover)))
          .on_click(move |_, _, cx| super::connect(&address, Some(&name), cx))
      })
      .child(picture)
      .child(
        v_flex()
          .flex_1()
          .min_w_0()
          .child(div().text_color(fg).truncate().child(row.name.clone()))
          .child(
            div()
              .text_sm()
              .text_color(detail_fg)
              .truncate()
              .child(row.detail.clone())
          )
      )
      .when(row.this_pc, |el| {
        el.child(div().text_sm().text_color(detail_fg).child("This PC"))
      })
      .when(row.recent, |el| {
        el.child(
          div()
            .invisible()
            .group_hover(group, |s| s.visible())
            .when(selected, |el| el.visible())
            .child(
              Button::new(("forget", ix))
                .ghost()
                .small()
                .icon(icons::forget())
                .tooltip("Forget this host")
                .on_click(move |_, _, cx| {
                  cx.stop_propagation();
                  super::forget_recent(&forget_address);
                })
            )
        )
      })
      .into_any_element()
  }

  /// KDE's placeholder message: a large faded icon, a heading, a line of
  /// explanation and the action.
  fn placeholder(&self, cx: &mut Context<Self>) -> impl IntoElement {
    let theme = cx.theme();
    let picture = div().opacity(0.6).child(icons::picture(
      &["network-workgroup", "network-wired"],
      64.,
      theme.muted_foreground,
      "wifi"
    ));
    v_flex()
      .flex_1()
      .items_center()
      .justify_center()
      .gap_2()
      .px_8()
      .child(picture)
      .child(
        div()
          .text_lg()
          .text_color(theme.foreground)
          .child("Looking for hosts")
      )
      .child(
        div()
          .text_sm()
          .text_center()
          .text_color(theme.muted_foreground)
          .child("Computers running the Continuum host on this network appear here.")
      )
      .child(
        div().pt_2().child(
          Button::new("placeholder-connect")
            .icon(icons::connect())
            .label("Connect to an Address…")
            .on_click(cx.listener(|this, _, window, cx| this.ask(window, cx)))
        )
      )
  }
}

/// KDE's inline message: a tinted frame with an icon, the text (wrapped)
/// and actions.
fn message(color: Hsla, icon: AnyElement, text: String, close: Option<AnyElement>) -> Div {
  h_flex()
    .flex_none()
    .items_start()
    .mx_2()
    .mt_2()
    .px_3()
    .py_2()
    .gap_3()
    .rounded(px(4.))
    .border_1()
    .border_color(color)
    .bg(color.opacity(0.15))
    .child(div().flex_none().pt(px(1.)).child(icon))
    .child(div().flex_1().min_w_0().py(px(2.)).child(text))
    .children(close)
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
    let theme = cx.theme().clone();

    let error_message = (!error.is_empty()).then(|| {
      message(
        theme.danger,
        icons::picture(
          &["dialog-error", "data-error"],
          22.,
          theme.danger,
          "circle-alert"
        ),
        error,
        Some(
          Button::new("dismiss")
            .ghost()
            .small()
            .icon(icons::close())
            .tooltip("Dismiss")
            .on_click(|_, _, cx| super::dismiss_error(cx))
            .into_any_element()
        )
      )
    });
    let status_message = (!idle).then(|| {
      message(
        theme.info,
        Spinner::new().color(theme.info).into_any_element(),
        status.clone(),
        None
      )
    });

    let list = if hosts.is_empty() {
      self.placeholder(cx).into_any_element()
    } else {
      v_flex()
        .id("hosts")
        .flex_1()
        .overflow_y_scroll()
        .pb_2()
        .children(
          hosts
            .iter()
            .enumerate()
            .map(|(ix, row)| self.row(ix, row, idle, cx))
        )
        .into_any_element()
    };

    let hosting_dot = match hosting_state {
      1 => theme.info,
      2 => theme.warning,
      3 => theme.danger,
      _ => theme.success
    };
    let status_bar = h_flex()
      .flex_none()
      .h(px(28.))
      .px_3()
      .gap_2()
      .text_sm()
      .text_color(theme.muted_foreground)
      .bg(theme.status_bar)
      .border_t_1()
      .border_color(theme.status_bar_border)
      .child(div().flex_1().truncate().child(subtitle))
      .when(!hosting.is_empty(), |el| {
        el.child(
          div()
            .size(px(8.))
            .flex_none()
            .rounded_full()
            .bg(hosting_dot)
        )
        .child(div().truncate().child(hosting.clone()))
      });

    v_flex()
      .track_focus(&self.focus)
      .key_context("Home")
      .on_action(cx.listener(|this, _: &super::SelectNext, _, cx| this.step(1, cx)))
      .on_action(cx.listener(|this, _: &super::SelectPrevious, _, cx| this.step(-1, cx)))
      .on_action(cx.listener(|this, _: &super::ConnectSelected, _, cx| this.connect_selected(cx)))
      .on_action(cx.listener(|this, _: &super::AskAddress, window, cx| this.ask(window, cx)))
      // The address field passes Escape on when it has nothing to dismiss.
      .on_action(cx.listener(|this, _: &Escape, window, cx| {
        if this.asking {
          this.stop_asking(window, cx);
        } else {
          cx.propagate();
        }
      }))
      .size_full()
      .bg(theme.colors.list)
      .text_color(theme.foreground)
      .child(self.toolbar(cx))
      .when(self.asking, |el| el.child(self.address_bar(cx)))
      .children(error_message)
      .children(status_message)
      .child(list)
      .child(status_bar)
  }
}
