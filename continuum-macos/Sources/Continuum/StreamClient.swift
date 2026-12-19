import CContinuum
import CoreGraphics
import Foundation

/// Owns the Rust client and wires its frames through decode → present.
/// Frame callbacks run on the Rust network thread; decode and present happen
/// right there, so nothing queues behind a busy main thread.
final class StreamClient {
  enum State: Int32 {
    case connecting = 0, connected = 1, disconnected = 2, failed = 3
  }

  var onState: ((State, String) -> Void)?
  /// Host displays and the active one (main thread).
  var onDisplays: (([RemoteDisplay], UInt32) -> Void)?
  /// Host cursor image + hotspot in image pixels (main thread).
  var onCursorShape: ((CGImage, CGPoint) -> Void)?
  /// Host cursor shown/hidden (main thread).
  /// Host cursor shown or not, and where (normalized, top-left origin).
  var onCursorState: ((Bool, CGPoint) -> Void)?
  /// Host clipboard content: kind (1 text, 2 PNG) and bytes (main thread).
  var onClipboard: ((UInt8, Data) -> Void)?

  private let address: String
  private let renderer: MetalRenderer
  private let decoder = VideoDecoder()
  private var raw: OpaquePointer?
  private var audio: AudioPlayer?
  private var recorder: Recorder?
  /// The host cursor, clicks and keys, for recordings.
  let marks = RecordingMarks()
  private let recorderLock = NSLock()

  private let lock = NSLock()
  private var frames: UInt32 = 0
  private var decodeSum: UInt64 = 0
  private var latencySum: UInt64 = 0
  private var latencyCount: UInt32 = 0
  private var lastKeyframeRequest: UInt64 = 0
  private var lastLost: UInt32 = 0
  private var decodeErrors: UInt32 = 0
  /// First decode failure of the current run (0 = decoding fine).
  private var failingSinceUs: UInt64 = 0
  private var lastStatsUs: UInt64 = 0
  /// Capture → decoded (ready to present) of recent frames, for frame timing.
  private var readyUs: [UInt64] = []
  /// Capture → on screen of this stats window (presented time from Metal).
  private var presentLatencies: [UInt64] = []
  /// Decoded → on screen (local clock only).
  private var decodedToShown: [UInt64] = []

  init(address: String, renderer: MetalRenderer) {
    self.address = address
    self.renderer = renderer
    renderer.onPresented = { [weak self] capture, decoded, shown in
      self?.presented(captureLocalUs: capture, decodedUs: decoded, presentedUs: shown)
    }
  }

  deinit { stop() }

