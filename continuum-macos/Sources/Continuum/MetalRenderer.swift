import CContinuum
import CoreVideo
import Metal
import QuartzCore
import simd

/// Presents decoded frames immediately: no vsync wait (`displaySyncEnabled =
/// false`) and no Core Animation transaction, so a frame reaches the screen on
/// the next scanout instead of the next CA commit.
///
/// Frames arrive as NV12 straight from the decoder (no conversion pass in
/// VideoToolbox); YUV→RGB happens in the fragment shader with the stream's
/// own matrix and range.
///
/// Presentation runs on its own thread with a latest-wins handoff:
/// `nextDrawable()` can block (window occluded, compositor busy) and that
/// must never stall the network thread that delivers frames.
final class MetalRenderer: @unchecked Sendable {
  let layer: CAMetalLayer
  private let device: MTLDevice
  private let queue: MTLCommandQueue
  private let yuvPipeline: MTLRenderPipelineState
  private let rgbPipeline: MTLRenderPipelineState
  private var textureCache: CVMetalTextureCache?
  private let lock = NSLock()
  private var targetSize = CGSize(width: 1, height: 1)
  private var lastVideoSize = CGSize.zero
  /// Last (video, drawable) pair logged, to note the fit mode on changes.
  private var loggedFit: (CGSize, CGSize)?
  private var visible = true

  private let pendingCond = NSCondition()
  /// CONTINUUM_TRACE_PRESENT: log every 30th frame's present timeline
  /// (time waiting for a drawable, and when it reached the screen).
  private let tracePresent = ProcessInfo.processInfo.environment["CONTINUUM_TRACE_PRESENT"] != nil
  private var traceCount = 0
  /// Frame to present, its capture time, and whether it's a redraw of the
  /// last frame (tiles changed) rather than a new one.
  private var pending: (CVPixelBuffer, UInt64, Bool, UInt64)?
  private var lastFrame: CVPixelBuffer?
  private var running = true

  /// Lossless tiles drawn over the video: exact pixels (stream size, BGRA)
  /// and one byte per 64 px tile, nonzero where they're valid. The CPU
  /// mask is copied to the GPU before each draw, so a tile dropped before a
  /// frame is gone by the time that frame shows.
  private static let tileSize = 64
  private let tileLock = NSLock()
  private var overlay: MTLTexture
  private var maskTexture: MTLTexture
  private var mask: [UInt8] = [0]
  private var maskCols = 1
  private var maskRows = 1
  private var maskChanged = false
  private var tilesReceived = 0
  /// Scratch for shifting tile pixels (a copy can't overlap itself).
  private var moveScratch: MTLTexture?

  /// Debug overlay (the Debug panel): tile outlines and fading flashes.
  let debug = DebugOverlay()
  private var heat: MTLTexture
  private let heatPlaceholder: MTLTexture
  private var heatBytes: [UInt8] = []
  private var redrawQueued = false

  /// Shader side of the debug overlay; matches `DebugParams` in the shader.
  private struct DebugParams {
    /// Bit 0: blend the flash texture; bit 1: outline lossless tiles.
    var flags: UInt32 = 0
    var cell: Float = Float(DebugOverlay.cell)
    var size = SIMD2<Float>(1, 1)
  }

  /// Lossless tiles drawn over `region` (stream pixels; nil: everywhere)
  /// out of all there, and tiles received so far (a screenshot waits for
  /// them).
  func tileProgress(in region: CGRect?) -> (held: Int, total: Int, received: Int) {
    tileLock.lock()
    defer { tileLock.unlock() }
    let t = CGFloat(Self.tileSize)
    var c0 = 0, r0 = 0, c1 = maskCols, r1 = maskRows
    if let r = region {
      c0 = max(Int(r.minX / t), 0)
      r0 = max(Int(r.minY / t), 0)
      c1 = min(Int((r.maxX / t).rounded(.up)), maskCols)
      r1 = min(Int((r.maxY / t).rounded(.up)), maskRows)
    }
    var held = 0, total = 0
    for row in r0..<max(r1, r0) {
      for col in c0..<max(c1, c0) {
        total += 1
        if mask[row * maskCols + col] != 0 { held += 1 }
      }
    }
    return (held, total, tilesReceived)
  }

  /// Called once each new frame is on screen: its host capture time, when
  /// it was handed over decoded, and when it was shown (local `cn_now_us`
  /// clock; capture 0 if unknown).
  var onPresented: ((UInt64, UInt64, UInt64) -> Void)?

