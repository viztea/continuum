import AppKit
import Combine
import SwiftUI

/// The stream's own window, one per connection. In a window, a standard
/// toolbar sits under the host's name and display, and the remote desktop
/// fills the rest, so its top edge is free for input. Full screen is the
/// desktop edge to edge, with a floating bar revealed at the top edge.
/// Closing it disconnects; the main window stays.
@MainActor
final class StreamWindowController: NSWindowController, NSWindowDelegate {
  let model: AppModel
  private(set) var streamView: StreamView?
  private var subscriptions = Set<AnyCancellable>()
  private var clickMonitor: Any?
  private var sizeReport: DispatchWorkItem?
  private var lastReported: (UInt32, UInt32, Float, UInt16)?
  /// Settings → "Send system shortcuts to the host".
  private let keyTap = SystemKeyTap()
  private static let streamSizeKey = "streamContentSize"
  /// Edge-to-edge full screen: the window state to restore.
  private var edgeSaved: (frame: NSRect, style: NSWindow.StyleMask, level: NSWindow.Level)?
  private let streamToolbar: StreamToolbar
  private var infoPanel: ConnectionInfoPanel?
  private var debugPanel: DebugPanel?

  /// Either full-screen mode is on.
  var isFullScreen: Bool {
    edgeSaved != nil || window?.styleMask.contains(.fullScreen) == true
  }

