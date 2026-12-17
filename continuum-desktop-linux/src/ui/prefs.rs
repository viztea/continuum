//! Settings: the Mac app's groups (Display, Input, Audio & Clipboard,
//! Network, Hosting, Shortcuts) plus About, with gpui-kit's settings view
//! (sidebar, search, grouped rows). Values are read from and written to the
//! app's settings store as they change.

use gpui_kit::component::button::Button;
use gpui_kit::component::group_box::GroupBoxVariant;
use gpui_kit::component::setting::{
  NumberFieldOptions, SelectIndex, SettingField, SettingGroup, SettingItem, SettingPage, Settings,
  SettingsState
};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::*;

use super::{Core, core, icons};
use crate::desktop;
use crate::host_service::{HostService, State};
use crate::settings::{self, Settings as Values};

pub const PAGES: [&str; 7] = [
  "Display",
  "Input",
  "Audio & Clipboard",
  "Network",
  "Hosting",
  "Shortcuts",
  "About"
];

const BITRATES: [u32; 5] = [10, 20, 40, 80, 150];
const FRAME_RATES: [u32; 4] = [30, 60, 120, 144];

const SHORTCUTS: [(&str, &str); 10] = [
  ("F", "Full screen"),
  ("1–9", "Switch display"),
  ("S", "Show stats"),
  ("M", "Show controls"),
  ("L", "Pointer lock (relative mouse, for games)"),
  ("A", "Mute host audio"),
  ("C", "Clipboard sync on/off"),
  ("0", "Reset the host's desktop zoom"),
  ("D", "Disconnect"),
  ("Q", "Quit")
];

pub struct SettingsView {
  state: Entity<SettingsState>,
  _subscriptions: Vec<Subscription>
}

impl SettingsView {
  pub fn build(page: Option<&str>, window: &mut Window, cx: &mut App) -> Entity<Self> {
    let view = cx.new(|cx| {
      let state = cx.new(|cx| SettingsState::new(window, cx));
      Self {
        state,
        _subscriptions: vec![
          cx.observe(&core(cx).model.clone(), |_: &mut Self, _, cx| cx.notify()),
        ]
      }
    });
    let state = view.read(cx).state.downgrade();
    cx.global_mut::<Core>().settings_state = Some(state);
    if let Some(p) = page {
      select_page(p, window, cx);
    }
    view
  }
}

/// Show the page titled `name`.
pub fn select_page(name: &str, _window: &mut Window, cx: &mut App) {
  let Some(page_ix) = PAGES.iter().position(|p| *p == name) else {
    return;
  };
  if let Some(state) = core(cx)
    .settings_state
    .as_ref()
    .and_then(WeakEntity::upgrade)
  {
    state.update(cx, |s, cx| {
      s.set_selected_index(SelectIndex { page_ix, group_ix: None }, cx)
    });
  }
}

/// A switch bound to a settings field.
fn toggle(
  title: &str, description: &str, get: fn(&Values) -> bool, set: fn(&mut Values, bool),
  keywords: &[&str]
) -> SettingItem {
  SettingItem::new(
    title.to_string(),
    SettingField::switch(
      move |_| get(&settings::get()),
      move |v, _| settings::update(|s| set(s, v))
    )
  )
  .description(description.to_string())
  .keywords(keywords.iter().map(|k| SharedString::from(k.to_string())))
}

/// A value row's button: its label, and what it does (given the value).
type RowButton<'a> = (&'a str, fn(&str, &mut App));

/// A row with a title, a value on the right and an optional button.
fn value_row(
  id: &str, title: &str, value: String, warn: bool, button: Option<RowButton>, keywords: &[&str]
) -> SettingItem {
  let (id, title) = (id.to_string(), title.to_string());
  let button = button.map(|(label, f)| (label.to_string(), f));
  SettingItem::render(move |_, _, cx| {
    let muted = cx.theme().muted_foreground;
    let color = if warn { cx.theme().danger } else { muted };
    let key = id.clone();
    h_flex()
      .w_full()
      .gap_3()
      .text_sm()
      .child(div().flex_1().child(title.clone()))
      .child(div().text_color(color).child(value.clone()))
      .children(button.clone().map(|(label, f)| {
        Button::new(SharedString::from(format!("{key}-button")))
          .label(label)
          .on_click(move |_, _, cx| f(&key, cx))
      }))
  })
  .keywords(keywords.iter().map(|k| SharedString::from(k.to_string())))
}