  func start() -> Bool {
    // Settings: "Exact pixels when the screen is still" (default on).
    let lossless = UserDefaults.standard.object(forKey: "losslessTiles") as? Bool ?? true
    // Tiles follow scrolled content (CONTINUUM_TILE_MOVES=0: drop them instead).
    let moves = lossless && ProcessInfo.processInfo.environment["CONTINUUM_TILE_MOVES"] != "0"
    let callbacks = CnCallbacks(
      ctx: Unmanaged.passUnretained(self).toOpaque(),
      on_state: { ctx, state, message in
        let me = Unmanaged<StreamClient>.fromOpaque(ctx!).takeUnretainedValue()
        let text = message.map { String(cString: $0) } ?? ""
        let s = State(rawValue: state) ?? .failed
        DispatchQueue.main.async { me.onState?(s, text) }
      },
      on_config: { ctx, config in
        guard let ctx, let c = config?.pointee else { return }
        NSLog("continuum: stream \(c.width)x\(c.height)@\(c.fps) codec \(c.codec)")
        let me = Unmanaged<StreamClient>.fromOpaque(ctx).takeUnretainedValue()
        me.renderer.resetTiles(width: Int(c.width), height: Int(c.height))
      },
      on_frame: { ctx, frame in
        guard let ctx, let frame else { return }
        Unmanaged<StreamClient>.fromOpaque(ctx).takeUnretainedValue().handle(frame)
      },
      on_displays: { ctx, list, count, active in
        guard let ctx else { return }
        let me = Unmanaged<StreamClient>.fromOpaque(ctx).takeUnretainedValue()
        let displays = (0..<count).compactMap { i -> RemoteDisplay? in
          guard let d = list?[i] else { return nil }
          return RemoteDisplay(
            id: d.id, name: d.name.map { String(cString: $0) } ?? "Display \(i + 1)",
            x: d.x, y: d.y, width: d.width, height: d.height, isVirtual: d.is_virtual)
        }
        DispatchQueue.main.async { me.onDisplays?(displays, active) }
      },
      on_cursor_shape: { ctx, shape in
        guard let ctx, let s = shape?.pointee, let bytes = s.bgra, s.width > 0, s.height > 0,
          let data = CFDataCreate(nil, bytes, s.len), let provider = CGDataProvider(data: data),
          let image = CGImage(
            width: Int(s.width), height: Int(s.height), bitsPerComponent: 8, bitsPerPixel: 32,
            bytesPerRow: Int(s.width) * 4, space: CGColorSpace(name: CGColorSpace.sRGB)!,
            bitmapInfo: CGBitmapInfo(
              rawValue: CGBitmapInfo.byteOrder32Little.rawValue
                | CGImageAlphaInfo.premultipliedFirst.rawValue),
            provider: provider, decode: nil, shouldInterpolate: true, intent: .defaultIntent)
        else { return }
        let me = Unmanaged<StreamClient>.fromOpaque(ctx).takeUnretainedValue()
        let hot = CGPoint(x: Int(s.hot_x), y: Int(s.hot_y))
        me.marks.setCursor(image, hotspot: hot)
        DispatchQueue.main.async { me.onCursorShape?(image, hot) }
      },
      on_cursor_state: { ctx, _, visible, x, y in
        guard let ctx else { return }
        let me = Unmanaged<StreamClient>.fromOpaque(ctx).takeUnretainedValue()
        me.marks.setCursor(visible: visible, x: x, y: y)
        let p = CGPoint(x: CGFloat(x), y: CGFloat(y))
        DispatchQueue.main.async { me.onCursorState?(visible, p) }
      },
      on_clipboard: { ctx, kind, data, len in
        guard let ctx, let data else { return }
        let me = Unmanaged<StreamClient>.fromOpaque(ctx).takeUnretainedValue()
        let bytes = Data(bytes: data, count: len)
        DispatchQueue.main.async { me.onClipboard?(kind, bytes) }
      },
      on_tile: !lossless
        ? nil
        : { ctx, x, y, w, h, bgra in
          guard let ctx, let bgra else { return }
          let me = Unmanaged<StreamClient>.fromOpaque(ctx).takeUnretainedValue()
          me.renderer.setTile(x: Int(x), y: Int(y), width: Int(w), height: Int(h), bgra: bgra)
        },
      on_drop_tiles: !lossless
        ? nil
        : { ctx, tiles, count in
          guard let ctx else { return }
          let me = Unmanaged<StreamClient>.fromOpaque(ctx).takeUnretainedValue()
          if let tiles {
            me.renderer.dropTiles(UnsafeBufferPointer(start: tiles, count: count * 2))
          } else {
            me.renderer.dropTiles(nil)
          }
        },
      on_regions: { ctx, _, kind, cell, cols, rows, runs, count in
        guard let ctx else { return }
        let me = Unmanaged<StreamClient>.fromOpaque(ctx).takeUnretainedValue()
        me.renderer.debug.regions(
          kind: kind, cell: Int(cell), cols: Int(cols), rows: Int(rows),
          runs: UnsafeBufferPointer(start: runs, count: runs == nil ? 0 : count * 3))
      },
      on_move_tiles: !moves
        ? nil
        : { ctx, x, y, w, h, dy, keep, keepCount, drop, dropCount in
          guard let ctx else { return }
          let me = Unmanaged<StreamClient>.fromOpaque(ctx).takeUnretainedValue()
          me.renderer.moveTiles(
            x: Int(x), y: Int(y), width: Int(w), height: Int(h), dy: Int(dy),
            keep: UnsafeBufferPointer(start: keep, count: keep == nil ? 0 : keepCount * 2),
            drop: UnsafeBufferPointer(start: drop, count: drop == nil ? 0 : dropCount * 2))
        })
    raw = address.withCString { cn_client_connect($0, nil, callbacks) }
    return raw != nil
  }

