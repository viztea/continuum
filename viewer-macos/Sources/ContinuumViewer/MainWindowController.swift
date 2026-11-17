import AppKit
import Combine
import SwiftUI

/// One window, two faces: the home screen, and the edge-to-edge stream with
/// floating SwiftUI overlays. There's no visible title bar in either; while
/// streaming the title bar is removed from hit-testing entirely so the top
/// edge belongs to the remote desktop.
@MainActor
final class MainWindowController: NSWindowController, NSWindowDelegate {
  let model: AppModel
  private(set) var streamView: StreamView?
  private var homeFrame: NSRect?
  private var subscriptions = Set<AnyCancellable>()
  private var sizeReport: DispatchWorkItem?
  private var lastReported: (UInt32, UInt32, Float, UInt16)?
  /// Settings → "Send system shortcuts to the host".
  private let keyTap = SystemKeyTap()
  private static let streamSizeKey = "streamContentSize"
  /// Edge-to-edge full screen: the window state to restore.
  private var edgeSaved: (frame: NSRect, style: NSWindow.StyleMask, level: NSWindow.Level)?

  /// Either full-screen mode is on.
  var isFullScreen: Bool {
    edgeSaved != nil || window?.styleMask.contains(.fullScreen) == true
  }

  init(model: AppModel) {
    self.model = model
    let window = StreamWindow(
      contentRect: NSRect(x: 0, y: 0, width: 560, height: 620),
      styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
      backing: .buffered, defer: false)
    window.titlebarAppearsTransparent = true
    window.titleVisibility = .hidden
    window.titlebarSeparatorStyle = .none
    window.title = "Continuum"
    window.backgroundColor = NSColor(calibratedRed: 0.05, green: 0.06, blue: 0.08, alpha: 1)
    window.collectionBehavior.insert(.fullScreenPrimary)
    window.minSize = NSSize(width: 480, height: 360)
    window.center()
    window.setFrameAutosaveName("ContinuumMain")
    super.init(window: window)
    window.delegate = self
    model.window = self
    showHome()

    model.$hudVisible
      .removeDuplicates()
      .sink { [weak self] visible in self?.hudVisibilityChanged(visible) }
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

  private func showHome() {
    guard let window else { return }
    window.contentView = NSHostingView(rootView: HomeView().environmentObject(model))
    window.isMovableByWindowBackground = true
    setTitlebarHidden(false)
    window.contentResizeIncrements = NSSize(width: 1, height: 1)
    if let frame = homeFrame {
      window.setFrame(frame, display: true, animate: true)
    }
  }

  /// Swap in the stream view; returns its renderer.
  func beginStream() -> MetalRenderer? {
    guard let window else { return nil }
    if homeFrame == nil || model.phase == .connecting {
      homeFrame = window.frame
    }
    lastReported = nil
    setStreamWindowSize()
    let container = StreamContainer(model: model)
    window.contentView = container
    window.isMovableByWindowBackground = false
    window.makeFirstResponder(container.streamView)
    streamView = container.streamView
    setTitlebarHidden(true)
    if window.styleMask.contains(.fullScreen) {
      NSApp.presentationOptions = Self.streamingFullScreen
    }
    container.streamView.renderer?.setFullScreen(isFullScreen)
    // CONTINUUM_FULLSCREEN (testing): go full screen once streaming starts.
    if ProcessInfo.processInfo.environment["CONTINUUM_FULLSCREEN"] != nil, !isFullScreen {
      DispatchQueue.main.asyncAfter(deadline: .now() + 1) { [weak self] in
        guard let self, !self.isFullScreen else { return }
        self.toggleFullScreen()
      }
    }
    return container.streamView.renderer
  }

  func endStream() {
    sizeReport?.cancel()
    if let window, !isFullScreen, let view = window.contentView {
      UserDefaults.standard.set(NSStringFromSize(view.bounds.size), forKey: Self.streamSizeKey)
    }
    streamView?.setPointerLock(false)
    streamView = nil
    exitEdgeFullScreen()
    if window?.styleMask.contains(.fullScreen) == true {
      window?.toggleFullScreen(nil)
    }
    showHome()
  }

  /// Start a stream at the last stream window size (or a large 16:10 one),
  /// not the home screen's: with a virtual display the host adopts it.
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
    let current = window.frame
    var frame = window.frameRect(forContentRect: NSRect(origin: .zero, size: size))
    frame.origin = NSPoint(x: current.midX - frame.width / 2, y: current.midY - frame.height / 2)
    frame.origin.x = min(max(frame.origin.x, visible.minX), visible.maxX - frame.width)
    frame.origin.y = min(max(frame.origin.y, visible.minY), visible.maxY - frame.height)
    window.setFrame(frame, display: true, animate: false)
  }