  /// Size of the most recently presented frame (thread-safe).
  var videoSize: CGSize {
    lock.lock()
    defer { lock.unlock() }
    return lastVideoSize
  }

  /// Hand over a decoded frame; replaces any frame not yet presented.
  func submit(_ pixelBuffer: CVPixelBuffer, captureLocalUs: UInt64) {
    pendingCond.lock()
    pending = (pixelBuffer, captureLocalUs, false, cn_now_us())
    lastFrame = pixelBuffer
    pendingCond.signal()
    pendingCond.unlock()
  }

  /// Draw the last frame again: the debug overlay changed.
  func refreshDebug() { redraw() }

  /// Draw the last frame again (tiles changed on a still screen, where no
  /// new frame would come to show them).
  private func redraw() {
    pendingCond.lock()
    if pending == nil, let last = lastFrame {
      pending = (last, 0, true, 0)
      pendingCond.signal()
    }
    pendingCond.unlock()
  }

  private func makeTexture(_ format: MTLPixelFormat, _ w: Int, _ h: Int) -> MTLTexture {
    let d = MTLTextureDescriptor.texture2DDescriptor(
      pixelFormat: format, width: max(w, 1), height: max(h, 1), mipmapped: false)
    d.usage = .shaderRead
    d.storageMode = device.hasUnifiedMemory ? .shared : .managed
    return device.makeTexture(descriptor: d)!
  }

  /// New stream: tiles for a `width`×`height` picture, none valid yet.
  func resetTiles(width: Int, height: Int) {
    let cols = (width + Self.tileSize - 1) / Self.tileSize
    let rows = (height + Self.tileSize - 1) / Self.tileSize
    let overlay = makeTexture(.bgra8Unorm, width, height)
    let maskTexture = makeTexture(.r8Uint, cols, rows)
    tileLock.lock()
    self.overlay = overlay
    self.maskTexture = maskTexture
    mask = [UInt8](repeating: 0, count: max(cols * rows, 1))
    maskCols = max(cols, 1)
    maskRows = max(rows, 1)
    maskChanged = true
    tileLock.unlock()
    debug.reset(width: width, height: height)
  }

  /// Exact pixels for a region (network thread); shown from the next draw.
  func setTile(x: Int, y: Int, width: Int, height: Int, bgra: UnsafePointer<UInt8>) {
    tileLock.lock()
    let col = x / Self.tileSize
    let row = y / Self.tileSize
    guard x + width <= overlay.width, y + height <= overlay.height, col < maskCols, row < maskRows
    else {
      tileLock.unlock()
      return
    }
    overlay.replace(
      region: MTLRegionMake2D(x, y, width, height), mipmapLevel: 0, withBytes: bgra,
      bytesPerRow: width * 4)
    mask[row * maskCols + col] = 1
    tilesReceived &+= 1
    maskChanged = true
    tileLock.unlock()
    debug.tileArrived(x: x, y: y, width: width, height: height)
    redraw()
  }

  /// Stop drawing tiles: (column, row) byte pairs, or all (nil).
  func dropTiles(_ tiles: UnsafeBufferPointer<UInt8>?) {
    tileLock.lock()
    if let tiles {
      for i in stride(from: 0, to: tiles.count - 1, by: 2) {
        let (c, r) = (Int(tiles[i]), Int(tiles[i + 1]))
        if c < maskCols, r < maskRows { mask[r * maskCols + c] = 0 }
      }
    } else {
      mask = [UInt8](repeating: 0, count: mask.count)
    }
    maskChanged = true
    tileLock.unlock()
  }