fn note(text: &str) -> SettingItem {
  let text = text.to_string();
  SettingItem::render(move |_, _, cx| {
    div()
      .text_sm()
      .text_color(cx.theme().muted_foreground)
      .child(text.clone())
  })
}

fn display_page() -> SettingPage {
  SettingPage::new("Display")
    .icon(icons::icon(
      &["video-display", "preferences-desktop-display"],
      "monitor"
    ))
    .group(SettingGroup::new().items([
      toggle(
        "Smooth presentation",
        "Present frames in step with the display's refresh: no tearing, but up to a frame more \
         latency. Off: each frame is shown as soon as it's decoded.",
        |s| s.smooth_present,
        |s, v| s.smooth_present = v,
        &["tearing", "vsync", "fifo", "mailbox", "latency"]
      ),
      toggle(
        "Lowest latency in full screen",
        "In full screen, frames are shown the moment they're decoded, without waiting for the \
         display's refresh. Motion can tear. Off: full screen waits for the refresh like a window.",
        |s| s.fullscreen_tearing,
        |s, v| s.fullscreen_tearing = v,
        &["tearing", "latency", "immediate", "vsync", "fullscreen"]
      ),
      toggle(
        "Keep the window's shape",
        "Resizing a stream window keeps the host display's shape, so there are no black bars. A \
         virtual display follows the window instead.",
        |s| s.keep_aspect,
        |s, v| s.keep_aspect = v,
        &["aspect", "ratio", "resize", "window", "black bars"]
      ),
      toggle(
        "Open streams in full screen",
        "Ctrl+Alt+Shift+F switches either way while streaming.",
        |s| s.start_fullscreen,
        |s, v| s.start_fullscreen = v,
        &["fullscreen", "window"]
      ),
      toggle(
        "Exact pixels when the screen is still",
        "Once a region stops changing, the host sends its exact pixels, drawn over the video \
         until it changes again. Applies from the next connection.",
        |s| s.lossless_tiles,
        |s, v| s.lossless_tiles = v,
        &["lossless", "quality", "text", "sharp"]
      ),
      toggle(
        "Align frames to this display",
        "Experimental. The host runs at twice this display's refresh and sends each refresh the \
         newest frame that still makes it. Uses more GPU on the host.",
        |s| s.frame_timing,
        |s, v| s.frame_timing = v,
        &["latency", "timing", "vsync", "experimental"]
      )
    ]))
}

fn input_page() -> SettingPage {
  SettingPage::new("Input")
    .icon(icons::icon(
      &["input-keyboard", "preferences-desktop-keyboard"],
      "keyboard"
    ))
    .group(
      SettingGroup::new().items([
        toggle(
          "Send system shortcuts to the host",
          "Alt+Tab, Meta and other desktop shortcuts go to the host while the stream window is \
           focused.",
          |s| s.capture_system_shortcuts,
          |s, v| s.capture_system_shortcuts = v,
          &["keyboard", "meta", "super", "alt", "tab", "inhibit"]
        ),
        toggle(
          "Reverse scroll direction",
          "Scroll the host the opposite way to this PC.",
          |s| s.reverse_scroll,
          |s, v| s.reverse_scroll = v,
          &["natural", "wheel", "touchpad"]
        ),
        SettingItem::new(
          "Touchpad scroll speed",
          SettingField::number_input(
            NumberFieldOptions { min: 0.25, max: 3.0, step: 0.05 },
            |_| settings::get().scroll_speed as f64,
            |v, _| settings::update(|s| s.scroll_speed = ((v * 20.0).round() / 20.0) as f32)
          )
        )
        .description("How far the host scrolls for a touchpad swipe.")
        .keywords(["scroll", "trackpad", "touchpad", "speed"].map(SharedString::from))
      ])
    )
}

fn audio_page() -> SettingPage {
  SettingPage::new("Audio & Clipboard")
    .icon(icons::icon(
      &["audio-volume-high", "audio-speakers"],
      "volume-2"
    ))
    .group(SettingGroup::new().items([
      toggle(
        "Mute host audio",
        "The host stops capturing audio while muted.",
        |s| s.audio_muted,
        |s, v| s.audio_muted = v,
        &["sound", "volume"]
      ),
      toggle(
        "Sync clipboard",
        "Text and images copied on either side can be pasted on the other.",
        |s| s.clipboard_sync,
        |s, v| s.clipboard_sync = v,
        &["copy", "paste", "images"]
      )
    ]))
}

