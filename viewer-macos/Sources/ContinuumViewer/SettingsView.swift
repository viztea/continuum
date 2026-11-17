import AppKit
import SettingsKit
import SwiftUI

/// Settings, laid out like System Settings: a searchable sidebar of
/// categories and a grouped form for the selected one. Built with
/// SettingsKit: every control is indexed, so search shows the live control.
/// Values live in UserDefaults; the stream picks changes up as they happen.
struct ContinuumSettings: SettingsContainer {
  @AppStorage("presentSmooth") private var presentSmooth = false
  @AppStorage("nativeFullScreen") private var nativeFullScreen = false
  @AppStorage("losslessTiles") private var losslessTiles = true
  @AppStorage("frameTiming") private var frameTiming = false
  @AppStorage("captureSystemShortcuts") private var captureSystemShortcuts = false
  @AppStorage("scrollLikeMac") private var scrollLikeMac = true
  @AppStorage("scrollAcceleration") private var scrollAcceleration = 1
  @AppStorage("scrollSpeed") private var scrollSpeed = 0.6
  @AppStorage("audioMuted") private var audioMuted = false
  @AppStorage("clipboardSync") private var clipboardSync = true
  @AppStorage("preferLAN") private var preferLAN = true

  private static let shortcuts: [(String, String)] = [
    ("M", "Show controls"), ("1–9", "Switch display"), ("S", "Show stats"),
    ("L", "Pointer lock"), ("F", "Full screen"), ("D", "Disconnect"), ("A", "Mute audio"),
    ("C", "Sync clipboard"), ("0", "Reset host zoom"), ("Q", "Quit"),
  ]

  var body: some View {
    SettingsHost(container: self) { context in
      SettingsLayout(context: context)
    }
  }

  var settingsBody: some SettingsContent {
    SettingsGroup("Display", systemImage: "display") {
      option(
        "Smooth presentation in a window", $presentSmooth,
        "Present frames in step with this display's refresh, which avoids tearing in a window but adds latency. Full screen always presents immediately: no tearing there, and about 45 ms faster.",
        tags: ["tearing", "vsync", "latency"])
      option(
        "Use macOS full screen", $nativeFullScreen,
        "Full screen in its own Space, below the notch. Off: edge to edge, covering the menu bar and notch strip.",
        tags: ["space", "notch"])
      option(
        "Exact pixels when the screen is still", $losslessTiles,
        "Once a region stops changing, the host sends its exact pixels, drawn over the video until it changes again. Applies from the next connection.",
        tags: ["lossless", "quality", "text"])
      option(
        "Align frames to this display", $frameTiming,
        "Experimental. The host runs at twice this display's refresh and sends each refresh the newest frame that still makes it. Uses more GPU on the host.",
        tags: ["latency", "timing", "experimental"])
    }

    SettingsGroup("Input", systemImage: "keyboard") {
      option(
        "Send system shortcuts to the host", $captureSystemShortcuts,
        "⌘Tab, ⌘Space, Mission Control and similar go to the remote desktop while the stream window is focused. Needs Accessibility permission.",
        tags: ["keyboard", "command", "tab"])
      option(
        "Scroll in the same direction as this Mac", $scrollLikeMac,
        "Scrolling on the host follows this Mac's scroll direction setting. Off: the opposite direction.",
        tags: ["natural", "trackpad", "mouse"])
      Picker(selection: $scrollAcceleration) {
        Text("Flat").tag(0)
        Text("Reduced").tag(1)
        Text("macOS").tag(2)
      } label: {
        Text("Trackpad scroll acceleration")
        Text("How much faster scrolling gets with a faster swipe. Apps on the host add their own, so the full macOS curve can overshoot.")
      }
      .pickerStyle(.segmented)
      .indexed("Trackpad scroll acceleration", tags: ["scroll", "trackpad", "speed"])
      LabeledContent {
        HStack {
          Slider(value: $scrollSpeed, in: 0.25...2, step: 0.05)
          Text(String(format: "%.2f×", scrollSpeed))
            .monospacedDigit()
            .foregroundStyle(.secondary)
            .frame(width: 48, alignment: .trailing)
        }
      } label: {
        Text("Trackpad scroll speed")
      }
      .indexed("Trackpad scroll speed", tags: ["scroll", "trackpad"])
    }

    SettingsGroup("Audio & Clipboard", systemImage: "speaker.wave.2") {
      option(
        "Mute host audio", $audioMuted, "The host stops capturing audio while muted.",
        tags: ["sound", "volume"])
      option(
        "Sync clipboard", $clipboardSync,
        "Text and images copied on either side can be pasted on the other.",
        tags: ["copy", "paste", "images"])
    }

    SettingsGroup("Network", systemImage: "network") {
      option(
        "Prefer the local network", $preferLAN,
        "When a host is reachable both directly and over a VPN such as Tailscale, connect directly.",
        tags: ["lan", "vpn", "tailscale"])
    }

    SettingsGroup("Shortcuts", systemImage: "command") {
      ForEach(Self.shortcuts, id: \.0) { key, action in
        LabeledContent(action) {
          Text("⌃⌥⌘\(key)")
            .monospaced()
            .foregroundStyle(.secondary)
        }
        .indexed(action, tags: ["shortcut", "keyboard"])
      }
    }
  }

