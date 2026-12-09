//! Settings pages as rows for the Slint `SettingsWindow`: the same groups as
//! the Mac app (Display, Input, Audio & Clipboard, Network, Hosting,
//! Shortcuts), plus About. Search matches every row's title, help and tags
//! across groups.

use slint::{Model, ModelRc, SharedString, VecModel};

use crate::SettingRow;
use crate::host_service::{HostService, State, Status};
use crate::settings::{self, Settings};

pub const GROUPS: [&str; 7] = [
  "Display",
  "Input",
  "Audio & Clipboard",
  "Network",
  "Hosting",
  "Shortcuts",
  "About"
];

pub const BITRATES: [u32; 5] = [10, 20, 40, 80, 150];
pub const FRAME_RATES: [u32; 4] = [30, 60, 120, 144];
pub const ABR: [&str; 3] = ["sensitive", "relaxed", "off"];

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

struct Row {
  row: SettingRow,
  tags: &'static str
}

fn base(kind: i32, key: &str, title: &str, help: &str) -> SettingRow {
  SettingRow {
    kind,
    key: key.into(),
    title: title.into(),
    help: help.into(),
    ..Default::default()
  }
}

fn section(title: &str) -> Row {
  Row { row: base(0, "", title, ""), tags: "" }
}

fn note(help: &str) -> Row {
  Row { row: base(6, "", "", help), tags: "" }
}

fn toggle(key: &str, title: &str, help: &str, on: bool, tags: &'static str) -> Row {
  let mut row = base(1, key, title, help);
  row.checked = on;
  Row { row, tags }
}

fn choice(
  key: &str, title: &str, help: &str, options: &[String], index: usize, tags: &'static str
) -> Row {
  let mut row = base(2, key, title, help);
  let options: Vec<SharedString> = options.iter().map(SharedString::from).collect();
  row.options = ModelRc::new(VecModel::from(options));
  row.index = index as i32;
  Row { row, tags }
}

fn value(key: &str, title: &str, text: &str, button: &str, tags: &'static str) -> Row {
  let mut row = base(5, key, title, "");
  row.text = text.into();
  row.button = button.into();
  Row { row, tags }
}

fn group_rows(group: &str, s: &Settings, host: &Status) -> Vec<Row> {
  match group {
    "Display" => vec![
      toggle(
        "smooth_present",
        "Smooth presentation",
        "Present frames in step with the display's refresh: no tearing, but up to a frame more \
         latency. Off: each frame is shown as soon as it's decoded.",
        s.smooth_present,
        "tearing vsync fifo mailbox latency"
      ),
      toggle(
        "fullscreen_tearing",
        "Lowest latency in full screen",
        "In full screen, frames are shown the moment they're decoded, without waiting for the \
         display's refresh. Motion can tear. Off: full screen waits for the refresh like a window.",
        s.fullscreen_tearing,
        "tearing latency immediate vsync fullscreen"
      ),
      toggle(
        "start_fullscreen",
        "Open streams in full screen",
        "Ctrl+Alt+Shift+F switches either way while streaming.",
        s.start_fullscreen,
        "fullscreen window"
      ),
      toggle(
        "lossless_tiles",
        "Exact pixels when the screen is still",
        "Once a region stops changing, the host sends its exact pixels, drawn over the video \
         until it changes again. Applies from the next connection.",
        s.lossless_tiles,
        "lossless quality text sharp"
      ),
      toggle(
        "frame_timing",
        "Align frames to this display",
        "Experimental. The host runs at twice this display's refresh and sends each refresh the \
         newest frame that still makes it. Uses more GPU on the host.",
        s.frame_timing,
        "latency timing vsync experimental"
      ),
    ],
    "Input" => vec![
      toggle(
        "capture_system_shortcuts",
        "Send system shortcuts to the host",
        "Alt+Tab, Meta and other desktop shortcuts go to the host while the stream window is \
         focused.",
        s.capture_system_shortcuts,
        "keyboard meta super alt tab inhibit"
      ),
      toggle(
        "reverse_scroll",
        "Reverse scroll direction",
        "Scroll the host the opposite way to this PC.",
        s.reverse_scroll,
        "natural wheel touchpad"
      ),
      Row {
        row: SettingRow {
          kind: 4,
          key: "scroll_speed".into(),
          title: "Touchpad scroll speed".into(),
          value: s.scroll_speed,
          min: 0.25,
          max: 3.0,
          ..Default::default()
        },
        tags: "scroll trackpad touchpad speed"
      },
    ],
    "Audio & Clipboard" => vec![
      toggle(
        "audio_muted",
        "Mute host audio",
        "The host stops capturing audio while muted.",
        s.audio_muted,
        "sound volume"
      ),
      toggle(
        "clipboard_sync",
        "Sync clipboard",
        "Text and images copied on either side can be pasted on the other.",
        s.clipboard_sync,
        "copy paste images"
      ),
    ],
    "Network" => vec![toggle(
      "prefer_lan",
      "Prefer the local network",
      "When a host is reachable both directly and over a VPN such as Tailscale, connect directly.",
      s.prefer_lan,
      "lan vpn tailscale"
    )],
    "Hosting" => hosting_rows(s, host),
    "Shortcuts" => {
      let mut rows = vec![note(
        "While a stream window is focused. They're never sent to the host."
      )];
      rows.extend(SHORTCUTS.iter().map(|(key, what)| {
        value(
          "",
          what,
          &format!("Ctrl+Alt+Shift+{key}"),
          "",
          "shortcut keyboard hotkey"
        )
      }));
      rows
    }
    "About" => vec![
      value(
        "",
        "Continuum",
        concat!("version ", env!("CARGO_PKG_VERSION")),
        "",
        "version about"
      ),
      note("A local-first, low-latency remote desktop. Licensed under the MPL 2.0."),
      if crate::desktop::installed() {
        value(
          "",
          "Application launcher",
          "Added",
          "",
          "desktop launcher menu icon"
        )
      } else {
        value(
          "desktop",
          "Application launcher",
          "Not added for this build",
          "Add",
          "desktop launcher menu icon"
        )
      },
    ],
    _ => Vec::new()
  }
}

