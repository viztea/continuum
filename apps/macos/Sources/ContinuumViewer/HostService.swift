import AppKit
import ApplicationServices
import ServiceManagement
import SystemConfiguration

/// Hosting: this Mac can be streamed too, Parsec-style. The app bundles the
/// `continuum-host` binary and runs it as a child process while "Allow
/// connections to this Mac" is on, restarting it if it exits and when its
/// settings change. Being our child, it shares this app's Screen Recording
/// and Accessibility permissions. Its log lines drive the status shown in
/// the menu bar.
@MainActor
final class HostService: ObservableObject {
  static let shared = HostService()

  enum State: Equatable {
    case off
    case starting
    case running
    /// Exited unexpectedly; restarting after a delay.
    case failed(String)
  }

  struct Viewer: Identifiable, Equatable {
    var id: String { address }
    let fingerprint: String
    let address: String
  }

  @Published private(set) var state: State = .off
  @Published private(set) var viewers: [Viewer] = []
  /// This host's key fingerprint, as viewers see it.
  @Published private(set) var fingerprint: String?
  /// The last viewer turned away because it isn't paired, and when.
  @Published private(set) var rejected: (fingerprint: String, at: Date)?
  @Published private(set) var log: [String] = []

  private var process: Process?
  private var runningArgs: [String] = []
  private var stopping = false
  private var restartDelay: TimeInterval = 1
  private var restartTask: Task<Void, Never>?
  private var applyTask: Task<Void, Never>?
  private var lineBuffer = Data()
  /// A viewer paired: stop accepting new ones once it has gone.
  private var pairedThisSession = false
  /// The paired-viewer list changed on disk; restart to reload it.
  private var trustChanged = false

  private let defaults = UserDefaults.standard

  private init() {
    HostDefaults.register()
    NotificationCenter.default.addObserver(
      forName: UserDefaults.didChangeNotification, object: nil, queue: .main
    ) { [weak self] _ in
      MainActor.assumeIsolated { self?.scheduleApply() }
    }
  }

  var isEnabled: Bool { defaults.bool(forKey: HostDefaults.enabled) }

  /// Start hosting if it's turned on (at launch).
  func startIfEnabled() {
    apply()
  }

  /// The address viewers dial, e.g. "Mac-mini.local:9870".
  var address: String {
    let local = SCDynamicStoreCopyLocalHostName(nil).map { "\($0 as String).local" } ?? "localhost"
    return "\(local):\(defaults.integer(forKey: HostDefaults.port))"
  }

  // MARK: Settings → process

  private func scheduleApply() {
    applyTask?.cancel()
    applyTask = Task { [weak self] in
      try? await Task.sleep(for: .milliseconds(600))
      guard !Task.isCancelled else { return }
      self?.apply()
    }
  }

  /// Bring the process in line with the settings. A running stream isn't
  /// cut for a settings change: the restart waits until no viewer is
  /// connected (turning hosting off stops at once).
  private func apply() {
    guard isEnabled else {
      stop()
      state = .off
      return
    }
    let args = arguments()
    if let p = process, p.isRunning {
      if (args != runningArgs || trustChanged) && viewers.isEmpty {
        appendLog("settings changed; restarting the host")
        trustChanged = false
        restart()
      }
      return
    }
    if restartTask == nil { start() }
  }

  private func arguments() -> [String] {
    let d = defaults
    var a = [
      "--bind", "0.0.0.0:\(d.integer(forKey: HostDefaults.port))",
      "--bitrate-mbps", "\(d.integer(forKey: HostDefaults.bitrateMbps))",
      "--fps", "\(d.integer(forKey: HostDefaults.fps))",
      "--abr", d.string(forKey: HostDefaults.abr) ?? "sensitive",
    ]
    let name = (d.string(forKey: HostDefaults.name) ?? "").trimmingCharacters(in: .whitespaces)
    if !name.isEmpty { a += ["--name", name] }
    if !d.bool(forKey: HostDefaults.advertise) { a.append("--no-mdns") }
    if !d.bool(forKey: HostDefaults.audio) { a.append("--no-audio") }
    if !d.bool(forKey: HostDefaults.clipboard) { a.append("--no-clipboard") }
    if d.bool(forKey: HostDefaults.captureYUV) { a.append("--capture-yuv") }
    if d.bool(forKey: HostDefaults.lowLatencyRC) { a.append("--vt-low-latency") }
    if d.bool(forKey: HostDefaults.acceptNew) { a.append("--pair") }
    return a
  }

