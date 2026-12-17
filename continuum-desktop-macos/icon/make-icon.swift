// Draws the app icon (continuum-desktop-linux/ui/icon.svg's design on a macOS-style
// rounded square) into AppIcon.icns next to this file.
//   swift continuum-desktop-macos/icon/make-icon.swift
import AppKit

let here = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
let sRGB = CGColorSpace(name: CGColorSpace.sRGB)!

func color(_ hex: UInt32, _ alpha: CGFloat = 1) -> CGColor {
  CGColor(
    srgbRed: CGFloat(hex >> 16 & 0xFF) / 255, green: CGFloat(hex >> 8 & 0xFF) / 255,
    blue: CGFloat(hex & 0xFF) / 255, alpha: alpha)
}

/// The icon at `px`×`px`, drawn on a 1024-point canvas (top-left origin).
func draw(_ px: Int) -> CGImage {
  let ctx = CGContext(
    data: nil, width: px, height: px, bitsPerComponent: 8, bytesPerRow: 0, space: sRGB,
    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
  let s = CGFloat(px) / 1024
  ctx.scaleBy(x: s, y: -s)
  ctx.translateBy(x: 0, y: -1024)

  // Body: Apple's grid, 824 pt with a soft shadow.
  let body = CGRect(x: 100, y: 100, width: 824, height: 824)
  let shape = CGPath(roundedRect: body, cornerWidth: 185, cornerHeight: 185, transform: nil)
  ctx.saveGState()
  ctx.setShadow(offset: CGSize(width: 0, height: 10), blur: 28, color: color(0, 0.3))
  ctx.addPath(shape)
  ctx.setFillColor(color(0x5b8cff))
  ctx.fillPath()
  ctx.restoreGState()

  ctx.saveGState()
  ctx.addPath(shape)
  ctx.clip()
  let gradient = CGGradient(
    colorsSpace: sRGB, colors: [color(0x5b8cff), color(0xb05bff)] as CFArray,
    locations: [0, 1])!
  ctx.drawLinearGradient(
    gradient, start: CGPoint(x: body.minX, y: body.minY), end: CGPoint(x: body.maxX, y: body.maxY),
    options: [])
  let shine = CGGradient(
    colorsSpace: sRGB, colors: [color(0xffffff, 0.22), color(0xffffff, 0)] as CFArray,
    locations: [0, 1])!
  ctx.drawLinearGradient(
    shine, start: CGPoint(x: 512, y: body.minY), end: CGPoint(x: 512, y: body.midY), options: [])
  ctx.restoreGState()

  // Monitor: bezel, screen, the arc; neck and foot below.
  let bezel = CGRect(x: 212, y: 269, width: 600, height: 400)
  let screen = bezel.insetBy(dx: 22, dy: 22)
  ctx.saveGState()
  ctx.setShadow(offset: CGSize(width: 0, height: 12), blur: 30, color: color(0x1a0f40, 0.35))
  ctx.addPath(CGPath(roundedRect: bezel, cornerWidth: 54, cornerHeight: 54, transform: nil))
  ctx.setFillColor(color(0xffffff, 0.95))
  ctx.fillPath()
  ctx.addPath(
    CGPath(roundedRect: CGRect(x: 448, y: 669, width: 128, height: 40), cornerWidth: 6,
      cornerHeight: 6, transform: nil))
  ctx.addPath(
    CGPath(roundedRect: CGRect(x: 362, y: 705, width: 300, height: 44), cornerWidth: 22,
      cornerHeight: 22, transform: nil))
  ctx.setFillColor(color(0xffffff, 0.9))
  ctx.fillPath()
  ctx.restoreGState()
  ctx.addPath(CGPath(roundedRect: screen, cornerWidth: 34, cornerHeight: 34, transform: nil))
  ctx.setFillColor(color(0x10131c))
  ctx.fillPath()

  func at(_ x: CGFloat, _ y: CGFloat) -> CGPoint {
    CGPoint(x: screen.minX + x * screen.width, y: screen.minY + y * screen.height)
  }
  let arc = CGMutablePath()
  arc.move(to: at(0.196, 0.75))
  arc.addCurve(to: at(0.804, 0.75), control1: at(0.37, 0.18), control2: at(0.63, 0.18))
  ctx.saveGState()
  ctx.addPath(arc)
  ctx.setLineWidth(38)
  ctx.setLineCap(.round)
  ctx.replacePathWithStrokedPath()
  ctx.clip()
  let glow = CGGradient(
    colorsSpace: sRGB, colors: [color(0x7fb0ff), color(0xc59bff)] as CFArray, locations: [0, 1])!
  ctx.drawLinearGradient(
    glow, start: at(0.196, 0.5), end: at(0.804, 0.5),
    options: [.drawsBeforeStartLocation, .drawsAfterEndLocation])
  ctx.restoreGState()
  return ctx.makeImage()!
}

let iconset = FileManager.default.temporaryDirectory.appendingPathComponent("AppIcon.iconset")
try? FileManager.default.removeItem(at: iconset)
try FileManager.default.createDirectory(at: iconset, withIntermediateDirectories: true)
for size in [16, 32, 128, 256, 512] {
  for scale in [1, 2] {
    let name = scale == 1 ? "icon_\(size)x\(size).png" : "icon_\(size)x\(size)@2x.png"
    let rep = NSBitmapImageRep(cgImage: draw(size * scale))
    try rep.representation(using: .png, properties: [:])!.write(
      to: iconset.appendingPathComponent(name))
  }
}
let out = here.appendingPathComponent("AppIcon.icns")
let p = Process()
p.executableURL = URL(fileURLWithPath: "/usr/bin/iconutil")
p.arguments = ["-c", "icns", iconset.path, "-o", out.path]
try p.run()
p.waitUntilExit()
try? FileManager.default.removeItem(at: iconset)
print(p.terminationStatus == 0 ? "wrote \(out.path)" : "iconutil failed")