  init(model: AppModel, title: String) {
    self.model = model
    let window = StreamWindow(
      contentRect: NSRect(x: 0, y: 0, width: 1280, height: 800),
      styleMask: [.titled, .closable, .miniaturizable, .resizable],
      backing: .buffered, defer: false)
    window.appearance = NSAppearance(named: .darkAqua)
    window.titlebarSeparatorStyle = .line
    // Compact: about as tall as a title bar, leaving the stream the room.
    window.toolbarStyle = .unifiedCompact
    // The bar takes the window's black, not a grey strip above the stream.
    window.titlebarAppearsTransparent = true
    window.title = title.replacingOccurrences(of: ":9870", with: "")
    window.backgroundColor = .black
    window.collectionBehavior.insert(.fullScreenPrimary)
    // Wide enough for the toolbar's controls.
    window.minSize = NSSize(width: 760, height: 360)
    window.isReleasedWhenClosed = false
    window.center()
    streamToolbar = StreamToolbar(model: model)
    super.init(window: window)
    window.delegate = self
    window.toolbar = streamToolbar.toolbar

    // Subtitle: the display, its size and the bitrate; or how long a
    // recording has run.
    model.$activeDisplay.combineLatest(model.$displays, model.$targetMbps, model.$recordingSince)
      .receive(on: DispatchQueue.main)
      .sink { [weak self] _, _, _, _ in self?.updateSubtitle() }
      .store(in: &subscriptions)
    Timer.publish(every: 1, on: .main, in: .common).autoconnect()
      .sink { [weak self] _ in
        if self?.model.recordingSince != nil { self?.updateSubtitle() }
      }
      .store(in: &subscriptions)
    // Connection Info: a window of its own; in full screen the stats sit
    // over the stream instead.
    model.$showStats.combineLatest(model.$fullScreen, model.$phase)
      .receive(on: DispatchQueue.main)
      .sink { [weak self] show, full, phase in
        self?.showInfo(show && !full && phase == .streaming)
      }
      .store(in: &subscriptions)
    model.$showDebug.combineLatest(model.$fullScreen, model.$phase)
      .receive(on: DispatchQueue.main)
      .sink { [weak self] show, full, phase in
        self?.showDebugPanel(show && !full && phase == .streaming)
      }
      .store(in: &subscriptions)

    // A click anywhere in this window but the stream (toolbar, controls,
    // title bar) gives the keyboard back to this Mac.
    clickMonitor = NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown]) {
      [weak self] event in
      guard let self, let window = self.window, event.window === window,
        self.model.phase == .streaming, let stream = self.streamView
      else { return event }
      let hit = (window.contentView?.superview ?? window.contentView)?
        .hitTest(event.locationInWindow)
      if hit !== stream, !(hit is RegionSelectView) {
        self.model.noteControlClick()
        self.model.setKeyboardCaptured(false)
      }
      return event
    }
    model.$keyboardCaptured
      .removeDuplicates()
      .sink { [weak self] _ in DispatchQueue.main.async { self?.updateKeyTap() } }
      .store(in: &subscriptions)

    model.$hudVisible
      .removeDuplicates()
      .sink { [weak self] visible in self?.hudVisibilityChanged(visible) }
      .store(in: &subscriptions)

    model.$recordingSince
      .map { $0 != nil }
      .removeDuplicates()
      .receive(on: DispatchQueue.main)
      .sink { [weak self] recording in self?.recordingChanged(recording) }
      .store(in: &subscriptions)
    model.$fullScreen
      .receive(on: DispatchQueue.main)
      .sink { [weak self] full in self?.recordingView?.fullScreen = full }
      .store(in: &subscriptions)

    keyTap.handler = { [weak self] event in
      self?.streamView?.handleTappedKey(event) ?? false
    }
    model.$phase
      .sink { [weak self] phase in
        // AppKit merges mouse moves to about the display's refresh: a sample
        // waited ~8 ms on average before reaching the host. While
        // streaming, every move goes out as it happens.
        NSEvent.isMouseCoalescingEnabled = phase != .streaming
        DispatchQueue.main.async { self?.updateKeyTap() }
      }
      .store(in: &subscriptions)
    NotificationCenter.default.publisher(for: UserDefaults.didChangeNotification)
      .receive(on: DispatchQueue.main)
      .sink { [weak self] _ in
        self?.updateKeyTap()
        self?.reportViewerSize(immediately: true)  // frame timing changes the refresh
      }
      .store(in: &subscriptions)
    // Edge-to-edge full screen floats over the menu bar only while we're the
    // active app; other apps can come in front after ⌘Tab.
    NotificationCenter.default.publisher(for: NSApplication.didResignActiveNotification)
      .sink { [weak self] _ in
        guard let self, self.edgeSaved != nil else { return }
        self.window?.level = .normal
      }
      .store(in: &subscriptions)
    NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)
      .sink { [weak self] _ in
        guard let self, self.edgeSaved != nil else { return }
        self.window?.level = .mainMenu + 1
        NSApp.presentationOptions = [.hideDock, .hideMenuBar]
      }
      .store(in: &subscriptions)
  }

  required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

  // MARK: content

  /// Show the window with the stream view; returns its renderer.
  func beginStream() -> MetalRenderer? {
    guard let window else { return nil }
    lastReported = nil
    setStreamWindowSize()
    let container = StreamContainer(model: model)
    window.contentView = container
    window.isMovableByWindowBackground = false
    window.makeFirstResponder(container.streamView)
    streamView = container.streamView
    fullScreenChanged()
    if window.styleMask.contains(.fullScreen) {
      NSApp.presentationOptions = Self.streamingFullScreen
    }
    showWindow(nil)
    window.makeKeyAndOrderFront(nil)
    // CONTINUUM_FULLSCREEN (testing): go full screen once streaming starts.
    if ProcessInfo.processInfo.environment["CONTINUUM_FULLSCREEN"] != nil, !isFullScreen {
      DispatchQueue.main.asyncAfter(deadline: .now() + 1) { [weak self] in
        guard let self, !self.isFullScreen else { return }
        self.toggleFullScreen()
      }
    }
    return container.streamView.renderer
  }

  /// The stream ended: remember the window size and close it.
  func endStream() {
    sizeReport?.cancel()
    if let window, !isFullScreen, let view = window.contentView {
      UserDefaults.standard.set(NSStringFromSize(view.bounds.size), forKey: Self.streamSizeKey)
    }
    streamView?.setPointerLock(false)
    streamView?.renderer?.stop()
    streamView = nil
    keyTap.stop()
    exitEdgeFullScreen()
    closing = true
    if window?.styleMask.contains(.fullScreen) == true {
      // Leave the full-screen Space first; closing from it can leave a
      // black Space behind.
      window?.toggleFullScreen(nil)
      DispatchQueue.main.asyncAfter(deadline: .now() + 0.8) { [weak self] in self?.close() }
    } else {
      close()
    }
  }

  /// Closing because the stream ended (not the user closing the window).
  private var closing = false

  /// Start a stream at the last stream window size (or a large 16:10 one):
  /// with a virtual display the host adopts it.
  private func setStreamWindowSize() {
    guard let window, !isFullScreen, let screen = window.screen ?? NSScreen.main else { return }
    let visible = screen.visibleFrame
    var size = UserDefaults.standard.string(forKey: Self.streamSizeKey).map(NSSizeFromString)
      ?? .zero
    if size.width < 480 || size.height < 300 {
      let w = visible.width * 0.8
      size = NSSize(width: w, height: (w / 1.6).rounded())
    }
    size.width = min(size.width, visible.width)
    size.height = min(size.height, visible.height)
    window.contentResizeIncrements = NSSize(width: 1, height: 1)
    var frame = window.frameRect(forContentRect: NSRect(origin: .zero, size: size))
    frame.origin = NSPoint(x: visible.midX - frame.width / 2, y: visible.midY - frame.height / 2)
    window.setFrame(frame, display: true, animate: false)
  }

  /// The stream follows the window (virtual display). The host makes it a
  /// multiple of 8 pixels wide and an even number high, and the viewer
  /// letterboxed the rest in black: keep the window to those steps so the
  /// video fills it exactly.
  func followWindowSize() {
    guard let window else { return }
    window.contentResizeIncrements = NSSize(width: 1, height: 1)
    snapToHost = true
    guard !isFullScreen else { return }
    let content = window.contentRect(forFrameRect: window.frame).size
    let size = window.frameRect(forContentRect: NSRect(origin: .zero, size: snapped(content))).size
    guard size != window.frame.size else { return }
    var frame = window.frame
    frame.origin.y += frame.height - size.height  // keep the top edge
    frame.size = size
    window.setFrame(frame, display: true)
  }

  /// The window follows the host's virtual display sizes (see above).
  private var snapToHost = false

  private func snapped(_ content: NSSize) -> NSSize {
    let s = window?.backingScaleFactor ?? 2
    return NSSize(
      width: (content.width * s / 8).rounded(.down) * 8 / s,
      height: (content.height * s / 2).rounded(.down) * 2 / s)
  }

  func windowWillResize(_ sender: NSWindow, to frameSize: NSSize) -> NSSize {
    guard snapToHost, !isFullScreen else { return frameSize }
    let content = sender.contentRect(forFrameRect: NSRect(origin: .zero, size: frameSize)).size
    return sender.frameRect(forContentRect: NSRect(origin: .zero, size: snapped(content))).size
  }

  /// Tell the host the stream area's pixel size, debounced while resizing.
  func reportViewerSize(immediately: Bool = false) {
    sizeReport?.cancel()
    let work = DispatchWorkItem { [weak self] in
      guard let self, let window = self.window, let view = self.streamView,
        self.model.phase == .streaming
      else { return }
      let scale = Float(window.backingScaleFactor)
      let px = view.convertToBacking(view.bounds).size
      // The virtual display runs at this screen's refresh rate, so frames
      // land evenly on its refreshes.
      // With frame timing (Settings), twice that: the host then picks, for
      // each refresh here, the newest frame that still makes it.
      let screenHz = window.screen?.maximumFramesPerSecond ?? 0
      let hz = UInt16(
        clamping: UserDefaults.standard.bool(forKey: "frameTiming") && screenHz > 0
          ? min(screenHz * 2, 240) : screenHz)
      let size = (UInt32(px.width.rounded()), UInt32(px.height.rounded()), scale, hz)
      guard size.0 > 0, size.1 > 0, self.lastReported.map({ $0 != size }) ?? true else { return }
      self.lastReported = size
      NSLog("continuum: viewer size %dx%d @%.0fx, %d Hz", size.0, size.1, scale, hz)
      self.model.viewerSizeChanged(width: size.0, height: size.1, scale: scale, refreshHz: hz)
    }
    sizeReport = work
    DispatchQueue.main.asyncAfter(deadline: .now() + (immediately ? 0 : 0.3), execute: work)
  }

  func windowDidResize(_ notification: Notification) { reportViewerSize() }
  func windowDidEndLiveResize(_ notification: Notification) { reportViewerSize() }
  func windowDidChangeBackingProperties(_ notification: Notification) { reportViewerSize() }
  func windowDidChangeScreen(_ notification: Notification) { reportViewerSize() }

  /// Resize the window to the remote display's aspect ratio, as large as fits.
  func fitToVideo(_ size: CGSize) {
    guard let window, size.width > 0, size.height > 0, !isFullScreen,
      let screen = window.screen ?? NSScreen.main
    else { return }
    let visible = screen.visibleFrame
    let maxW = visible.width * 0.88
    let maxH = visible.height * 0.88
    let scale = min(maxW / size.width, maxH / size.height, 1)
    var content = NSSize(width: (size.width * scale).rounded(), height: (size.height * scale).rounded())
    // Prefer a 1:1 pixel mapping on Retina when the remote display fits.
    let native = NSSize(
      width: size.width / screen.backingScaleFactor, height: size.height / screen.backingScaleFactor)
    if native.width <= maxW, native.height <= maxH, native.width >= 640 {
      content = native
    }
    snapToHost = false
    window.contentAspectRatio = size
    let current = window.frame
    var frame = window.frameRect(forContentRect: NSRect(origin: .zero, size: content))
    frame.origin = NSPoint(x: current.midX - frame.width / 2, y: current.midY - frame.height / 2)
    frame.origin.x = min(max(frame.origin.x, visible.minX), visible.maxX - frame.width)
    frame.origin.y = min(max(frame.origin.y, visible.minY), visible.maxY - frame.height)
    window.setFrame(frame, display: true, animate: true)
  }

  // MARK: full screen

  /// ⌃⌥⌘F / HUD / Stream menu. Edge-to-edge by default; Settings can pick
  /// macOS full screen (its own Space, but the window stays below the notch,
  /// leaving a black band on notched MacBooks).
  func toggleFullScreen() {
    if edgeSaved != nil {
      exitEdgeFullScreen()
    } else if window?.styleMask.contains(.fullScreen) == true
      || UserDefaults.standard.bool(forKey: "nativeFullScreen")
    {
      window?.toggleFullScreen(nil)
    } else {
      enterEdgeFullScreen()
    }
  }

  /// Cover the whole screen, the menu-bar / notch strip included: borderless,
  /// sized to `screen.frame`, with the menu bar and Dock hidden.
  private func enterEdgeFullScreen() {
    guard let window, edgeSaved == nil, let screen = window.screen ?? NSScreen.main else { return }
    edgeSaved = (window.frame, window.styleMask, window.level)
    NSApp.presentationOptions = [.hideDock, .hideMenuBar]
    window.styleMask = [.borderless]
    window.level = .mainMenu + 1
    window.setFrame(screen.frame, display: true)
    window.makeKeyAndOrderFront(nil)
    if let streamView { window.makeFirstResponder(streamView) }
    reportViewerSize(immediately: true)
    fullScreenChanged()
  }

  /// Full screen presents immediately (see MetalRenderer.setFullScreen).
  /// Full screen has no toolbar: the floating bar comes down at the top
  /// edge instead. A window has no floating bar.
  private func fullScreenChanged(_ full: Bool? = nil) {
    let full = full ?? isFullScreen
    streamView?.renderer?.setFullScreen(full)
    model.fullScreen = full
    if !full { model.hudVisible = false }
    streamView?.hudVisible = full && model.hudVisible
    window?.toolbar?.isVisible = !full
    setTitlebarHidden(full)
  }

  func windowWillEnterFullScreen(_ notification: Notification) { fullScreenChanged(true) }
  func windowDidEnterFullScreen(_ notification: Notification) { fullScreenChanged() }
  func windowWillExitFullScreen(_ notification: Notification) { fullScreenChanged(false) }
  func windowDidExitFullScreen(_ notification: Notification) { fullScreenChanged() }

  private func exitEdgeFullScreen() {
    guard let window, let saved = edgeSaved else { return }
    edgeSaved = nil
    window.styleMask = saved.style
    window.level = saved.level
    window.setFrame(saved.frame, display: true)
    NSApp.presentationOptions = []
    window.toolbar = streamToolbar.toolbar
    if let streamView { window.makeFirstResponder(streamView) }
    reportViewerSize(immediately: true)
    fullScreenChanged()
  }

  // MARK: title and info

  private func updateSubtitle() {
    guard let window else { return }
    if let since = model.recordingSince {
      let s = max(Int(Date().timeIntervalSince(since)), 0)
      window.subtitle = String(format: "Recording %d:%02d", s / 60, s % 60)
    } else if let d = model.activeDisplayInfo {
      window.subtitle =
        model.targetMbps > 0
        ? "\(d.name) · \(d.sizeLabel) · \(String(format: "%.1f", model.targetMbps)) Mbps"
        : "\(d.name) · \(d.sizeLabel)"
    } else {
      window.subtitle = ""
    }
  }

  /// The Debug panel, beside the window. In full screen it hides, but the
  /// overlays stay on until it's closed.
  private func showDebugPanel(_ show: Bool) {
    if show {
      if debugPanel == nil {
        let panel = DebugPanel(model: model)
        panel.onClose = { [weak self] in
          guard let self, self.debugPanel != nil else { return }
          self.debugPanel = nil
          self.model.showDebug = false
        }
        if let window, !panel.setFrameUsingName("ContinuumDebug") {
          let f = window.frame
          panel.setFrameTopLeftPoint(NSPoint(x: f.minX - 332, y: f.maxY))
        }
        debugPanel = panel
      }
      debugPanel?.orderFront(nil)
    } else if let panel = debugPanel {
      debugPanel = nil
      panel.close()
    }
  }

  private func showInfo(_ show: Bool) {
    if show {
      if infoPanel == nil {
        let panel = ConnectionInfoPanel(model: model)
        panel.onClose = { [weak self] in
          guard let self, self.infoPanel != nil else { return }
          self.infoPanel = nil
          self.model.showStats = false
        }
        if let window, !panel.setFrameUsingName("ContinuumConnectionInfo") {
          let f = window.frame
          panel.setFrameTopLeftPoint(NSPoint(x: f.maxX + 12, y: f.maxY))
        }
        infoPanel = panel
      }
      infoPanel?.orderFront(nil)
    } else if let panel = infoPanel {
      infoPanel = nil
      panel.close()
    }
  }

  // MARK: region select

  private var regionView: RegionSelectView?
  private var recordingView: RecordingOverlayView?

  /// While recording: a region's surroundings dimmed and its edge marked,
  /// with the time and Stop beside it.
  private func recordingChanged(_ recording: Bool) {
    recordingView?.removeFromSuperview()
    recordingView = nil
    guard recording, let container = window?.contentView, let streamView else { return }
    let pill = NSHostingView(rootView: RecordingPill().environmentObject(model))
    let view = RecordingOverlayView(
      frame: container.bounds, stream: streamView, region: model.recordingRegion, pill: pill)
    view.fullScreen = model.fullScreen
    view.autoresizingMask = [.width, .height]
    container.addSubview(view)
    recordingView = view
  }

  /// Let the user drag out a region of the stream; `done` gets it in stream
  /// pixels (top-left origin), or nil if cancelled.
  /// Replace the frozen picture under the selection (sharpened).
  func updateFrozen(_ image: CGImage) {
    regionView?.image = image
  }

  func selectRegion(frozen: CGImage? = nil, _ done: @escaping (CGRect?) -> Void) {
    guard regionView == nil, let window, let container = window.contentView,
      let streamView, let (video, pixels) = streamView.videoFrame()
    else { return }
    streamView.setPointerLock(false)
    let rect = streamView.convert(video, to: container)
    let view = RegionSelectView(frame: container.bounds, video: rect, videoPixels: pixels)
    view.image = frozen
    view.autoresizingMask = [.width, .height]
    let end: (CGRect?) -> Void = { [weak self, weak view] region in
      guard let self, let view, self.regionView === view else { return }
      self.regionView = nil
      view.removeFromSuperview()
      streamView.selecting = false
      streamView.cancelSelection = nil
      window.makeFirstResponder(streamView)
      // Let the overlay leave the screen before the frame is read.
      DispatchQueue.main.async { done(region) }
    }
    view.finish = end
    streamView.cancelSelection = { end(nil) }
    streamView.selecting = true
    model.client?.releaseAll()
    container.addSubview(view)
    regionView = view
    window.makeFirstResponder(view)
    window.invalidateCursorRects(for: view)
  }

  // MARK: chrome

  /// Full screen: hide the title bar container (not just the buttons) so it
  /// doesn't slide down or eat clicks along the top of the stream.
  private func setTitlebarHidden(_ hidden: Bool) {
    guard let window else { return }
    for b in [NSWindow.ButtonType.closeButton, .miniaturizeButton, .zoomButton] {
      window.standardWindowButton(b)?.isHidden = hidden
    }
    window.standardWindowButton(.closeButton)?.superview?.superview?.isHidden = hidden
  }

  private func hudVisibilityChanged(_ visible: Bool) {
    streamView?.hudVisible = visible && isFullScreen
  }

  /// Full screen while streaming: no menu bar (and so no Dock, which macOS
  /// requires along with it) sliding down at the top edge, which belongs to
  /// the remote desktop and the controls bar.
  private static let streamingFullScreen: NSApplication.PresentationOptions = [
    .fullScreen, .hideDock, .hideMenuBar,
  ]

  func window(
    _ window: NSWindow,
    willUseFullScreenPresentationOptions proposedOptions: NSApplication.PresentationOptions = []
  ) -> NSApplication.PresentationOptions {
    proposedOptions.subtracting([.autoHideMenuBar, .autoHideDock])
      .union(Self.streamingFullScreen)
  }

  func windowWillClose(_ notification: Notification) {
    showInfo(false)
    showDebugPanel(false)
    if let clickMonitor { NSEvent.removeMonitor(clickMonitor) }
    clickMonitor = nil
    // The user closed the stream window: disconnect (the main window stays).
    if !closing { model.disconnect() }
  }

  /// Tap system shortcuts only while streaming in the focused window, and
  /// only if the user opted in.
  private func updateKeyTap() {
    let want =
      UserDefaults.standard.bool(forKey: "captureSystemShortcuts") && model.phase == .streaming
      && window?.isKeyWindow == true && model.keyboardCaptured
    if want, !keyTap.isRunning {
      keyTap.start()
    } else if !want, keyTap.isRunning {
      keyTap.stop()
    }
  }

  private var capturedBeforeResign = false

  func windowDidBecomeKey(_ notification: Notification) {
    if capturedBeforeResign, model.phase == .streaming {
      capturedBeforeResign = false
      model.setKeyboardCaptured(true)
    }
    updateKeyTap()
  }

  func windowDidResignKey(_ notification: Notification) {
    updateKeyTap()
    if model.phase == .streaming {
      model.client?.releaseAll()
      streamView?.setPointerLock(false)
      // Back to this window (⌘Tab, a click): as it was, unless that click
      // is outside the stream.
      capturedBeforeResign = model.keyboardCaptured
      model.setKeyboardCaptured(false)
    }
  }
}