  /// The stream follows the window (virtual display): any size goes.
  func followWindowSize() {
    window?.contentResizeIncrements = NSSize(width: 1, height: 1)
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
  private func fullScreenChanged() {
    streamView?.renderer?.setFullScreen(isFullScreen)
  }

  func windowDidEnterFullScreen(_ notification: Notification) { fullScreenChanged() }
  func windowDidExitFullScreen(_ notification: Notification) { fullScreenChanged() }

  private func exitEdgeFullScreen() {
    guard let window, let saved = edgeSaved else { return }
    edgeSaved = nil
    window.styleMask = saved.style
    window.level = saved.level
    window.setFrame(saved.frame, display: true)
    NSApp.presentationOptions = []
    setTitlebarHidden(model.phase != .home && !model.hudVisible)
    if let streamView { window.makeFirstResponder(streamView) }
    reportViewerSize(immediately: true)
    fullScreenChanged()
  }

  // MARK: chrome

  /// Hiding the title bar container (not just making it transparent) stops
  /// it from eating clicks along the top of the stream.
  private func setTitlebarHidden(_ hidden: Bool) {
    guard let window else { return }
    for b in [NSWindow.ButtonType.closeButton, .miniaturizeButton, .zoomButton] {
      window.standardWindowButton(b)?.isHidden = hidden
    }
    window.standardWindowButton(.closeButton)?.superview?.superview?.isHidden = hidden
  }

  private func hudVisibilityChanged(_ visible: Bool) {
    guard model.phase != .home else { return }
    setTitlebarHidden(!visible)
    streamView?.hudVisible = visible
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
    guard model.phase != .home else { return proposedOptions }
    return proposedOptions.subtracting([.autoHideMenuBar, .autoHideDock])
      .union(Self.streamingFullScreen)
  }

  func windowWillClose(_ notification: Notification) {
    model.disconnect()
    NSApp.terminate(nil)
  }

  /// Tap system shortcuts only while streaming in the focused window, and
  /// only if the user opted in.
  private func updateKeyTap() {
    let want =
      UserDefaults.standard.bool(forKey: "captureSystemShortcuts") && model.phase == .streaming
      && window?.isKeyWindow == true
    if want, !keyTap.isRunning {
      keyTap.start()
    } else if !want, keyTap.isRunning {
      keyTap.stop()
    }
  }

  func windowDidBecomeKey(_ notification: Notification) { updateKeyTap() }

  func windowDidResignKey(_ notification: Notification) {
    updateKeyTap()
    if model.phase == .streaming {
      model.client?.releaseAll()
      streamView?.setPointerLock(false)
    }
  }
}

/// Stream view plus its overlays. Overlays are separate, content-sized hosting
/// views so everywhere else mouse input goes straight to the stream.
final class StreamContainer: NSView {
  let streamView = StreamView(frame: .zero)
  private var subscriptions = Set<AnyCancellable>()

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
    for v in [hint, hud, stats, status] as [NSView] {
      v.translatesAutoresizingMaskIntoConstraints = false
      addSubview(v)
    }
    NSLayoutConstraint.activate([
      streamView.leadingAnchor.constraint(equalTo: leadingAnchor),
      streamView.trailingAnchor.constraint(equalTo: trailingAnchor),
      streamView.topAnchor.constraint(equalTo: topAnchor),
      streamView.bottomAnchor.constraint(equalTo: bottomAnchor),
      hud.centerXAnchor.constraint(equalTo: centerXAnchor),
      hud.topAnchor.constraint(equalTo: topAnchor),
      stats.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 12),
      stats.topAnchor.constraint(equalTo: topAnchor, constant: 12),
      status.centerXAnchor.constraint(equalTo: centerXAnchor),
      status.centerYAnchor.constraint(equalTo: centerYAnchor),
      hint.centerXAnchor.constraint(equalTo: centerXAnchor),
      hint.topAnchor.constraint(equalTo: topAnchor, constant: 18),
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
    bind(stats, model.$showStats.combineLatest(streaming).map { $0 && $1 }.eraseToAnyPublisher(), hideDelay: 0)
    bind(hint, model.$showHint.eraseToAnyPublisher(), hideDelay: 0.4)
    bind(status, model.$phase.map { $0 == .connecting }.eraseToAnyPublisher(), hideDelay: 0)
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