  /// The bundled host (Contents/MacOS/continuum-host), or
  /// `CONTINUUM_HOST_BIN` for development.
  private var executable: URL? {
    if let path = ProcessInfo.processInfo.environment["CONTINUUM_HOST_BIN"] {
      return URL(fileURLWithPath: path)
    }
    return Bundle.main.url(forAuxiliaryExecutable: "continuum-host")
  }

  private func start() {
    guard let exe = executable, FileManager.default.isExecutableFile(atPath: exe.path) else {
      state = .failed("The host isn't bundled with this build")
      return
    }
    let p = Process()
    p.executableURL = exe
    p.arguments = arguments()
    Self.stopOrphanedHosts()
    var env = ProcessInfo.processInfo.environment
    // The host exits by itself if this app goes away without stopping it.
    env["CONTINUUM_EXIT_WITH_PARENT"] = "1"
    env["RUST_LOG_STYLE"] = "never"
    env["RUST_LOG"] = env["CONTINUUM_HOST_LOG"] ?? "info"
    p.environment = env
    let pipe = Pipe()
    p.standardOutput = pipe
    p.standardError = pipe
    pipe.fileHandleForReading.readabilityHandler = { [weak self] h in
      let data = h.availableData
      Task { @MainActor in self?.consume(data) }
    }
    p.terminationHandler = { [weak self] p in
      let status = p.terminationStatus
      Task { @MainActor in self?.exited(p, status: status) }
    }
    do {
      try p.run()
    } catch {
      state = .failed("Couldn't start the host: \(error.localizedDescription)")
      return
    }
    process = p
    runningArgs = p.arguments ?? []
    stopping = false
    state = .starting
    viewers = []
    appendLog("started host: \(runningArgs.joined(separator: " "))")
  }

  private func restart() {
    guard let p = process, p.isRunning else {
      start()
      return
    }
    // Start again once it has exited (see `exited`).
    stopping = true
    restartTask = Task { @MainActor [weak self] in
      while p.isRunning { try? await Task.sleep(for: .milliseconds(50)) }
      self?.restartTask = nil
      self?.start()
    }
    p.terminate()
  }