fn network_page() -> SettingPage {
  SettingPage::new("Network")
    .icon(icons::icon(
      &["network-wired", "network-workgroup"],
      "network"
    ))
    .group(SettingGroup::new().item(toggle(
      "Prefer the local network",
      "When a host is reachable both directly and over a VPN such as Tailscale, connect directly.",
      |s| s.prefer_lan,
      |s, v| s.prefer_lan = v,
      &["lan", "vpn", "tailscale"]
    )))
}

fn copy_action(key: &str, _cx: &mut App) {
  if let Some(text) = key.strip_prefix("copy:") {
    super::copy(text.to_string());
  }
}

fn hosting_page(cx: &App) -> SettingPage {
  let s = settings::get();
  let st = core(cx).model.read(cx).host.clone();
  let h = &s.host;
  let status = if !h.enabled {
    "Off".to_string()
  } else {
    let viewers = st
      .viewers
      .iter()
      .map(|v| v.fingerprint.as_str())
      .collect::<Vec<_>>()
      .join(", ");
    match &st.state {
      State::Off | State::Starting => "Starting…".into(),
      State::Running | State::Service if !viewers.is_empty() => format!("Streaming to {viewers}"),
      State::Running => "Waiting for viewers".into(),
      State::Service => "Hosting through the systemd service".into(),
      State::Failed(why) => why.clone()
    }
  };
  let failed = h.enabled && matches!(st.state, State::Failed(_));

  let mut this_pc = vec![
    toggle(
      "Allow connections to this PC",
      "Run the Continuum host in the background so other computers can stream this one. Continuum \
       stays in the system tray while it's on.",
      |s| s.host.enabled,
      |s, v| s.host.enabled = v,
      &["host", "server", "remote", "share"]
    ),
    value_row(
      "status",
      "Status",
      status,
      failed,
      None,
      &["host", "state", "viewers"]
    ),
  ];
  if st.state == State::Service {
    this_pc.push(note(
      "The continuum-host systemd user service is hosting this PC, with the options it was \
       installed with; the settings below don't apply to it. To host from this app instead: \
       systemctl --user disable --now continuum-host"
    ));
  }
  if h.enabled {
    let address = HostService::address();
    this_pc.push(value_row(
      &format!("copy:{address}"),
      "Address",
      address.clone(),
      false,
      Some(("Copy", copy_action)),
      &["address", "hostname"]
    ));
    if let Some(fp) = &st.fingerprint {
      this_pc.push(value_row(
        &format!("copy:{fp}"),
        "Fingerprint",
        fp.clone(),
        false,
        Some(("Copy", copy_action)),
        &["fingerprint", "key"]
      ));
    }
    if let Some((fp, at)) = &st.rejected &&
      crate::tray::recently(*at) &&
      !h.accept_new
    {
      this_pc.push(value_row(
        "accept",
        "Refused viewer",
        format!("{fp} isn't paired"),
        true,
        Some(("Accept New Viewers", |_, _| {
          settings::update(|s| s.host.accept_new = true)
        })),
        &["pair", "refused"]
      ));
    }
  }
  this_pc.extend([
    toggle(
      "Accept new viewers",
      "The next viewer that connects is paired and remembered. Turns itself off once that viewer \
       disconnects; other viewers are refused.",
      |s| s.host.accept_new,
      |s, v| s.host.accept_new = v,
      &["pair", "trust", "approve"]
    ),
    SettingItem::new(
      "Name on the network",
      SettingField::input(
        |_| SharedString::from(settings::get().host.name),
        |v, _| {
          let v = v.to_string();
          settings::update(|s| s.host.name = v)
        }
      )
    )
    .description("Empty: this PC's hostname.")
    .keywords(["mdns", "computer", "name"].map(SharedString::from)),
    toggle(
      "Show on the local network",
      "Viewers on your network find this PC by name. Off: they connect by address.",
      |s| s.host.advertise,
      |s, v| s.host.advertise = v,
      &["mdns", "discovery", "bonjour"]
    ),
    toggle(
      "Open at login",
      "Start Continuum when you log in, so this PC can be reached without opening it first. It \
       starts in the tray.",
      |s| s.host.open_at_login,
      |s, v| s.host.open_at_login = v,
      &["startup", "autostart", "background"]
    ),
    toggle(
      "Notify when someone connects",
      "A notification when a viewer starts streaming this PC, and when one that isn't paired is \
       turned away (with a button to accept new viewers).",
      |s| s.host.notify,
      |s, v| s.host.notify = v,
      &["notification", "alert", "security", "viewer"]
    )
  ]);

  let vd = HostService::desktop_file_installed();
  let screen = vec![
    note(
      "When the host first starts, the desktop asks to share the screen and allow remote control. \
       Later starts reuse that permission."
    ),
    value_row(
      "desktop_file",
      "Virtual display (KDE Plasma)",
      if vd {
        "Allowed".into()
      } else {
        "KWin needs to list the host first".into()
      },
      false,
      (!vd).then_some(("Allow", allow_virtual_display as fn(&str, &mut App))),
      &["virtual", "display", "kwin", "output", "fit"]
    ),
  ];

  let dropdown = |values: Vec<(String, String)>| {
    values
      .into_iter()
      .map(|(v, l)| (SharedString::from(v), SharedString::from(l)))
      .collect::<Vec<_>>()
  };
  let quality = vec![
    SettingItem::new(
      "Maximum bitrate",
      SettingField::dropdown(
        dropdown(
          BITRATES
            .iter()
            .map(|b| (b.to_string(), format!("{b} Mbps")))
            .collect()
        ),
        |_| SharedString::from(settings::get().host.bitrate_mbps.to_string()),
        |v, _| {
          if let Ok(b) = v.parse() {
            settings::update(|s| s.host.bitrate_mbps = b)
          }
        }
      )
    )
    .description("Adaptive bitrate works below this.")
    .keywords(["quality", "bandwidth", "mbps"].map(SharedString::from)),
    SettingItem::new(
      "Maximum frame rate",
      SettingField::dropdown(
        dropdown(
          FRAME_RATES
            .iter()
            .map(|f| (f.to_string(), format!("{f} fps")))
            .collect()
        ),
        |_| SharedString::from(settings::get().host.fps.to_string()),
        |v, _| {
          if let Ok(f) = v.parse() {
            settings::update(|s| s.host.fps = f)
          }
        }
      )
    )
    .keywords(["fps", "refresh"].map(SharedString::from)),
    SettingItem::new(
      "Adaptive bitrate",
      SettingField::dropdown(
        dropdown(vec![
          ("sensitive".into(), "Sensitive".into()),
          ("relaxed".into(), "Relaxed".into()),
          ("off".into(), "Off".into()),
        ]),
        |_| SharedString::from(settings::get().host.abr),
        |v, _| {
          let v = v.to_string();
          settings::update(|s| s.host.abr = v)
        }
      )
    )
    .description("Relaxed rides out flaky Wi-Fi; Off keeps the maximum bitrate.")
    .keywords(["abr", "wifi", "congestion"].map(SharedString::from)),
    toggle(
      "Sharp coloured text (4:4:4)",
      "HEVC 4:4:4 keeps coloured text crisp while it moves, for a little more bitrate.",
      |s| s.host.yuv444,
      |s, v| s.host.yuv444 = v,
      &["chroma", "yuv444", "quality", "text"]
    ),
    toggle(
      "Offer a virtual display",
      "Viewers can stream a display sized to their window (KDE Plasma).",
      |s| s.host.virtual_display,
      |s, v| s.host.virtual_display = v,
      &["virtual", "display", "fit", "window"]
    ),
    toggle(
      "Share this PC's audio",
      "Viewers hear what this PC plays.",
      |s| s.host.audio,
      |s, v| s.host.audio = v,
      &["sound"]
    ),
    toggle(
      "Share this PC's clipboard",
      "Text and images copied here can be pasted on viewers, and the other way round.",
      |s| s.host.clipboard,
      |s, v| s.host.clipboard = v,
      &["copy", "paste"]
    ),
  ];

  let paired = HostService::paired_viewers();
  let mut viewers: Vec<SettingItem> = paired
    .iter()
    .map(|fp| {
      let connected = st.viewers.iter().any(|v| &v.fingerprint == fp);
      value_row(
        &format!("forget:{fp}"),
        fp,
        if connected {
          "Connected".into()
        } else {
          String::new()
        },
        false,
        Some(("Forget", |key: &str, cx: &mut App| {
          if let Some(fp) = key.strip_prefix("forget:") {
            core(cx).host.forget(fp);
          }
        })),
        &["trust", "forget", "remove", "paired"]
      )
    })
    .collect();
  if viewers.is_empty() {
    viewers.push(note(
      "No paired viewers yet. Turn on Accept new viewers, then connect from the other computer."
    ));
  }

  SettingPage::new("Hosting")
    .icon(icons::icon(
      &[
        "network-server",
        "krfb",
        "preferences-desktop-remote-desktop"
      ],
      "cast"
    ))
    .groups([
      SettingGroup::new().title("This PC").items(this_pc),
      SettingGroup::new().title("Screen and Input").items(screen),
      SettingGroup::new()
        .title("Quality")
        .description("Changes apply when no viewer is connected.")
        .items(quality),
      SettingGroup::new().title("Paired Viewers").items(viewers),
      SettingGroup::new().title("Troubleshooting").item(value_row(
        "log",
        "Host log",
        String::new(),
        false,
        Some(("Show", |_, cx| super::open_log(cx))),
        &["log", "debug", "errors"]
      ))
    ])
}

