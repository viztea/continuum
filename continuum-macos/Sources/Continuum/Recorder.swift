import AVFoundation
import AppKit
import CoreImage
import CoreMedia
import CoreVideo
import QuartzCore

/// Records the stream to a movie: the decoded frames re-encoded with the
/// Mac's hardware HEVC encoder, and the host audio (as played) in AAC.
/// Frames are stamped with the time they were decoded here, so the movie
/// plays back as the stream was seen. Lossless tiles aren't in it (they're
/// drawn over the video, not part of the frames).
///
/// What can go into a recording besides the stream itself.
struct RecordingOptions {
  var cursor = true
  var clicks = false
  var keys = false
  var audio = true

  static var current: RecordingOptions {
    let d = UserDefaults.standard
    return RecordingOptions(
      cursor: d.object(forKey: "recordCursor") as? Bool ?? true,
      clicks: d.bool(forKey: "recordClicks"),
      keys: d.bool(forKey: "recordKeys"),
      audio: d.object(forKey: "recordAudio") as? Bool ?? true)
  }
}

/// Thread-safe: frames come from the decoder, audio from the audio engine.
final class Recorder: @unchecked Sendable {
  let url: URL
  private let queue = DispatchQueue(label: "continuum.recorder")
  private let writer: AVAssetWriter
  private let video: AVAssetWriterInput
  private let adaptor: AVAssetWriterInputPixelBufferAdaptor
  private let audio: AVAssetWriterInput?
  /// The stream's size; frames of another size stop the recording.
  private let size: CGSize
  /// Record only this part (stream pixels, top-left origin).
  private let crop: CGRect?
  private let options: RecordingOptions
  private let marks: RecordingMarks
  /// The output size (the crop's, or the stream's).
  private let outSize: CGSize
  private var clickRing: CIImage?
  private var keysImage: (String, CIImage)?
  private lazy var ci = CIContext(options: [.cacheIntermediates: false])
  private var started = false
  private var finished = false
  /// The first frame's time: audio before it is dropped.
  private var startTime = CMTime.invalid
  private var lastVideoTime = CMTime.invalid
  /// The picture changed size (another display): recording stopped there.
  private(set) var sizeChanged = false

  /// `width`×`height`: the stream's size; `crop`: only this part of it
  /// (stream pixels, top-left origin); `withAudio` adds an audio track.
  init(
    url: URL, width: Int, height: Int, crop: CGRect? = nil, options: RecordingOptions,
    marks: RecordingMarks
  ) throws {
    self.url = url
    self.options = options
    self.marks = marks
    size = CGSize(width: width, height: height)
    // Even sizes (4:2:0 video), inside the picture.
    self.crop = crop.map { r in
      let r = r.integral.intersection(CGRect(x: 0, y: 0, width: width, height: height))
      return CGRect(
        x: r.minX, y: r.minY, width: max(2, (r.width / 2).rounded(.down) * 2),
        height: max(2, (r.height / 2).rounded(.down) * 2))
    }
    let width = self.crop.map { Int($0.width) } ?? width
    let height = self.crop.map { Int($0.height) } ?? height
    outSize = CGSize(width: width, height: height)
    let drawn = crop != nil || options.cursor || options.clicks || options.keys
    writer = try AVAssetWriter(outputURL: url, fileType: .mov)
    // About 0.1 bit per pixel per frame at 60 fps: clean desktop video.
    let bitrate = max(Int(Double(width * height) * 60 * 0.1), 8_000_000)
    video = AVAssetWriterInput(
      mediaType: .video,
      outputSettings: [
        AVVideoCodecKey: AVVideoCodecType.hevc,
        AVVideoWidthKey: width,
        AVVideoHeightKey: height,
        AVVideoCompressionPropertiesKey: [
          AVVideoAverageBitRateKey: bitrate,
          AVVideoExpectedSourceFrameRateKey: 60,
          AVVideoAllowFrameReorderingKey: false,
        ],
      ])
    video.expectsMediaDataInRealTime = true
    adaptor = AVAssetWriterInputPixelBufferAdaptor(
      assetWriterInput: video,
      sourcePixelBufferAttributes: !drawn
        ? nil
        : [
          kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
          kCVPixelBufferWidthKey as String: width,
          kCVPixelBufferHeightKey as String: height,
          kCVPixelBufferIOSurfacePropertiesKey as String: [:],
        ])
    writer.add(video)
    if options.audio {
      let a = AVAssetWriterInput(
        mediaType: .audio,
        outputSettings: [
          AVFormatIDKey: kAudioFormatMPEG4AAC,
          AVSampleRateKey: 48_000,
          AVNumberOfChannelsKey: 2,
          AVEncoderBitRateKey: 192_000,
        ])
      a.expectsMediaDataInRealTime = true
      writer.add(a)
      audio = a
    } else {
      audio = nil
    }
    guard writer.startWriting() else {
      throw writer.error ?? CocoaError(.fileWriteUnknown)
    }
  }

