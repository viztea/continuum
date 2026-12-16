import AppKit

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
  private let model = AppModel()
  private var home: HomeWindowController?
  private lazy var streamMenu = StreamMenu(model: model)
  private let hostMenu = HostMenu()

  func applicationDidFinishLaunching(_ notification: Notification) {
    installMenu()
    let home = HomeWindowController(model: model)
    self.home = home
    model.showMainWindow = { [weak home] in home?.show() }
    // Hosting (this Mac streamed to others) runs in the background with a
    // menu bar item; opened at login with hosting on, start there only.
    hostMenu.showMainWindow = { [weak home] in home?.show() }
    hostMenu.install()
    HostService.shared.startIfEnabled()
    if !(launchedAsLoginItem && HostService.shared.isEnabled) {
      home.show()
    }
    // CONTINUUM_OPEN_SETTINGS (testing): open Settings at launch.
    if ProcessInfo.processInfo.environment["CONTINUUM_OPEN_SETTINGS"] != nil {
      SettingsWindowController.shared.show()
    }

    // `Continuum host[:port]` connects straight away.
    if let address = CommandLine.arguments.dropFirst().first(where: { !$0.hasPrefix("-") }) {
      model.connect(address: address)
    }
  }

  /// While hosting, closing the last window leaves Continuum in the menu bar.
  func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
    !HostService.shared.isEnabled
  }

  private var launchedAsLoginItem: Bool {
    guard let event = NSAppleEventManager.shared().currentAppleEvent else { return false }
    return event.eventID == kAEOpenApplication
      && event.paramDescriptor(forKeyword: keyAEPropData)?.enumCodeValue == keyAELaunchedAsLogInItem
  }

  /// Clicking the Dock icon with no window open brings the main window back.
  func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
    if !hasVisibleWindows { home?.show() }
    return true
  }

  func applicationWillTerminate(_ notification: Notification) {
    model.disconnect()
    HostService.shared.stopAndWait()
  }

  @objc private func showSettings(_ sender: Any?) {
    SettingsWindowController.shared.show()
  }

  @objc private func newConnection(_ sender: Any?) { home?.connect() }

  @objc private func showAsIcons(_ sender: Any?) {
    home?.state.asList = false
    home?.show()
  }

  @objc private func showAsList(_ sender: Any?) {
    home?.state.asList = true
    home?.show()
  }

  private func menuItem(_ title: String, _ action: Selector, _ key: String) -> NSMenuItem {
    let item = NSMenuItem(title: title, action: action, keyEquivalent: key)
    item.target = self
    return item
  }

  private func installMenu() {
    let main = NSMenu()
    let appItem = NSMenuItem()
    main.addItem(appItem)
    let appMenu = NSMenu()
    let settings = NSMenuItem(
      title: "Settings…", action: #selector(showSettings(_:)), keyEquivalent: ",")
    settings.target = self
    appMenu.addItem(settings)
    appMenu.addItem(.separator())
    appMenu.addItem(
      withTitle: "Quit Continuum", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
    appItem.submenu = appMenu

    let fileItem = NSMenuItem()
    main.addItem(fileItem)
    let file = NSMenu(title: "File")
    file.addItem(menuItem("New Connection…", #selector(newConnection(_:)), "n"))
    file.addItem(.separator())
    file.addItem(withTitle: "Close", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w")
    fileItem.submenu = file

    // Standard edit menu so ⌘C/⌘V work in the address field.
    let editItem = NSMenuItem()
    main.addItem(editItem)
    let edit = NSMenu(title: "Edit")
    edit.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
    edit.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
    edit.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
    edit.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
    editItem.submenu = edit

    let viewItem = NSMenuItem()
    main.addItem(viewItem)
    let view = NSMenu(title: "View")
    view.addItem(menuItem("as Icons", #selector(showAsIcons(_:)), "1"))
    view.addItem(menuItem("as List", #selector(showAsList(_:)), "2"))
    view.addItem(.separator())
    let sidebar = NSMenuItem(
      title: "Show Sidebar", action: #selector(NSSplitViewController.toggleSidebar(_:)), keyEquivalent: "s")
    sidebar.keyEquivalentModifierMask = [.control, .command]
    view.addItem(sidebar)
    viewItem.submenu = view
    streamMenu.install(file: file, view: view, in: main)

    let windowItem = NSMenuItem()
    main.addItem(windowItem)
    let windows = NSMenu(title: "Window")
    windows.addItem(withTitle: "Minimize", action: #selector(NSWindow.performMiniaturize(_:)), keyEquivalent: "m")
    windows.addItem(withTitle: "Zoom", action: #selector(NSWindow.performZoom(_:)), keyEquivalent: "")
    windows.addItem(.separator())
    windows.addItem(
      withTitle: "Bring All to Front", action: #selector(NSApplication.arrangeInFront(_:)), keyEquivalent: "")
    windowItem.submenu = windows
    NSApp.windowsMenu = windows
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