/// KWin's permission for virtual outputs (`continuum-host
/// --install-desktop-file`), then a host restart once idle.
fn allow_virtual_display(_: &str, cx: &mut App) {
  match HostService::install_desktop_file() {
    Ok(()) => {
      log::info!("the host may now create virtual displays");
      // The host reads the permission at start.
      core(cx).host.restart_when_idle();
    }
    Err(e) => super::show_error(format!("Allowing the virtual display: {e}"), cx)
  }
  cx.refresh_windows();
}

fn shortcuts_page() -> SettingPage {
  SettingPage::new("Shortcuts")
    .icon(icons::icon(
      &[
        "configure-shortcuts",
        "preferences-desktop-keyboard-shortcuts"
      ],
      "command"
    ))
    .group(
      SettingGroup::new()
        .title("While streaming")
        .description("While a stream window is focused. They're never sent to the host.")
        .items(SHORTCUTS.iter().map(|(key, what)| {
          value_row(
            &format!("shortcut-{key}"),
            what,
            format!("Ctrl+Alt+Shift+{key}"),
            false,
            None,
            &["shortcut", "keyboard", "hotkey"]
          )
        }))
    )
    .group(SettingGroup::new().title("In Continuum's windows").items(
      super::APP_SHORTCUTS.iter().map(|(key, what)| {
        value_row(
          &format!("app-shortcut-{key}"),
          what,
          key.to_string(),
          false,
          None,
          &["shortcut", "keyboard", "hotkey"]
        )
      })
    ))
}

