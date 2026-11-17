import AppKit

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
  private var window: NSWindow!
  private var view: StreamView!
  private var client: StreamClient?
  private var statsTimer: Timer?

  func applicationDidFinishLaunching(_ notification: Notification) {
    installMenu()
    guard let address = resolveAddress() else {
      NSApp.terminate(nil)
      return
    }

    window = NSWindow(
      contentRect: NSRect(x: 0, y: 0, width: 1280, height: 720),
      styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered,
      defer: false)
    window.title = "Continuum — \(address)"
    window.collectionBehavior.insert(.fullScreenPrimary)
    window.backgroundColor = .black
    window.center()
    view = StreamView(frame: window.contentLayoutRect)
    window.contentView = view
    window.makeKeyAndOrderFront(nil)
    window.makeFirstResponder(view)
    NSApp.activate()

    guard let renderer = view.renderer else {
      fail("Metal is unavailable on this Mac.")
      return
    }
    let client = StreamClient(address: address, renderer: renderer)
    client.onState = { [weak self] state, message in self?.stateChanged(state, message) }
    view.client = client
    self.client = client
    guard client.start() else {
      fail("Could not resolve \(address).")
      return
    }
    let logStats = ProcessInfo.processInfo.environment["CONTINUUM_LOG_STATS"] != nil
    statsTimer = Timer.scheduledTimer(withTimeInterval: logStats ? 1 : 0.5, repeats: true) {
      [weak self] _ in
      MainActor.assumeIsolated {
        guard let self, let client = self.client else { return }
        if logStats {
          NSLog("continuum stats: %@", client.statsText().replacingOccurrences(of: "\n", with: " | "))
        } else if !self.view.overlay.isHidden {
          self.view.showStatus(client.statsText())
        }
      }
    }
  }

  func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }

  func applicationWillTerminate(_ notification: Notification) {
    client?.stop()
  }

  private func stateChanged(_ state: StreamClient.State, _ message: String) {
    switch state {
    case .connecting: view.showStatus("Connecting to \(message)…")
    case .connected: view.showStatus("Connected · host key \(message)")
    case .disconnected: fail("Disconnected: \(message)")
    case .failed: fail(message)
    }
  }

  private func fail(_ message: String) {
    let alert = NSAlert()
    alert.messageText = "Continuum"
    alert.informativeText = message
    alert.runModal()
    NSApp.terminate(nil)
  }

  /// First CLI argument ("host[:port]"), else prompt (remembering the last host).
  private func resolveAddress() -> String? {
    let cli = CommandLine.arguments.dropFirst().first { !$0.hasPrefix("-") }
    var address = cli
    if address == nil {
      let alert = NSAlert()
      alert.messageText = "Connect to host"
      alert.informativeText = "Address of a machine running continuum-host."
      let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 260, height: 24))
      field.placeholderString = "192.168.1.20:9870"
      field.stringValue = UserDefaults.standard.string(forKey: "lastHost") ?? ""
      alert.accessoryView = field
      alert.addButton(withTitle: "Connect")
      alert.addButton(withTitle: "Cancel")
      alert.window.initialFirstResponder = field
      guard alert.runModal() == .alertFirstButtonReturn else { return nil }
      address = field.stringValue.trimmingCharacters(in: .whitespaces)
    }
    guard var a = address, !a.isEmpty else { return nil }
    if !a.contains(":") || (a.hasPrefix("[") && !a.contains("]:")) {
      a += ":9870"
    }
    UserDefaults.standard.set(a, forKey: "lastHost")
    return a
  }

  private func installMenu() {
    let main = NSMenu()
    let appItem = NSMenuItem()
    main.addItem(appItem)
    let appMenu = NSMenu()
    appMenu.addItem(
      withTitle: "Quit Continuum (⌃⌥⌘Q while streaming)",
      action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
    appItem.submenu = appMenu
    NSApp.mainMenu = main
  }
}

MainActor.assumeIsolated {
  let app = NSApplication.shared
  let delegate = AppDelegate()
  app.delegate = delegate
  app.setActivationPolicy(.regular)
  app.run()
}
