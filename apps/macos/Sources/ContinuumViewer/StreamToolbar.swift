import AppKit
import Combine
import SwiftUI

/// The stream window's toolbar: a standard, customizable NSToolbar under
/// the host's name (the window title) and display (the subtitle). Items
/// follow the model: their symbols and labels say what a click will do.
@MainActor
final class StreamToolbar: NSObject, NSToolbarDelegate, NSMenuDelegate {
  private let model: AppModel
  let toolbar: NSToolbar
  private var items: [NSToolbarItem.Identifier: NSToolbarItem] = [:]
  private var watchers: Set<AnyCancellable> = []
  private let displayMenu = NSMenu()

  private enum ID: String, CaseIterable {
    case display, status, info, pointerLock, keyboard, audio, clipboard, screenshot, record,
      fullScreen, resetZoom, disconnect
    var id: NSToolbarItem.Identifier { .init("continuum.stream.\(rawValue)") }
  }

  init(model: AppModel) {
    self.model = model
    toolbar = NSToolbar(identifier: "ContinuumStreamToolbar")
    super.init()
    toolbar.delegate = self
    toolbar.displayMode = .iconOnly
    toolbar.allowsUserCustomization = true
    toolbar.autosavesConfiguration = true
    displayMenu.delegate = self

    let refresh: () -> Void = { [weak self] in DispatchQueue.main.async { self?.update() } }
    for p in [
      model.$pointerLocked.map { _ in () }.eraseToAnyPublisher(),
      model.$keyboardCaptured.map { _ in () }.eraseToAnyPublisher(),
      model.$audioMuted.map { _ in () }.eraseToAnyPublisher(),
      model.$clipboardSync.map { _ in () }.eraseToAnyPublisher(),
      model.$recordingSince.map { _ in () }.eraseToAnyPublisher(),
      model.$fullScreen.map { _ in () }.eraseToAnyPublisher(),
      model.$displays.map { _ in () }.eraseToAnyPublisher(),
      model.$showStats.map { _ in () }.eraseToAnyPublisher(),
      model.$phase.map { _ in () }.eraseToAnyPublisher(),
    ] {
      p.sink { refresh() }.store(in: &watchers)
    }
  }