/// Stream view plus its overlays. Overlays are separate, content-sized hosting
/// views so everywhere else mouse input goes straight to the stream.
final class StreamContainer: NSView {
  let streamView = StreamView(frame: .zero)
  private var subscriptions = Set<AnyCancellable>()
  /// The controls bar and the hint sit this far below the top: the notch's
  /// height when the stream reaches the top of a notched screen (edge to
  /// edge full screen), else nothing.
  private var hudTop: NSLayoutConstraint!
  private var hintTop: NSLayoutConstraint!

  init(model: AppModel) {
    super.init(frame: .zero)
    wantsLayer = true
    layer?.backgroundColor = NSColor.black.cgColor
    streamView.translatesAutoresizingMaskIntoConstraints = false
    addSubview(streamView)

    let hud = NSHostingView(rootView: StreamHUD().environmentObject(model))
    let stats = PassthroughHostingView(rootView: StatsPanel().environmentObject(model))
    let status = NSHostingView(rootView: StreamStatus().environmentObject(model))
    let hint = PassthroughHostingView(rootView: StreamHint().environmentObject(model))
    let toast = PassthroughHostingView(rootView: StreamToast().environmentObject(model))
    for v in [hint, hud, stats, status, toast] as [NSView] {
      v.translatesAutoresizingMaskIntoConstraints = false
      addSubview(v)
    }
    hudTop = hud.topAnchor.constraint(equalTo: topAnchor)
    hintTop = hint.topAnchor.constraint(equalTo: topAnchor, constant: 18)
    NSLayoutConstraint.activate([
      streamView.leadingAnchor.constraint(equalTo: leadingAnchor),
      streamView.trailingAnchor.constraint(equalTo: trailingAnchor),
      streamView.topAnchor.constraint(equalTo: topAnchor),
      streamView.bottomAnchor.constraint(equalTo: bottomAnchor),
      hud.centerXAnchor.constraint(equalTo: centerXAnchor),
      hudTop,
      stats.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 12),
      stats.topAnchor.constraint(equalTo: topAnchor, constant: 12),
      status.centerXAnchor.constraint(equalTo: centerXAnchor),
      status.centerYAnchor.constraint(equalTo: centerYAnchor),
      hint.centerXAnchor.constraint(equalTo: centerXAnchor),
      hintTop,
      toast.centerXAnchor.constraint(equalTo: centerXAnchor),
      toast.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -24),
    ])

    streamView.model = model

    // Overlays are removed from compositing entirely when they have nothing
    // to show, leaving the Metal layer alone on screen (lets macOS present it
    // without an extra composition pass, notably in full screen).
    func bind(_ view: NSView, _ publisher: AnyPublisher<Bool, Never>, hideDelay: TimeInterval) {
      publisher.removeDuplicates().sink { [weak view] show in
        guard let view else { return }
        if show {
          view.isHidden = false
        } else {
          DispatchQueue.main.asyncAfter(deadline: .now() + hideDelay) { view.isHidden = true }
        }
      }.store(in: &subscriptions)
    }
    let streaming = model.$phase.map { $0 == .streaming }
    bind(hud, model.$hudVisible.combineLatest(streaming).map { $0 && $1 }.eraseToAnyPublisher(), hideDelay: 0.35)
    bind(
      stats,
      model.$showStats.combineLatest(streaming, model.$fullScreen).map { $0 && $1 && $2 }
        .eraseToAnyPublisher(), hideDelay: 0)
    bind(hint, model.$showHint.eraseToAnyPublisher(), hideDelay: 0.4)
    bind(toast, model.$toast.map { $0 != nil }.eraseToAnyPublisher(), hideDelay: 0.3)
    bind(status, model.$phase.map { $0 == .connecting }.eraseToAnyPublisher(), hideDelay: 0)
  }

  override func layout() {
    super.layout()
    var inset: CGFloat = 0
    if let window, let screen = window.screen {
      let top = window.convertToScreen(convert(bounds, to: nil)).maxY
      if top >= screen.frame.maxY - 1 { inset = screen.safeAreaInsets.top }
    }
    if hudTop.constant != inset {
      hudTop.constant = inset
      hintTop.constant = inset + 18
    }
  }

  required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }
}

