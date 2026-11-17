import CoreVideo
import Metal
import QuartzCore

/// Presents decoded frames immediately: no vsync wait (`displaySyncEnabled =
/// false`) and no Core Animation transaction, so a frame reaches the screen on
/// the next scanout instead of the next CA commit.
final class MetalRenderer {
  let layer: CAMetalLayer
  private let device: MTLDevice
  private let queue: MTLCommandQueue
  private let pipeline: MTLRenderPipelineState
  private var textureCache: CVMetalTextureCache?
  private let lock = NSLock()
  private var targetSize = CGSize(width: 1, height: 1)
  private var lastVideoSize = CGSize.zero

  /// Size of the most recently presented frame (thread-safe).
  var videoSize: CGSize {
    lock.lock()
    defer { lock.unlock() }
    return lastVideoSize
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
    fragment float4 fmain(VOut in [[stage_in]], texture2d<float> tex [[texture(0)]]) {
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
    layer.displaySyncEnabled = false
    layer.presentsWithTransaction = false
    layer.maximumDrawableCount = 3
    layer.colorspace = CGColorSpace(name: CGColorSpace.itur_709)
    layer.backgroundColor = CGColor(gray: 0, alpha: 1)

    do {
      let library = try device.makeLibrary(source: Self.shaderSource, options: nil)
      let desc = MTLRenderPipelineDescriptor()
      desc.vertexFunction = library.makeFunction(name: "vmain")
      desc.fragmentFunction = library.makeFunction(name: "fmain")
      desc.colorAttachments[0].pixelFormat = .bgra8Unorm
      pipeline = try device.makeRenderPipelineState(descriptor: desc)
    } catch {
      NSLog("continuum: Metal pipeline: \(error)")
      return nil
    }
    CVMetalTextureCacheCreate(kCFAllocatorDefault, nil, device, nil, &textureCache)
  }

  /// Call from the main thread when the view's backing size changes.
  func resize(to pixels: CGSize) {
    lock.lock()
    targetSize = CGSize(width: max(pixels.width, 1), height: max(pixels.height, 1))
    lock.unlock()
  }

  /// Aspect-fit rectangle of the video inside the drawable, in pixels.
  static func fitRect(video: CGSize, in bounds: CGSize) -> CGRect {
    guard video.width > 0, video.height > 0 else { return CGRect(origin: .zero, size: bounds) }
    let scale = min(bounds.width / video.width, bounds.height / video.height)
    let w = (video.width * scale).rounded()
    let h = (video.height * scale).rounded()
    return CGRect(
      x: ((bounds.width - w) / 2).rounded(), y: ((bounds.height - h) / 2).rounded(),
      width: w, height: h)
  }

  /// Render and present. Safe to call from the decode thread.
  func present(_ pixelBuffer: CVPixelBuffer) {
    guard let cache = textureCache else { return }
    let w = CVPixelBufferGetWidth(pixelBuffer)
    let h = CVPixelBufferGetHeight(pixelBuffer)
    var cvTexture: CVMetalTexture?
    guard
      CVMetalTextureCacheCreateTextureFromImage(
        kCFAllocatorDefault, cache, pixelBuffer, nil, .bgra8Unorm, w, h, 0, &cvTexture)
        == kCVReturnSuccess,
      let cvTexture, let texture = CVMetalTextureGetTexture(cvTexture)
    else { return }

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
    enc.setViewport(
      MTLViewport(
        originX: fit.origin.x, originY: fit.origin.y, width: fit.width, height: fit.height,
        znear: 0, zfar: 1))
    enc.setRenderPipelineState(pipeline)
    enc.setFragmentTexture(texture, index: 0)
    enc.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3)
    enc.endEncoding()
    cmd.present(drawable)
    cmd.addCompletedHandler { _ in _ = cvTexture }  // keep the IOSurface alive until the GPU is done
    cmd.commit()
  }
}
