import AppKit

/// The stream's commands, where a Mac app keeps them: screenshots and
/// recording in File, what's shown in View, and the connection's own
/// switches in a Connection menu. Each keeps its ⌃⌥⌘ shortcut: while
/// streaming, keys go to the host, and StreamView's key monitor takes ⌃⌥⌘
/// combos before menu key equivalents are looked at, so each acts once.
@MainActor
final class StreamMenu: NSObject, NSMenuDelegate, NSMenuItemValidation {
  private let model: AppModel
  private let connection = NSMenu(title: "Connection")
  private let displaysMenu = NSMenu(title: "Displays")
  private let recordingOptions = NSMenu(title: "Recording Options")
  private static let hot: NSEvent.ModifierFlags = [.control, .option, .command]

  init(model: AppModel) {
    self.model = model
    super.init()
    displaysMenu.delegate = self
    recordingOptions.delegate = self
  }

  /// Add the stream's items to File and View, and the Connection menu
  /// after View.
  func install(file: NSMenu, view: NSMenu, in main: NSMenu) {
    file.addItem(.separator())
    file.addItem(item("Save Screenshot", "p", #selector(screenshot)))
    file.addItem(item("Copy Screenshot", "p", #selector(copyScreenshot), shift: true))
    file.addItem(item("Copy Region…", "r", #selector(copyRegion)))
    file.addItem(item("Save Region…", "r", #selector(saveRegion), shift: true))
    file.addItem(.separator())
    file.addItem(item("Record to File", "v", #selector(toggleRecording)))
    file.addItem(item("Record to Clipboard", "v", #selector(recordToClipboard), shift: true))
    file.addItem(item("Record Region to File…", "b", #selector(recordRegion)))
    file.addItem(item("Record Region to Clipboard…", "b", #selector(recordRegionToClipboard), shift: true))
    let options = NSMenuItem(title: "Recording Options", action: nil, keyEquivalent: "")
    options.submenu = recordingOptions
    file.addItem(options)

    view.addItem(.separator())
    view.addItem(item("Show Connection Info", "s", #selector(toggleStats)))
    view.addItem(item("Show Debug Panel", "g", #selector(toggleDebug)))
    view.addItem(item("Show Controls", "m", #selector(toggleControls)))
    view.addItem(item("Enter Full Screen", "f", #selector(toggleFullScreen)))
    view.addItem(.separator())
    view.addItem(
      NSMenuItem(
        title: "Show Toolbar", action: #selector(NSWindow.toggleToolbarShown(_:)), keyEquivalent: ""))
    view.addItem(
      NSMenuItem(
        title: "Customize Toolbar…", action: #selector(NSWindow.runToolbarCustomizationPalette(_:)),
        keyEquivalent: ""))

    let displays = NSMenuItem(title: "Displays", action: nil, keyEquivalent: "")
    displays.submenu = displaysMenu
    connection.addItem(displays)
    connection.addItem(.separator())
    connection.addItem(item("Lock Pointer", "l", #selector(togglePointerLock)))
    let keys = NSMenuItem(title: "Send Keys to Host", action: #selector(toggleKeyboard), keyEquivalent: "")
    keys.target = self
    connection.addItem(keys)
    connection.addItem(.separator())
    connection.addItem(item("Mute Audio", "a", #selector(toggleAudio)))
    connection.addItem(item("Share Clipboard", "c", #selector(toggleClipboard)))
    connection.addItem(item("Reset Host Zoom", "0", #selector(resetZoom)))
    connection.addItem(.separator())
    connection.addItem(item("Disconnect", "d", #selector(disconnect)))
    let item = NSMenuItem()
    item.submenu = connection
    main.addItem(item)
  }

  private func item(_ title: String, _ key: String, _ action: Selector, shift: Bool = false)
    -> NSMenuItem
  {
    let i = NSMenuItem(title: title, action: action, keyEquivalent: key)
    i.keyEquivalentModifierMask = shift ? Self.hot.union(.shift) : Self.hot
    i.target = self
    return i
  }

  // MARK: state

  func validateMenuItem(_ item: NSMenuItem) -> Bool {
    let streaming = model.phase == .streaming
    let recording = model.recordingSince != nil
    switch item.action {
    case #selector(toggleStats):
      item.title = model.showStats ? "Hide Connection Info" : "Show Connection Info"
    case #selector(toggleDebug):
      item.title = model.showDebug ? "Hide Debug Panel" : "Show Debug Panel"
    case #selector(toggleControls):
      item.state = model.hudVisible ? .on : .off
      return streaming && model.fullScreen
    case #selector(toggleFullScreen):
      item.title = model.fullScreen ? "Exit Full Screen" : "Enter Full Screen"
    case #selector(togglePointerLock):
      item.title = model.pointerLocked ? "Unlock Pointer" : "Lock Pointer"
    case #selector(toggleKeyboard):
      item.state = model.keyboardCaptured ? .on : .off
    case #selector(toggleAudio):
      item.state = model.audioMuted ? .on : .off
    case #selector(toggleClipboard):
      item.state = model.clipboardSync ? .on : .off
    case #selector(toggleRecording):
      item.title = recording ? "Stop Recording" : "Record to File"
    case #selector(recordToClipboard), #selector(recordRegion), #selector(recordRegionToClipboard):
      return streaming && !recording
    default:
      break
    }
    return streaming
  }

  func menuNeedsUpdate(_ menu: NSMenu) {
    menu.removeAllItems()
    if menu === recordingOptions {
      for item in RecordingOptionMenu.menuItems() { menu.addItem(item) }
      return
    }
    for (index, d) in model.displays.enumerated() {
      let title = d.width > 0 ? "\(d.name) (\(d.sizeLabel))" : d.name
      let i = item(title, index < 9 ? "\(index + 1)" : "", #selector(selectDisplay(_:)))
      if index >= 9 { i.keyEquivalentModifierMask = [] }
      i.state = d.id == model.activeDisplay ? .on : .off
      i.tag = Int(d.id)
      if d.isVirtual { i.image = NSImage(systemSymbolName: "macwindow", accessibilityDescription: nil) }
      menu.addItem(i)
    }
    if menu.items.isEmpty {
      let none = NSMenuItem(title: "No Displays", action: nil, keyEquivalent: "")
      none.isEnabled = false
      menu.addItem(none)
    }
  }

  // MARK: actions

  @objc private func disconnect() { model.disconnect() }
  @objc private func toggleStats() { model.showStats.toggle() }
  @objc private func toggleDebug() { model.showDebug.toggle() }
  @objc private func togglePointerLock() { model.togglePointerLock() }
  @objc private func toggleKeyboard() { model.setKeyboardCaptured(!model.keyboardCaptured) }
  @objc private func toggleControls() { model.toggleHUD() }
  @objc private func toggleFullScreen() { model.toggleFullScreen() }
  @objc private func resetZoom() { model.resetHostZoom() }
  @objc private func screenshot() { model.takeScreenshot() }
  @objc private func toggleRecording() { model.toggleRecording() }
  @objc private func recordToClipboard() { model.toggleRecording(toClipboard: true) }
  @objc private func recordRegion() { model.toggleRecording(region: true) }
  @objc private func recordRegionToClipboard() {
    model.toggleRecording(toClipboard: true, region: true)
  }
  @objc private func copyScreenshot() { model.takeScreenshot(toClipboard: true) }
  @objc private func copyRegion() { model.takeRegionScreenshot(toClipboard: true) }
  @objc private func saveRegion() { model.takeRegionScreenshot(toClipboard: false) }
  @objc private func toggleAudio() { model.toggleAudio() }
  @objc private func toggleClipboard() { model.toggleClipboardSync() }
  @objc private func selectDisplay(_ sender: NSMenuItem) { model.selectDisplay(UInt32(sender.tag)) }
}