fn host_status_text(s: &Settings, st: &Status) -> (String, bool) {
  if !s.host.enabled {
    return ("Off".into(), false);
  }
  let viewers = st
    .viewers
    .iter()
    .map(|v| v.fingerprint.as_str())
    .collect::<Vec<_>>()
    .join(", ");
  match &st.state {
    State::Off | State::Starting => ("Starting…".into(), false),
    State::Running | State::Service if !viewers.is_empty() => {
      (format!("Streaming to {viewers}"), false)
    }
    State::Running => ("Waiting for viewers".into(), false),
    State::Service => ("Hosting through the systemd service".into(), false),
    State::Failed(why) => (why.clone(), true)
  }
}

fn hosting_rows(s: &Settings, st: &Status) -> Vec<Row> {
  let h = &s.host;
  let (status, warn) = host_status_text(s, st);
  let mut status_row = value("", "Status", &status, "", "host fingerprint viewers state");
  status_row.row.warn = warn;
  let mut rows = vec![
    section("This PC"),
    toggle(
      "host.enabled",
      "Allow connections to this PC",
      "Run the Continuum host in the background so other computers can stream this one. Continuum \
       stays in the system tray while it's on.",
      h.enabled,
      "host server remote share"
    ),
    status_row,
  ];
  if st.state == State::Service {
    rows.push(note(
      "The continuum-host systemd user service is hosting this PC, with the options it was \
       installed with; the settings below don't apply to it. To host from this app instead: \
       systemctl --user disable --now continuum-host"
    ));
  }
  if h.enabled {
    let address = HostService::address();
    rows.push(value(
      &format!("copy:{address}"),
      "Address",
      &address,
      "Copy",
      "address hostname"
    ));
    if let Some(fp) = &st.fingerprint {
      rows.push(value(
        &format!("copy:{fp}"),
        "Fingerprint",
        fp,
        "Copy",
        "fingerprint key"
      ));
    }
    if let Some((fp, at)) = &st.rejected &&
      crate::tray::recently(*at) &&
      !h.accept_new
    {
      let mut r = value(
        "accept",
        "Refused viewer",
        &format!("{fp} isn't paired"),
        "Accept New Viewers",
        "pair refused"
      );
      r.row.warn = true;
      rows.push(r);
    }
  }
  rows.extend([
    toggle(
      "host.accept_new",
      "Accept new viewers",
      "The next viewer that connects is paired and remembered. Turns itself off once that viewer \
       disconnects; other viewers are refused.",
      h.accept_new,
      "pair trust approve"
    ),
    Row {
      row: SettingRow {
        kind: 3,
        key: "host.name".into(),
        title: "Name on the network".into(),
        text: h.name.as_str().into(),
        placeholder: hostname().into(),
        ..Default::default()
      },
      tags: "mdns computer name"
    },
    toggle(
      "host.advertise",
      "Show on the local network",
      "Viewers on your network find this PC by name. Off: they connect by address.",
      h.advertise,
      "mdns discovery bonjour"
    ),
    toggle(
      "host.open_at_login",
      "Open at login",
      "Start Continuum when you log in, so this PC can be reached without opening it first. It \
       starts in the tray.",
      h.open_at_login,
      "startup autostart background"
    ),
    section("Screen and Input"),
    note(
      "When the host first starts, the desktop asks to share the screen and allow remote control. \
       Later starts reuse that permission."
    )
  ]);
  let vd = HostService::desktop_file_installed();
  rows.push(value(
    "host.desktop_file",
    "Virtual display (KDE Plasma)",
    if vd {
      "Allowed"
    } else {
      "KWin needs to list the host first"
    },
    if vd { "" } else { "Allow" },
    "virtual display kwin output fit window"
  ));
  rows.extend([
    section("Quality"),
    choice(
      "host.bitrate",
      "Maximum bitrate",
      "Adaptive bitrate works below this.",
      &BITRATES.map(|b| format!("{b} Mbps")),
      BITRATES
        .iter()
        .position(|&b| b == h.bitrate_mbps)
        .unwrap_or(2),
      "quality bandwidth mbps"
    ),
    choice(
      "host.fps",
      "Maximum frame rate",
      "",
      &FRAME_RATES.map(|f| format!("{f} fps")),
      FRAME_RATES.iter().position(|&f| f == h.fps).unwrap_or(2),
      "fps refresh"
    ),
    choice(
      "host.abr",
      "Adaptive bitrate",
      "Relaxed rides out flaky Wi-Fi; Off keeps the maximum bitrate.",
      &["Sensitive".into(), "Relaxed".into(), "Off".into()],
      ABR.iter().position(|&a| a == h.abr).unwrap_or(0),
      "abr wifi congestion"
    ),
    toggle(
      "host.yuv444",
      "Sharp coloured text (4:4:4)",
      "HEVC 4:4:4 keeps coloured text crisp while it moves, for a little more bitrate.",
      h.yuv444,
      "chroma yuv444 quality text"
    ),
    toggle(
      "host.virtual_display",
      "Offer a virtual display",
      "Viewers can stream a display sized to their window (KDE Plasma).",
      h.virtual_display,
      "virtual display fit window"
    ),
    toggle(
      "host.audio",
      "Share this PC's audio",
      "Viewers hear what this PC plays.",
      h.audio,
      "sound"
    ),
    toggle(
      "host.clipboard",
      "Share this PC's clipboard",
      "Text and images copied here can be pasted on viewers, and the other way round.",
      h.clipboard,
      "copy paste"
    ),
    note("Changes apply when no viewer is connected."),
    section("Paired Viewers")
  ]);
  let paired = HostService::paired_viewers();
  if paired.is_empty() {
    rows.push(note(
      "No paired viewers yet. Turn on Accept new viewers, then connect from the other computer."
    ));
  }
  for fp in paired {
    let connected = st.viewers.iter().any(|v| v.fingerprint == fp);
    rows.push(value(
      &format!("forget:{fp}"),
      &fp,
      if connected { "Connected" } else { "" },
      "Forget",
      "trust forget remove paired"
    ));
  }
  rows.push(section("Troubleshooting"));
  rows.push(value(
    "host.log",
    "Host log",
    "",
    "Show",
    "log debug errors"
  ));
  rows
}

