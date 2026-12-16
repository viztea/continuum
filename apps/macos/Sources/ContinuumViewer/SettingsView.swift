import AppKit
import SwiftUI

/// Settings in the classic Mac layout, like Finder's: a toolbar of panes,
/// each a short column of headings, checkboxes and pop-up menus. The window
/// takes each pane's size. Values live in UserDefaults; the stream picks
/// changes up as they happen.

// MARK: - Panes

private struct GeneralPane: View {
  @AppStorage("audioMuted") private var audioMuted = false
  @AppStorage("clipboardSync") private var clipboardSync = true
  @AppStorage("preferLAN") private var preferLAN = true

  var body: some View {
    Pane {
      Heading("While streaming:") {
        Check(
          "Mute host audio", $audioMuted,
          "The host stops capturing audio while muted.")
        Check(
          "Sync clipboard", $clipboardSync,
          "Text and images copied on either side can be pasted on the other.")
      }
      Check(
        "Prefer the local network", $preferLAN,
        "When a host is reachable both directly and over a VPN such as Tailscale, connect directly.")
    }
  }
}

private struct DisplayPane: View {
  @AppStorage("presentSmooth") private var presentSmooth = false
  @AppStorage("nativeFullScreen") private var nativeFullScreen = false
  @AppStorage("losslessTiles") private var losslessTiles = true
  @AppStorage("frameTiming") private var frameTiming = false

  var body: some View {
    Pane {
      Check(
        "Smooth presentation in a window", $presentSmooth,
        "Present frames in step with this display's refresh. Avoids tearing in a window but adds latency. Full screen always presents immediately.")
      Check(
        "Use macOS full screen", $nativeFullScreen,
        "Full screen in its own Space, below the notch. Off: edge to edge, covering the menu bar and notch.")
      Check(
        "Exact pixels when the screen is still", $losslessTiles,
        "Once a region stops changing, the host sends its exact pixels. Applies from the next connection.")
      Check(
        "Align frames to this display", $frameTiming,
        "Experimental. The host sends each refresh the newest frame that still makes it. Uses more GPU on the host.")
    }
  }
}

private struct InputPane: View {
  @AppStorage("captureSystemShortcuts") private var captureSystemShortcuts = false
  @AppStorage("scrollLikeMac") private var scrollLikeMac = true
  @AppStorage("scrollAcceleration") private var scrollAcceleration = 1
  @AppStorage("scrollSpeed") private var scrollSpeed = 0.6

  var body: some View {
    Pane {
      Check(
        "Send system shortcuts to the host", $captureSystemShortcuts,
        "⌘Tab, ⌘Space, Mission Control and similar go to the host while the stream window is focused. Needs Accessibility permission.")
      Check(
        "Scroll in the same direction as this Mac", $scrollLikeMac,
        "Off: scrolling on the host goes the opposite way.")
      Heading("Trackpad scroll acceleration:") {
        Picker("Trackpad scroll acceleration", selection: $scrollAcceleration) {
          Text("Flat").tag(0)
          Text("Reduced").tag(1)
          Text("macOS").tag(2)
        }
        .pickerStyle(.segmented)
        .labelsHidden()
        .fixedSize()
        Help("Apps on the host add their own acceleration, so the full macOS curve can overshoot.")
      }
      Heading("Trackpad scroll speed:") {
        HStack {
          Slider(value: $scrollSpeed, in: 0.25...2, step: 0.05)
            .frame(width: 220)
          Text(String(format: "%.2f×", scrollSpeed))
            .monospacedDigit()
            .foregroundStyle(.secondary)
        }
      }
    }
  }
}

private struct HostingPane: View {
  @AppStorage(HostDefaults.enabled) private var hostEnabled = false
  @AppStorage(HostDefaults.acceptNew) private var hostAcceptNew = false
  @AppStorage(HostDefaults.name) private var hostName = ""
  @AppStorage(HostDefaults.advertise) private var hostAdvertise = true

