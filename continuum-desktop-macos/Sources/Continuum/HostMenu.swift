import AppKit
import Combine
import SwiftUI

/// The menu bar item shown while hosting is on: status, viewers, pairing,
/// and shortcuts to settings. With hosting on, closing the last window
/// keeps the app running here, without a Dock icon (like Parsec).
@MainActor
final class HostMenu: NSObject, NSMenuDelegate {
  private let host = HostService.shared
  private var item: NSStatusItem?
  private var subscriptions: Set<AnyCancellable> = []
  /// Brings the main window back.
  var showMainWindow: () -> Void = {}

  func install() {
    host.objectWillChange
      .receive(on: RunLoop.main)
      .sink { [weak self] _ in self?.refresh() }
      .store(in: &subscriptions)
    NotificationCenter.default.publisher(for: UserDefaults.didChangeNotification)
      .receive(on: RunLoop.main)
      .sink { [weak self] _ in self?.refresh() }
      .store(in: &subscriptions)
    // Dock icon only while a window is open (or hosting is off).
    for name in [NSWindow.didBecomeKeyNotification, NSWindow.willCloseNotification] {
      NotificationCenter.default.publisher(for: name)
        .receive(on: RunLoop.main)
        .sink { [weak self] _ in self?.updateDockPresence() }
        .store(in: &subscriptions)
    }
    refresh()
  }

  private func refresh() {
    let on = host.isEnabled
    if on && item == nil {
      let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
      let menu = NSMenu()
      menu.delegate = self
      item.menu = menu
      self.item = item
    } else if !on, let item {
      NSStatusBar.system.removeStatusItem(item)
      self.item = nil
    }
    guard let button = item?.button else { return }
    let (symbol, tip): (String, String) =
      switch host.state {
      case .running where !host.viewers.isEmpty:
        ("play.display", "Continuum: streaming this Mac")
      case .running: ("display", "Continuum: waiting for viewers")
      case .starting, .off: ("display", "Continuum: starting the host")
      case .failed: ("exclamationmark.triangle", "Continuum: the host stopped")
      }
    button.image = NSImage(systemSymbolName: symbol, accessibilityDescription: tip)
    button.toolTip = tip
    updateDockPresence()
  }

  /// No Dock icon while hosting runs with no window open.
  private func updateDockPresence() {
    // After a window closes it's still listed as visible: look next turn.
    DispatchQueue.main.async {
      let windowOpen = NSApp.windows.contains {
        $0.isVisible && $0.styleMask.contains(.titled) && !($0 is NSPanel)
      }
      let policy: NSApplication.ActivationPolicy =
        windowOpen || !self.host.isEnabled ? .regular : .accessory
      if NSApp.activationPolicy() != policy {
        NSApp.setActivationPolicy(policy)
        if policy == .regular { NSApp.activate() }
      }
    }
  }

  // MARK: Menu