  /// Content moved (scrolling; network thread, before the frame that shows
  /// it): shift the tile pixels in columns `x ..< x + width` so rows `y ..<
  /// y + height` show what rows `y - dy ..< y - dy + height` showed, then
  /// draw exactly the `keep` tiles of those rows and drop the `drop` ones
  /// ((column, row) byte pairs). The library decides which stay by the same
  /// rule as the host.
  func moveTiles(
    x: Int, y: Int, width: Int, height: Int, dy: Int,
    keep: UnsafeBufferPointer<UInt8>, drop: UnsafeBufferPointer<UInt8>
  ) {
    tileLock.lock()
    let srcY = y - dy
    let fits =
      width > 0 && height > 0 && x >= 0 && y >= 0 && srcY >= 0 && x + width <= overlay.width
      && y + height <= overlay.height && srcY + height <= overlay.height
    var cmd: MTLCommandBuffer?
    if fits {
      if moveScratch.map({ $0.width < width || $0.height < height }) ?? true {
        let d = MTLTextureDescriptor.texture2DDescriptor(
          pixelFormat: .bgra8Unorm, width: overlay.width, height: overlay.height,
          mipmapped: false)
        d.storageMode = .private
        moveScratch = device.makeTexture(descriptor: d)
      }
      // Two encoders: the second copy reads what the first wrote. Queued
      // ahead of any later draw, which then sees the shifted pixels.
      if let scratch = moveScratch, let c = queue.makeCommandBuffer(),
        let toScratch = c.makeBlitCommandEncoder()
      {
        let size = MTLSize(width: width, height: height, depth: 1)
        toScratch.copy(
          from: overlay, sourceSlice: 0, sourceLevel: 0,
          sourceOrigin: MTLOrigin(x: x, y: srcY, z: 0), sourceSize: size,
          to: scratch, destinationSlice: 0, destinationLevel: 0,
          destinationOrigin: MTLOrigin(x: 0, y: 0, z: 0))
        toScratch.endEncoding()
        if let back = c.makeBlitCommandEncoder() {
          back.copy(
            from: scratch, sourceSlice: 0, sourceLevel: 0,
            sourceOrigin: MTLOrigin(x: 0, y: 0, z: 0), sourceSize: size,
            to: overlay, destinationSlice: 0, destinationLevel: 0,
            destinationOrigin: MTLOrigin(x: x, y: y, z: 0))
          // A managed texture's CPU copy (tiles are written from the CPU)
          // must see the GPU's change.
          if overlay.storageMode == .managed { back.synchronize(resource: overlay) }
          back.endEncoding()
          c.commit()
          cmd = c
        }
      }
    }
    let shifted = cmd != nil
    for i in stride(from: 0, to: keep.count - 1, by: 2) {
      let (c, r) = (Int(keep[i]), Int(keep[i + 1]))
      if c < maskCols, r < maskRows { mask[r * maskCols + c] = shifted ? 1 : 0 }
    }
    for i in stride(from: 0, to: drop.count - 1, by: 2) {
      let (c, r) = (Int(drop[i]), Int(drop[i + 1]))
      if c < maskCols, r < maskRows { mask[r * maskCols + c] = 0 }
    }
    maskChanged = true
    tileLock.unlock()
    // Tiles written from the CPU after this must land after the shift.
    cmd?.waitUntilCompleted()
  }

  /// While the window is fully hidden, frames are dropped instead of waiting
  /// on drawables that won't come back.
  func setVisible(_ v: Bool) {
    lock.lock()
    visible = v
    lock.unlock()
  }

  func stop() {
    pendingCond.lock()
    running = false
    pendingCond.signal()
    pendingCond.unlock()
  }

  private func renderLoop() {
    while true {
      pendingCond.lock()
      while pending == nil && running { pendingCond.wait() }
      guard running, let (pb, capture, isRedraw, submitted) = pending else {
        pendingCond.unlock()
        return
      }
      pending = nil
      pendingCond.unlock()

      lock.lock()
      let show = visible
      lock.unlock()
      if show {
        present(pb, captureLocalUs: isRedraw ? nil : capture, submittedUs: submitted)
      }
    }
  }

