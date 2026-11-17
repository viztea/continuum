import AppKit
import SwiftUI

struct SettingsView: View {
  @AppStorage("presentSmooth") private var presentSmooth = false
  @AppStorage("nativeFullScreen") private var nativeFullScreen = false
  @AppStorage("captureSystemShortcuts") private var captureSystemShortcuts = false
  @AppStorage("preferLAN") private var preferLAN = true
  @AppStorage("audioMuted") private var audioMuted = false
  @AppStorage("clipboardSync") private var clipboardSync = true
  @AppStorage("losslessTiles") private var losslessTiles = true
  @AppStorage("scrollLikeMac") private var scrollLikeMac = true
  @AppStorage("scrollAcceleration") private var scrollAcceleration = 1
  @AppStorage("scrollSpeed") private var scrollSpeed = 0.6
  @AppStorage("frameTiming") private var frameTiming = false

  private static let shortcuts: [(String, String)] = [
    ("M", "Controls"), ("1–9", "Display"), ("S", "Stats"), ("L", "Pointer lock"),
    ("F", "Full screen"), ("D", "Disconnect"), ("A", "Mute"), ("C", "Clipboard"),
    ("0", "Reset host zoom"), ("Q", "Quit"),
  ]

  var body: some View {
    Form {
      Section("Stream") {
        toggle("Smooth presentation", $presentSmooth,
          help: "In a window: present frames in step with the display's refresh, which avoids tearing but adds latency. Full screen always presents immediately: no tearing there, and about 45 ms faster.")
        toggle("Use macOS full screen", $nativeFullScreen,
          help: "Full screen in its own Space (swipe between Spaces), below the notch. Off: edge to edge, covering the menu bar and notch strip.")
        toggle("Send system shortcuts to the host", $captureSystemShortcuts,
          help: "⌘Tab, ⌘Space, Mission Control and similar go to the remote desktop while the stream window is focused. Needs Accessibility permission.")
        toggle("Prefer the local network", $preferLAN,
          help: "When a host is reachable both directly and over a VPN such as Tailscale, connect directly.")
        Toggle("Mute host audio", isOn: $audioMuted)
        Toggle("Sync clipboard (text and images)", isOn: $clipboardSync)
        toggle("Scroll in the same direction as this Mac", $scrollLikeMac,
          help: "Scrolling on the host follows this Mac's scroll direction setting. Off: the opposite direction.")
        Picker(selection: $scrollAcceleration) {
          Text("Flat").tag(0)
          Text("Reduced").tag(1)
          Text("macOS").tag(2)
        } label: {
          Text("Trackpad scroll acceleration")
          Text("How much faster scrolling gets with a faster swipe. macOS speeds it up and apps on the host add their own, so the full macOS curve can overshoot.")
        }
        .pickerStyle(.segmented)
        LabeledContent {
          HStack {
            Slider(value: $scrollSpeed, in: 0.25...2, step: 0.05)
            Text(String(format: "%.2f×", scrollSpeed)).monospacedDigit().frame(width: 48)
          }
        } label: {
          Text("Trackpad scroll speed")
        }
        toggle("Align frames to this display (experimental)", $frameTiming,
          help: "The host runs at twice this display's refresh and sends each refresh the newest frame that still makes it: less waiting, and host apps react sooner. Uses more GPU on the host.")
        toggle("Exact pixels when the screen is still", $losslessTiles,
          help: "Once a region stops changing, the host sends its exact pixels, drawn over the video until it changes again. Uses some extra bandwidth after each change. Applies from the next connection.")
      }
      Section("Shortcuts") {
        ForEach(Self.shortcuts, id: \.0) { key, action in
          LabeledContent(action) {
            Text("⌃⌥⌘ \(key)").monospaced().foregroundStyle(.secondary)
          }
        }
      }
    }
    .formStyle(.grouped)
    .frame(width: 420)
    .fixedSize(horizontal: false, vertical: true)
  }

  private func toggle(_ title: String, _ binding: Binding<Bool>, help: String) -> some View {
    Toggle(isOn: binding) {
      Text(title)
      Text(help)
    }
  }
}

@MainActor
final class SettingsWindowController {
  static let shared = SettingsWindowController()
  private var window: NSWindow?

  func show() {
    if window == nil {
      let w = NSWindow(contentViewController: NSHostingController(rootView: SettingsView()))
      w.title = "Settings"
      w.styleMask = [.titled, .closable]
      w.isReleasedWhenClosed = false
      w.center()
      window = w
    }
    window?.makeKeyAndOrderFront(nil)
    NSApp.activate()
  }
}
