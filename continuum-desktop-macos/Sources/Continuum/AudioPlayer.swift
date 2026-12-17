import AVFoundation
import CContinuum

/// Plays host audio: an AVAudioSourceNode whose render callback pulls
/// decoded 48 kHz stereo straight from the Rust jitter buffer (which does
/// reordering, loss concealment and latency control). The engine resamples
/// to the output device.
final class AudioPlayer {
  private let engine = AVAudioEngine()
  private var source: AVAudioSourceNode?

  /// `client` must outlive the player: call `stop()` before freeing it.
  init(client: OpaquePointer) {
    guard
      let format = AVAudioFormat(
        commonFormat: .pcmFormatFloat32, sampleRate: 48_000, channels: 2, interleaved: false)
    else { return }
    let node = AVAudioSourceNode(format: format) { _, _, frameCount, audioBufferList in
      let buffers = UnsafeMutableAudioBufferListPointer(audioBufferList)
      let frames = Int(frameCount)
      guard buffers.count >= 2,
        let left = buffers[0].mData?.assumingMemoryBound(to: Float.self),
        let right = buffers[1].mData?.assumingMemoryBound(to: Float.self)
      else {
        for b in buffers { if let p = b.mData { memset(p, 0, Int(b.mDataByteSize)) } }
        return noErr
      }
      cn_audio_read(client, left, right, frames)
      return noErr
    }
    engine.attach(node)
    engine.connect(node, to: engine.mainMixerNode, format: format)
    // Small IO buffer: the jitter buffer already holds what's needed.
    engine.outputNode.auAudioUnit.maximumFramesToRender = 512
    source = node
  }

  func start() {
    guard source != nil, !engine.isRunning else { return }
    engine.prepare()
    do {
      try engine.start()
    } catch {
      NSLog("continuum: audio output failed: \(error)")
    }
  }

  func stop() {
    if engine.isRunning { engine.stop() }
  }

  /// Hand every played buffer (and when it plays, mach host time) to
  /// `handler`, e.g. a recording; nil stops.
  func tap(_ handler: ((AVAudioPCMBuffer, UInt64) -> Void)?) {
    guard let source else { return }
    source.removeTap(onBus: 0)
    guard let handler else { return }
    source.installTap(onBus: 0, bufferSize: 1024, format: nil) { buffer, when in
      handler(buffer, when.hostTime)
    }
  }
}