fn hostname() -> String {
  HostService::address()
    .split(".local:")
    .next()
    .unwrap_or_default()
    .to_string()
}

/// Mark where each card (a run of kinds 1-5) starts and ends.
fn mark_cards(mut rows: Vec<SettingRow>) -> Vec<SettingRow> {
  let in_card = |r: &SettingRow| (1..=5).contains(&r.kind);
  for i in 0..rows.len() {
    let card = in_card(&rows[i]);
    rows[i].first = card && (i == 0 || !in_card(&rows[i - 1]));
    rows[i].last = card && (i + 1 == rows.len() || !in_card(&rows[i + 1]));
  }
  rows
}

/// Rows for a group, or search results across all groups.
pub fn rows(group: usize, search: &str, s: &Settings, host: &Status) -> Vec<SettingRow> {
  mark_cards(rows_unmarked(group, search, s, host))
}

fn rows_unmarked(group: usize, search: &str, s: &Settings, host: &Status) -> Vec<SettingRow> {
  let q = search.trim().to_lowercase();
  if q.is_empty() {
    return group_rows(GROUPS[group.min(GROUPS.len() - 1)], s, host)
      .into_iter()
      .map(|r| r.row)
      .collect();
  }
  let mut out = Vec::new();
  for g in GROUPS {
    let hits: Vec<SettingRow> = group_rows(g, s, host)
      .into_iter()
      .filter(|r| {
        r.row.kind != 0 &&
          r.row.kind != 6 &&
          [r.row.title.as_str(), r.row.help.as_str(), r.tags]
            .iter()
            .any(|t| t.to_lowercase().contains(&q))
      })
      .map(|r| r.row)
      .collect();
    if !hits.is_empty() {
      out.push(section(g).row);
      out.extend(hits);
    }
  }
  if out.is_empty() {
    out.push(note(&format!("Nothing matches “{}”.", search.trim())).row);
  }
  out
}