  /// A decoded frame, as it's handed to the screen.
  func append(_ pixelBuffer: CVPixelBuffer) {
    let time = CMTime(seconds: CACurrentMediaTime(), preferredTimescale: 1_000_000)
    queue.async { [self] in
      guard !finished, !sizeChanged else { return }
      if CVPixelBufferGetWidth(pixelBuffer) != Int(size.width)
        || CVPixelBufferGetHeight(pixelBuffer) != Int(size.height)
      {
        sizeChanged = true
        return
      }
      if !started {
        writer.startSession(atSourceTime: time)
        startTime = time
        started = true
      }
      guard lastVideoTime.isValid == false || time > lastVideoTime,
        video.isReadyForMoreMediaData
      else { return }
      guard let frame = compose(pixelBuffer) else { return }
      if adaptor.append(frame, withPresentationTime: time) {
        lastVideoTime = time
      }
    }
  }

  /// The frame as recorded: cropped, with the cursor, clicks and keys drawn
  /// in as chosen (`pixelBuffer` itself when there's nothing to do).
  private func compose(_ pixelBuffer: CVPixelBuffer) -> CVPixelBuffer? {
    let drawn = crop != nil || options.cursor || options.clicks || options.keys
    guard drawn else { return pixelBuffer }
    guard let pool = adaptor.pixelBufferPool else { return nil }
    var out: CVPixelBuffer?
    guard CVPixelBufferPoolCreatePixelBuffer(nil, pool, &out) == kCVReturnSuccess, let out
    else { return nil }
    let now = CACurrentMediaTime()
    let m = marks.snapshot(now: now)
    let w = size.width
    let h = size.height
    // Core Image's origin is bottom-left; marks are top-left, normalized.
    var image = CIImage(cvPixelBuffer: pixelBuffer)
    if options.clicks {
      let ring = clickRingImage()
      let d = max(h / 14, 32)
      for (age, p) in m.clicks where age < 0.5 {
        let t = age / 0.5
        let scale = d * (0.4 + 0.6 * t) / ring.extent.width
        let c = CGPoint(x: p.x * w, y: h - p.y * h)
        let r = ring
          .transformed(by: CGAffineTransform(scaleX: scale, y: scale))
          .transformed(
            by: CGAffineTransform(
              translationX: c.x - ring.extent.width * scale / 2,
              y: c.y - ring.extent.height * scale / 2))
          .applyingFilter(
            "CIColorMatrix", parameters: ["inputAVector": CIVector(x: 0, y: 0, z: 0, w: 1 - t)])
        image = r.composited(over: image)
      }
    }
    if options.cursor, let (cursor, hot, p) = m.cursor {
      let x = p.x * w - hot.x
      let y = h - (p.y * h - hot.y) - CGFloat(cursor.height)
      image = CIImage(cgImage: cursor).transformed(by: CGAffineTransform(translationX: x, y: y))
        .composited(over: image)
    }
    if let crop {
      let y = h - crop.maxY
      image = image.cropped(to: CGRect(x: crop.minX, y: y, width: crop.width, height: crop.height))
        .transformed(by: CGAffineTransform(translationX: -crop.minX, y: -y))
    } else {
      image = image.cropped(to: CGRect(origin: .zero, size: size))
    }
    if options.keys, let (text, age) = m.keys, age < 2 {
      let pill = keysPill(text)
      let alpha = age < 1.5 ? 1 : 1 - (age - 1.5) / 0.5
      let x = (outSize.width - pill.extent.width) / 2
      let y = outSize.height * 0.07
      image = pill.transformed(by: CGAffineTransform(translationX: x, y: y))
        .applyingFilter(
          "CIColorMatrix", parameters: ["inputAVector": CIVector(x: 0, y: 0, z: 0, w: alpha)])
        .composited(over: image)
        .cropped(to: CGRect(origin: .zero, size: outSize))
    }
    ci.render(image, to: out)
    return out
  }

  /// A click: a white ring with a dark edge (shows on light and dark).
  private func clickRingImage() -> CIImage {
    if let clickRing { return clickRing }
    let d = 128
    let ctx = CGContext(
      data: nil, width: d, height: d, bitsPerComponent: 8, bytesPerRow: 0,
      space: CGColorSpace(name: CGColorSpace.sRGB)!,
      bitmapInfo: CGImageAlphaInfo.premultipliedFirst.rawValue
        | CGBitmapInfo.byteOrder32Little.rawValue)!
    let r = CGRect(x: 10, y: 10, width: d - 20, height: d - 20)
    ctx.setFillColor(NSColor.white.withAlphaComponent(0.25).cgColor)
    ctx.fillEllipse(in: r)
    ctx.setStrokeColor(NSColor.black.withAlphaComponent(0.5).cgColor)
    ctx.setLineWidth(14)
    ctx.strokeEllipse(in: r)
    ctx.setStrokeColor(NSColor.white.cgColor)
    ctx.setLineWidth(9)
    ctx.strokeEllipse(in: r)
    let image = CIImage(cgImage: ctx.makeImage()!)
    clickRing = image
    return image
  }