  /// Frames (and host audio, if playing) go to `recorder` too; nil stops.
  func record(to recorder: Recorder?) {
    recorderLock.lock()
    self.recorder = recorder
    recorderLock.unlock()
    if let recorder {
      audio?.tap { buffer, time in recorder.append(buffer, hostTime: time) }
    } else {
      audio?.tap(nil)
    }
  }

  func stop() {
    record(to: nil)
    // The audio render thread reads through `raw`: stop it first.
    audio?.stop()
    audio = nil
    if let raw {
      cn_client_free(raw)
    }
    raw = nil
  }

  func sendClipboard(kind: UInt8, _ data: Data) {
    guard let raw else { return }
    data.withUnsafeBytes { buf in
      cn_send_clipboard(raw, kind, buf.bindMemory(to: UInt8.self).baseAddress, buf.count)
    }
  }

  func setClipboardSync(_ enabled: Bool) {
    guard let raw else { return }
    cn_set_clipboard_sync(raw, enabled)
  }

  /// Host audio on/off. Off also tells the host to stop capturing.
  func setAudio(enabled: Bool) {
    guard let raw else { return }
    cn_set_audio_enabled(raw, enabled)
    if enabled {
      if audio == nil { audio = AudioPlayer(client: raw) }
      audio?.start()
    } else {
      audio?.stop()
    }
  }

  private func handle(_ frame: UnsafePointer<CnFrame>) {
    guard let out = decoder.decode(frame) else {
      let now = cn_now_us()
      lock.lock()
      decodeErrors += 1
      lock.unlock()
      // Self-healing stream: damage after a loss is expected and clears with
      // the next refresh wave, so only escalate to a keyframe if decoding
      // stays broken for a while (or we can't decode at all yet).
      if frame.pointee.refresh && decoder.isConfigured {
        if failingSinceUs == 0 { failingSinceUs = now }
        if now - failingSinceUs < 500_000 { return }
      }
      if now - lastKeyframeRequest > 100_000 {
        lastKeyframeRequest = now
        cn_request_keyframe(raw)
      }
      return
    }
    failingSinceUs = 0
    let capture = frame.pointee.capture_local_us
    if capture > 0 {
      let now = cn_now_us()
      lock.lock()
      if now > capture {
        readyUs.append(now - capture)
        if readyUs.count > 120 { readyUs.removeFirst(readyUs.count - 120) }
      }
      lock.unlock()
    }
    renderer.submit(out.pixelBuffer, captureLocalUs: capture)
    recorderLock.lock()
    let rec = recorder
    recorderLock.unlock()
    rec?.append(out.pixelBuffer)
    cn_report_decode_time(raw, out.decodeMicros)

    lock.lock()
    frames += 1
    decodeSum += out.decodeMicros
    lock.unlock()
  }

  /// A frame reached the screen at `shown` (both on the cn_now_us clock).
  private func presented(captureLocalUs capture: UInt64, decodedUs: UInt64, presentedUs shown: UInt64) {
    lock.lock()
    if shown > decodedUs { decodedToShown.append(shown - decodedUs) }
    lock.unlock()
    guard capture > 0, shown > capture else { return }
    lock.lock()
    latencySum += shown - capture
    latencyCount += 1
    presentLatencies.append(shown - capture)
    lock.unlock()
  }

  /// Frame timing: report this display's refresh plus how long frames take
  /// to become presentable (90th percentile of recent frames).
  func reportDisplayTiming(periodUs: UInt32, nextVsyncUs: UInt64) {
    guard let raw else { return }
    lock.lock()
    let sorted = readyUs.sorted()
    lock.unlock()
    guard sorted.count >= 10 else { return }
    let p90 = sorted[sorted.count * 9 / 10]
    cn_report_display_timing(raw, periodUs, nextVsyncUs, UInt32(clamping: p90))
  }

