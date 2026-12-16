import AppKit

/// The "Stream" menu: every ⌃⌥⌘ hotkey as a menu item, so they're
/// discoverable and reachable with the mouse. While streaming, StreamView's
/// key monitor consumes ⌃⌥⌘ combos before menu key equivalents are looked
/// at, so each shortcut acts once; the equivalents here are for display and
/// for when the stream view isn't handling keys.
@MainActor
final class StreamMenu: NSObject, NSMenuDelegate {
  private let model: AppModel
  private let menu = NSMenu(title: "Stream")
  private let displaysMenu = NSMenu(title: "Displays")
  private static let hot: NSEvent.ModifierFlags = [.control, .option, .command]

  init(model: AppModel) {
    self.model = model
    super.init()
    menu.delegate = self
    menu.autoenablesItems = false
    displaysMenu.delegate = self
    displaysMenu.autoenablesItems = false
  }

  func install(in main: NSMenu) {
    let item = NSMenuItem()
    item.submenu = menu
    main.addItem(item)
  }

  func menuNeedsUpdate(_ menu: NSMenu) {
    if menu === displaysMenu {
      rebuildDisplays()
    } else {
      rebuild()
    }
  }

  private func item(_ title: String, _ key: String, _ action: Selector, on: Bool = false) -> NSMenuItem {
    let i = NSMenuItem(title: title, action: action, keyEquivalent: key)
    i.keyEquivalentModifierMask = Self.hot
    i.target = self
    i.state = on ? .on : .off
    i.isEnabled = model.phase == .streaming
    return i
  }

  private func rebuild() {
    menu.removeAllItems()
    menu.addItem(item("Disconnect", "d", #selector(disconnect)))
    menu.addItem(.separator())
    let displays = NSMenuItem(title: "Displays", action: nil, keyEquivalent: "")
    displays.submenu = displaysMenu
    displays.isEnabled = model.phase == .streaming && !model.displays.isEmpty
    menu.addItem(displays)
    menu.addItem(item("Show Stats", "s", #selector(toggleStats), on: model.showStats))
    menu.addItem(item("Pointer Lock", "l", #selector(togglePointerLock), on: model.pointerLocked))
    menu.addItem(item("Show Controls", "m", #selector(toggleControls), on: model.hudVisible))
    menu.addItem(item("Mute Audio", "a", #selector(toggleAudio), on: model.audioMuted))
    menu.addItem(item("Sync Clipboard", "c", #selector(toggleClipboard), on: model.clipboardSync))
    menu.addItem(item("Reset Host Zoom", "0", #selector(resetZoom)))
    menu.addItem(.separator())
    menu.addItem(item("Save Screenshot", "p", #selector(screenshot)))
    let copy = item("Copy Screenshot", "p", #selector(copyScreenshot))
    copy.keyEquivalentModifierMask = Self.hot.union(.shift)
    menu.addItem(copy)
    menu.addItem(item("Copy Region…", "r", #selector(copyRegion)))
    let saveRegion = item("Save Region…", "r", #selector(saveRegion))
    saveRegion.keyEquivalentModifierMask = Self.hot.union(.shift)
    menu.addItem(saveRegion)
    let fullScreen = model.streamWindow?.isFullScreen == true
    menu.addItem(
      item(fullScreen ? "Exit Full Screen" : "Enter Full Screen", "f", #selector(toggleFullScreen)))
  }

  private func rebuildDisplays() {
    displaysMenu.removeAllItems()
    for (index, d) in model.displays.enumerated() {
      let key = index < 9 ? "\(index + 1)" : ""
      let title = d.width > 0 ? "\(d.name) (\(d.sizeLabel))" : d.name
      let i = item(title, key, #selector(selectDisplay(_:)), on: d.id == model.activeDisplay)
      if key.isEmpty { i.keyEquivalentModifierMask = [] }
      i.tag = Int(d.id)
      if d.isVirtual { i.image = NSImage(systemSymbolName: "macwindow", accessibilityDescription: nil) }
      displaysMenu.addItem(i)
    }
  }

  @objc private func disconnect() { model.disconnect() }
  @objc private func toggleStats() { model.showStats.toggle() }
  @objc private func togglePointerLock() { model.togglePointerLock() }
  @objc private func toggleControls() { model.toggleHUD() }
  @objc private func toggleFullScreen() { model.toggleFullScreen() }
  @objc private func resetZoom() { model.resetHostZoom() }
  @objc private func screenshot() { model.takeScreenshot() }
  @objc private func copyScreenshot() { model.takeScreenshot(toClipboard: true) }
  @objc private func copyRegion() { model.takeRegionScreenshot(toClipboard: true) }
  @objc private func saveRegion() { model.takeRegionScreenshot(toClipboard: false) }
  @objc private func toggleAudio() { model.toggleAudio() }
  @objc private func toggleClipboard() { model.toggleClipboardSync() }
  @objc private func selectDisplay(_ sender: NSMenuItem) { model.selectDisplay(UInt32(sender.tag)) }
}
