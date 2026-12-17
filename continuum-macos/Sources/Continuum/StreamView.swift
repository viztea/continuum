import CContinuum
import AppKit
import QuartzCore

/// Hosts the CAMetalLayer and forwards keyboard/mouse input to the host.
///
/// Local hotkeys (⌃⌥⌘ + key): M controls, 1–9 display, S stats, L pointer
/// lock, F full screen, D disconnect, A mute host audio, C clipboard sync,
/// P screenshot (⇧ copies), R region to the clipboard (⇧ saves), V record
/// (⇧ to the clipboard), B record a region (⇧ to the clipboard), 0 reset
/// host zoom, Q quit.
final class StreamView: NSView {
  var client: StreamClient?
  weak var model: AppModel?
  let metalLayer = CAMetalLayer()
  let renderer: MetalRenderer?

  /// Set by the window controller; shows the local cursor while the HUD is up.
  var hudVisible = false {
    didSet { updateCursor() }
  }

  /// A region is being selected over the stream: show the local cursor,
  /// keep keys here (Escape calls `cancelSelection`).
  var selecting = false {
    didSet { updateCursor() }
  }
  var cancelSelection: (() -> Void)?

  /// Where the video is drawn, in view points (bottom-left origin), and the
  /// video's size in pixels.
  func videoFrame() -> (CGRect, CGSize)? {
    guard let renderer else { return nil }
    let video = renderer.videoSize
    let s = backingScale
    let fit = MetalRenderer.fitRect(
      video: video, in: CGSize(width: bounds.width * s, height: bounds.height * s))
    guard fit.width > 0, fit.height > 0, video.width > 0 else { return nil }
    // fitRect is top-left origin in pixels.
    let rect = CGRect(
      x: fit.minX / s, y: bounds.height - fit.maxY / s, width: fit.width / s, height: fit.height / s)
    return (rect, video)
  }

  /// Height of the HUD region at the top: no input is forwarded under it
  /// while it's showing.
  private let hudZone: CGFloat = 64

  /// Host cursor (metadata mode): drawn locally so it moves with zero latency.
  private var remoteImage: (CGImage, CGPoint)?
  private var remoteCursor: NSCursor?
  private var remoteCursorScale: CGFloat = 0
  private var remoteVisible = true
  /// Where the host cursor is (normalized, top-left origin).
  private var remotePosition = CGPoint(x: 0.5, y: 0.5)
  /// The host cursor drawn where the host has it, while the pointer is
  /// locked (the local one is hidden and doesn't move): it shows when the
  /// host shows one, as on a desktop, and not when the app hides it, as
  /// games do.
  private let lockedCursor: CALayer = {
    let l = CALayer()
    l.isHidden = true
    l.zPosition = 100
    l.contentsGravity = .resize
    l.actions = ["position": NSNull(), "bounds": NSNull(), "contents": NSNull(), "hidden": NSNull()]
    return l
  }()

  /// Keeps the panel at its maximum refresh while streaming (ProMotion would
  /// otherwise lower it and delay presents by up to a frame).
  private var refreshPin: CADisplayLink?

  private var keyMonitor: Any?
  private var tracking: NSTrackingArea?
  private var cursorHidden = false
  private var pointerInside = false
  private(set) var pointerLocked = false

  override init(frame: NSRect) {
    renderer = MetalRenderer(layer: metalLayer)
    super.init(frame: frame)
    wantsLayer = true
    layerContentsRedrawPolicy = .never
    metalLayer.addSublayer(lockedCursor)
  }

  required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

  deinit {
    refreshPin?.invalidate()
    renderer?.stop()
    if let keyMonitor { NSEvent.removeMonitor(keyMonitor) }
    if cursorHidden { NSCursor.unhide() }
    if pointerLocked { CGAssociateMouseAndMouseCursorPosition(1) }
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
    window?.invalidateCursorRects(for: self)
    updateLockedCursor()
  }

  override func viewDidChangeBackingProperties() {
    super.viewDidChangeBackingProperties()
    updateDrawableSize()
  }