  private func option(
    _ title: String, _ value: Binding<Bool>, _ help: String, tags: [String] = []
  ) -> some View {
    Toggle(isOn: value) {
      Text(title)
      Text(help)
    }
    .indexed(title, tags: tags)
  }
}

/// Sidebar + detail, System Settings style. The detail is rebuilt whenever
/// the selection changes (SettingsKit's guidance for macOS: a reused detail
/// hierarchy could show stale control state).
private struct SettingsLayout: View {
  let context: SettingsPresentationContext

  /// The selected group as the host resolves it: content looked up in the
  /// host's live registry. A sidebar row's own configuration carries content
  /// captured where the row was built, which showed an empty page.
  private func live(_ group: SettingsGroupConfiguration) -> SettingsGroupConfiguration {
    context.nodes.first { $0.id == group.id }.flatMap { context.groupConfiguration(for: $0) } ?? group
  }

  var body: some View {
    NavigationSplitView {
      List(selection: context.selectedGroup) {
        context.content
      }
      .searchable(text: context.searchText, placement: .sidebar, prompt: "Search")
      .navigationSplitViewColumnWidth(min: 180, ideal: 200, max: 260)
    } detail: {
      NavigationStack(path: context.navigationPath) {
        if let group = context.selectedGroup.wrappedValue.map(live) {
          Form { group.content }
            .formStyle(.grouped)
            .navigationTitle(group.title)
            .id(group)
            .navigationDestination(for: SettingsGroupConfiguration.self) { nested in
              Form { nested.content }
                .formStyle(.grouped)
                .navigationTitle(nested.title)
            }
        } else {
          ContentUnavailableView(
            "Settings", systemImage: "gearshape", description: Text("Choose a category."))
        }
      }
    }
    .task(id: context.nodes.count) {
      // Open on the first category rather than an empty detail (the nodes
      // are built when the host appears).
      // The host's own configuration: its content resolves through the host's
      // live registry (a bare node's doesn't: "Content not available").
      if context.selectedGroup.wrappedValue == nil,
        let first = context.nodes.lazy.compactMap({ context.groupConfiguration(for: $0) }).first
      {
        context.selectedGroup.wrappedValue = first
      }
      // CONTINUUM_SETTINGS_PAGE=<title> (testing): select a page through a
      // bare configuration, as a sidebar row does.
      if let page = ProcessInfo.processInfo.environment["CONTINUUM_SETTINGS_PAGE"],
        let node = context.nodes.first(where: { $0.title == page })
      {
        context.selectedGroup.wrappedValue = node.asGroupConfiguration()
      }
    }
  }
}

@MainActor
final class SettingsWindowController {
  static let shared = SettingsWindowController()
  private var window: NSWindow?

  func show() {
    if window == nil {
      let host = NSHostingController(rootView: ContinuumSettings())
      host.sceneBridgingOptions = [.toolbars, .title]
      let w = NSWindow(contentViewController: host)
      w.title = "Settings"
      w.styleMask = [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView]
      // A real toolbar and a transparent title bar: the split view's
      // sidebar then floats as glass under unified chrome (without a toolbar
      // macOS draws the old flat title bar and sidebar).
      w.toolbar = NSToolbar(identifier: "ContinuumSettings")
      w.toolbarStyle = .unified
      w.titlebarAppearsTransparent = true
      w.setContentSize(NSSize(width: 700, height: 470))
      w.minSize = NSSize(width: 560, height: 360)
      w.isReleasedWhenClosed = false
      w.center()
      w.setFrameAutosaveName("ContinuumSettings")
      window = w
    }
    window?.makeKeyAndOrderFront(nil)
    NSApp.activate()
  }
}