  private static let shaderSource = """
    #include <metal_stdlib>
    using namespace metal;
    struct VOut { float4 pos [[position]]; float2 uv; };
    vertex VOut vmain(uint vid [[vertex_id]]) {
      float2 p = float2((vid << 1) & 2, vid & 2);
      VOut o;
      o.pos = float4(p * 2.0 - 1.0, 0.0, 1.0);
      o.uv = float2(p.x, 1.0 - p.y);
      return o;
    }
    // Lossless tiles: where the tile under this pixel is valid, its exact
    // pixels replace the video. Scaled, the bilinear filter would blend in
    // texels of the neighbouring tile (never filled: black, or a dropped
    // tile's old pixels) and draw a line along the edge, so sample only
    // within this tile.
    float4 tiled(float4 video, float2 uv, texture2d<float> overlay, texture2d<uint> mask) {
      float2 size = float2(overlay.get_width(), overlay.get_height());
      uint2 px = uint2(uv * size);
      uint2 t = px / 64;
      if (t.x < mask.get_width() && t.y < mask.get_height() && mask.read(t).r != 0) {
        constexpr sampler s(filter::linear, address::clamp_to_edge);
        float2 lo = (float2(t * 64) + 0.5) / size;
        float2 hi = (min(float2((t + 1) * 64), size) - 0.5) / size;
        return float4(overlay.sample(s, clamp(uv, lo, hi)).rgb, 1.0);
      }
      return video;
    }
    // Debug overlay: lossless tile outlines and fading flashes, one texel of
    // `heat` (premultiplied) per region cell.
    struct DebugParams { uint flags; float cell; float2 size; };
    float4 debugged(float4 c, float2 uv, texture2d<uint> mask, texture2d<float> heat,
                    constant DebugParams &d) {
      if (d.flags == 0) return c;
      float2 px = uv * d.size;
      // About 1.5 screen pixels, in stream pixels.
      float2 line = fwidth(px) * 1.5;
      if ((d.flags & 2) != 0) {
        uint2 t = uint2(px) / 64;
        if (t.x < mask.get_width() && t.y < mask.get_height() && mask.read(t).r != 0) {
          float2 f = px - float2(t * 64);
          float2 extent = min(float2(64.0), d.size - float2(t * 64));
          if (any(f < line) || any(f > extent - line)) {
            c.rgb = mix(c.rgb, float3(0.2, 1.0, 0.35), 0.85);
          }
        }
      }
      if ((d.flags & 1) != 0) {
        constexpr sampler s(filter::nearest, address::clamp_to_edge);
        float4 h = heat.sample(s, uv);
        if (h.a > 0) {
          // Stronger along each cell's edge, so the grid shows.
          float2 f = fmod(px, d.cell);
          if (any(f < line) || any(f > d.cell - line)) h = min(h * 1.8, 1.0);
          c.rgb = c.rgb * (1.0 - h.a) + h.rgb;
        }
      }
      return c;
    }
    // Biplanar 4:2:0: plane 0 = Y (r8), plane 1 = CbCr (rg8). `m` maps
    // (Y, Cb, Cr, 1) to RGB including range expansion.
    fragment float4 fyuv(VOut in [[stage_in]],
                         texture2d<float> luma [[texture(0)]],
                         texture2d<float> chroma [[texture(1)]],
                         texture2d<float> overlay [[texture(2)]],
                         texture2d<uint> mask [[texture(3)]],
                         texture2d<float> heat [[texture(4)]],
                         constant float4x4 &m [[buffer(0)]],
                         constant DebugParams &dbg [[buffer(1)]]) {
      constexpr sampler s(filter::linear, address::clamp_to_edge);
      float4 yuv = float4(luma.sample(s, in.uv).r, chroma.sample(s, in.uv).rg, 1.0);
      float4 c = tiled(float4(saturate((m * yuv).rgb), 1.0), in.uv, overlay, mask);
      return debugged(c, in.uv, mask, heat, dbg);
    }
    fragment float4 frgb(VOut in [[stage_in]], texture2d<float> tex [[texture(0)]],
                         texture2d<float> overlay [[texture(2)]],
                         texture2d<uint> mask [[texture(3)]],
                         texture2d<float> heat [[texture(4)]],
                         constant DebugParams &dbg [[buffer(1)]]) {
      constexpr sampler s(filter::linear, address::clamp_to_edge);
      float4 c = tiled(tex.sample(s, in.uv), in.uv, overlay, mask);
      return debugged(c, in.uv, mask, heat, dbg);
    }
    """

