import Foundation
import QuartzCore

/// What the debug overlay draws over the stream, while the Debug panel is
/// open. Saved in UserDefaults (`debug.*`).
struct DebugOptions: Equatable {
  /// Outline the lossless tiles the viewer is drawing.
  var tileEdges = true
  /// Flash each lossless tile as it arrives.
  var tileArrivals = true
  /// Flash the regions the host re-encodes sharper once they're still.
  var refine = true
  /// Flash the regions that changed.
  var changed = false
  /// Flash the whole picture on keyframes and refresh waves.
  var frames = true
  /// How long a flash takes to fade (seconds).
  var fade: Double = 0.6

  /// The host has to send each frame's regions.
  var needsRegions: Bool { refine || changed || frames }

  static var current: DebugOptions {
    let d = UserDefaults.standard
    var o = DebugOptions()
    func flag(_ key: String, _ value: inout Bool) {
      if let v = d.object(forKey: "debug.\(key)") as? Bool { value = v }
    }
    flag("tileEdges", &o.tileEdges)
    flag("tileArrivals", &o.tileArrivals)
    flag("refine", &o.refine)
    flag("changed", &o.changed)
    flag("frames", &o.frames)
    if let f = d.object(forKey: "debug.fade") as? Double { o.fade = f }
    return o
  }
}

/// Flashes on a grid of 16 px cells (the host's region grid), fading out,
/// turned into a small texture the renderer blends over the video.
/// Fed from the network thread, read from the render thread.
final class DebugOverlay: @unchecked Sendable {
  enum Kind: UInt8, CaseIterable {
    case changed = 0, refine, refresh, keyframe, tile
  }

  /// Premultiplied colour at full strength, per kind.
  private static let colors: [Kind: SIMD4<Float>] = [
    .changed: SIMD4(0.25, 0.55, 1.0, 1) * 0.35,
    .refine: SIMD4(1.0, 0.25, 0.85, 1) * 0.55,
    .refresh: SIMD4(1.0, 0.85, 0.1, 1) * 0.3,
    .keyframe: SIMD4(1.0, 0.2, 0.15, 1) * 0.4,
    .tile: SIMD4(0.2, 1.0, 0.4, 1) * 0.45,
  ]

  static let cell = 16

  private let lock = NSLock()
  private(set) var enabled = false
  private(set) var options = DebugOptions()
  private var cols = 0
  private var rows = 0
  /// Per cell: when it last flashed and why.
  private var times: [Double] = []
  private var kinds: [Kind] = []
  /// The whole picture (keyframe or refresh wave).
  private var frameFlash: (Double, Kind)?
  private var counts: [Kind: Int] = [:]
  private var lastRefineCells = 0

  /// The panel opened or closed, or an option changed.
  func configure(enabled: Bool, options: DebugOptions) {
    lock.lock()
    self.enabled = enabled
    self.options = options
    if !enabled {
      times = times.map { _ in -.infinity }
      frameFlash = nil
    }
    lock.unlock()
  }

  /// New stream: a grid for a `width`×`height` picture.
  func reset(width: Int, height: Int) {
    lock.lock()
    cols = (width + Self.cell - 1) / Self.cell
    rows = (height + Self.cell - 1) / Self.cell
    times = [Double](repeating: -.infinity, count: cols * rows)
    kinds = [Kind](repeating: .changed, count: cols * rows)
    frameFlash = nil
    counts = [:]
    lastRefineCells = 0
    lock.unlock()
  }

  /// Totals since the stream started, for the panel.
  func stats() -> (counts: [Kind: Int], refineCells: Int, totalCells: Int) {
    lock.lock()
    defer { lock.unlock() }
    return (counts, lastRefineCells, cols * rows)
  }

  /// The host's report for the frame about to show (network thread).
  func regions(
    kind raw: UInt8, cell: Int, cols c: Int, rows r: Int, runs: UnsafeBufferPointer<UInt16>
  ) {
    guard let kind = Kind(rawValue: raw), kind != .tile else { return }
    let now = CACurrentMediaTime()
    lock.lock()
    defer { lock.unlock() }
    counts[kind, default: 0] += 1
    guard enabled else { return }
    let wanted: Bool =
      switch kind {
      case .changed: options.changed
      case .refine: options.refine
      case .refresh, .keyframe: options.frames
      case .tile: false
      }
    if kind == .refine {
      lastRefineCells = stride(from: 2, to: runs.count, by: 3).reduce(0) { $0 + Int(runs[$1]) }
    }
    guard wanted else { return }
    // Whole picture, or a grid that doesn't match this stream's.
    if runs.isEmpty || cell != Self.cell || c != cols || r != rows {
      frameFlash = (now, kind)
      return
    }
    for i in stride(from: 0, to: runs.count - 2, by: 3) {
      let (row, col, len) = (Int(runs[i]), Int(runs[i + 1]), Int(runs[i + 2]))
      guard row < rows, col + len <= cols else { continue }
      for x in col..<(col + len) {
        times[row * cols + x] = now
        kinds[row * cols + x] = kind
      }
    }
  }

  /// A lossless tile arrived (network thread), stream pixels.
  func tileArrived(x: Int, y: Int, width: Int, height: Int) {
    lock.lock()
    defer { lock.unlock() }
    counts[.tile, default: 0] += 1
    guard enabled, options.tileArrivals, cols > 0 else { return }
    let now = CACurrentMediaTime()
    let c0 = x / Self.cell
    let c1 = min((x + width + Self.cell - 1) / Self.cell, cols)
    let r0 = y / Self.cell
    let r1 = min((y + height + Self.cell - 1) / Self.cell, rows)
    for row in r0..<max(r1, r0) {
      for col in c0..<max(c1, c0) {
        times[row * cols + col] = now
        kinds[row * cols + col] = .tile
      }
    }
  }

  /// The flashes as they look now: RGBA8 (premultiplied), one texel per
  /// cell, and whether anything is still fading (render thread).
  func compose(into bytes: inout [UInt8]) -> (cols: Int, rows: Int, fading: Bool) {
    let now = CACurrentMediaTime()
    lock.lock()
    defer { lock.unlock() }
    let n = cols * rows
    if bytes.count != n * 4 { bytes = [UInt8](repeating: 0, count: n * 4) }
    let fade = max(options.fade, 0.05)
    var fading = false
    var base = SIMD4<Float>(repeating: 0)
    if let (t, kind) = frameFlash {
      let k = Float(1 - (now - t) / fade)
      if k > 0 {
        base = Self.colors[kind]! * k
        fading = true
      } else {
        frameFlash = nil
      }
    }
    for i in 0..<n {
      var c = base
      let k = Float(1 - (now - times[i]) / fade)
      if k > 0 {
        let top = Self.colors[kinds[i]]! * k
        c = top + c * (1 - top.w)
        fading = true
      }
      let o = i * 4
      bytes[o] = UInt8(min(c.x, 1) * 255)
      bytes[o + 1] = UInt8(min(c.y, 1) * 255)
      bytes[o + 2] = UInt8(min(c.z, 1) * 255)
      bytes[o + 3] = UInt8(min(c.w, 1) * 255)
    }
    return (cols, rows, fading)
  }
}
