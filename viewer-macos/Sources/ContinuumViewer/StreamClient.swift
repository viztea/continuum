import CContinuum
import Foundation

/// Owns the Rust client and wires its frames through decode → present.
/// Frame callbacks run on the Rust network thread; decode and present happen
/// right there, so nothing queues behind a busy main thread.
final class StreamClient {
  enum State: Int32 {
    case connecting = 0, connected = 1, disconnected = 2, failed = 3
  }

  var onState: ((State, String) -> Void)?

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

  init(address: String, renderer: MetalRenderer) {
    self.address = address
    self.renderer = renderer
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
      if now - lastKeyframeRequest > 100_000 {
        lastKeyframeRequest = now
        cn_request_keyframe(raw)
      }
      return
    }
    renderer.present(out.pixelBuffer)
    let presented = cn_now_us()
    cn_report_decode_time(raw, out.decodeMicros)

    lock.lock()
    frames += 1
    decodeSum += out.decodeMicros
    let capture = frame.pointee.capture_local_us
    if capture > 0, presented > capture {
      latencySum += presented - capture
      latencyCount += 1
    }
    lock.unlock()
  }

  // MARK: input

  func key(_ hid: UInt16, down: Bool) { cn_send_key(raw, hid, down) }
  func button(_ button: UInt8, down: Bool) { cn_send_button(raw, button, down) }
  func moveAbs(_ x: Float, _ y: Float) { cn_send_motion_abs(raw, x, y) }
  func moveRel(_ dx: Float, _ dy: Float) { cn_send_motion_rel(raw, dx, dy) }
  func scroll(_ dx: Float, _ dy: Float, precise: Bool) { cn_send_scroll(raw, dx, dy, precise) }
  func releaseAll() { cn_release_all(raw) }

  // MARK: stats

  /// Text for the overlay; resets the local accumulators.
  func statsText() -> String {
    var s = CnStats()
    cn_get_stats(raw, &s)
    lock.lock()
    let n = max(frames, 1)
    let decodeMs = Double(decodeSum) / Double(n) / 1000
    let e2eMs = latencyCount > 0 ? Double(latencySum) / Double(latencyCount) / 1000 : .nan
    frames = 0
    decodeSum = 0
    latencySum = 0
    latencyCount = 0
    lock.unlock()
    return String(
      format:
        "%.0f fps  %.1f Mbps  rtt %.2f ms\nnet %.2f ms  decode %.2f ms  capture→present %.2f ms\nlost %u  recovered %u",
      s.fps, s.mbps, Double(s.rtt_us) / 1000, Double(s.network_latency_us) / 1000, decodeMs,
      e2eMs, s.frames_lost, s.frames_recovered)
  }
}