  /// Keys pressed, white on a dark rounded pill, sized to the output.
  private func keysPill(_ text: String) -> CIImage {
    if let (t, image) = keysImage, t == text { return image }
    let font = NSFont.systemFont(ofSize: max(outSize.height / 26, 14), weight: .semibold)
    let line = NSAttributedString(
      string: text, attributes: [.font: font, .foregroundColor: NSColor.white])
    let ts = line.size()
    let pad = font.pointSize * 0.6
    let size = CGSize(
      width: min(ceil(ts.width + pad * 2), outSize.width - 8), height: ceil(ts.height + pad))
    let ctx = CGContext(
      data: nil, width: Int(size.width), height: Int(size.height), bitsPerComponent: 8,
      bytesPerRow: 0, space: CGColorSpace(name: CGColorSpace.sRGB)!,
      bitmapInfo: CGImageAlphaInfo.premultipliedFirst.rawValue
        | CGBitmapInfo.byteOrder32Little.rawValue)!
    let gc = NSGraphicsContext(cgContext: ctx, flipped: false)
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = gc
    NSColor.black.withAlphaComponent(0.72).setFill()
    NSBezierPath(
      roundedRect: CGRect(origin: .zero, size: size), xRadius: size.height / 2.6,
      yRadius: size.height / 2.6
    ).fill()
    line.draw(
      with: CGRect(
        x: (size.width - ts.width) / 2, y: (size.height - ts.height) / 2, width: ts.width,
        height: ts.height),
      options: [.usesLineFragmentOrigin, .truncatesLastVisibleLine])
    NSGraphicsContext.restoreGraphicsState()
    let image = CIImage(cgImage: ctx.makeImage()!)
    keysImage = (text, image)
    return image
  }

  /// Host audio as it's played: 48 kHz stereo float. `hostTime` is when
  /// it plays (mach host time, the clock video is stamped with).
  func append(_ buffer: AVAudioPCMBuffer, hostTime: UInt64) {
    guard let audio, let sample = Self.sampleBuffer(buffer, hostTime: hostTime) else { return }
    queue.async { [self] in
      guard started, !finished, CMSampleBufferGetPresentationTimeStamp(sample) >= startTime,
        audio.isReadyForMoreMediaData
      else { return }
      audio.append(sample)
    }
  }

  /// Finish the file; `done` gets whether it was written (on the main queue).
  func finish(_ done: @escaping @Sendable (Bool) -> Void) {
    queue.async { [self] in
      guard !finished else { return }
      finished = true
      guard started else {
        writer.cancelWriting()
        try? FileManager.default.removeItem(at: url)
        DispatchQueue.main.async { done(false) }
        return
      }
      video.markAsFinished()
      audio?.markAsFinished()
      writer.finishWriting { [writer] in
        let ok = writer.status == .completed
        DispatchQueue.main.async { done(ok) }
      }
    }
  }

  private static func sampleBuffer(_ buffer: AVAudioPCMBuffer, hostTime: UInt64)
    -> CMSampleBuffer?
  {
    let frames = CMItemCount(buffer.frameLength)
    guard frames > 0 else { return nil }
    var format: CMAudioFormatDescription?
    guard
      CMAudioFormatDescriptionCreate(
        allocator: kCFAllocatorDefault, asbd: buffer.format.streamDescription, layoutSize: 0,
        layout: nil, magicCookieSize: 0, magicCookie: nil, extensions: nil,
        formatDescriptionOut: &format) == noErr, let format
    else { return nil }
    let rate = buffer.format.sampleRate
    var timing = CMSampleTimingInfo(
      duration: CMTime(value: 1, timescale: CMTimeScale(rate)),
      presentationTimeStamp: CMTime(
        seconds: AVAudioTime.seconds(forHostTime: hostTime), preferredTimescale: 1_000_000),
      decodeTimeStamp: .invalid)
    var sample: CMSampleBuffer?
    guard
      CMSampleBufferCreate(
        allocator: kCFAllocatorDefault, dataBuffer: nil, dataReady: false,
        makeDataReadyCallback: nil, refcon: nil, formatDescription: format,
        sampleCount: frames, sampleTimingEntryCount: 1, sampleTimingArray: &timing,
        sampleSizeEntryCount: 0, sampleSizeArray: nil, sampleBufferOut: &sample) == noErr,
      let sample,
      CMSampleBufferSetDataBufferFromAudioBufferList(
        sample, blockBufferAllocator: kCFAllocatorDefault,
        blockBufferMemoryAllocator: kCFAllocatorDefault, flags: 0,
        bufferList: buffer.audioBufferList) == noErr
    else { return nil }
    return sample
  }
}