  init?(layer: CAMetalLayer) {
    guard let device = MTLCreateSystemDefaultDevice(), let queue = device.makeCommandQueue()
    else { return nil }
    self.layer = layer
    self.device = device
    self.queue = queue
    func placeholder(_ format: MTLPixelFormat) -> MTLTexture? {
      let d = MTLTextureDescriptor.texture2DDescriptor(
        pixelFormat: format, width: 1, height: 1, mipmapped: false)
      d.usage = .shaderRead
      return device.makeTexture(descriptor: d)
    }
    guard let overlay = placeholder(.bgra8Unorm), let maskTexture = placeholder(.r8Uint),
      let heat = placeholder(.rgba8Unorm)
    else {
      return nil
    }
    heat.replace(
      region: MTLRegionMake2D(0, 0, 1, 1), mipmapLevel: 0, withBytes: [UInt8](repeating: 0, count: 4),
      bytesPerRow: 4)
    self.heat = heat
    heatPlaceholder = heat
    // A 1×1 mask of zero: no tiles until the stream's size is known.
    maskTexture.replace(
      region: MTLRegionMake2D(0, 0, 1, 1), mipmapLevel: 0, withBytes: [UInt8(0)], bytesPerRow: 1)
    self.overlay = overlay
    self.maskTexture = maskTexture
    layer.device = device
    layer.pixelFormat = .bgra8Unorm
    layer.framebufferOnly = true
    layer.presentsWithTransaction = false
    layer.displaySyncEnabled = false
    layer.maximumDrawableCount = 3
    layer.isOpaque = true
    // Desktop pixels are sRGB-encoded; the shader's BT.709 matrix only
    // undoes the encoder's RGB→YUV, so the values it produces are sRGB.
    // Tagging them BT.709 applied the wrong transfer curve (measured: a
    // 16…240 grey ramp came out 4…239, mid-greys up to 11 levels dark).
    layer.colorspace = CGColorSpace(name: CGColorSpace.sRGB)
    layer.backgroundColor = CGColor(gray: 0, alpha: 1)

    do {
      let library = try device.makeLibrary(source: Self.shaderSource, options: nil)
      func pipeline(_ fragment: String) throws -> MTLRenderPipelineState {
        let desc = MTLRenderPipelineDescriptor()
        desc.vertexFunction = library.makeFunction(name: "vmain")
        desc.fragmentFunction = library.makeFunction(name: fragment)
        desc.colorAttachments[0].pixelFormat = .bgra8Unorm
        return try device.makeRenderPipelineState(descriptor: desc)
      }
      yuvPipeline = try pipeline("fyuv")
      rgbPipeline = try pipeline("frgb")
    } catch {
      NSLog("continuum: Metal pipeline: \(error)")
      return nil
    }
    CVMetalTextureCacheCreate(kCFAllocatorDefault, nil, device, nil, &textureCache)

    applyPresentationMode()
    // Settings: "Smooth presentation" (presentSmooth) switches live.
    defaultsObserver = NotificationCenter.default.addObserver(
      forName: UserDefaults.didChangeNotification, object: nil, queue: .main
    ) { [weak self] _ in self?.applyPresentationMode() }
    let thread = Thread { [self] in renderLoop() }
    thread.name = "continuum-render"
    thread.qualityOfService = .userInteractive
    thread.start()
  }

  /// Call from the main thread when the view's backing size changes.
  func resize(to pixels: CGSize) {
    lock.lock()
    targetSize = CGSize(width: max(pixels.width, 1), height: max(pixels.height, 1))
    lock.unlock()
  }

  /// Aspect-fit rectangle of the video inside the drawable, in pixels.
  /// Where the video goes in a drawable of `bounds` pixels: aspect-fit, but
  /// 1:1 (centred on whole pixels, thin black border) when the video is only
  /// slightly smaller. The virtual display rounds its width down to a
  /// multiple of 8 for KScreen, and stretching those few pixels would
  /// resample every edge and soften text. At 1:1 every pixel samples exactly
  /// a texel centre, so the bilinear filter changes nothing.
  static func fitRect(video: CGSize, in bounds: CGSize) -> CGRect {
    guard video.width > 0, video.height > 0 else { return CGRect(origin: .zero, size: bounds) }
    let slackW = bounds.width - video.width
    let slackH = bounds.height - video.height
    let allowance = { (b: CGFloat) in max(16, (b * 0.02).rounded()) }
    if slackW >= 0, slackH >= 0, slackW <= allowance(bounds.width), slackH <= allowance(bounds.height) {
      return CGRect(
        x: (slackW / 2).rounded(.down), y: (slackH / 2).rounded(.down),
        width: video.width, height: video.height)
    }
    let scale = min(bounds.width / video.width, bounds.height / video.height)
    let w = (video.width * scale).rounded()
    let h = (video.height * scale).rounded()
    return CGRect(
      x: ((bounds.width - w) / 2).rounded(), y: ((bounds.height - h) / 2).rounded(),
      width: w, height: h)
  }

  private func texture(
    _ pb: CVPixelBuffer, plane: Int, format: MTLPixelFormat, cache: CVMetalTextureCache
  ) -> (MTLTexture, CVMetalTexture)? {
    let planar = CVPixelBufferIsPlanar(pb)
    let w = planar ? CVPixelBufferGetWidthOfPlane(pb, plane) : CVPixelBufferGetWidth(pb)
    let h = planar ? CVPixelBufferGetHeightOfPlane(pb, plane) : CVPixelBufferGetHeight(pb)
    var cv: CVMetalTexture?
    guard
      CVMetalTextureCacheCreateTextureFromImage(
        kCFAllocatorDefault, cache, pb, nil, format, w, h, plane, &cv) == kCVReturnSuccess,
      let cv, let tex = CVMetalTextureGetTexture(cv)
    else { return nil }
    return (tex, cv)
  }