/// Hosting view that never takes mouse events (informational overlays).
final class PassthroughHostingView<Content: View>: NSHostingView<Content> {
  override func hitTest(_ point: NSPoint) -> NSView? { nil }
}

/// A borderless window (edge-to-edge full screen) can't become key or main
/// by default, which would cut off keyboard input to the stream.
final class StreamWindow: NSWindow {
  override var canBecomeKey: Bool { true }
  override var canBecomeMain: Bool { true }
}

/// Drag out a rectangle over the stream (Escape or a click cancels).
/// Reports it in stream pixels, top-left origin.
final class RegionSelectView: NSView {
  private let video: CGRect
  private let videoPixels: CGSize
  private var start: NSPoint?
  private var current: NSPoint?
  var finish: ((CGRect?) -> Void)?
  /// The stream frozen when selection started, drawn under the selection
  /// so nothing moves while choosing.
  var image: CGImage? {
    didSet { needsDisplay = true }
  }

  init(frame: NSRect, video: CGRect, videoPixels: CGSize) {
    self.video = video
    self.videoPixels = videoPixels
    super.init(frame: frame)
  }

  required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

  override var acceptsFirstResponder: Bool { true }
  override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
  override func resetCursorRects() { addCursorRect(bounds, cursor: .crosshair) }

