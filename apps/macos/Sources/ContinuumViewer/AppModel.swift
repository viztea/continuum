import AppKit
import Combine
import ImageIO

struct RemoteDisplay: Identifiable, Equatable {
  let id: UInt32
  let name: String
  let x: Int32
  let y: Int32
  let width: UInt32
  let height: UInt32
  /// Host display that follows this window's size ("Fit to window").
  let isVirtual: Bool

  var sizeLabel: String { width == 0 ? "window" : "\(width)×\(height)" }
}

struct RecentHost: Codable, Hashable, Identifiable {
  var name: String
  var address: String
  var id: String { address }
}

/// App state shared by the home screen, the stream HUD and the window.
@MainActor
final class AppModel: ObservableObject {
  enum Phase: Equatable {
    case home
    case connecting
    case streaming
  }

  @Published private(set) var phase: Phase = .home
  @Published var error: String?
  @Published private(set) var hostName = ""
  @Published private(set) var hostFingerprint = ""
  @Published private(set) var displays: [RemoteDisplay] = []
  @Published private(set) var activeDisplay: UInt32 = 0
  /// Floating controls (full screen only; a window has its toolbar).
  @Published var hudVisible = false
  /// The stream window is full screen (set by its controller).
  @Published var fullScreen = false
  @Published var showStats = false
  @Published private(set) var stats = ""
  /// Frame rate, bitrate and round trip, for the toolbar.
  @Published private(set) var summary = ""
  /// Brief note over the stream ("Screenshot saved…").
  @Published private(set) var toast: String?
  private var toastWork: DispatchWorkItem?
  /// Host's adaptive video bitrate target (Mbit/s; 0 = unknown), for the HUD.
  @Published private(set) var targetMbps: Double = 0
  @Published private(set) var pointerLocked = false
  @Published private(set) var recents: [RecentHost] = []
  @Published var showHint = false
  /// The main window's "Connect to address" sheet is open.
  @Published var askAddress = false
  /// Display picker popover is open: keep the HUD (its anchor) up.
  @Published var displayPickerOpen = false
  /// Clipboard sync on (remembered; defaults on).
  @Published private(set) var clipboardSync =
    UserDefaults.standard.object(forKey: "clipboardSync") as? Bool ?? true
  private var clipboard: ClipboardSync?
  /// Host audio muted (remembered across sessions).
  @Published private(set) var audioMuted = UserDefaults.standard.bool(forKey: "audioMuted")
  private let pinHUD = ProcessInfo.processInfo.environment["CONTINUUM_DEBUG_HUD"] != nil

  let discovery = Discovery()
  /// The stream's window while connecting or streaming.
  private(set) var streamWindow: StreamWindowController?
  /// Brings the main window forward (set by the app delegate).
  var showMainWindow: (() -> Void)?
  private(set) var client: StreamClient?
  private var generation = 0
  private var statsTimer: Timer?
  private var hudHideWork: DispatchWorkItem?

  init() {
    loadRecents()
    // The Settings window writes the same keys: apply them to a live stream.
    NotificationCenter.default.addObserver(
      forName: UserDefaults.didChangeNotification, object: nil, queue: .main
    ) { [weak self] _ in
      MainActor.assumeIsolated { self?.applyStoredPrefs() }
    }
  }

  private func applyStoredPrefs() {
    let d = UserDefaults.standard
    let muted = d.bool(forKey: "audioMuted")
    if muted != audioMuted { setAudioMuted(muted) }
    let sync = d.object(forKey: "clipboardSync") as? Bool ?? true
    if sync != clipboardSync { setClipboardSync(sync) }
  }

  var activeDisplayInfo: RemoteDisplay? { displays.first { $0.id == activeDisplay } }

  // MARK: connection

  func connect(address raw: String, name: String? = nil) {
    var address = raw.trimmingCharacters(in: .whitespaces)
    guard !address.isEmpty, phase == .home else { return }
    if !address.contains(":") || (address.hasPrefix("[") && !address.contains("]:")) {
      address += ":9870"
    }
    NSLog("continuum: connecting to %@", address)
    error = nil
    hostName = name ?? address
    hostFingerprint = ""
    displays = []
    phase = .connecting
    generation += 1
    let gen = generation

    let streamWindow = StreamWindowController(model: self, title: hostName)
    self.streamWindow = streamWindow
    guard let renderer = streamWindow.beginStream() else {
      fail("Metal is unavailable on this Mac.")
      return
    }
    // Settings → "Prefer the local network" (default on).
    let preferLAN = UserDefaults.standard.object(forKey: "preferLAN") as? Bool ?? true
    guard preferLAN else {
      startClient(dial: address, address: address, renderer: renderer, gen: gen)
      return
    }
    Task {
      let dial = await LANPreference.choose(address, discovery: discovery)
      guard generation == gen else { return }
      startClient(dial: dial, address: address, renderer: renderer, gen: gen)
    }
  }