  // MARK: input

  func key(_ hid: UInt16, down: Bool) { cn_send_key(raw, hid, down) }
  func button(_ button: UInt8, down: Bool) { cn_send_button(raw, button, down) }
  func moveAbs(_ x: Float, _ y: Float) { cn_send_motion_abs(raw, x, y) }
  func moveRel(_ dx: Float, _ dy: Float) { cn_send_motion_rel(raw, dx, dy) }
  func scroll(_ dx: Float, _ dy: Float, precise: Bool) { cn_send_scroll(raw, dx, dy, precise) }
  func releaseAll() { cn_release_all(raw) }
  func selectDisplay(_ id: UInt32) { cn_select_display(raw, id) }
  func resetZoom() { cn_reset_zoom(raw) }
  /// Exact pixels over the whole screen now (before a screenshot).
  func sharpenAll() { cn_sharpen_all(raw) }
  /// The debug overlay: ask the host where and why it encodes each frame.
  func setDebugRegions(_ enabled: Bool) { cn_set_debug_regions(raw, enabled) }
  func requestKeyframe() { cn_request_keyframe(raw) }
  /// Why lossless tiles were dropped, since connecting.
  func tileDrops() -> CnTileDrops {
    var d = CnTileDrops()
    cn_get_tile_drops(raw, &d)
    return d
  }
  /// Video area in pixels plus backing scale (the host sizes its virtual
  /// display to it).
  func viewerSize(width: UInt32, height: UInt32, scale: Float, refreshHz: UInt16) {
    cn_send_viewer_size(raw, width, height, scale, refreshHz)
  }

  // MARK: stats

  /// The host's adaptive bitrate target in Mbit/s (0: not reported yet).
  func targetMbps() -> Double {
    guard let raw else { return 0 }
    var s = CnStats()
    cn_get_stats(raw, &s)
    return Double(s.target_kbps) / 1000
  }

  /// One line for the toolbar (frame rate, bitrate, round trip); unlike
  /// `statsText`, resets nothing.
  func summaryText() -> String {
    guard let raw else { return "" }
    var s = CnStats()
    cn_get_stats(raw, &s)
    return String(
      format: "%.0f fps · %.1f Mbps · %.1f ms", s.fps, s.mbps, Double(s.rtt_us) / 1000)
  }

  /// Everything about the stream since the last call; resets the local
  /// accumulators (call from one place only).
  func info() -> ConnectionInfo {
    var s = CnStats()
    cn_get_stats(raw, &s)
    var info = ConnectionInfo()
    lock.lock()
    let n = max(frames, 1)
    info.decodeMs = Double(decodeSum) / Double(n) / 1000
    let shown = presentLatencies.sorted()
    if latencyCount > 0, !shown.isEmpty {
      info.captureToScreenMs = Double(latencySum) / Double(latencyCount) / 1000
      info.captureToScreenP95 = Double(shown[shown.count * 95 / 100]) / 1000
    }
    presentLatencies.removeAll(keepingCapacity: true)
    let d2s = decodedToShown.sorted()
    decodedToShown.removeAll(keepingCapacity: true)
    if !d2s.isEmpty {
      info.decodedToShownMs = Double(d2s.reduce(0, +)) / Double(d2s.count) / 1000
      info.decodedToShownP95 = Double(d2s[d2s.count * 95 / 100]) / 1000
    }
    frames = 0
    decodeSum = 0
    latencySum = 0
    latencyCount = 0
    info.decodeErrors = decodeErrors
    decodeErrors = 0
    lock.unlock()
    // Loss as a rate since the last call; the running total beside it.
    let now = cn_now_us()
    let secs = lastStatsUs > 0 ? max(Double(now - lastStatsUs) / 1e6, 0.001) : 1
    info.lostPerSecond = Double(s.frames_lost &- lastLost) / secs
    lastLost = s.frames_lost
    lastStatsUs = now
    info.fps = Double(s.fps)
    info.mbps = Double(s.mbps)
    info.targetMbps = Double(s.target_kbps) / 1000
    info.roundTripMs = Double(s.rtt_us) / 1000
    info.networkMs = Double(s.network_latency_us) / 1000
    info.lostTotal = s.frames_lost
    info.recovered = s.frames_recovered
    if s.audio_target_ms > 0 {
      info.audio = .init(
        bufferedMs: Double(s.audio_buffered_ms), targetMs: Double(s.audio_target_ms), concealed: s.audio_concealed,
        recovered: s.audio_recovered, underruns: s.audio_underruns)
    }
    info.host = hostInfo()
    return info
  }