  private var selection: NSRect? {
    guard let a = start, let b = current else { return nil }
    let r = NSRect(
      x: min(a.x, b.x), y: min(a.y, b.y), width: abs(a.x - b.x), height: abs(a.y - b.y))
    return r.intersection(video)
  }

  private func clamp(_ p: NSPoint) -> NSPoint {
    NSPoint(x: min(max(p.x, video.minX), video.maxX), y: min(max(p.y, video.minY), video.maxY))
  }

  override func mouseDown(with event: NSEvent) {
    start = clamp(convert(event.locationInWindow, from: nil))
    current = start
    needsDisplay = true
  }

  override func mouseDragged(with event: NSEvent) {
    current = clamp(convert(event.locationInWindow, from: nil))
    needsDisplay = true
  }

  override func mouseUp(with event: NSEvent) {
    current = clamp(convert(event.locationInWindow, from: nil))
    guard let r = selection, r.width >= 4, r.height >= 4 else {
      finish?(nil)
      return
    }
    let sx = videoPixels.width / video.width
    let sy = videoPixels.height / video.height
    finish?(
      CGRect(
        x: (r.minX - video.minX) * sx, y: (video.maxY - r.maxY) * sy,
        width: r.width * sx, height: r.height * sy))
  }

  override func rightMouseDown(with event: NSEvent) { finish?(nil) }