  override func viewDidMoveToWindow() {
    super.viewDidMoveToWindow()
    updateDrawableSize()
    window?.acceptsMouseMovedEvents = true
    pinRefreshRate()
    if let window {
      NotificationCenter.default.addObserver(
        self, selector: #selector(occlusionChanged), name: NSWindow.didChangeOcclusionStateNotification,
        object: window)
      occlusionChanged()
    }
    if window != nil, keyMonitor == nil {
      keyMonitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp, .flagsChanged]) {
        [weak self] event in
        guard let self else { return event }
        return self.handleKey(event)
      }
    } else if window == nil, let monitor = keyMonitor {
      NSEvent.removeMonitor(monitor)
      keyMonitor = nil
    }
  }

  private func pinRefreshRate() {
    refreshPin?.invalidate()
    refreshPin = nil
    guard let window else { return }
    let maxFPS = Float(window.screen?.maximumFramesPerSecond ?? 60)
    let link = displayLink(target: self, selector: #selector(refreshTick))
    link.preferredFrameRateRange = CAFrameRateRange(
      minimum: maxFPS, maximum: maxFPS, preferred: maxFPS)
    link.add(to: .main, forMode: .common)
    refreshPin = link
  }

  private var timingTicks = 0

  /// Frame timing (Settings, experimental): a few times a second, tell the
  /// host when this display refreshes, so it sends each refresh the newest
  /// frame that still makes it.
  @objc private func refreshTick(_ link: CADisplayLink) {
    timingTicks += 1
    guard timingTicks % 15 == 0, UserDefaults.standard.bool(forKey: "frameTiming"), let client
    else { return }
    let period = link.targetTimestamp - link.timestamp
    guard period > 0.002, period < 0.1 else { return }
    // CACurrentMediaTime → the client's clock (cn_now_us).
    let nowUs = cn_now_us()
    let ahead = link.targetTimestamp - CACurrentMediaTime()
    let next = UInt64(max(0, Double(nowUs) + ahead * 1e6))
    client.reportDisplayTiming(periodUs: UInt32(period * 1e6), nextVsyncUs: next)
  }

  @objc private func occlusionChanged() {
    // CONTINUUM_DEBUG_RENDER_HIDDEN keeps drawing off-screen (for screenshots).
    let always = ProcessInfo.processInfo.environment["CONTINUUM_DEBUG_RENDER_HIDDEN"] != nil
    renderer?.setVisible(always || (window?.occlusionState.contains(.visible) ?? false))
  }

  // MARK: keyboard

  /// Sees every key event before AppKit dispatch (including ⌘ shortcuts and
  /// the key-up of ⌘ combos, which views never receive).
  /// A key event from the system shortcut tap (no window attached): handled
  /// like any other key while this view's window is focused.
  func handleTappedKey(_ event: NSEvent) -> Bool {
    handleKey(event, tapped: true) == nil
  }

  private func handleKey(_ event: NSEvent, tapped: Bool = false) -> NSEvent? {
    guard tapped || event.window === window, window?.isKeyWindow == true else { return event }
    // Let text fields in popovers etc. work normally.
    if let responder = window?.firstResponder, responder !== self, responder is NSText {
      return event
    }

    // Selecting a region or taking a screenshot: keys stay here; Escape
    // cancels a selection.
    if selecting || model?.shooting == true {
      if event.type == .keyDown, event.keyCode == 0x35 { cancelSelection?() }
      return nil
    }

    let hot: NSEvent.ModifierFlags = [.control, .option, .command]
    let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
    if event.type == .keyDown, flags.isSuperset(of: hot) {
      if handleHotkey(event.keyCode, shift: flags.contains(.shift)) { return nil }
    }
    // Keys are this Mac's until the stream is clicked (menu shortcuts work).
    guard model?.keyboardCaptured == true else { return event }

    guard let client, model?.phase == .streaming else { return nil }
    switch event.type {
    case .keyDown:
      // The host compositor generates auto-repeat itself.
      if !event.isARepeat, let hid = KeyMap.hid(for: event.keyCode) {
        client.key(hid, down: true)
        if let (text, typing) = RecordingMarks.label(event) {
          client.marks.key(text, typing: typing)
        }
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

  private func handleHotkey(_ keyCode: UInt16, shift: Bool) -> Bool {
    guard let model else { return false }
    let digits: [UInt16: Int] = [
      0x12: 0, 0x13: 1, 0x14: 2, 0x15: 3, 0x17: 4, 0x16: 5, 0x1A: 6, 0x1C: 7, 0x19: 8,
    ]
    if let index = digits[keyCode] {
      model.selectDisplay(index: index)
      return true
    }
    switch keyCode {
    case 0x0C: NSApp.terminate(nil)  // Q
    case 0x03: model.toggleFullScreen()  // F
    case 0x25: setPointerLock(!pointerLocked)  // L
    case 0x01: model.showStats.toggle()  // S
    case 0x2E: model.toggleHUD()  // M
    case 0x02: model.disconnect()  // D
    case 0x1D: model.resetHostZoom()  // 0
    case 0x00: model.toggleAudio()  // A
    case 0x08: model.toggleClipboardSync()  // C
    case 0x23: model.takeScreenshot(toClipboard: shift)  // P (⇧: copy)
    case 0x0F: model.takeRegionScreenshot(toClipboard: !shift)  // R (⇧: save)
    case 0x09: model.toggleRecording(toClipboard: shift)  // V (⇧: to the clipboard)
    case 0x0B: model.toggleRecording(toClipboard: shift, region: true)  // B (⇧: clipboard)
    default: return false
    }
    return true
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

  override func mouseEntered(with event: NSEvent) {
    pointerInside = true
    updateCursor()
  }

  override func mouseExited(with event: NSEvent) {
    pointerInside = false
    updateCursor()
  }

  /// Cursor over the stream:
  /// - host sends cursor metadata → show its shape as our own cursor (moves
  ///   with the local pointer, no round trip), hidden when the host hides it;
  /// - otherwise the cursor is baked into the video → hide ours.
  /// Pointer locked: ours is hidden and still, so the host cursor is drawn
  /// where the host has it, whenever the host shows one.
  /// The HUD always gets a normal arrow.
  private func updateCursor() {
    let streaming = model?.phase == .streaming
    let local = remoteImage != nil && remoteVisible
    let hide =
      !selecting && (pointerLocked || (pointerInside && !hudVisible && streaming && !local))
    if hide != cursorHidden {
      cursorHidden = hide
      if hide { NSCursor.hide() } else { NSCursor.unhide() }
    }
    window?.invalidateCursorRects(for: self)
    updateLockedCursor()
  }

  private func updateLockedCursor() {
    let show =
      pointerLocked && remoteVisible && !hudVisible && !selecting
      && model?.phase == .streaming
    guard show, let (image, hot) = remoteImage, let (video, pixels) = videoFrame(),
      pixels.width > 0
    else {
      if !lockedCursor.isHidden { lockedCursor.isHidden = true }
      return
    }
    let scale = video.width / pixels.width  // points per host pixel
    let size = CGSize(width: CGFloat(image.width) * scale, height: CGFloat(image.height) * scale)
    let p = CGPoint(
      x: video.minX + remotePosition.x * video.width,
      y: video.maxY - remotePosition.y * video.height)
    if lockedCursor.contents as! CGImage? !== image { lockedCursor.contents = image }
    lockedCursor.contentsScale = backingScale
    lockedCursor.frame = CGRect(
      x: p.x - hot.x * scale, y: p.y + hot.y * scale - size.height, width: size.width,
      height: size.height)
    lockedCursor.isHidden = false
  }

  override func resetCursorRects() {
    if let c = scaledRemoteCursor(), remoteVisible, !hudVisible, !pointerLocked, !selecting {
      addCursorRect(visibleRect, cursor: c)
    }
  }

  func setRemoteCursor(_ image: CGImage, hotspot: CGPoint) {
    remoteImage = (image, hotspot)
    remoteCursor = nil  // rebuilt at the right scale on demand
    updateCursor()
  }

  func setRemoteCursor(visible: Bool, at position: CGPoint) {
    if visible { remotePosition = position }
    if visible != remoteVisible {
      remoteVisible = visible
      updateCursor()
    } else if pointerLocked {
      updateLockedCursor()
    }
  }

  /// The host cursor at the size the remote screen is drawn (host pixels →
  /// our points), rebuilt when the window or video size changes.
  private func scaledRemoteCursor() -> NSCursor? {
    guard let (image, hot) = remoteImage, let renderer else { return nil }
    let video = renderer.videoSize
    guard video.width > 0 else { return nil }
    let px = MetalRenderer.fitRect(
      video: video, in: CGSize(width: bounds.width * backingScale, height: bounds.height * backingScale))
    let scale = px.width / video.width / backingScale  // points per host pixel
    if let c = remoteCursor, abs(scale - remoteCursorScale) < 0.001 { return c }
    let size = NSSize(width: CGFloat(image.width) * scale, height: CGFloat(image.height) * scale)
    let ns = NSImage(cgImage: image, size: size)
    let c = NSCursor(image: ns, hotSpot: NSPoint(x: hot.x * scale, y: hot.y * scale))
    remoteCursor = c
    remoteCursorScale = scale
    return c
  }

  func setPointerLock(_ locked: Bool) {
    guard locked != pointerLocked else { return }
    pointerLocked = locked
    if let (video, _) = videoFrame() {
      if locked {
        // The Mac's pointer stays put (hidden) while locked, and clicks
        // land under it: park it on the stream, not on the toolbar button
        // that locked it (the next click would unlock) or off the window.
        warpPointer(to: CGPoint(x: video.midX, y: video.midY))
      } else if remoteVisible, remoteImage != nil {
        // Back where the host cursor is.
        warpPointer(
          to: CGPoint(
            x: video.minX + remotePosition.x * video.width,
            y: video.maxY - remotePosition.y * video.height))
      }
    }
    CGAssociateMouseAndMouseCursorPosition(locked ? 0 : 1)
    updateCursor()
    model?.pointerLockChanged(locked)
  }

  /// Move the Mac's pointer to `point` (this view's coordinates).
  private func warpPointer(to point: CGPoint) {
    guard let window, let primary = NSScreen.screens.first else { return }
    let inWindow = convert(point, to: nil)
    let onScreen = window.convertPoint(toScreen: inWindow)
    // Quartz display space: top-left origin of the primary display.
    CGWarpMouseCursorPosition(CGPoint(x: onScreen.x, y: primary.frame.maxY - onScreen.y))
  }

  private func distanceFromTop(_ event: NSEvent) -> CGFloat {
    bounds.height - convert(event.locationInWindow, from: nil).y
  }

  /// True while the pointer is over the HUD area (input stays local).
  private func overHUD(_ event: NSEvent) -> Bool {
    hudVisible && distanceFromTop(event) <= hudZone
  }

  private func sendMotion(_ event: NSEvent) {
    guard let client, let renderer, model?.phase == .streaming, model?.shooting != true
    else { return }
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

  override func mouseMoved(with event: NSEvent) {
    // Full screen only: a window has its toolbar, and the top of the
    // stream belongs to the remote desktop.
    if !pointerLocked, let model, model.phase == .streaming, model.fullScreen {
      let top = distanceFromTop(event)
      if top <= 2 {
        model.revealHUD()
      } else if model.hudVisible && top > hudZone + 24 {
        model.scheduleHideHUD()
      }
    }
    if !overHUD(event) { sendMotion(event) }
  }

  override func mouseDragged(with event: NSEvent) { sendMotion(event) }
  override func rightMouseDragged(with event: NSEvent) { sendMotion(event) }
  override func otherMouseDragged(with event: NSEvent) { sendMotion(event) }

  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

  override func mouseDown(with event: NSEvent) {
    window?.makeFirstResponder(self)
    model?.setKeyboardCaptured(true)
    guard !overHUD(event), model?.shooting != true else { return }
    sendMotion(event)
    client?.button(1, down: true)
    client?.marks.click()
  }
  override func mouseUp(with event: NSEvent) { client?.button(1, down: false) }
  override func rightMouseDown(with event: NSEvent) {
    model?.setKeyboardCaptured(true)
    guard !overHUD(event), model?.shooting != true else { return }
    client?.button(2, down: true)
    client?.marks.click()
  }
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
    guard model?.shooting != true else { return }
    if let b = otherButton(event) { client?.button(b, down: true) }
  }
  override func otherMouseUp(with event: NSEvent) {
    if let b = otherButton(event) { client?.button(b, down: false) }
  }

  override func scrollWheel(with event: NSEvent) {
    guard model?.shooting != true else { return }
    // macOS deltas already include this Mac's scroll direction setting.
    // Sent negated (the Wayland convention, positive = scroll down), KDE
    // scrolled the opposite way to this Mac; "Scroll in the same direction
    // as this Mac" (default on) sends them as they are.
    let d = UserDefaults.standard
    let sameAsMac = d.object(forKey: "scrollLikeMac") as? Bool ?? true
    let sign: CGFloat = sameAsMac ? 1 : -1
    if event.hasPreciseScrollingDeltas {
      let accel = d.object(forKey: "scrollAcceleration") as? Int ?? 1
      let speed = d.object(forKey: "scrollSpeed") as? Double ?? 0.6
      client?.scroll(
        Float(sign * Self.trackpadDelta(event.scrollingDeltaX, acceleration: accel, speed: speed)),
        Float(sign * Self.trackpadDelta(event.scrollingDeltaY, acceleration: accel, speed: speed)),
        precise: true)
    } else {
      client?.scroll(
        Float(sign * event.scrollingDeltaX * 120), Float(sign * event.scrollingDeltaY * 120),
        precise: false)
    }
  }
}

extension StreamView {
  /// Trackpad scroll delta (points) to send. macOS already speeds deltas up
  /// with finger speed, and KDE apps add their own pixel→line gain, so a
  /// fast swipe overshoots. `acceleration`: 2 = as macOS sends it, 1 =
  /// reduced (|d|^0.75), 0 = flat (|d|^0.55); both keep a slow 3-point step
  /// the same size. `speed` scales the result.
  static func trackpadDelta(_ d: CGFloat, acceleration: Int, speed: Double) -> CGFloat {
    let e: CGFloat = acceleration >= 2 ? 1 : acceleration == 1 ? 0.75 : 0.55
    let keep = pow(3, 1 - e)  // f(3) == 3
    let m = abs(d)
    return (d < 0 ? -1 : 1) * keep * pow(m, e) * CGFloat(speed)
  }
}

extension Comparable {
  fileprivate func clamped(to r: ClosedRange<Self>) -> Self { min(max(self, r.lowerBound), r.upperBound) }
}