  private func hostInfo() -> ConnectionInfo.Host? {
    var h = CnHostStats()
    guard cn_get_host_stats(raw, &h) else { return nil }
    let name = withUnsafePointer(to: h.encoder) {
      $0.withMemoryRebound(to: CChar.self, capacity: MemoryLayout.size(ofValue: h.encoder)) {
        String(cString: $0)
      }
    }
    let fps = Double(h.fps)
    let encode = Double(h.encode_avg_us) / 1000
    let encodeMax = Double(h.encode_max_us) / 1000
    let wait = Double(h.wait_avg_us) / 1000
    let send = Double(h.send_max_us) / 1000
    return ConnectionInfo.Host(
      encoder: name, fps: fps, encodeMs: encode, encodeMaxMs: encodeMax, waitMs: wait, sendMs: send)
  }
}

/// One reading of the stream's numbers, for Connection Info and the
/// full-screen stats overlay.
struct ConnectionInfo: Equatable {
  struct Host: Equatable {
    var encoder: String
    var fps: Double
    var encodeMs: Double
    var encodeMaxMs: Double
    var waitMs: Double
    var sendMs: Double
  }
  struct Audio: Equatable {
    var bufferedMs: Double
    var targetMs: Double
    var concealed: UInt32
    var recovered: UInt32
    var underruns: UInt32
  }

  var fps = 0.0
  var mbps = 0.0
  /// The host's adaptive target (0: not reported).
  var targetMbps = 0.0
  var roundTripMs = 0.0
  var networkMs = 0.0
  var decodeMs = 0.0
  var captureToScreenMs: Double?
  var captureToScreenP95: Double?
  var decodedToShownMs: Double?
  var decodedToShownP95: Double?
  var lostPerSecond = 0.0
  var lostTotal: UInt32 = 0
  var recovered: UInt32 = 0
  var decodeErrors: UInt32 = 0
  var host: Host?
  var audio: Audio?

  /// The overlay's compact text.
  var text: String {
    let target = targetMbps > 0 ? String(format: " (target %.1f)", targetMbps) : ""
    var lines = [
      String(format: "%.0f fps  %.1f Mbps%@  rtt %.2f ms", fps, mbps, target, roundTripMs)
    ]
    if let h = host {
      lines.append(
        h.fps == 0
          ? "host \(h.encoder)  idle"
          : String(
            format: "host %@  %.0f fps  encode %.2f ms (max %.2f)  wait %.2f ms  send %.2f ms",
            h.encoder, h.fps, h.encodeMs, h.encodeMaxMs, h.waitMs, h.sendMs))
    }
    let e2e = captureToScreenMs.map { String(format: "%.2f ms (p95 %.2f)", $0, captureToScreenP95 ?? 0) } ?? "–"
    lines.append(String(format: "net %.2f ms  decode %.2f ms  capture→present %@", networkMs, decodeMs, e2e))
    var loss = String(
      format: "lost %.0f/s (%u total)  recovered %u  decode errors %u", lostPerSecond, lostTotal,
      recovered, decodeErrors)
    if let d = decodedToShownMs {
      loss += String(format: "  decoded→shown %.2f ms (p95 %.2f)", d, decodedToShownP95 ?? 0)
    }
    lines.append(loss)
    if let a = audio {
      lines.append(
        String(
          format: "audio %.0f ms (target %.0f)  concealed %u  recovered %u  underruns %u",
          a.bufferedMs, a.targetMs, a.concealed, a.recovered, a.underruns))
    }
    return lines.joined(separator: "\n")
  }
}
