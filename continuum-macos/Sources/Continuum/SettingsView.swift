import AppKit
import SwiftUI

/// Settings in the classic Mac layout, like Finder's: a toolbar of panes,
/// each a short column of headings, checkboxes and pop-up menus. The window
/// takes each pane's size. Values live in UserDefaults; the stream picks
/// changes up as they happen.

// MARK: - Panes

private struct GeneralPane: View {
  @AppStorage("clipboardSync") private var clipboardSync = true
  @AppStorage("audioMuted") private var audioMuted = false
  @AppStorage("preferLAN") private var preferLAN = true
  @AppStorage("captureSystemShortcuts") private var captureSystemShortcuts = false
  @AppStorage("scrollLikeMac") private var scrollLikeMac = true
  @AppStorage("scrollSpeed") private var scrollSpeed = 0.6

  var body: some View {
    Pane {
      Heading("While streaming:") {
        Check(
          "Share the clipboard", $clipboardSync,
          "Text and images copied on either side can be pasted on the other.")
        Check("Mute the host's audio", $audioMuted)
        Check(
          "Send system shortcuts to the host", $captureSystemShortcuts,
          "⌘Tab, ⌘Space, Mission Control and similar go to the host while the stream window is in front. Needs Accessibility permission.")
      }
      Check(
        "Prefer the local network", $preferLAN,
        "When a host is reachable both directly and over a VPN such as Tailscale, connect directly.")
      Heading("Scrolling:") {
        Check("Scroll in the same direction as this Mac", $scrollLikeMac)
        HStack {
          Text("Speed:")
          Slider(value: $scrollSpeed, in: 0.25...2, step: 0.05) {
            Text("Speed")
          } minimumValueLabel: {
            Text("Slow")
          } maximumValueLabel: {
            Text("Fast")
          }
          .labelsHidden()
          .frame(width: 240)
        }
      }
    }
  }
}

private struct DisplayPane: View {
  @AppStorage("nativeFullScreen") private var nativeFullScreen = false
  @AppStorage("presentSmooth") private var presentSmooth = false
  @AppStorage("losslessTiles") private var losslessTiles = true

  var body: some View {
    Pane {
      Check(
        "Use macOS full screen", $nativeFullScreen,
        "Full screen in its own Space, below the notch. Off: edge to edge, covering the menu bar and notch.")
      Check(
        "Smooth presentation in a window", $presentSmooth,
        "Present frames in step with this display's refresh. Avoids tearing in a window but adds latency. Full screen always presents immediately.")
      Check(
        "Exact pixels when the screen is still", $losslessTiles,
        "Once a region stops changing, the host sends its exact pixels. Applies from the next connection.")
    }
  }
}

private struct SharingPane: View {
  @AppStorage(HostDefaults.enabled) private var hostEnabled = false
  @AppStorage(HostDefaults.acceptNew) private var hostAcceptNew = false
  @AppStorage(HostDefaults.name) private var hostName = ""
  @AppStorage(HostDefaults.advertise) private var hostAdvertise = true
  @AppStorage(HostDefaults.audio) private var hostAudio = true
  @AppStorage(HostDefaults.clipboard) private var hostClipboard = true

  var body: some View {
    Pane {
      Check(
        "Allow connections to this Mac", $hostEnabled,
        "Other Macs and PCs running Continuum can stream this Mac. Continuum stays in the menu bar while this is on.")
      HostStatusRow()
      HStack {
        Text("Name on the network:")
        TextField("Name", text: $hostName, prompt: Text("This Mac's name"))
          .labelsHidden()
          .frame(width: 200)
      }
      Heading("Viewers:") {
        Check(
          "Accept new viewers", $hostAcceptNew,
          "The next viewer that connects is paired and remembered. Turns itself off once that viewer disconnects.")
        Check(
          "Show this Mac on the local network", $hostAdvertise,
          "Off: viewers connect by address.")
        Check("Share this Mac's audio", $hostAudio)
        Check("Share this Mac's clipboard", $hostClipboard)
      }
      HostLoginRow()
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

private struct AdvancedPane: View {
  @AppStorage("scrollAcceleration") private var scrollAcceleration = 1
  @AppStorage("frameTiming") private var frameTiming = false
  @AppStorage(HostDefaults.bitrateMbps) private var hostBitrate = 40
  @AppStorage(HostDefaults.fps) private var hostFPS = 120
  @AppStorage(HostDefaults.abr) private var hostABR = "sensitive"
  @AppStorage(HostDefaults.captureYUV) private var hostCaptureYUV = false
  @AppStorage(HostDefaults.lowLatencyRC) private var hostLowLatencyRC = false

  var body: some View {
    Pane {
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
      Check(
        "Align frames to this display (experimental)", $frameTiming,
        "The host sends each refresh the newest frame that still makes it. Uses more GPU on the host.")
      Heading("When this Mac is the host:") {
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
            Picker("Adaptive bitrate", selection: $hostABR) {
              Text("Sensitive").tag("sensitive")
              Text("Relaxed").tag("relaxed")
              Text("Off").tag("off")
            }
            .labelsHidden()
            .fixedSize()
          }
        }
        Check(
          "Faster encoding", $hostCaptureYUV,
          "Capture in 4:2:0, about 2 ms faster per frame, but still regions can't be sent as exact pixels.")
        Check(
          "Steady frame sizes", $hostLowLatencyRC,
          "Every frame stays within its share of the bitrate, but each takes 3–4 ms longer to encode.")
        Help("Changes apply when no viewer is connected.")
      }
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
    ("Sharing", "person.2.wave.2", { AnyView(SharingPane()) }),
    ("Advanced", "gearshape.2", { AnyView(AdvancedPane()) }),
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