  func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
    // Stats beside the title; then, at the right, what's shown, input and
    // sharing, capture, and the window.
    [
      ID.status.id, .flexibleSpace, ID.display.id, .space, ID.pointerLock.id, ID.keyboard.id,
      ID.audio.id, ID.clipboard.id, .space, ID.screenshot.id, ID.record.id, .space, ID.info.id,
      ID.fullScreen.id,
    ]
  }

  func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
    ID.allCases.map(\.id) + [.space, .flexibleSpace]
  }

  func toolbar(
    _ toolbar: NSToolbar, itemForItemIdentifier id: NSToolbarItem.Identifier,
    willBeInsertedIntoToolbar flag: Bool
  ) -> NSToolbarItem? {
    guard let which = ID.allCases.first(where: { $0.id == id }) else { return nil }
    let item: NSToolbarItem
    switch which {
    case .display:
      let m = NSMenuToolbarItem(itemIdentifier: id)
      m.menu = displayMenu
      m.showsIndicator = true
      item = m
    case .screenshot:
      let m = NSMenuToolbarItem(itemIdentifier: id)
      m.menu = screenshotMenu()
      m.showsIndicator = false
      item = m
    case .record:
      let m = NSMenuToolbarItem(itemIdentifier: id)
      m.showsIndicator = false
      item = m
    case .status:
      let view = NSHostingView(rootView: StreamStatusItem().environmentObject(model))
      view.sizingOptions = [.intrinsicContentSize]
      item = NSToolbarItem(itemIdentifier: id)
      item.view = view
      // Plain text, not a glass capsule.
      item.isBordered = false
    default:
      item = NSToolbarItem(itemIdentifier: id)
      item.isBordered = true
      item.target = self
      item.action = #selector(clicked(_:))
    }
    item.paletteLabel = Self.paletteLabel(which)
    items[id] = item
    configure(which, item)
    return item
  }

  private static func paletteLabel(_ which: ID) -> String {
    switch which {
    case .display: "Display"
    case .status: "Status"
    case .info: "Connection Info"
    case .pointerLock: "Pointer Lock"
    case .keyboard: "Keyboard"
    case .audio: "Audio"
    case .clipboard: "Clipboard"
    case .screenshot: "Screenshot"
    case .record: "Record"
    case .fullScreen: "Full Screen"
    case .resetZoom: "Reset Zoom"
    case .disconnect: "Disconnect"
    }
  }

  private func update() {
    for which in ID.allCases {
      if let item = items[which.id] { configure(which, item) }
    }
  }

  private func symbol(_ name: String, red: Bool = false) -> NSImage? {
    let image = NSImage(systemSymbolName: name, accessibilityDescription: nil)
    guard red else { return image }
    return image?.withSymbolConfiguration(.init(paletteColors: [.systemRed]))
  }

  /// Symbol, label and tooltip for the model's current state.
  private func configure(_ which: ID, _ item: NSToolbarItem) {
    let m = model
    let streaming = m.phase == .streaming
    item.isEnabled = streaming || which == .disconnect
    switch which {
    case .display:
      let name = m.activeDisplayInfo?.name ?? "Display"
      item.label = "Display"
      item.image = symbol(m.activeDisplayInfo?.isVirtual == true ? "macwindow" : "display")
      item.toolTip = "Showing \(name). Choose another display (⌃⌥⌘1–9)"
      if #available(macOS 15, *) {
        item.isHidden = m.displays.count < 2
      } else {
        item.isEnabled = streaming && m.displays.count > 1
      }
    case .status:
      item.label = "Status"
      item.toolTip = "Frame rate, bitrate and round trip. Click for Connection Info"
    case .info:
      item.label = "Info"
      item.image = symbol(m.showStats ? "info.circle.fill" : "info.circle")
      item.toolTip = m.showStats ? "Hide Connection Info (⌃⌥⌘S)" : "Show Connection Info (⌃⌥⌘S)"
    case .pointerLock:
      item.label = m.pointerLocked ? "Unlock Pointer" : "Lock Pointer"
      item.image = symbol(m.pointerLocked ? "cursorarrow.square.fill" : "cursorarrow.square")
      item.toolTip =
        m.pointerLocked
        ? "Release the pointer (⌃⌥⌘L)" : "Lock the pointer to the stream, for games (⌃⌥⌘L)"
    case .keyboard:
      item.label = "Keyboard"
      item.image = symbol(m.keyboardCaptured ? "keyboard.fill" : "keyboard")
      item.toolTip =
        m.keyboardCaptured
        ? "Keys go to the host. Click to keep them on this Mac"
        : "Keys stay on this Mac. Click to send them to the host"
    case .audio:
      item.label = m.audioMuted ? "Unmute" : "Mute"
      item.image = symbol(m.audioMuted ? "speaker.slash" : "speaker.wave.2")
      item.toolTip = m.audioMuted ? "Play the host's audio (⌃⌥⌘A)" : "Mute the host's audio (⌃⌥⌘A)"
    case .clipboard:
      item.label = "Clipboard"
      item.image = symbol(m.clipboardSync ? "list.clipboard.fill" : "list.clipboard")
      item.toolTip =
        m.clipboardSync
        ? "Clipboard shared with the host. Click to stop sharing (⌃⌥⌘C)"
        : "Clipboard not shared. Click to share it with the host (⌃⌥⌘C)"
    case .screenshot:
      item.label = "Screenshot"
      item.image = symbol("camera")
      item.toolTip = "Take a screenshot of the stream"
    case .record:
      guard let menuItem = item as? NSMenuToolbarItem else { return }
      if m.recordingSince != nil {
        item.label = "Stop"
        item.image = symbol("stop.circle.fill", red: true)
        item.toolTip = "Stop recording and save (⌃⌥⌘V)"
        menuItem.menu = NSMenu()
        item.target = self
        item.action = #selector(clicked(_:))
      } else {
        item.label = "Record"
        item.image = symbol("record.circle")
        item.toolTip = "Record the stream"
        menuItem.menu = recordMenu()
        item.target = nil
        item.action = nil
      }
    case .fullScreen:
      item.label = m.fullScreen ? "Exit Full Screen" : "Full Screen"
      item.image = symbol(
        m.fullScreen ? "arrow.down.right.and.arrow.up.left" : "arrow.up.left.and.arrow.down.right")
      item.toolTip = m.fullScreen ? "Exit full screen (⌃⌥⌘F)" : "Enter full screen (⌃⌥⌘F)"
    case .resetZoom:
      item.label = "Reset Zoom"
      item.image = symbol("1.magnifyingglass")
      item.toolTip = "Undo the host desktop's zoom (⌃⌥⌘0)"
    case .disconnect:
      item.label = "Disconnect"
      item.image = symbol("xmark.circle")
      item.toolTip = "Disconnect (⌃⌥⌘D)"
    }
  }

  @objc private func clicked(_ sender: NSToolbarItem) {
    guard let which = ID.allCases.first(where: { $0.id == sender.itemIdentifier }) else { return }
    switch which {
    case .info: model.showStats.toggle()
    case .pointerLock: model.togglePointerLock()
    case .keyboard: model.toggleKeyboardCapture()
    case .audio: model.toggleAudio()
    case .clipboard: model.toggleClipboardSync()
    case .record: model.stopRecording()
    case .fullScreen: model.toggleFullScreen()
    case .resetZoom: model.resetHostZoom()
    case .disconnect: model.disconnect()
    default: break
    }
  }

  // MARK: menus

  private func screenshotMenu() -> NSMenu {
    let menu = NSMenu()
    menu.addItem(action("Save Screenshot") { $0.takeScreenshot() })
    menu.addItem(action("Copy Screenshot") { $0.takeScreenshot(toClipboard: true) })
    menu.addItem(.separator())
    menu.addItem(action("Copy Region…") { $0.takeRegionScreenshot(toClipboard: true) })
    menu.addItem(action("Save Region…") { $0.takeRegionScreenshot(toClipboard: false) })
    return menu
  }

  private func recordMenu() -> NSMenu {
    let menu = NSMenu()
    menu.addItem(action("Record to File") { $0.toggleRecording() })
    menu.addItem(action("Record to Clipboard") { $0.toggleRecording(toClipboard: true) })
    menu.addItem(.separator())
    menu.addItem(action("Record Region to File…") { $0.toggleRecording(region: true) })
    menu.addItem(action("Record Region to Clipboard…") { $0.toggleRecording(toClipboard: true, region: true) })
    menu.addItem(.separator())
    for item in RecordingOptionMenu.menuItems() { menu.addItem(item) }
    return menu
  }

  private func action(_ title: String, _ run: @escaping (AppModel) -> Void) -> NSMenuItem {
    let item = ClosureMenuItem(title: title) { [weak self] in
      if let model = self?.model { run(model) }
    }
    return item
  }

  /// The display menu lists the host's displays when it opens.
  func menuNeedsUpdate(_ menu: NSMenu) {
    guard menu === displayMenu else { return }
    menu.removeAllItems()
    for (index, d) in model.displays.enumerated() {
      let title = d.width > 0 ? "\(d.name) (\(d.sizeLabel))" : d.name
      let item = ClosureMenuItem(title: title) { [weak self] in self?.model.selectDisplay(d.id) }
      item.state = d.id == model.activeDisplay ? .on : .off
      if index < 9 {
        item.keyEquivalent = "\(index + 1)"
        item.keyEquivalentModifierMask = [.control, .option, .command]
      }
      if d.isVirtual { item.image = NSImage(systemSymbolName: "macwindow", accessibilityDescription: nil) }
      menu.addItem(item)
    }
  }
}