fn about_page() -> SettingPage {
  let launcher = if desktop::installed() {
    value_row(
      "launcher",
      "Application launcher",
      "Added".into(),
      false,
      None,
      &["desktop", "launcher", "menu", "icon"]
    )
  } else {
    value_row(
      "launcher",
      "Application launcher",
      "Not added for this build".into(),
      false,
      Some(("Add", |_, cx| {
        if let Err(e) = desktop::install() {
          super::show_error(format!("Adding Continuum to the launcher: {e:#}"), cx);
        }
        cx.refresh_windows();
      })),
      &["desktop", "launcher", "menu", "icon"]
    )
  };
  SettingPage::new("About")
    .icon(icons::icon(&["help-about", "documentinfo"], "info"))
    .group(SettingGroup::new().items([
      value_row(
        "version",
        "Continuum",
        concat!("version ", env!("CARGO_PKG_VERSION")).into(),
        false,
        None,
        &["version", "about"]
      ),
      note("A local-first, low-latency remote desktop. Licensed under the MPL 2.0."),
      launcher
    ]))
}

impl Render for SettingsView {
  fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    v_flex().size_full().bg(cx.theme().background).child(
      Settings::new("settings")
        .state(&self.state)
        .with_group_variant(GroupBoxVariant::Fill)
        .sidebar_width(px(220.))
        .pages([
          display_page(),
          input_page(),
          audio_page(),
          network_page(),
          hosting_page(cx),
          shortcuts_page(),
          about_page()
        ])
    )
  }
}
