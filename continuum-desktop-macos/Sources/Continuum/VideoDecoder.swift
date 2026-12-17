import CContinuum
import CoreMedia
import VideoToolbox

/// Hardware H.264/HEVC decode via VideoToolbox, synchronous and real-time:
/// each call returns once the frame is decoded (no reorder queue, since the
/// host never sends B-frames).
final class VideoDecoder {
  struct Output {
    let pixelBuffer: CVPixelBuffer
    let decodeMicros: UInt64
  }

  private var session: VTDecompressionSession?
  private var format: CMVideoFormatDescription?
  private var paramSets: [Data] = []

  deinit { invalidate() }

  /// Has a session (i.e. has seen parameter sets and can decode P-frames).
  var isConfigured: Bool { session != nil }

  func invalidate() {
    if let session {
      VTDecompressionSessionInvalidate(session)
    }
    session = nil
  }

  /// Returns nil when the frame couldn't be decoded; the caller should ask
  /// the host for a keyframe.
  func decode(_ frame: UnsafePointer<CnFrame>) -> Output? {
    let f = frame.pointee
    if f.param_set_count > 0 {
      let sets = (0..<f.param_set_count).map { i in
        Data(bytes: f.param_sets[i]!, count: f.param_set_sizes[i])
      }
      if sets != paramSets || session == nil {
        guard configure(codec: f.codec, sets: sets) else { return nil }
      }
    }
    guard let session, let format, f.len > 0 else { return nil }

    var block: CMBlockBuffer?
    guard
      CMBlockBufferCreateWithMemoryBlock(
        allocator: kCFAllocatorDefault, memoryBlock: nil, blockLength: f.len,
        blockAllocator: kCFAllocatorDefault, customBlockSource: nil, offsetToData: 0,
        dataLength: f.len, flags: kCMBlockBufferAssureMemoryNowFlag, blockBufferOut: &block)
        == noErr, let block,
      CMBlockBufferReplaceDataBytes(
        with: f.data, blockBuffer: block, offsetIntoDestination: 0, dataLength: f.len) == noErr
    else { return nil }

    var sample: CMSampleBuffer?
    var size = f.len
    guard
      CMSampleBufferCreateReady(
        allocator: kCFAllocatorDefault, dataBuffer: block, formatDescription: format,
        sampleCount: 1, sampleTimingEntryCount: 0, sampleTimingArray: nil,
        sampleSizeEntryCount: 1, sampleSizeArray: &size, sampleBufferOut: &sample) == noErr,
      let sample
    else { return nil }

    let start = cn_now_us()
    var result: CVPixelBuffer?
    var infoFlags = VTDecodeInfoFlags()
    let status = VTDecompressionSessionDecodeFrame(
      session, sampleBuffer: sample, flags: [._1xRealTimePlayback], infoFlagsOut: &infoFlags
    ) { status, _, imageBuffer, _, _ in
      if status == noErr { result = imageBuffer }
    }
    if status == kVTInvalidSessionErr {
      // Happens after sleep/GPU changes; rebuild on the next keyframe.
      invalidate()
      return nil
    }
    guard status == noErr, let result else { return nil }
    return Output(pixelBuffer: result, decodeMicros: cn_now_us() - start)
  }

  /// HEVC SPS with general_profile_idc 4 (Range Extensions: the host's
  /// 4:4:4 mode). NAL header (2 bytes), then vps id / sub-layers (1 byte),
  /// then profile_tier_level's first byte.
  static func isHEVCRangeExtensions(_ sets: [Data]) -> Bool {
    sets.contains { nal in
      let b = [UInt8](nal.prefix(4))
      return b.count == 4 && (b[0] >> 1) & 0x3F == 33 && b[3] & 0x1F == 4
    }
  }

  private func configure(codec: UInt8, sets: [Data]) -> Bool {
    invalidate()
    paramSets = sets
    format = nil

    var desc: CMVideoFormatDescription?
    let status: OSStatus = withPointers(sets) { ptrs, sizes in
      switch Int(codec) {
      case Int(CN_CODEC_HEVC):
        return CMVideoFormatDescriptionCreateFromHEVCParameterSets(
          allocator: kCFAllocatorDefault, parameterSetCount: sets.count,
          parameterSetPointers: ptrs, parameterSetSizes: sizes, nalUnitHeaderLength: 4,
          extensions: nil, formatDescriptionOut: &desc)
      case Int(CN_CODEC_H264):
        return CMVideoFormatDescriptionCreateFromH264ParameterSets(
          allocator: kCFAllocatorDefault, parameterSetCount: sets.count,
          parameterSetPointers: ptrs, parameterSetSizes: sizes, nalUnitHeaderLength: 4,
          formatDescriptionOut: &desc)
      default:
        return kCMFormatDescriptionError_InvalidParameter
      }
    }
    guard status == noErr, let desc else {
      NSLog("continuum: format description failed (\(status))")
      return false
    }

    let spec: [CFString: Any] = [
      kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: true
    ]
    // Output biplanar YUV in the stream's own range and chroma resolution:
    // no conversion pass inside VideoToolbox; the Metal shader does YUV→RGB.
    let fullRange =
      (CMFormatDescriptionGetExtension(desc, extensionKey: kCMFormatDescriptionExtension_FullRangeVideo)
        as? Bool) ?? false
    let yuv444 = codec == 2 && Self.isHEVCRangeExtensions(sets)
    let pixelFormat: OSType =
      switch (yuv444, fullRange) {
      case (true, true): kCVPixelFormatType_444YpCbCr8BiPlanarFullRange
      case (true, false): kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange
      case (false, true): kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
      case (false, false): kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
      }
    let attrs: [CFString: Any] = [
      kCVPixelBufferPixelFormatTypeKey: pixelFormat,
      kCVPixelBufferMetalCompatibilityKey: true,
      kCVPixelBufferIOSurfacePropertiesKey: [String: Any](),
    ]
    var newSession: VTDecompressionSession?
    let s = VTDecompressionSessionCreate(
      allocator: kCFAllocatorDefault, formatDescription: desc,
      decoderSpecification: spec as CFDictionary, imageBufferAttributes: attrs as CFDictionary,
      outputCallback: nil, decompressionSessionOut: &newSession)
    guard s == noErr, let newSession else {
      NSLog("continuum: VTDecompressionSessionCreate failed (\(s))")
      return false
    }
    VTSessionSetProperty(newSession, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
    let dims = CMVideoFormatDescriptionGetDimensions(desc)
    NSLog("continuum: decoder configured \(dims.width)x\(dims.height) codec \(codec)\(yuv444 ? " 4:4:4" : "")")
    format = desc
    session = newSession
    return true
  }
}

private func withPointers<R>(
  _ sets: [Data], _ body: ([UnsafePointer<UInt8>], [Int]) -> R
) -> R {
  // Copy into stable buffers for the duration of the call.
  let buffers = sets.map { d -> UnsafeMutablePointer<UInt8> in
    let p = UnsafeMutablePointer<UInt8>.allocate(capacity: max(d.count, 1))
    d.copyBytes(to: p, count: d.count)
    return p
  }
  defer { buffers.forEach { $0.deallocate() } }
  return body(buffers.map { UnsafePointer($0) }, sets.map(\.count))
}