/// A menu item that runs a closure.
final class ClosureMenuItem: NSMenuItem {
  private let run: () -> Void

  init(title: String, _ run: @escaping () -> Void) {
    self.run = run
    super.init(title: title, action: #selector(runAction), keyEquivalent: "")
    target = self
  }

  required init(coder: NSCoder) { fatalError("init(coder:) is not supported") }

  @objc private func runAction() { run() }
}

/// The recording options (cursor, clicks, keystrokes, audio) as checkable
/// menu items, stored in UserDefaults.
enum RecordingOptionMenu {
  static let all: [(title: String, key: String, fallback: Bool)] = [
    ("Show Cursor", "recordCursor", true), ("Show Clicks", "recordClicks", false),
    ("Show Keystrokes", "recordKeys", false), ("Include Audio", "recordAudio", true),
  ]

  static func value(_ key: String, _ fallback: Bool) -> Bool {
    UserDefaults.standard.object(forKey: key) as? Bool ?? fallback
  }

  @MainActor
  static func menuItems() -> [NSMenuItem] {
    all.map { option in
      let item = ClosureMenuItem(title: option.title) {
        UserDefaults.standard.set(!value(option.key, option.fallback), forKey: option.key)
      }
      item.state = value(option.key, option.fallback) ? .on : .off
      return item
    }
  }
}

/// The toolbar's live summary; a click opens Connection Info.
private struct StreamStatusItem: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
    Button {
      model.showStats.toggle()
    } label: {
      HStack(spacing: 8) {
        // A compact toolbar has no subtitle: the recording's time goes here.
        if let since = model.recordingSince {
          TimelineView(.periodic(from: since, by: 1)) { context in
            let s = max(Int(context.date.timeIntervalSince(since)), 0)
            Label(String(format: "%d:%02d", s / 60, s % 60), systemImage: "record.circle.fill")
              .foregroundStyle(.red)
          }
        }
        Text(model.summary)
          .foregroundStyle(.secondary)
      }
      .font(.system(size: 11, weight: .medium, design: .monospaced))
      .lineLimit(1)
      .fixedSize()
      .padding(.horizontal, 4)
    }
    .buttonStyle(.plain)
  }
}