  /// (Y, Cb, Cr, 1) → RGB for the frame's matrix and range.
  static func yuvMatrix(for pb: CVPixelBuffer) -> simd_float4x4 {
    let format = CVPixelBufferGetPixelFormatType(pb)
    let full =
      format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
      || format == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange
    let matrix = CVBufferCopyAttachment(pb, kCVImageBufferYCbCrMatrixKey, nil) as? String
    let (kr, kb): (Float, Float) =
      if matrix == (kCVImageBufferYCbCrMatrix_ITU_R_601_4 as String) {
        (0.299, 0.114)
      } else if matrix == (kCVImageBufferYCbCrMatrix_ITU_R_2020 as String) {
        (0.2627, 0.0593)
      } else {
        (0.2126, 0.0722)  // BT.709
      }
    let kg = 1 - kr - kb
    // Range expansion: video range Y 16–235, C 16–240 (8-bit).
    let ys: Float = full ? 1 : 255.0 / 219.0
    let yo: Float = full ? 0 : -16.0 / 255.0 * ys
    let cs: Float = full ? 1 : 255.0 / 224.0
    let co: Float = -128.0 / 255.0 * cs
    // R = Y' + 2(1-Kr) Cr', B = Y' + 2(1-Kb) Cb', G = Y' - a Cb' - b Cr'
    let rCr = 2 * (1 - kr)
    let bCb = 2 * (1 - kb)
    let gCb = -2 * kb * (1 - kb) / kg
    let gCr = -2 * kr * (1 - kr) / kg
    let row0 = SIMD4<Float>(ys, 0, rCr * cs, yo + rCr * co)
    let row1 = SIMD4<Float>(ys, gCb * cs, gCr * cs, yo + (gCb + gCr) * co)
    let row2 = SIMD4<Float>(ys, bCb * cs, 0, yo + bCb * co)
    let row3 = SIMD4<Float>(0, 0, 0, 1)
    return simd_float4x4(rows: [row0, row1, row2, row3])
  }

  private var defaultsObserver: NSObjectProtocol?

  deinit {
    if let defaultsObserver { NotificationCenter.default.removeObserver(defaultsObserver) }
  }
  private var smooth: Bool?
  private var fullScreen = false

  /// The stream window is full screen (main thread). Full screen always
  /// presents immediately: macOS then shows frames without compositing them
  /// and without tearing (measured decoded → shown 7.7–8.2 ms, vs 52–56 ms
  /// display-synced in full screen).
  func setFullScreen(_ on: Bool) {
    guard on != fullScreen else { return }
    fullScreen = on
    applyPresentationMode()
  }

  /// Lowest latency (default): present the moment a frame is decoded, no
  /// vsync wait. Smooth (windowed only): present in step with the display's
  /// refresh, which avoids tearing in a window but queues frames.
  private func applyPresentationMode() {
    let want = UserDefaults.standard.bool(forKey: "presentSmooth") && !fullScreen
    guard want != smooth else { return }
    smooth = want
    layer.displaySyncEnabled = want
    layer.maximumDrawableCount = want ? 2 : 3
    NSLog(
      "continuum: presentation %@",
      want ? "smooth (display-synced)" : fullScreen ? "immediate (full screen)" : "immediate")
  }