  /// `dial` is where to connect; `address` is what the user asked for
  /// (remembered in recents).
  private func startClient(dial: String, address: String, renderer: MetalRenderer, gen: Int) {
    let client = StreamClient(address: dial, renderer: renderer)
    client.onState = { [weak self] state, message in
      guard let self, self.generation == gen else { return }
      self.stateChanged(state, message, address: address)
    }
    client.onDisplays = { [weak self] list, active in
      guard let self, self.generation == gen else { return }
      self.displays = list
      self.activeDisplay = active
      self.layoutForActiveDisplay(fit: !list.contains(where: \.isVirtual))
    }
    client.onCursorShape = { [weak self] image, hot in
      NSLog("continuum: host cursor %dx%d hotspot %.0f,%.0f", image.width, image.height, hot.x, hot.y)
      self?.streamWindow?.streamView?.setRemoteCursor(image, hotspot: hot)
    }
    client.onCursorVisible = { [weak self] visible in
      self?.streamWindow?.streamView?.setRemoteCursorVisible(visible)
    }
    let sync = ClipboardSync { [weak client] kind, data in client?.sendClipboard(kind: kind, data) }
    clipboard = sync
    client.onClipboard = { [weak self, weak sync] kind, data in
      guard let self, self.generation == gen, self.clipboardSync else { return }
      sync?.apply(kind: kind, data: data)
    }
    self.client = client
    streamWindow?.streamView?.client = client
    guard client.start() else {
      fail("Couldn't resolve \(dial).")
      return
    }
  }

  /// Connect to a Bonjour-discovered host (resolves its address first).
  func connect(to host: Discovery.Host) {
    guard phase == .home else { return }
    error = nil
    Task {
      guard let address = await Discovery.resolve(host.endpoint) else {
        self.error = "Couldn't resolve \(host.name) on the network."
        return
      }
      self.connect(address: address, name: host.name)
    }
  }

  func disconnect() {
    endStream()
  }

  private func stateChanged(_ state: StreamClient.State, _ message: String, address: String) {
    switch state {
    case .connecting:
      break
    case .connected:
      hostFingerprint = message
      keyboardCaptured = true
      phase = .streaming
      remember(RecentHost(name: hostName, address: address))
      showHint = true
      DispatchQueue.main.asyncAfter(deadline: .now() + 4) { [weak self] in self?.showHint = false }
      startStats()
      streamWindow?.reportViewerSize(immediately: true)
      client?.setAudio(enabled: !audioMuted)
      client?.setClipboardSync(clipboardSync)
      if clipboardSync { clipboard?.start() }
      // Debugging aid: keep the HUD (and stats) up without hovering.
      if pinHUD {
        showStats = true
        hudVisible = true
      }
    case .disconnected:
      fail(message == "closed" ? nil : "Disconnected: \(message)")
    case .failed:
      fail(message)
    }
  }

  private func fail(_ message: String?) {
    endStream()
    error = message
  }

  private func endStream() {
    generation += 1
    statsTimer?.invalidate()
    statsTimer = nil
    clipboard?.stop()
    clipboard = nil
    client?.stop()
    client = nil
    pointerLocked = false
    hudVisible = false
    displayPickerOpen = false
    showHint = false
    displays = []
    phase = .home
    let ending = streamWindow
    streamWindow = nil
    ending?.endStream()
    showMainWindow?()
  }

  // MARK: displays

  func selectDisplay(_ id: UInt32) {
    guard id != activeDisplay, displays.contains(where: { $0.id == id }) else { return }
    activeDisplay = id  // optimistic; the host confirms with a new list
    client?.selectDisplay(id)
    layoutForActiveDisplay(fit: true)
  }

  /// A virtual display follows the window, so the window is freely
  /// resizable; a physical one gets the window fitted to its aspect (only
  /// when `fit`: list updates while a virtual display is coming up mustn't
  /// snap the window to a monitor first).
  private func layoutForActiveDisplay(fit: Bool) {
    guard let d = activeDisplayInfo else { return }
    if d.isVirtual {
      streamWindow?.followWindowSize()
    } else if fit, d.width > 0 {
      streamWindow?.fitToVideo(CGSize(width: Int(d.width), height: Int(d.height)))
    }
  }

  /// Report the stream area to the host (it sizes the virtual display).
  func viewerSizeChanged(width: UInt32, height: UInt32, scale: Float, refreshHz: UInt16) {
    guard phase == .streaming else { return }
    client?.viewerSize(width: width, height: height, scale: scale, refreshHz: refreshHz)
  }