  /// Stop hosts an earlier run of the app left behind (force-quit, crashed,
  /// or replaced while hosting): a bundled `continuum-host` of this user
  /// whose parent is gone (reparented to launchd). One still holds the port,
  /// and a new host would stop at "binding UDP socket". Hosts from builds
  /// with `CONTINUUM_EXIT_WITH_PARENT` exit on their own; this covers older
  /// ones.
  private static func stopOrphanedHosts() {
    let capacity = Int(proc_listallpids(nil, 0)) + 32
    guard capacity > 32 else { return }
    var pids = [pid_t](repeating: 0, count: capacity)
    let count = Int(
      proc_listallpids(&pids, Int32(capacity * MemoryLayout<pid_t>.size)))
    var stopped: [pid_t] = []
    for pid in pids.prefix(max(count, 0)) where pid > 0 {
      var info = proc_bsdinfo()
      let size = Int32(MemoryLayout<proc_bsdinfo>.size)
      guard proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, size) == size,
        info.pbi_ppid == 1, info.pbi_uid == getuid()
      else { continue }
      var path = [CChar](repeating: 0, count: 4 * Int(MAXPATHLEN))
      guard proc_pidpath(pid, &path, UInt32(path.count)) > 0,
        String(cString: path).hasSuffix(".app/Contents/MacOS/continuum-host")
      else { continue }
      NSLog("Continuum: stopping a host left running by an earlier run (pid \(pid))")
      kill(pid, SIGTERM)
      stopped.append(pid)
    }
    // Wait for them to let go of the port (SIGKILL after 1.5 s).
    let deadline = Date().addingTimeInterval(1.5)
    while stopped.contains(where: { kill($0, 0) == 0 }) && Date() < deadline {
      usleep(20_000)
    }
    for pid in stopped where kill(pid, 0) == 0 { kill(pid, SIGKILL) }
  }

  /// Stop the host (SIGTERM: it restores what it changed and exits).
  func stop() {
    restartTask?.cancel()
    restartTask = nil
    guard let p = process, p.isRunning else { return }
    stopping = true
    p.terminate()
  }

  /// Stop and wait briefly, for quitting the app.
  func stopAndWait() {
    stop()
    guard let p = process else { return }
    let deadline = Date().addingTimeInterval(1.5)
    while p.isRunning && Date() < deadline { usleep(20_000) }
    if p.isRunning { kill(p.processIdentifier, SIGKILL) }
  }

  private func exited(_ p: Process, status: Int32) {
    guard p === process else { return }
    process = nil
    viewers = []
    if stopping {
      stopping = false
      if restartTask == nil { state = isEnabled ? .starting : .off }
      return
    }
    let reason = lastError ?? "The host exited (status \(status))"
    appendLog("host exited with status \(status)")
    state = .failed(reason)
    guard isEnabled else { return }
    let delay = restartDelay
    restartDelay = min(restartDelay * 2, 30)
    restartTask = Task { @MainActor [weak self] in
      try? await Task.sleep(for: .seconds(delay))
      guard let self, !Task.isCancelled else { return }
      self.restartTask = nil
      if self.isEnabled { self.start() }
    }
  }

  // MARK: Log → status

  private var lastError: String?

  private func consume(_ data: Data) {
    guard !data.isEmpty else { return }
    lineBuffer.append(data)
    while let nl = lineBuffer.firstIndex(of: 0x0a) {
      let line = String(decoding: lineBuffer[..<nl], as: UTF8.self)
      lineBuffer.removeSubrange(...nl)
      handle(line)
    }
  }

  private func appendLog(_ line: String) {
    log.append(line)
    if log.count > 2000 { log.removeFirst(log.count - 2000) }
  }

  private func handle(_ line: String) {
    appendLog(line)
    // env_logger: "[time LEVEL module] message"
    let message = line.split(separator: "]", maxSplits: 1).last.map {
      $0.trimmingCharacters(in: .whitespaces)
    } ?? line
    let words = message.split(separator: " ").map(String.init)
    func word(after prefix: [String]) -> String? {
      guard words.count > prefix.count, Array(words.prefix(prefix.count)) == prefix else { return nil }
      return words[prefix.count]
    }
    if let fp = word(after: ["host", "fingerprint"]) {
      fingerprint = fp
    } else if message.hasPrefix("listening on ") {
      state = .running
      restartDelay = 1
      lastError = nil
    } else if words.count >= 5, words[0] == "viewer", words[2] == "connected", words[3] == "from" {
      viewers.removeAll { $0.address == words[4] }
      viewers.append(Viewer(fingerprint: words[1], address: words[4]))
    } else if words.count >= 3, words[0] == "viewer", words[2] == "disconnected" {
      viewers.removeAll { $0.address == words[1] }
      viewerLeft()
    } else if let fp = word(after: ["paired", "new", "viewer"]) {
      pairedThisSession = true
      appendLog("paired viewer \(fp)")
    } else if let fp = word(after: ["rejected", "unknown", "viewer"]) {
      rejected = (fp.trimmingCharacters(in: CharacterSet(charactersIn: ";")), Date())
    } else if message.hasPrefix("Error: ") {
      lastError = String(message.dropFirst(7))
    }
  }

  private func viewerLeft() {
    guard viewers.isEmpty else { return }
    // Pairing is for one viewer at a time: once the one that just paired
    // has gone, stop accepting new ones.
    if pairedThisSession {
      pairedThisSession = false
      defaults.set(false, forKey: HostDefaults.acceptNew)
    }
    scheduleApply()
  }

  // MARK: Paired viewers

  /// `~/Library/Application Support/continuum/viewers` (the host's trust
  /// store: one hex public key per line).
  static var trustFile: URL {
    FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
      .appendingPathComponent("continuum/viewers")
  }

  /// Paired viewers' key fingerprints (as the host logs them).
  func pairedViewers() -> [String] {
    guard let text = try? String(contentsOf: Self.trustFile, encoding: .utf8) else { return [] }
    return text.split(separator: "\n").compactMap { Self.fingerprint(hexKey: String($0)) }
  }

  /// Forget a paired viewer; it must pair again to connect.
  func forget(fingerprint fp: String) {
    guard let text = try? String(contentsOf: Self.trustFile, encoding: .utf8) else { return }
    let kept = text.split(separator: "\n").filter { Self.fingerprint(hexKey: String($0)) != fp }
    try? (kept.joined(separator: "\n") + (kept.isEmpty ? "" : "\n"))
      .write(to: Self.trustFile, atomically: true, encoding: .utf8)
    trustChanged = true
    objectWillChange.send()
    scheduleApply()
  }

  /// "abcd-ef01-2345-6789" from the first 8 bytes of a 32-byte hex key.
  static func fingerprint(hexKey: String) -> String? {
    let hex = hexKey.trimmingCharacters(in: .whitespaces).lowercased()
    guard hex.count == 64, hex.allSatisfy(\.isHexDigit) else { return nil }
    let head = Array(hex.prefix(16))
    return stride(from: 0, to: 16, by: 4).map { String(head[$0..<$0 + 4]) }.joined(separator: "-")
  }

  // MARK: Permissions and login

  static var canCaptureScreen: Bool { CGPreflightScreenCaptureAccess() }
  static var canControl: Bool { AXIsProcessTrusted() }

  static func requestScreenCapture() {
    if !CGRequestScreenCaptureAccess() { openPrivacyPane("Privacy_ScreenCapture") }
  }

  static func requestControl() {
    let prompt = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
    if !AXIsProcessTrustedWithOptions([prompt: true] as CFDictionary) {
      openPrivacyPane("Privacy_Accessibility")
    }
  }

  static func openPrivacyPane(_ anchor: String) {
    if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?\(anchor)") {
      NSWorkspace.shared.open(url)
    }
  }

  static var opensAtLogin: Bool {
    get { SMAppService.mainApp.status == .enabled }
    set {
      do {
        if newValue {
          try SMAppService.mainApp.register()
        } else {
          try SMAppService.mainApp.unregister()
        }
      } catch {
        NSLog("Continuum: login item: \(error.localizedDescription)")
      }
    }
  }
}

/// UserDefaults keys and defaults for hosting.
enum HostDefaults {
  static let enabled = "host.enabled"
  static let acceptNew = "host.acceptNew"
  static let name = "host.name"
  static let port = "host.port"
  static let bitrateMbps = "host.bitrateMbps"
  static let fps = "host.fps"
  static let abr = "host.abr"
  static let advertise = "host.advertise"
  static let audio = "host.audio"
  static let clipboard = "host.clipboard"
  static let captureYUV = "host.captureYUV"
  static let lowLatencyRC = "host.lowLatencyRC"

  static func register() {
    UserDefaults.standard.register(defaults: [
      enabled: false,
      acceptNew: false,
      name: "",
      port: 9870,
      bitrateMbps: 40,
      fps: 120,
      abr: "sensitive",
      advertise: true,
      audio: true,
      clipboard: true,
      captureYUV: false,
      lowLatencyRC: false,
    ])
  }
}