  var body: some View {
    Pane {
      Check(
        "Allow connections to this Mac", $hostEnabled,
        "Run the Continuum host in the background so other Macs can stream this one. Continuum stays in the menu bar while it's on.")
      HostStatusRow()
      Check(
        "Accept new viewers", $hostAcceptNew,
        "The next viewer that connects is paired and remembered. Turns itself off once that viewer disconnects.")
      Check(
        "Show on the local network", $hostAdvertise,
        "Viewers on your network find this Mac by name. Off: they connect by address.")
      HostLoginRow()
      HStack {
        Text("Name on the network:")
        TextField("Name", text: $hostName, prompt: Text("This Mac's name"))
          .labelsHidden()
          .frame(width: 200)
      }
      Heading("Permissions:") {
        HostPermissionRow(
          title: "Screen Recording",
          help: "To capture the displays and system audio.",
          granted: { HostService.canCaptureScreen },
          request: HostService.requestScreenCapture)
        HostPermissionRow(
          title: "Accessibility",
          help: "To type and click for viewers. Without it they can watch but not control.",
          granted: { HostService.canControl },
          request: HostService.requestControl)
      }
      Heading("Paired viewers:") {
        HostPairedViewers()
      }
    }
  }
}

private struct EncodingPane: View {
  @AppStorage(HostDefaults.bitrateMbps) private var hostBitrate = 40
  @AppStorage(HostDefaults.fps) private var hostFPS = 120
  @AppStorage(HostDefaults.abr) private var hostABR = "sensitive"
  @AppStorage(HostDefaults.audio) private var hostAudio = true
  @AppStorage(HostDefaults.clipboard) private var hostClipboard = true
  @AppStorage(HostDefaults.captureYUV) private var hostCaptureYUV = false
  @AppStorage(HostDefaults.lowLatencyRC) private var hostLowLatencyRC = false

  var body: some View {
    Pane {
      Text("When this Mac is the host. Changes apply when no viewer is connected.")
        .font(.subheadline)
        .foregroundStyle(.secondary)
      Grid(alignment: .leadingFirstTextBaseline, verticalSpacing: 10) {
        GridRow {
          Text("Maximum bitrate:").gridColumnAlignment(.trailing)
          Picker("Maximum bitrate", selection: $hostBitrate) {
            ForEach([10, 20, 40, 80, 150], id: \.self) { Text("\($0) Mbps").tag($0) }
          }
          .labelsHidden()
          .fixedSize()
        }
        GridRow {
          Text("Maximum frame rate:")
          Picker("Maximum frame rate", selection: $hostFPS) {
            ForEach([30, 60, 120, 144], id: \.self) { Text("\($0) fps").tag($0) }
          }
          .labelsHidden()
          .fixedSize()
        }
        GridRow {
          Text("Adaptive bitrate:")
          VStack(alignment: .leading, spacing: 3) {
            Picker("Adaptive bitrate", selection: $hostABR) {
              Text("Sensitive").tag("sensitive")
              Text("Relaxed").tag("relaxed")
              Text("Off").tag("off")
            }
            .labelsHidden()
            .fixedSize()
            Text("Relaxed rides out flaky Wi-Fi. Off keeps the maximum bitrate.")
              .font(.subheadline)
              .foregroundStyle(.secondary)
          }
        }
      }
      Check(
        "Faster encoding", $hostCaptureYUV,
        "Capture in 4:2:0, about 2 ms faster per frame, but still regions can't be sent as exact pixels.")
      Check(
        "Steady frame sizes", $hostLowLatencyRC,
        "Every frame stays within its share of the bitrate, but each takes 3–4 ms longer to encode.")
      Check("Share this Mac's audio", $hostAudio, "Viewers hear what this Mac plays.")
      Check(
        "Share this Mac's clipboard", $hostClipboard,
        "Text and images copied here can be pasted on viewers, and the other way round.")
    }
  }
}

private struct ShortcutsPane: View {
  private static let shortcuts: [(String, String)] = [
    ("M", "Show controls"), ("1–9", "Switch display"), ("S", "Show stats"),
    ("L", "Pointer lock"), ("F", "Full screen"), ("D", "Disconnect"),
    ("A", "Mute audio"), ("C", "Sync clipboard"), ("0", "Reset host zoom"),
    ("P", "Save screenshot"), ("⇧P", "Copy screenshot"),
    ("R", "Copy region"), ("⇧R", "Save region"),
    ("V", "Record to file"), ("⇧V", "Record to clipboard"),
    ("B", "Record region to file"), ("⇧B", "Record region to clipboard"),
  ]