  override func draw(_ dirtyRect: NSRect) {
    if let image, let cg = NSGraphicsContext.current?.cgContext {
      NSColor.black.setFill()
      bounds.fill()
      cg.interpolationQuality = .high
      cg.draw(image, in: video)
    }
    NSColor.black.withAlphaComponent(0.35).setFill()
    let dim = NSBezierPath(rect: bounds)
    if let r = selection {
      dim.append(NSBezierPath(rect: r).reversed)
    }
    dim.fill()
    if let r = selection {
      NSColor.white.withAlphaComponent(0.9).setStroke()
      let border = NSBezierPath(rect: r.insetBy(dx: 0.5, dy: 0.5))
      border.lineWidth = 1
      border.stroke()
      let label = "\(Int((r.width * videoPixels.width / video.width).rounded())) × \(Int((r.height * videoPixels.height / video.height).rounded()))" as NSString
      let attrs: [NSAttributedString.Key: Any] = [
        .font: NSFont.monospacedDigitSystemFont(ofSize: 11, weight: .medium),
        .foregroundColor: NSColor.white,
      ]
      let size = label.size(withAttributes: attrs)
      let box = NSRect(
        x: r.maxX - size.width - 10, y: max(r.minY - size.height - 10, 4),
        width: size.width + 8, height: size.height + 4)
      NSColor.black.withAlphaComponent(0.6).setFill()
      NSBezierPath(roundedRect: box, xRadius: 4, yRadius: 4).fill()
      label.draw(at: NSPoint(x: box.minX + 4, y: box.minY + 2), withAttributes: attrs)
    } else {
      let hint = "Drag to select a region  ·  Esc to cancel" as NSString
      let attrs: [NSAttributedString.Key: Any] = [
        .font: NSFont.systemFont(ofSize: 13, weight: .medium), .foregroundColor: NSColor.white,
      ]
      let size = hint.size(withAttributes: attrs)
      let box = NSRect(
        x: bounds.midX - size.width / 2 - 12, y: bounds.maxY - size.height - 40,
        width: size.width + 24, height: size.height + 12)
      NSColor.black.withAlphaComponent(0.6).setFill()
      NSBezierPath(roundedRect: box, xRadius: box.height / 2, yRadius: box.height / 2).fill()
      hint.draw(at: NSPoint(x: box.minX + 12, y: box.minY + 6), withAttributes: attrs)
    }
  }
}

