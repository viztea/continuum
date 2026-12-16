import AppKit
import ImageIO
import UniformTypeIdentifiers

/// Each host's last frame, shown on its tile in the main window. Kept as
/// small JPEGs in Application Support, keyed by the host's name.
@MainActor
final class Thumbnails: ObservableObject {
  static let shared = Thumbnails()

  /// Bumped on every change, so tiles redraw.
  @Published private(set) var version = 0
  private var cache: [String: NSImage] = [:]
  private var missing: Set<String> = []
  private let directory: URL

  private init() {
    let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
    directory = support.appendingPathComponent("Continuum/Thumbnails", isDirectory: true)
    try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
  }

  private func file(_ name: String) -> URL {
    let safe = name.addingPercentEncoding(withAllowedCharacters: .alphanumerics) ?? name
    return directory.appendingPathComponent(safe + ".jpg")
  }

  func image(for name: String) -> NSImage? {
    if let image = cache[name] { return image }
    if missing.contains(name) { return nil }
    guard let image = NSImage(contentsOf: file(name)) else {
      missing.insert(name)
      return nil
    }
    cache[name] = image
    return image
  }

  /// Scale `image` down to 640 px wide and store it for `name`.
  func save(_ image: CGImage, for name: String) {
    let url = file(name)
    Task.detached(priority: .utility) {
      guard let small = Self.scaled(image, width: 640), let data = Self.jpeg(small) else { return }
      try? data.write(to: url, options: .atomic)
      await MainActor.run {
        self.cache[name] = NSImage(cgImage: small, size: .zero)
        self.missing.remove(name)
        self.version += 1
      }
    }
  }

  func remove(_ name: String) {
    try? FileManager.default.removeItem(at: file(name))
    cache[name] = nil
    missing.insert(name)
    version += 1
  }

  func rename(_ old: String, to new: String) {
    guard old != new else { return }
    try? FileManager.default.removeItem(at: file(new))
    try? FileManager.default.moveItem(at: file(old), to: file(new))
    cache[old] = nil
    cache[new] = nil
    missing.removeAll()
    version += 1
  }

  nonisolated private static func scaled(_ image: CGImage, width: Int) -> CGImage? {
    let w = min(width, image.width)
    let h = max(1, image.height * w / max(1, image.width))
    guard
      let ctx = CGContext(
        data: nil, width: w, height: h, bitsPerComponent: 8, bytesPerRow: 0,
        space: CGColorSpace(name: CGColorSpace.sRGB)!,
        bitmapInfo: CGImageAlphaInfo.noneSkipFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue)
    else { return nil }
    ctx.interpolationQuality = .high
    ctx.draw(image, in: CGRect(x: 0, y: 0, width: w, height: h))
    return ctx.makeImage()
  }

  nonisolated private static func jpeg(_ image: CGImage) -> Data? {
    let data = NSMutableData()
    guard
      let dest = CGImageDestinationCreateWithData(data, UTType.jpeg.identifier as CFString, 1, nil)
    else { return nil }
    CGImageDestinationAddImage(dest, image, [kCGImageDestinationLossyCompressionQuality: 0.8] as CFDictionary)
    return CGImageDestinationFinalize(dest) ? data as Data : nil
  }
}