  func selectDisplay(index: Int) {
    guard displays.indices.contains(index) else { return }
    selectDisplay(displays[index].id)
  }

  // MARK: HUD

  func revealHUD() {
    hudHideWork?.cancel()
    if !hudVisible { hudVisible = true }
  }

  /// Hide after a short grace period (cancelled if the pointer comes back).
  func scheduleHideHUD(after delay: TimeInterval = 0.6) {
    guard hudVisible, !displayPickerOpen, !pinHUD,
      hudHideWork == nil || hudHideWork!.isCancelled
    else { return }
    let work = DispatchWorkItem { [weak self] in
      self?.hudVisible = false
      self?.hudHideWork = nil
    }
    hudHideWork = work
    DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: work)
  }

  func toggleHUD() {
    hudHideWork?.cancel()
    hudHideWork = nil
    hudVisible.toggle()
  }

  func togglePointerLock() {
    streamWindow?.streamView?.setPointerLock(!pointerLocked)
  }

  func pointerLockChanged(_ locked: Bool) {
    pointerLocked = locked
  }

  /// Keys go to the host only after a click in the stream; a click anywhere
  /// else in the window (toolbar, controls) or leaving the window gives
  /// them back to this Mac.
  @Published private(set) var keyboardCaptured = true

  func setKeyboardCaptured(_ captured: Bool) {
    guard captured != keyboardCaptured else { return }
    keyboardCaptured = captured
    // Nothing stays held on the host while keys are ours.
    if !captured { client?.releaseAll() }
  }

  func toggleClipboardSync() {
    setClipboardSync(!clipboardSync)
  }

  private func setClipboardSync(_ on: Bool) {
    clipboardSync = on
    if UserDefaults.standard.object(forKey: "clipboardSync") as? Bool != on {
      UserDefaults.standard.set(on, forKey: "clipboardSync")
    }
    guard phase == .streaming else { return }
    client?.setClipboardSync(on)
    if on { clipboard?.start() } else { clipboard?.stop() }
  }

  func toggleAudio() {
    setAudioMuted(!audioMuted)
  }

  private func setAudioMuted(_ muted: Bool) {
    audioMuted = muted
    if UserDefaults.standard.bool(forKey: "audioMuted") != muted {
      UserDefaults.standard.set(muted, forKey: "audioMuted")
    }
    if phase == .streaming {
      client?.setAudio(enabled: !muted)
    }
  }

  /// Undo an accidental desktop zoom on the host (⌘ + scroll arrives as
  /// Meta + scroll, which zooms KDE).
  /// Screenshot of the stream as shown (full resolution, lossless tiles
  /// included): saved as a PNG where macOS saves screenshots (the Desktop
  /// unless changed), or copied to the clipboard.
  func takeScreenshot(toClipboard: Bool = false) {
    capture(region: nil, toClipboard: toClipboard)
  }

  /// Drag out a region of the stream (Escape cancels), then copy it to the
  /// clipboard or save it.
  func takeRegionScreenshot(toClipboard: Bool = true) {
    guard phase == .streaming else { return }
    streamWindow?.selectRegion { [weak self] region in
      guard let region else { return }
      self?.capture(region: region, toClipboard: toClipboard)
    }
  }

  /// `region` in stream pixels (top-left origin); nil for all of it.
  /// With lossless tiles on, first asks the host for exact pixels there and
  /// waits (up to 3 s) until they're in, or stop coming (moving parts
  /// never settle): the shot is sharp, not the video's compression.
  private func capture(region: CGRect?, toClipboard: Bool) {
    guard phase == .streaming, let client, let renderer = streamWindow?.streamView?.renderer
    else { return }
    let tiles = UserDefaults.standard.object(forKey: "losslessTiles") as? Bool ?? true
    guard tiles else {
      save(region: region, toClipboard: toClipboard)
      return
    }
    client.sharpenAll()
    showToast("Sharpening…")
    let start = Date()
    var last = renderer.tileProgress(in: region).received
    var lastChange = start
    func poll() {
      DispatchQueue.main.asyncAfter(deadline: .now() + 0.05) { [weak self] in
        guard let self, self.phase == .streaming else { return }
        let p = renderer.tileProgress(in: region)
        let now = Date()
        if p.received != last {
          last = p.received
          lastChange = now
        }
        let done =
          p.held >= p.total
          || now.timeIntervalSince(start) > 3
          || (now.timeIntervalSince(start) > 0.6 && now.timeIntervalSince(lastChange) > 0.4)
        if done {
          self.save(region: region, toClipboard: toClipboard)
        } else {
          poll()
        }
      }
    }
    poll()
  }

  private func save(region: CGRect?, toClipboard: Bool) {
    guard phase == .streaming, let renderer = streamWindow?.streamView?.renderer else { return }
    let name = "Continuum \(hostName) \(Self.screenshotDate.string(from: Date())).png"
      .replacingOccurrences(of: "/", with: "-").replacingOccurrences(of: ":", with: ".")
    let folder = Self.screenshotFolder()
    let url = folder.appendingPathComponent(name)
    DispatchQueue.global(qos: .userInitiated).async { [weak self] in
      var image = renderer.snapshot()
      if let region, let full = image {
        image = full.cropping(to: region.integral)
      }
      var png: Data?
      if let image {
        let data = NSMutableData()
        if let dest = CGImageDestinationCreateWithData(data, "public.png" as CFString, 1, nil) {
          CGImageDestinationAddImage(dest, image, nil)
          if CGImageDestinationFinalize(dest) { png = data as Data }
        }
      }
      DispatchQueue.main.async {
        guard let self else { return }
        guard let png else {
          self.showToast("Couldn't take the screenshot")
          return
        }
        if toClipboard {
          let pb = NSPasteboard.general
          pb.clearContents()
          pb.setData(png, forType: .png)
          NSSound(named: "Grab")?.play()
          self.showToast("Screenshot copied")
        } else if (try? png.write(to: url)) != nil {
          NSSound(named: "Grab")?.play()
          self.showToast("Screenshot saved to \(folder.lastPathComponent)")
        } else {
          self.showToast("Couldn't save the screenshot")
        }
      }
    }
  }

  private static let screenshotDate: DateFormatter = {
    let f = DateFormatter()
    f.dateFormat = "yyyy-MM-dd 'at' HH.mm.ss"
    return f
  }()

  /// macOS's screenshot folder (Screenshot app → Options → Save to).
  private static func screenshotFolder() -> URL {
    let fm = FileManager.default
    if let path = UserDefaults(suiteName: "com.apple.screencapture")?.string(forKey: "location") {
      let url = URL(fileURLWithPath: (path as NSString).expandingTildeInPath, isDirectory: true)
      var dir: ObjCBool = false
      if fm.fileExists(atPath: url.path, isDirectory: &dir), dir.boolValue { return url }
    }
    return fm.urls(for: .desktopDirectory, in: .userDomainMask).first
      ?? fm.homeDirectoryForCurrentUser
  }

  func showToast(_ text: String) {
    toastWork?.cancel()
    toast = text
    let work = DispatchWorkItem { [weak self] in self?.toast = nil }
    toastWork = work
    DispatchQueue.main.asyncAfter(deadline: .now() + 2.5, execute: work)
  }

  func resetHostZoom() {
    client?.resetZoom()
  }

  func toggleFullScreen() {
    streamWindow?.toggleFullScreen()
  }

  // MARK: stats

  private func startStats() {
    let log = ProcessInfo.processInfo.environment["CONTINUUM_LOG_STATS"] != nil
    statsTimer?.invalidate()
    statsTimer = Timer.scheduledTimer(withTimeInterval: log ? 1 : 0.5, repeats: true) { [weak self] _ in
      MainActor.assumeIsolated {
        guard let self, let client = self.client else { return }
        if self.hudVisible || !self.fullScreen {
          let t = (client.targetMbps() * 10).rounded() / 10
          if t != self.targetMbps { self.targetMbps = t }
        }
        if !self.fullScreen {
          let s = client.summaryText()
          if s != self.summary { self.summary = s }
        }
        guard self.showStats || log else { return }
        let text = client.statsText()
        if log {
          NSLog("continuum stats: %@", text.replacingOccurrences(of: "\n", with: " | "))
        }
        self.stats = text
      }
    }
  }

  // MARK: recents

  private static let recentsKey = "recentHosts"

  private func loadRecents() {
    if let data = UserDefaults.standard.data(forKey: Self.recentsKey),
      let list = try? JSONDecoder().decode([RecentHost].self, from: data)
    {
      recents = list
    }
  }

  private func remember(_ host: RecentHost) {
    recents.removeAll { $0.address == host.address }
    recents.insert(host, at: 0)
    recents = Array(recents.prefix(6))
    if let data = try? JSONEncoder().encode(recents) {
      UserDefaults.standard.set(data, forKey: Self.recentsKey)
    }
  }

  func forget(_ host: RecentHost) {
    recents.removeAll { $0 == host }
    if let data = try? JSONEncoder().encode(recents) {
      UserDefaults.standard.set(data, forKey: Self.recentsKey)
    }
  }
}
