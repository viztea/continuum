import AppKit
import QuartzCore

/// Hosts the CAMetalLayer and forwards keyboard/mouse input to the host.
///
/// Local hotkeys (⌃⌥⌘ + key): Q quit, F full screen, L pointer lock, S stats.
final class StreamView: NSView {
  var client: StreamClient?
  let metalLayer = CAMetalLayer()
  private(set) lazy var renderer = MetalRenderer(layer: metalLayer)
  let overlay = NSTextField(labelWithString: "")

  private var keyMonitor: Any?
  private var tracking: NSTrackingArea?
  private var cursorHidden = false
  private var pointerLocked = false

  override init(frame: NSRect) {
    super.init(frame: frame)
    wantsLayer = true
    layerContentsRedrawPolicy = .never

    overlay.font = .monospacedSystemFont(ofSize: 11, weight: .medium)
    overlay.textColor = .white
    overlay.backgroundColor = NSColor.black.withAlphaComponent(0.55)
    overlay.drawsBackground = true
    overlay.maximumNumberOfLines = 0
    overlay.translatesAutoresizingMaskIntoConstraints = false
    addSubview(overlay)
    NSLayoutConstraint.activate([
      overlay.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 8),
      overlay.topAnchor.constraint(equalTo: topAnchor, constant: 8),
    ])
  }

  required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

  deinit {
    if let keyMonitor { NSEvent.removeMonitor(keyMonitor) }
  }

  override func makeBackingLayer() -> CALayer { metalLayer }
  override var acceptsFirstResponder: Bool { true }
  override var isOpaque: Bool { true }

  // MARK: sizing

  private var backingScale: CGFloat { window?.backingScaleFactor ?? 2 }

  private func updateDrawableSize() {
    metalLayer.contentsScale = backingScale
    renderer?.resize(
      to: CGSize(width: bounds.width * backingScale, height: bounds.height * backingScale))
  }

  override func setFrameSize(_ newSize: NSSize) {
    super.setFrameSize(newSize)
    updateDrawableSize()
  }

  override func viewDidChangeBackingProperties() {
    super.viewDidChangeBackingProperties()
    updateDrawableSize()
  }

  override func viewDidMoveToWindow() {
    super.viewDidMoveToWindow()
    updateDrawableSize()
    window?.acceptsMouseMovedEvents = true
    if keyMonitor == nil {
      keyMonitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp, .flagsChanged]) {
        [weak self] event in
        guard let self else { return event }
        return self.handleKey(event)
      }
    }
    NotificationCenter.default.addObserver(
      self, selector: #selector(windowResignedKey), name: NSWindow.didResignKeyNotification,
      object: window)
  }

  @objc private func windowResignedKey() {
    client?.releaseAll()
    setPointerLock(false)
  }

  func showStatus(_ text: String) {
    overlay.stringValue = text
  }

  // MARK: keyboard

  /// Sees every key event before AppKit dispatch (including ⌘ shortcuts and
  /// the key-up of ⌘ combos, which views never receive).
  private func handleKey(_ event: NSEvent) -> NSEvent? {
    guard event.window === window, window?.isKeyWindow == true else { return event }

    let hot: NSEvent.ModifierFlags = [.control, .option, .command]
    if event.type == .keyDown,
      event.modifierFlags.intersection(.deviceIndependentFlagsMask).isSuperset(of: hot)
    {
      switch event.keyCode {
      case 0x0C:  // Q
        NSApp.terminate(nil)
        return nil
      case 0x03:  // F
        window?.toggleFullScreen(nil)
        return nil
      case 0x25:  // L
        setPointerLock(!pointerLocked)
        return nil
      case 0x01:  // S
        overlay.isHidden.toggle()
        return nil
      default: break
      }
    }

    guard let client else { return nil }
    switch event.type {
    case .keyDown:
      // The host compositor generates auto-repeat itself.
      if !event.isARepeat, let hid = KeyMap.hid(for: event.keyCode) {
        client.key(hid, down: true)
      }
    case .keyUp:
      if let hid = KeyMap.hid(for: event.keyCode) {
        client.key(hid, down: false)
      }
    case .flagsChanged:
      if event.keyCode == 0x39 {
        // Caps Lock reports state, not presses: forward one toggle.
        client.key(0x39, down: true)
        client.key(0x39, down: false)
      } else if let down = KeyMap.modifierIsDown(keyCode: event.keyCode, flags: event.modifierFlags),
        let hid = KeyMap.hid(for: event.keyCode)
      {
        client.key(hid, down: down)
      }
    default:
      break
    }
    return nil
  }

  // MARK: pointer

  override func updateTrackingAreas() {
    super.updateTrackingAreas()
    if let tracking { removeTrackingArea(tracking) }
    let area = NSTrackingArea(
      rect: .zero,
      options: [.mouseMoved, .mouseEnteredAndExited, .activeInKeyWindow, .inVisibleRect],
      owner: self, userInfo: nil)
    addTrackingArea(area)
    tracking = area
  }

  // The host cursor is embedded in the video; hide ours to avoid two cursors.
  override func mouseEntered(with event: NSEvent) { setCursorHidden(true) }
  override func mouseExited(with event: NSEvent) { if !pointerLocked { setCursorHidden(false) } }

  private func setCursorHidden(_ hidden: Bool) {
    guard hidden != cursorHidden else { return }
    cursorHidden = hidden
    if hidden { NSCursor.hide() } else { NSCursor.unhide() }
  }

  private func setPointerLock(_ locked: Bool) {
    guard locked != pointerLocked else { return }
    pointerLocked = locked
    CGAssociateMouseAndMouseCursorPosition(locked ? 0 : 1)
    setCursorHidden(locked)
  }

  private func sendMotion(_ event: NSEvent) {
    guard let client, let renderer else { return }
    if pointerLocked {
      client.moveRel(Float(event.deltaX), Float(event.deltaY))
      return
    }
    let p = convert(event.locationInWindow, from: nil)
    let scale = backingScale
    let fit = MetalRenderer.fitRect(
      video: renderer.videoSize,
      in: CGSize(width: bounds.width * scale, height: bounds.height * scale))
    guard fit.width > 0, fit.height > 0 else { return }
    // View coordinates are bottom-left origin; the video is top-left.
    let px = p.x * scale
    let py = (bounds.height - p.y) * scale
    let x = Float((px - fit.minX) / fit.width).clamped(to: 0...1)
    let y = Float((py - fit.minY) / fit.height).clamped(to: 0...1)
    client.moveAbs(x, y)
  }

  override func mouseMoved(with event: NSEvent) { sendMotion(event) }
  override func mouseDragged(with event: NSEvent) { sendMotion(event) }
  override func rightMouseDragged(with event: NSEvent) { sendMotion(event) }
  override func otherMouseDragged(with event: NSEvent) { sendMotion(event) }

  override func mouseDown(with event: NSEvent) {
    window?.makeFirstResponder(self)
    sendMotion(event)
    client?.button(1, down: true)
  }
  override func mouseUp(with event: NSEvent) { client?.button(1, down: false) }
  override func rightMouseDown(with event: NSEvent) { client?.button(2, down: true) }
  override func rightMouseUp(with event: NSEvent) { client?.button(2, down: false) }

  private func otherButton(_ event: NSEvent) -> UInt8? {
    switch event.buttonNumber {
    case 2: return 3  // middle
    case 3: return 4  // back
    case 4: return 5  // forward
    default: return nil
    }
  }
  override func otherMouseDown(with event: NSEvent) {
    if let b = otherButton(event) { client?.button(b, down: true) }
  }
  override func otherMouseUp(with event: NSEvent) {
    if let b = otherButton(event) { client?.button(b, down: false) }
  }

  override func scrollWheel(with event: NSEvent) {
    // macOS deltas are positive when content should move down; the wire uses
    // the Wayland convention (positive = scroll down), hence the negation.
    if event.hasPreciseScrollingDeltas {
      client?.scroll(
        Float(-event.scrollingDeltaX), Float(-event.scrollingDeltaY), precise: true)
    } else {
      client?.scroll(
        Float(-event.scrollingDeltaX * 120), Float(-event.scrollingDeltaY * 120), precise: false)
    }
  }
}

extension Comparable {
  fileprivate func clamped(to r: ClosedRange<Self>) -> Self { min(max(self, r.lowerBound), r.upperBound) }
}
