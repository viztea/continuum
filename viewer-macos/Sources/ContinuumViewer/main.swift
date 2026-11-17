import AppKit

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
  private let model = AppModel()
  private var windowController: MainWindowController?
  private lazy var streamMenu = StreamMenu(model: model)

  func applicationDidFinishLaunching(_ notification: Notification) {
    installMenu()
    let wc = MainWindowController(model: model)
    windowController = wc
    wc.showWindow(nil)
    NSApp.activate()

    // `Continuum host[:port]` connects straight away.
    if let address = CommandLine.arguments.dropFirst().first(where: { !$0.hasPrefix("-") }) {
      model.connect(address: address)
    }
  }

  func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }

  func applicationWillTerminate(_ notification: Notification) {
    model.disconnect()
  }

  @objc private func showSettings(_ sender: Any?) {
    SettingsWindowController.shared.show()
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

    // Standard edit menu so ⌘C/⌘V work in the address field.
    let editItem = NSMenuItem()
    main.addItem(editItem)
    let edit = NSMenu(title: "Edit")
    edit.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
    edit.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
    edit.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
    edit.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
    editItem.submenu = edit
    streamMenu.install(in: main)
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
