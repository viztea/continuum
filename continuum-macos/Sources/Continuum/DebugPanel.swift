import AppKit
import CContinuum
import SwiftUI

/// View → Show Debug Panel: overlays that show what the host encodes and
/// where lossless tiles are, drawn over the stream while this is open.
final class DebugPanel: NSPanel, NSWindowDelegate {
  var onClose: () -> Void = {}

  init(model: AppModel) {
    super.init(
      contentRect: NSRect(x: 0, y: 0, width: 320, height: 560),
      styleMask: [.titled, .closable, .resizable, .utilityWindow, .nonactivatingPanel],
      backing: .buffered, defer: true)
    title = "Debug"
    isFloatingPanel = true
    hidesOnDeactivate = true
    becomesKeyOnlyIfNeeded = true
    isReleasedWhenClosed = false
    contentMinSize = NSSize(width: 280, height: 320)
    let host = NSHostingController(rootView: DebugView().environmentObject(model))
    host.sizingOptions = []
    contentViewController = host
    setContentSize(NSSize(width: 320, height: 560))
    setFrameAutosaveName("ContinuumDebug")
    delegate = self
  }

  func windowWillClose(_ notification: Notification) { onClose() }
}

private struct DebugView: View {
  @EnvironmentObject var model: AppModel
  @AppStorage("debug.tileEdges") private var tileEdges = true
  @AppStorage("debug.tileArrivals") private var tileArrivals = true
  @AppStorage("debug.refine") private var refine = true
  @AppStorage("debug.changed") private var changed = false
  @AppStorage("debug.frames") private var frames = true
  @AppStorage("debug.fade") private var fade = 0.6
  @AppStorage("losslessTiles") private var lossless = true
  @State private var stats = AppModel.DebugStats()

  private let tick = Timer.publish(every: 0.5, on: .main, in: .common).autoconnect()

  var body: some View {
    Form {
      Section("Lossless tiles") {
        Toggle(isOn: $tileEdges) { Legend(color: .green, "Outline tiles in use", line: true) }
        Toggle(isOn: $tileArrivals) { Legend(color: .green, "Flash tiles as they arrive") }
        if lossless {
          LabeledContent("In use", value: "\(stats.tilesHeld) of \(stats.tilesTotal)")
          LabeledContent("Received", value: "\(stats.tilesReceived)")
          Button("Sharpen Whole Screen") { model.client?.sharpenAll() }
        } else {
          Text("Lossless tiles are off in Settings → Display.")
            .font(.callout)
            .foregroundStyle(.secondary)
        }
      }
      if lossless {
        Section {
          LabeledContent("All: frame lost", value: "\(stats.drops.all_lost)")
          LabeledContent("All: host asked", value: "\(stats.drops.all_host)")
          LabeledContent("All: new stream", value: "\(stats.drops.all_stream)")
          LabeledContent("Single tiles", value: "\(stats.drops.tiles)")
          LabeledContent("Moved (scrolling), kept", value: "\(stats.drops.moved)")
        } header: {
          Text("Tiles dropped")
        } footer: {
          Text(
            "After a lost frame, the host lists the tiles the lost frames changed; an "
              + "older host doesn't, so all are dropped. Keyframes drop them all. Tiles of "
              + "scrolled content move with it instead of being dropped."
          )
          .font(.footnote)
          .foregroundStyle(.secondary)
        }
      }
      Section {
        Toggle(isOn: $refine) { Legend(color: Color(red: 1, green: 0.25, blue: 0.85), "Sharpened regions") }
        Toggle(isOn: $changed) { Legend(color: Color(red: 0.25, green: 0.55, blue: 1), "Changed regions") }
        Toggle(isOn: $frames) { Legend(color: .red, "Keyframes and refresh waves") }
        LabeledContent("Sharpening passes", value: "\(stats.count(.refine))")
        LabeledContent("Last sharpened", value: stats.lastRefine)
        LabeledContent("Keyframes", value: "\(stats.count(.keyframe))")
        LabeledContent("Refresh frames", value: "\(stats.count(.refresh))")
        Button("Request Keyframe") { model.client?.requestKeyframe() }
      } header: {
        Text("Encoding")
      } footer: {
        Text(
          "Sharpened regions are re-encoded at higher quality once they stop changing. "
            + "Cells are 16 px; refresh waves cover the whole picture."
        )
        .font(.footnote)
        .foregroundStyle(.secondary)
      }
      Section("Flashes") {
        LabeledContent("Length") {
          HStack {
            Slider(value: $fade, in: 0.2...3)
            Text(String(format: "%.1f s", fade))
              .monospacedDigit()
              .frame(width: 40, alignment: .trailing)
          }
        }
      }
    }
    .formStyle(.grouped)
    .onChange(of: DebugOptions.current) { model.applyDebug() }
    .onAppear { stats = model.debugStats() }
    .onReceive(tick) { _ in stats = model.debugStats() }
  }
}

/// A toggle's label with the colour it flashes in.
private struct Legend: View {
  let color: Color
  let title: String
  let line: Bool

  init(color: Color, _ title: String, line: Bool = false) {
    self.color = color
    self.title = title
    self.line = line
  }

  var body: some View {
    HStack(spacing: 8) {
      Group {
        if line {
          RoundedRectangle(cornerRadius: 2).strokeBorder(color, lineWidth: 2)
        } else {
          RoundedRectangle(cornerRadius: 2).fill(color.opacity(0.7))
        }
      }
      .frame(width: 12, height: 12)
      Text(title)
    }
  }
}

extension AppModel {
  /// What the Debug panel shows: tiles and the host's region reports.
  struct DebugStats {
    var tilesHeld = 0
    var tilesTotal = 0
    var tilesReceived = 0
    var counts: [DebugOverlay.Kind: Int] = [:]
    var refineCells = 0
    var totalCells = 0
    var drops = CnTileDrops()

    func count(_ kind: DebugOverlay.Kind) -> Int { counts[kind] ?? 0 }

    var lastRefine: String {
      guard totalCells > 0, count(.refine) > 0 else { return "–" }
      let share = Double(refineCells) / Double(totalCells) * 100
      return String(format: "%d cells (%.1f%%)", refineCells, share)
    }
  }

  func debugStats() -> DebugStats {
    guard let renderer = streamWindow?.streamView?.renderer else { return DebugStats() }
    let tiles = renderer.tileProgress(in: nil)
    let regions = renderer.debug.stats()
    return DebugStats(
      tilesHeld: tiles.held, tilesTotal: tiles.total, tilesReceived: tiles.received,
      counts: regions.counts, refineCells: regions.refineCells, totalCells: regions.totalCells,
      drops: client?.tileDrops() ?? CnTileDrops())
  }
}