  func menuNeedsUpdate(_ menu: NSMenu) {
    menu.removeAllItems()
    menu.addItem(header(statusLine))
    for v in host.viewers {
      menu.addItem(header("   \(v.fingerprint) · \(v.address)"))
    }
    if let r = host.rejected, Date().timeIntervalSince(r.at) < 600,
      !UserDefaults.standard.bool(forKey: HostDefaults.acceptNew)
    {
      menu.addItem(
        action(
          "Viewer \(r.fingerprint) was refused. Accept New Viewers…", #selector(acceptNew)))
    }
    menu.addItem(.separator())

    let accept = action("Accept New Viewers", #selector(toggleAcceptNew))
    accept.state = UserDefaults.standard.bool(forKey: HostDefaults.acceptNew) ? .on : .off
    accept.toolTip =
      "The next viewer that connects is paired and remembered; this turns off again once it disconnects."
    menu.addItem(accept)
    if let fp = host.fingerprint {
      let item = action("This Mac: \(fp)", #selector(copyFingerprint))
      item.toolTip = "This host's key fingerprint, as viewers show it. Click to copy."
      menu.addItem(item)
    }
    let address = action("Address: \(host.address)", #selector(copyAddress))
    address.toolTip = "Click to copy."
    menu.addItem(address)

    if !HostService.canCaptureScreen || !HostService.canControl {
      menu.addItem(.separator())
      if !HostService.canCaptureScreen {
        menu.addItem(action("Allow Screen Recording…", #selector(allowScreen)))
      }
      if !HostService.canControl {
        menu.addItem(action("Allow Control (Accessibility)…", #selector(allowControl)))
      }
    }

    menu.addItem(.separator())
    menu.addItem(action("Open Continuum", #selector(openMain)))
    menu.addItem(action("Hosting Settings…", #selector(openSettings)))
    menu.addItem(action("Host Log", #selector(openLog)))
    menu.addItem(.separator())
    menu.addItem(action("Stop Hosting", #selector(stopHosting)))
    menu.addItem(
      NSMenuItem(
        title: "Quit Continuum", action: #selector(NSApplication.terminate(_:)), keyEquivalent: ""))
  }

  private var statusLine: String {
    switch host.state {
    case .off, .starting: "Starting the host…"
    case .running where host.viewers.count == 1: "Streaming to 1 viewer"
    case .running where host.viewers.count > 1: "Streaming to \(host.viewers.count) viewers"
    case .running: "Waiting for viewers"
    case .failed(let why): "Host stopped: \(why)"
    }
  }

  private func header(_ title: String) -> NSMenuItem {
    let item = NSMenuItem(title: title, action: nil, keyEquivalent: "")
    item.isEnabled = false
    return item
  }

  private func action(_ title: String, _ selector: Selector) -> NSMenuItem {
    let item = NSMenuItem(title: title, action: selector, keyEquivalent: "")
    item.target = self
    return item
  }

  @objc private func acceptNew() {
    UserDefaults.standard.set(true, forKey: HostDefaults.acceptNew)
  }

  @objc private func toggleAcceptNew() {
    let d = UserDefaults.standard
    d.set(!d.bool(forKey: HostDefaults.acceptNew), forKey: HostDefaults.acceptNew)
  }

  @objc private func copyFingerprint() {
    copy(host.fingerprint ?? "")
  }

  @objc private func copyAddress() {
    copy(host.address)
  }

  private func copy(_ s: String) {
    NSPasteboard.general.clearContents()
    NSPasteboard.general.setString(s, forType: .string)
  }

  @objc private func allowScreen() { HostService.requestScreenCapture() }
  @objc private func allowControl() { HostService.requestControl() }

  @objc private func openMain() {
    NSApp.setActivationPolicy(.regular)
    showMainWindow()
    NSApp.activate()
  }

  @objc private func openSettings() {
    NSApp.setActivationPolicy(.regular)
    SettingsWindowController.shared.show(page: "Sharing")
  }

  @objc private func openLog() {
    NSApp.setActivationPolicy(.regular)
    HostLogWindow.shared.show()
  }

  @objc private func stopHosting() {
    UserDefaults.standard.set(false, forKey: HostDefaults.enabled)
  }
}

/// The host's recent log lines, for troubleshooting.
@MainActor
final class HostLogWindow {
  static let shared = HostLogWindow()
  private var window: NSWindow?

  func show() {
    if window == nil {
      let w = NSWindow(contentViewController: NSHostingController(rootView: HostLogView()))
      w.title = "Host Log"
      w.setContentSize(NSSize(width: 760, height: 420))
      w.isReleasedWhenClosed = false
      w.center()
      w.setFrameAutosaveName("ContinuumHostLog")
      window = w
    }
    window?.makeKeyAndOrderFront(nil)
    NSApp.activate()
  }
}

private struct HostLogView: View {
  @ObservedObject private var host = HostService.shared

  var body: some View {
    ScrollViewReader { proxy in
      ScrollView {
        LazyVStack(alignment: .leading, spacing: 1) {
          ForEach(Array(host.log.enumerated()), id: \.offset) { i, line in
            Text(line)
              .font(.system(size: 11, design: .monospaced))
              .textSelection(.enabled)
              .frame(maxWidth: .infinity, alignment: .leading)
              .id(i)
          }
        }
        .padding(8)
      }
      .onAppear { proxy.scrollTo(host.log.count - 1, anchor: .bottom) }
      .onChange(of: host.log.count) { _, n in proxy.scrollTo(n - 1, anchor: .bottom) }
    }
    .frame(minWidth: 480, minHeight: 240)
  }
}