  /// The last frame as it's shown (lossless tiles included) at the
  /// stream's full size, unscaled; nil before the first frame.
  func snapshot() -> CGImage? {
    pendingCond.lock()
    let frame = lastFrame
    pendingCond.unlock()
    guard let frame, let cache = textureCache else { return nil }
    let w = CVPixelBufferGetWidth(frame)
    let h = CVPixelBufferGetHeight(frame)
    let yuv = CVPixelBufferIsPlanar(frame) && CVPixelBufferGetPlaneCount(frame) == 2
    var keep: [CVMetalTexture] = []
    var textures: [MTLTexture] = []
    if yuv {
      guard let y = texture(frame, plane: 0, format: .r8Unorm, cache: cache),
        let c = texture(frame, plane: 1, format: .rg8Unorm, cache: cache)
      else { return nil }
      textures = [y.0, c.0]
      keep = [y.1, c.1]
    } else {
      guard let t = texture(frame, plane: 0, format: .bgra8Unorm, cache: cache) else { return nil }
      textures = [t.0]
      keep = [t.1]
    }
    let d = MTLTextureDescriptor.texture2DDescriptor(
      pixelFormat: .bgra8Unorm, width: w, height: h, mipmapped: false)
    d.usage = .renderTarget
    d.storageMode = .shared
    guard let target = device.makeTexture(descriptor: d), let cmd = queue.makeCommandBuffer()
    else { return nil }
    let pass = MTLRenderPassDescriptor()
    pass.colorAttachments[0].texture = target
    pass.colorAttachments[0].loadAction = .dontCare
    pass.colorAttachments[0].storeAction = .store
    guard let enc = cmd.makeRenderCommandEncoder(descriptor: pass) else { return nil }
    enc.setViewport(
      MTLViewport(originX: 0, originY: 0, width: Double(w), height: Double(h), znear: 0, zfar: 1))
    tileLock.lock()
    if maskChanged {
      maskChanged = false
      maskTexture.replace(
        region: MTLRegionMake2D(0, 0, maskCols, maskRows), mipmapLevel: 0, withBytes: mask,
        bytesPerRow: maskCols)
    }
    enc.setFragmentTexture(overlay, index: 2)
    enc.setFragmentTexture(maskTexture, index: 3)
    tileLock.unlock()
    // Screenshots never include the debug overlay.
    var noDebug = DebugParams()
    enc.setFragmentTexture(heatPlaceholder, index: 4)
    enc.setFragmentBytes(&noDebug, length: MemoryLayout<DebugParams>.stride, index: 1)
    if yuv {
      var m = Self.yuvMatrix(for: frame)
      enc.setRenderPipelineState(yuvPipeline)
      enc.setFragmentTexture(textures[0], index: 0)
      enc.setFragmentTexture(textures[1], index: 1)
      enc.setFragmentBytes(&m, length: MemoryLayout<simd_float4x4>.stride, index: 0)
    } else {
      enc.setRenderPipelineState(rgbPipeline)
      enc.setFragmentTexture(textures[0], index: 0)
    }
    enc.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3)
    enc.endEncoding()
    cmd.commit()
    cmd.waitUntilCompleted()
    _ = keep
    let rowBytes = w * 4
    var bytes = [UInt8](repeating: 0, count: rowBytes * h)
    target.getBytes(
      &bytes, bytesPerRow: rowBytes, from: MTLRegionMake2D(0, 0, w, h), mipmapLevel: 0)
    guard
      let provider = CGDataProvider(data: Data(bytes) as CFData),
      let space = CGColorSpace(name: CGColorSpace.sRGB)
    else { return nil }
    return CGImage(
      width: w, height: h, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: rowBytes,
      space: space,
      bitmapInfo: CGBitmapInfo(
        rawValue: CGImageAlphaInfo.noneSkipFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue),
      provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent)
  }

  /// Render and present (render thread).
  private func present(_ pixelBuffer: CVPixelBuffer, captureLocalUs: UInt64?, submittedUs: UInt64) {
    guard let cache = textureCache else { return }
    let w = CVPixelBufferGetWidth(pixelBuffer)
    let h = CVPixelBufferGetHeight(pixelBuffer)
    let yuv = CVPixelBufferIsPlanar(pixelBuffer) && CVPixelBufferGetPlaneCount(pixelBuffer) == 2

    // Keep the CVMetalTextures (and so the IOSurface) alive until the GPU is done.
    var keep: [CVMetalTexture] = []
    var textures: [MTLTexture] = []
    if yuv {
      guard let y = texture(pixelBuffer, plane: 0, format: .r8Unorm, cache: cache),
        let c = texture(pixelBuffer, plane: 1, format: .rg8Unorm, cache: cache)
      else { return }
      textures = [y.0, c.0]
      keep = [y.1, c.1]
    } else {
      guard let t = texture(pixelBuffer, plane: 0, format: .bgra8Unorm, cache: cache) else { return }
      textures = [t.0]
      keep = [t.1]
    }

    let video = CGSize(width: w, height: h)
    lock.lock()
    let size = targetSize
    lastVideoSize = video
    lock.unlock()
    if layer.drawableSize != size {
      layer.drawableSize = size
    }

    let beforeDrawable = cn_now_us()
    guard let drawable = layer.nextDrawable(), let cmd = queue.makeCommandBuffer() else { return }
    let gotDrawable = cn_now_us()
    traceCount += 1
    if tracePresent && captureLocalUs != nil && traceCount % 30 == 0 {
      drawable.addPresentedHandler { d in
        let rel = { (t: Double) in (t - Double(submittedUs)) / 1000 }
        let shown =
          d.presentedTime > 0
          ? rel(Double(cn_now_us()) - (CACurrentMediaTime() - d.presentedTime) * 1e6) : -1
        NSLog(
          "continuum present: drawable %.1f→%.1f, shown %.1f ms after decode",
          rel(Double(beforeDrawable)), rel(Double(gotDrawable)), shown)
      }
    }
    let pass = MTLRenderPassDescriptor()
    pass.colorAttachments[0].texture = drawable.texture
    pass.colorAttachments[0].loadAction = .clear
    pass.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
    pass.colorAttachments[0].storeAction = .store
    guard let enc = cmd.makeRenderCommandEncoder(descriptor: pass) else { return }
    let fit = Self.fitRect(video: video, in: size)
    if loggedFit.map({ $0 != (video, size) }) ?? true {
      loggedFit = (video, size)
      let oneToOne = fit.size == video
      NSLog(
        "continuum: drawing %.0fx%.0f %@ in %.0fx%.0f", video.width, video.height,
        oneToOne ? "1:1" : "scaled", size.width, size.height)
    }
    enc.setViewport(
      MTLViewport(
        originX: fit.origin.x, originY: fit.origin.y, width: fit.width, height: fit.height,
        znear: 0, zfar: 1))
    tileLock.lock()
    if maskChanged {
      maskChanged = false
      maskTexture.replace(
        region: MTLRegionMake2D(0, 0, maskCols, maskRows), mipmapLevel: 0, withBytes: mask,
        bytesPerRow: maskCols)
    }
    let tileTextures = (overlay, maskTexture)
    tileLock.unlock()
    enc.setFragmentTexture(tileTextures.0, index: 2)
    enc.setFragmentTexture(tileTextures.1, index: 3)
    var params = debugParams(video: video)
    enc.setFragmentTexture(params.flags & 1 != 0 ? heat : heatPlaceholder, index: 4)
    enc.setFragmentBytes(&params, length: MemoryLayout<DebugParams>.stride, index: 1)
    if yuv {
      var m = Self.yuvMatrix(for: pixelBuffer)
      enc.setRenderPipelineState(yuvPipeline)
      enc.setFragmentTexture(textures[0], index: 0)
      enc.setFragmentTexture(textures[1], index: 1)
      enc.setFragmentBytes(&m, length: MemoryLayout<simd_float4x4>.stride, index: 0)
    } else {
      enc.setRenderPipelineState(rgbPipeline)
      enc.setFragmentTexture(textures[0], index: 0)
    }
    enc.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3)
    enc.endEncoding()
    if let capture = captureLocalUs, let report = onPresented {
      // When it actually reached the screen (CACurrentMediaTime) → cn_now_us.
      drawable.addPresentedHandler { d in
        guard d.presentedTime > 0 else { return }
        let shown = Double(cn_now_us()) - (CACurrentMediaTime() - d.presentedTime) * 1e6
        report(capture, submittedUs, UInt64(max(0, shown)))
      }
    }
    cmd.present(drawable)
    cmd.addCompletedHandler { _ in _ = keep }
    cmd.commit()
  }

  /// The debug overlay for this draw: uploads the flashes and, while any
  /// are fading, asks for another draw in a frame's time (render thread).
  private func debugParams(video: CGSize) -> DebugParams {
    var p = DebugParams()
    guard debug.enabled else { return p }
    p.size = SIMD2(Float(video.width), Float(video.height))
    if debug.options.tileEdges { p.flags |= 2 }
    let (cols, rows, fading) = debug.compose(into: &heatBytes)
    guard cols > 0, rows > 0 else { return p }
    if heat.width != cols || heat.height != rows || heat === heatPlaceholder {
      let d = MTLTextureDescriptor.texture2DDescriptor(
        pixelFormat: .rgba8Unorm, width: cols, height: rows, mipmapped: false)
      d.usage = .shaderRead
      d.storageMode = device.hasUnifiedMemory ? .shared : .managed
      guard let t = device.makeTexture(descriptor: d) else { return p }
      heat = t
    }
    heat.replace(
      region: MTLRegionMake2D(0, 0, cols, rows), mipmapLevel: 0, withBytes: heatBytes,
      bytesPerRow: cols * 4)
    p.flags |= 1
    if fading && !redrawQueued {
      redrawQueued = true
      DispatchQueue.global(qos: .userInteractive).asyncAfter(deadline: .now() + 1.0 / 60) {
        [weak self] in
        self?.redrawQueued = false
        self?.redraw()
      }
    }
    return p
  }
}