  var body: some View {
    Pane {
      Text("While a stream window is in front:")
      Grid(alignment: .leading, horizontalSpacing: 24, verticalSpacing: 6) {
        ForEach(Self.shortcuts, id: \.0) { key, action in
          GridRow {
            Text(action)
            Text("⌃⌥⌘\(key)")
              .monospaced()
              .foregroundStyle(.secondary)
          }
        }
      }
      .padding(.leading, 18)
    }
  }
}

// MARK: - Building blocks

/// A pane's column: Finder Settings' margins and spacing, a fixed width.
private struct Pane<Content: View>: View {
  @ViewBuilder let content: Content

  var body: some View {
    VStack(alignment: .leading, spacing: 18) {
      content
    }
    .padding(.horizontal, 30)
    .padding(.vertical, 22)
    .frame(width: 480, alignment: .leading)
    .fixedSize(horizontal: false, vertical: true)
  }
}

/// "Show these items on the desktop:" and the controls it introduces,
/// indented beneath it.
struct Heading<Content: View>: View {
  let title: String
  @ViewBuilder let content: Content

  init(_ title: String, @ViewBuilder content: () -> Content) {
    self.title = title
    self.content = content()
  }

  var body: some View {
    VStack(alignment: .leading, spacing: 7) {
      Text(title)
      VStack(alignment: .leading, spacing: 8) {
        content
      }
      .padding(.leading, 18)
    }
  }
}

/// A checkbox with its explanation in small grey text under the title.
struct Check: View {
  let title: String
  @Binding var isOn: Bool
  let help: String?

  init(_ title: String, _ isOn: Binding<Bool>, _ help: String? = nil) {
    self.title = title
    self._isOn = isOn
    self.help = help
  }

  var body: some View {
    VStack(alignment: .leading, spacing: 3) {
      Toggle(title, isOn: $isOn)
        .toggleStyle(.checkbox)
      if let help {
        Help(help).padding(.leading, 20)
      }
    }
  }
}

/// Small grey explanatory text.
struct Help: View {
  let text: String
  init(_ text: String) { self.text = text }

  var body: some View {
    Text(text)
      .font(.subheadline)
      .foregroundStyle(.secondary)
      .fixedSize(horizontal: false, vertical: true)
  }
}

// MARK: - Window

@MainActor
final class SettingsWindowController {
  static let shared = SettingsWindowController()
  private var window: NSWindow?
  private var tabs: NSTabViewController?

  private static let panes: [(String, String, () -> AnyView)] = [
    ("General", "gearshape", { AnyView(GeneralPane()) }),
    ("Display", "display", { AnyView(DisplayPane()) }),
    ("Input", "keyboard", { AnyView(InputPane()) }),
    ("Hosting", "desktopcomputer", { AnyView(HostingPane()) }),
    ("Encoding", "slider.horizontal.3", { AnyView(EncodingPane()) }),
    ("Shortcuts", "command", { AnyView(ShortcutsPane()) }),
  ]

  /// Open Settings on the pane titled `page`.
  func show(page: String) {
    show()
    select(page)
  }

  func show() {
    if window == nil {
      let tabs = NSTabViewController()
      tabs.tabStyle = .toolbar
      tabs.transitionOptions = [.allowUserInteraction]
      tabs.canPropagateSelectedChildViewControllerTitle = false
      for (title, symbol, view) in Self.panes {
        let host = NSHostingController(rootView: view())
        // The window resizes to each pane's own size.
        host.sizingOptions = [.preferredContentSize]
        let item = NSTabViewItem(viewController: host)
        item.label = title
        item.image = NSImage(systemSymbolName: symbol, accessibilityDescription: title)
        tabs.addTabViewItem(item)
      }
      let w = NSWindow(contentViewController: tabs)
      w.title = "Continuum Settings"
      w.styleMask = [.titled, .closable, .miniaturizable]
      w.toolbarStyle = .preference
      w.isReleasedWhenClosed = false
      w.center()
      w.setFrameAutosaveName("ContinuumSettingsPanes")
      self.tabs = tabs
      window = w
      // CONTINUUM_SETTINGS_PAGE=<title> (testing): open on that pane.
      if let page = ProcessInfo.processInfo.environment["CONTINUUM_SETTINGS_PAGE"] {
        select(page)
      }
    }
    window?.makeKeyAndOrderFront(nil)
    NSApp.activate()
  }

  private func select(_ page: String) {
    guard let tabs, let index = Self.panes.firstIndex(where: { $0.0 == page }) else { return }
    tabs.selectedTabViewItemIndex = index
  }
}