/// Over the stream while recording. A region: everything else dimmed, its
/// edge outlined. The whole stream: nothing (the toolbar shows it), but in
/// full screen a small pill at the bottom. Clicks go through to the stream,
/// except on the pill.
final class RecordingOverlayView: NSView {
  private weak var stream: StreamView?
  /// Stream pixels, top-left origin; nil = all of it.
  private let region: CGRect?
  private let pill: NSView
  var fullScreen = false {
    didSet { needsLayout = true }
  }

  init(frame: NSRect, stream: StreamView, region: CGRect?, pill: NSView) {
    self.stream = stream
    self.region = region
    self.pill = pill
    super.init(frame: frame)
    addSubview(pill)
  }

  required init?(coder: NSCoder) { fatalError() }

  override func setFrameSize(_ newSize: NSSize) {
    super.setFrameSize(newSize)
    needsLayout = true
  }

  /// The recorded part, in this view's coordinates.
  private func hole() -> CGRect? {
    guard let stream, let (video, pixels) = stream.videoFrame() else { return nil }
    let v = stream.convert(video, to: self)
    guard let region else { return v }
    let sx = v.width / pixels.width
    let sy = v.height / pixels.height
    return CGRect(
      x: v.minX + region.minX * sx, y: v.maxY - region.maxY * sy, width: region.width * sx,
      height: region.height * sy)
  }

