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
final class MetalRenderer {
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
  private var pending: (CVPixelBuffer, UInt64)?
  private var running = true

  /// Called on the render thread after each present with the frame's host
  /// capture time (local clock, 0 if unknown).
  var onPresented: ((UInt64) -> Void)?

  /// Size of the most recently presented frame (thread-safe).
  var videoSize: CGSize {
    lock.lock()
    defer { lock.unlock() }
    return lastVideoSize
  }

  /// Hand over a decoded frame; replaces any frame not yet presented.
  func submit(_ pixelBuffer: CVPixelBuffer, captureLocalUs: UInt64) {
    pendingCond.lock()
    pending = (pixelBuffer, captureLocalUs)
    pendingCond.signal()
    pendingCond.unlock()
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
      guard running, let (pb, capture) = pending else {
        pendingCond.unlock()
        return
      }
      pending = nil
      pendingCond.unlock()

      lock.lock()
      let show = visible
      lock.unlock()
      if show {
        present(pb)
        onPresented?(capture)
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
    // Biplanar 4:2:0: plane 0 = Y (r8), plane 1 = CbCr (rg8). `m` maps
    // (Y, Cb, Cr, 1) to RGB including range expansion.
    fragment float4 fyuv(VOut in [[stage_in]],
                         texture2d<float> luma [[texture(0)]],
                         texture2d<float> chroma [[texture(1)]],
                         constant float4x4 &m [[buffer(0)]]) {
      constexpr sampler s(filter::linear, address::clamp_to_edge);
      float4 yuv = float4(luma.sample(s, in.uv).r, chroma.sample(s, in.uv).rg, 1.0);
      return float4(saturate((m * yuv).rgb), 1.0);
    }
    fragment float4 frgb(VOut in [[stage_in]], texture2d<float> tex [[texture(0)]]) {
      constexpr sampler s(filter::linear, address::clamp_to_edge);
      return tex.sample(s, in.uv);
    }
    """

  init?(layer: CAMetalLayer) {
    guard let device = MTLCreateSystemDefaultDevice(), let queue = device.makeCommandQueue()
    else { return nil }
    self.layer = layer
    self.device = device
    self.queue = queue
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

  /// Lowest latency (default): present the moment a frame is decoded, no
  /// vsync wait. Smooth: present in step with the display's refresh, so
  /// frames land evenly; costs up to one refresh of latency.
  private func applyPresentationMode() {
    let want = UserDefaults.standard.bool(forKey: "presentSmooth")
    guard want != smooth else { return }
    smooth = want
    layer.displaySyncEnabled = want
    layer.maximumDrawableCount = want ? 2 : 3
    NSLog("continuum: presentation %@", want ? "smooth (display-synced)" : "immediate")
  }

  /// Render and present (render thread).
  private func present(_ pixelBuffer: CVPixelBuffer) {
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

    guard let drawable = layer.nextDrawable(), let cmd = queue.makeCommandBuffer() else { return }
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
    cmd.present(drawable)
    cmd.addCompletedHandler { _ in _ = keep }
    cmd.commit()
  }
}