/// Update `model` in place where rows line up (so fields being edited keep
/// focus), else replace it.
pub fn apply(model: &VecModel<SettingRow>, rows: Vec<SettingRow>) {
  let same_shape = model.row_count() == rows.len() &&
    rows.iter().enumerate().all(|(i, r)| {
      model
        .row_data(i)
        .is_some_and(|m| m.kind == r.kind && m.key == r.key)
    });
  if !same_shape {
    model.set_vec(rows);
    return;
  }
  for (i, r) in rows.into_iter().enumerate() {
    if model.row_data(i).as_ref() != Some(&r) {
      model.set_row_data(i, r);
    }
  }
}

pub fn toggled(key: &str, on: bool) {
  settings::update(|s| {
    let field = match key {
      "smooth_present" => &mut s.smooth_present,
      "fullscreen_tearing" => &mut s.fullscreen_tearing,
      "start_fullscreen" => &mut s.start_fullscreen,
      "frame_timing" => &mut s.frame_timing,
      "lossless_tiles" => &mut s.lossless_tiles,
      "capture_system_shortcuts" => &mut s.capture_system_shortcuts,
      "reverse_scroll" => &mut s.reverse_scroll,
      "audio_muted" => &mut s.audio_muted,
      "clipboard_sync" => &mut s.clipboard_sync,
      "prefer_lan" => &mut s.prefer_lan,
      "host.enabled" => &mut s.host.enabled,
      "host.accept_new" => &mut s.host.accept_new,
      "host.advertise" => &mut s.host.advertise,
      "host.open_at_login" => &mut s.host.open_at_login,
      "host.yuv444" => &mut s.host.yuv444,
      "host.virtual_display" => &mut s.host.virtual_display,
      "host.audio" => &mut s.host.audio,
      "host.clipboard" => &mut s.host.clipboard,
      _ => return
    };
    *field = on;
  });
}

pub fn chosen(key: &str, index: usize) {
  settings::update(|s| match key {
    "host.bitrate" => s.host.bitrate_mbps = BITRATES[index.min(BITRATES.len() - 1)],
    "host.fps" => s.host.fps = FRAME_RATES[index.min(FRAME_RATES.len() - 1)],
    "host.abr" => s.host.abr = ABR[index.min(ABR.len() - 1)].into(),
    _ => {}
  });
}

pub fn edited(key: &str, text: &str) {
  if key == "host.name" {
    settings::update(|s| s.host.name = text.to_string());
  }
}

pub fn slid(key: &str, v: f32) {
  if key == "scroll_speed" {
    settings::update(|s| s.scroll_speed = (v * 20.0).round() / 20.0);
  }
}