/// What's drawn over a recording besides the stream: the host cursor (its
/// shape and where it is), clicks, keys pressed. Kept up to date while
/// streaming, read for every recorded frame.
final class RecordingMarks: @unchecked Sendable {
  private let lock = NSLock()
  private var cursorImage: CGImage?
  private var hotspot = CGPoint.zero
  private var visible = false
  /// Normalized to the streamed display, top-left origin.
  private var position = CGPoint.zero
  private var clicks: [(Double, CGPoint)] = []
  /// Keys pressed: each entry a combination, or a run of typing.
  private var keys: [(time: Double, text: String, typing: Bool)] = []

  struct Snapshot {
    var cursor: (CGImage, CGPoint, CGPoint)?
    /// (seconds ago, where)
    var clicks: [(Double, CGPoint)]
    /// What to show and how long since the last key.
    var keys: (String, Double)?
  }

  func setCursor(_ image: CGImage, hotspot: CGPoint) {
    lock.lock()
    cursorImage = image
    self.hotspot = hotspot
    lock.unlock()
  }

  func setCursor(visible: Bool, x: Float, y: Float) {
    lock.lock()
    self.visible = visible
    if visible { position = CGPoint(x: CGFloat(x), y: CGFloat(y)) }
    lock.unlock()
  }

  /// A click, where the host cursor is.
  func click() {
    let now = CACurrentMediaTime()
    lock.lock()
    clicks.removeAll { now - $0.0 > 1 }
    clicks.append((now, position))
    lock.unlock()
  }

  /// A key pressed: `typing` runs join up (within a second of each other).
  func key(_ text: String, typing: Bool) {
    let now = CACurrentMediaTime()
    lock.lock()
    keys.removeAll { now - $0.time > 2 }
    if typing, let last = keys.last, last.typing, now - last.time < 1 {
      keys[keys.count - 1] = (now, String((last.text + text).suffix(32)), true)
    } else {
      keys.append((now, text, typing))
      if keys.count > 3 { keys.removeFirst(keys.count - 3) }
    }
    lock.unlock()
  }

  func snapshot(now: Double) -> Snapshot {
    lock.lock()
    defer { lock.unlock() }
    let recent = keys.filter { now - $0.time < 2 }
    return Snapshot(
      cursor: visible ? cursorImage.map { ($0, hotspot, position) } : nil,
      clicks: clicks.map { (now - $0.0, $0.1) },
      keys: recent.last.map { last in (recent.map(\.text).joined(separator: "  "), now - last.time) })
  }

  /// How a key press shows: modifiers and the key (⌃⌥⇧⌘ order), or the
  /// character typed. nil for keys that don't show (modifiers alone).
  static func label(_ event: NSEvent) -> (String, typing: Bool)? {
    let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
    let special: [UInt16: String] = [
      0x24: "↩", 0x4C: "⌤", 0x30: "⇥", 0x31: "␣", 0x33: "⌫", 0x75: "⌦", 0x35: "⎋",
      0x7B: "←", 0x7C: "→", 0x7D: "↓", 0x7E: "↑", 0x73: "↖", 0x77: "↘", 0x74: "⇞", 0x79: "⇟",
      0x7A: "F1", 0x78: "F2", 0x63: "F3", 0x76: "F4", 0x60: "F5", 0x61: "F6", 0x62: "F7",
      0x64: "F8", 0x65: "F9", 0x6D: "F10", 0x67: "F11", 0x6F: "F12",
    ]
    let chord = !flags.intersection([.control, .option, .command]).isEmpty
    if !chord, event.keyCode != 0x31, special[event.keyCode] == nil,
      let c = event.characters, !c.isEmpty, c.unicodeScalars.allSatisfy({ $0.value >= 0x20 })
    {
      return (c, true)
    }
    var mods = ""
    if flags.contains(.control) { mods += "⌃" }
    if flags.contains(.option) { mods += "⌥" }
    if flags.contains(.shift) { mods += "⇧" }
    if flags.contains(.command) { mods += "⌘" }
    let key =
      special[event.keyCode]
      ?? event.charactersIgnoringModifiers?.uppercased().trimmingCharacters(in: .controlCharacters)
      ?? ""
    guard !key.isEmpty else { return nil }
    return (mods + key, false)
  }
}
