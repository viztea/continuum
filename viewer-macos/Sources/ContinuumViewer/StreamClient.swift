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
  var onCursorVisible: ((Bool) -> Void)?

  private let address: String
  private let renderer: MetalRenderer
  private let decoder = VideoDecoder()
  private var raw: OpaquePointer?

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

  init(address: String, renderer: MetalRenderer) {
    self.address = address
    self.renderer = renderer
    renderer.onPresented = { [weak self] capture in self?.presented(captureLocalUs: capture) }
  }

  deinit { stop() }

  func start() -> Bool {
    let callbacks = CnCallbacks(
      ctx: Unmanaged.passUnretained(self).toOpaque(),
      on_state: { ctx, state, message in
        let me = Unmanaged<StreamClient>.fromOpaque(ctx!).takeUnretainedValue()
        let text = message.map { String(cString: $0) } ?? ""
        let s = State(rawValue: state) ?? .failed
        DispatchQueue.main.async { me.onState?(s, text) }
      },
      on_config: { _, config in
        guard let c = config?.pointee else { return }
        NSLog("continuum: stream \(c.width)x\(c.height)@\(c.fps) codec \(c.codec)")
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
            x: d.x, y: d.y, width: d.width, height: d.height)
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
        DispatchQueue.main.async { me.onCursorShape?(image, hot) }
      },
      on_cursor_state: { ctx, _, visible, _, _ in
        guard let ctx else { return }
        let me = Unmanaged<StreamClient>.fromOpaque(ctx).takeUnretainedValue()
        DispatchQueue.main.async { me.onCursorVisible?(visible) }
      })
    raw = address.withCString { cn_client_connect($0, nil, callbacks) }
    return raw != nil
  }

  func stop() {
    if let raw {
      cn_client_free(raw)
    }
    raw = nil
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
    renderer.submit(out.pixelBuffer, captureLocalUs: frame.pointee.capture_local_us)
    cn_report_decode_time(raw, out.decodeMicros)

    lock.lock()
    frames += 1
    decodeSum += out.decodeMicros
    lock.unlock()
  }

  /// Render thread: a frame reached the screen.
  private func presented(captureLocalUs capture: UInt64) {
    let now = cn_now_us()
    guard capture > 0, now > capture else { return }
    lock.lock()
    latencySum += now - capture
    latencyCount += 1
    lock.unlock()
  }

  // MARK: input

  func key(_ hid: UInt16, down: Bool) { cn_send_key(raw, hid, down) }
  func button(_ button: UInt8, down: Bool) { cn_send_button(raw, button, down) }
  func moveAbs(_ x: Float, _ y: Float) { cn_send_motion_abs(raw, x, y) }
  func moveRel(_ dx: Float, _ dy: Float) { cn_send_motion_rel(raw, dx, dy) }
  func scroll(_ dx: Float, _ dy: Float, precise: Bool) { cn_send_scroll(raw, dx, dy, precise) }
  func releaseAll() { cn_release_all(raw) }
  func selectDisplay(_ id: UInt32) { cn_select_display(raw, id) }

  // MARK: stats

  /// Text for the overlay; resets the local accumulators.
  func statsText() -> String {
    var s = CnStats()
    cn_get_stats(raw, &s)
    lock.lock()
    let n = max(frames, 1)
    let decodeMs = Double(decodeSum) / Double(n) / 1000
    // Nothing presented (e.g. window hidden): show a dash, not "nan".
    let e2e =
      latencyCount > 0
      ? String(format: "%.2f ms", Double(latencySum) / Double(latencyCount) / 1000) : "–"
    frames = 0
    decodeSum = 0
    latencySum = 0
    latencyCount = 0
    lock.unlock()
    // Loss as a rate since the last refresh; the running total in brackets.
    let now = cn_now_us()
    let secs = lastStatsUs > 0 ? max(Double(now - lastStatsUs) / 1e6, 0.001) : 1
    let lostRate = Double(s.frames_lost &- lastLost) / secs
    lastLost = s.frames_lost
    lastStatsUs = now
    lock.lock()
    let decErrors = decodeErrors
    decodeErrors = 0
    lock.unlock()
    return String(
      format:
        "%.0f fps  %.1f Mbps  rtt %.2f ms\nnet %.2f ms  decode %.2f ms  capture→present %@\nlost %.0f/s (%u total)  recovered %u  decode errors %u",
      s.fps, s.mbps, Double(s.rtt_us) / 1000, Double(s.network_latency_us) / 1000, decodeMs,
      e2e, lostRate, s.frames_lost, s.frames_recovered, decErrors)
  }
}