  override func hitTest(_ point: NSPoint) -> NSView? {
    guard !pill.isHidden, let hit = super.hitTest(point), hit !== self else { return nil }
    return hit
  }

  override func layout() {
    super.layout()
    needsDisplay = true
    let size = pill.fittingSize
    pill.frame.size = size
    guard let h = hole() else {
      pill.isHidden = true
      return
    }
    pill.isHidden = region == nil && !fullScreen
    let x = min(max(h.midX - size.width / 2, 8), bounds.width - size.width - 8)
    let gap: CGFloat = 10
    let y: CGFloat
    if region == nil {
      y = h.minY + 24
    } else if h.minY - size.height - gap >= 8 {
      y = h.minY - size.height - gap  // below
    } else if h.maxY + gap + size.height <= bounds.height - 8 {
      y = h.maxY + gap  // above
    } else {
      y = h.minY + gap  // inside, at the bottom
    }
    pill.frame.origin = NSPoint(x: x, y: y)
  }

  override func draw(_ dirtyRect: NSRect) {
    guard region != nil, let h = hole() else { return }
    let dim = NSBezierPath(rect: bounds)
    dim.append(NSBezierPath(rect: h))
    dim.windingRule = .evenOdd
    NSColor.black.withAlphaComponent(0.45).setFill()
    dim.fill()
    let edge = NSBezierPath(rect: h.insetBy(dx: -1, dy: -1))
    edge.lineWidth = 2
    NSColor.white.withAlphaComponent(0.9).setStroke()
    edge.stroke()
  }
}