// MARK: - Connection Info

/// A small floating window with the stream's numbers (⌃⌥⌘S, the toolbar's
/// Info button). It never takes the keyboard from the stream.
@MainActor
final class ConnectionInfoPanel: NSPanel, NSWindowDelegate {
  var onClose: () -> Void = {}

  init(model: AppModel) {
    super.init(
      contentRect: NSRect(x: 0, y: 0, width: 340, height: 560),
      styleMask: [.titled, .closable, .resizable, .utilityWindow, .nonactivatingPanel],
      backing: .buffered, defer: true)
    title = "Connection Info"
    isFloatingPanel = true
    hidesOnDeactivate = true
    becomesKeyOnlyIfNeeded = true
    isReleasedWhenClosed = false
    contentMinSize = NSSize(width: 300, height: 320)
    let host = NSHostingController(rootView: ConnectionInfoView().environmentObject(model))
    host.sizingOptions = []
    contentViewController = host
    setContentSize(NSSize(width: 340, height: 560))
    setFrameAutosaveName("ContinuumConnectionInfo")
    delegate = self
  }

  func windowWillClose(_ notification: Notification) { onClose() }
}

private struct ConnectionInfoView: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
    if let i = model.info {
      Form {
        Section {
          HStack(spacing: 0) {
            figure(String(format: "%.0f", i.fps), "fps", "Frame rate")
            Divider()
            figure(String(format: "%.1f", i.mbps), "Mbps", "Bitrate")
            Divider()
            figure(i.captureToScreenMs.map { String(format: "%.0f", $0) } ?? "–", "ms", "To screen")
          }
          .frame(maxWidth: .infinity)
        }
        Section("Connection") {
          row("Host", model.hostName.replacingOccurrences(of: ":9870", with: ""))
          if let d = model.activeDisplayInfo { row("Display", "\(d.name), \(d.sizeLabel)") }
          if i.targetMbps > 0 { row("Bitrate target", String(format: "%.1f Mbps", i.targetMbps)) }
          row("Round trip", ms(i.roundTripMs))
          row("Network", ms(i.networkMs))
          row("Frames lost", String(format: "%.0f/s (%u in all)", i.lostPerSecond, i.lostTotal))
          row("Frames recovered", "\(i.recovered)")
        }
        Section("This Mac") {
          row("Decode", ms(i.decodeMs))
          if let e = i.captureToScreenMs {
            row("Capture to screen", "\(ms(e)) (p95 \(ms(i.captureToScreenP95 ?? 0)))")
          }
          if let d = i.decodedToShownMs {
            row("Decoded to shown", "\(ms(d)) (p95 \(ms(i.decodedToShownP95 ?? 0)))")
          }
          row("Decode errors", "\(i.decodeErrors)")
        }
        if let h = i.host {
          Section("Host") {
            row("Encoder", h.encoder)
            if h.fps == 0 {
              row("Encoding", "Idle")
            } else {
              row("Frame rate", String(format: "%.0f fps", h.fps))
              row("Encode", "\(ms(h.encodeMs)) (max \(ms(h.encodeMaxMs)))")
              row("Waiting for frames", ms(h.waitMs))
              row("Send", ms(h.sendMs))
            }
          }
        }
        if let a = i.audio {
          Section("Audio") {
            row("Buffered", String(format: "%.0f ms (target %.0f)", a.bufferedMs, a.targetMs))
            row("Concealed", "\(a.concealed)")
            row("Recovered", "\(a.recovered)")
            row("Underruns", "\(a.underruns)")
          }
        }
      }
      .formStyle(.grouped)
    } else {
      ContentUnavailableView(
        "Not Connected", systemImage: "info.circle",
        description: Text("Figures appear once the stream starts."))
    }
  }

  private func figure(_ value: String, _ unit: String, _ caption: String) -> some View {
    VStack(spacing: 2) {
      HStack(alignment: .firstTextBaseline, spacing: 3) {
        Text(value).font(.title2.weight(.semibold)).monospacedDigit()
        Text(unit).font(.caption).foregroundStyle(.secondary)
      }
      Text(caption).font(.caption).foregroundStyle(.secondary)
    }
    .frame(maxWidth: .infinity)
  }

  private func row(_ label: String, _ value: String) -> some View {
    LabeledContent(label) {
      Text(value).monospacedDigit().textSelection(.enabled)
    }
  }

  private func ms(_ v: Double) -> String { String(format: "%.1f ms", v) }
}
