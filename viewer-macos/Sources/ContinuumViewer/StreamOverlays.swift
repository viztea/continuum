import AppKit
import SwiftUI

/// Floating control bar, revealed at the top edge (or ⌃⌥⌘M).
struct StreamHUD: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
    VStack {
      if model.hudVisible && model.phase == .streaming {
        bar
          .transition(.move(edge: .top).combined(with: .opacity))
      }
    }
    .animation(.spring(response: 0.28, dampingFraction: 0.86), value: model.hudVisible)
    .preferredColorScheme(.dark)
  }

  private var bar: some View {
    HStack(spacing: 6) {
      WindowDragHandle()
        .frame(width: 22, height: 28)
        .overlay(Image(systemName: "line.3.horizontal").foregroundStyle(.secondary).allowsHitTesting(false))
        .help("Drag to move the window")

      VStack(alignment: .leading, spacing: 0) {
        Text(model.hostName).font(.callout.weight(.semibold)).lineLimit(1)
        if let d = model.activeDisplayInfo {
          Text(
            model.targetMbps > 0
              ? "\(d.name) · \(d.sizeLabel) · \(String(format: "%.1f", model.targetMbps)) Mbps"
              : "\(d.name) · \(d.sizeLabel)"
          )
          .font(.caption2).foregroundStyle(.secondary).lineLimit(1)
          .help("Display, size, and the host's adaptive video bitrate")
        }
      }
      .padding(.trailing, 6)

      Divider().frame(height: 22)

      if model.displays.count > 1 {
        HUDButton(systemImage: "display.2", help: "Displays (⌃⌥⌘1–9)", active: model.displayPickerOpen) {
          model.displayPickerOpen.toggle()
        }
        .popover(isPresented: $model.displayPickerOpen, arrowEdge: .bottom) {
          DisplayPicker().environmentObject(model)
        }
      }
      HUDButton(systemImage: "chart.bar.xaxis", help: "Stats (⌃⌥⌘S)", active: model.showStats) {
        model.showStats.toggle()
      }
      HUDButton(
        systemImage: model.pointerLocked ? "cursorarrow.square" : "cursorarrow",
        help: "Pointer lock / relative mouse (⌃⌥⌘L)", active: model.pointerLocked
      ) {
        model.togglePointerLock()
      }
      HUDButton(
        systemImage: model.audioMuted ? "speaker.slash" : "speaker.wave.2",
        help: model.audioMuted ? "Unmute host audio (⌃⌥⌘A)" : "Mute host audio (⌃⌥⌘A)",
        active: model.audioMuted
      ) {
        model.toggleAudio()
      }
      HUDButton(
        systemImage: model.clipboardSync ? "doc.on.clipboard" : "clipboard",
        help: model.clipboardSync
          ? "Clipboard sync on: turn off (⌃⌥⌘C)" : "Clipboard sync off: turn on (⌃⌥⌘C)",
        active: model.clipboardSync
      ) {
        model.toggleClipboardSync()
      }
      HUDButton(systemImage: "1.magnifyingglass", help: "Reset the host's desktop zoom (⌃⌥⌘0)") {
        model.resetHostZoom()
      }
      HUDButton(systemImage: "arrow.up.left.and.arrow.down.right", help: "Full screen (⌃⌥⌘F)") {
        model.toggleFullScreen()
      }
      Divider().frame(height: 22)
      HUDButton(systemImage: "xmark", help: "Disconnect (⌃⌥⌘D)", tint: .red) {
        model.disconnect()
      }
    }
    .padding(.horizontal, 10)
    .padding(.vertical, 6)
    .background(.ultraThinMaterial, in: Capsule())
    .overlay(Capsule().strokeBorder(Color.white.opacity(0.12)))
    .shadow(color: .black.opacity(0.35), radius: 12, y: 4)
    .padding(.top, 10)
    .padding(.horizontal, 10)
    .onHover { inside in
      if inside { model.revealHUD() }
    }
  }
}

private struct HUDButton: View {
  let systemImage: String
  let help: String
  var active = false
  var tint: Color = .primary
  let action: () -> Void
  @State private var hovering = false

  var body: some View {
    Button(action: action) {
      Image(systemName: systemImage)
        .font(.system(size: 13, weight: .medium))
        .foregroundStyle(active ? Color.accentColor : tint)
        .frame(width: 30, height: 28)
        .background(
          RoundedRectangle(cornerRadius: 7)
            .fill(Color.white.opacity(hovering || active ? 0.12 : 0)))
        .contentShape(Rectangle())
    }
    .buttonStyle(.plain)
    .help(help)
    .onHover { hovering = $0 }
  }
}

/// Lets the borderless-looking window be dragged from the HUD.
struct WindowDragHandle: NSViewRepresentable {
  final class HandleView: NSView {
    override var mouseDownCanMoveWindow: Bool { true }
    override func mouseDown(with event: NSEvent) { window?.performDrag(with: event) }
    override func resetCursorRects() { addCursorRect(bounds, cursor: .openHand) }
  }

  func makeNSView(context: Context) -> HandleView { HandleView() }
  func updateNSView(_ nsView: HandleView, context: Context) {}
}

/// Pick which host display to stream: monitors drawn in their real layout.
struct DisplayPicker: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
    VStack(alignment: .leading, spacing: 12) {
      Text("Displays").font(.headline)
      DisplayLayout(displays: model.displays, active: model.activeDisplay) { model.selectDisplay($0) }
        .frame(width: 300, height: 160)
      if model.displays.contains(where: \.isVirtual) {
        Text("“Fit to window” is a virtual display on the host that matches this window, and keeps working while the host's monitors are off.")
          .font(.caption)
          .foregroundStyle(.secondary)
          .fixedSize(horizontal: false, vertical: true)
      }
      VStack(spacing: 2) {
        ForEach(Array(model.displays.enumerated()), id: \.element.id) { index, d in
          Button {
            model.selectDisplay(d.id)
          } label: {
            HStack {
              Text("\(index + 1)")
                .font(.caption.monospacedDigit().weight(.bold))
                .frame(width: 18, height: 18)
                .background(Circle().fill(d.id == model.activeDisplay ? Color.accentColor : Color.white.opacity(0.12)))
              if d.isVirtual {
                Image(systemName: "macwindow").foregroundStyle(.secondary)
              }
              Text(d.name).lineLimit(1)
              Spacer()
              Text(d.sizeLabel).font(.caption.monospaced()).foregroundStyle(.secondary)
              if d.id == model.activeDisplay {
                Image(systemName: "checkmark").foregroundStyle(Color.accentColor)
              }
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 5)
            .contentShape(Rectangle())
          }
          .buttonStyle(.plain)
        }
      }
      Text("Switch with ⌃⌥⌘1–\(min(model.displays.count, 9))")
        .font(.caption)
        .foregroundStyle(.secondary)
    }
    .padding(16)
    .frame(width: 332)
    .preferredColorScheme(.dark)
  }
}

struct DisplayLayout: View {
  let displays: [RemoteDisplay]
  let active: UInt32
  let select: (UInt32) -> Void

  var body: some View {
    // Physical monitors only (the virtual one has no place in their layout),
    // numbered as in the full list (= the hotkeys).
    let monitors = displays.enumerated().filter { !$0.element.isVirtual }
    let displays = monitors.map(\.element)
    GeometryReader { geo in
      let minX = displays.map { CGFloat($0.x) }.min() ?? 0
      let minY = displays.map { CGFloat($0.y) }.min() ?? 0
      let maxX = displays.map { CGFloat($0.x) + CGFloat($0.width) }.max() ?? 1
      let maxY = displays.map { CGFloat($0.y) + CGFloat($0.height) }.max() ?? 1
      let bw = max(maxX - minX, 1)
      let bh = max(maxY - minY, 1)
      let scale = min(geo.size.width / bw, geo.size.height / bh) * 0.94
      let ox = (geo.size.width - bw * scale) / 2
      let oy = (geo.size.height - bh * scale) / 2

      ZStack(alignment: .topLeading) {
        ForEach(monitors, id: \.element.id) { index, d in
          let isActive = d.id == active
          let rect = CGRect(
            x: ox + (CGFloat(d.x) - minX) * scale + 2,
            y: oy + (CGFloat(d.y) - minY) * scale + 2,
            width: CGFloat(d.width) * scale - 4,
            height: CGFloat(d.height) * scale - 4)
          RoundedRectangle(cornerRadius: 6)
            .fill(isActive ? Color.accentColor.opacity(0.85) : Color.white.opacity(0.10))
            .overlay(
              RoundedRectangle(cornerRadius: 6)
                .strokeBorder(isActive ? Color.accentColor : Color.white.opacity(0.25), lineWidth: 1.5)
            )
            .overlay(
              VStack(spacing: 2) {
                Text("\(index + 1)").font(.title3.weight(.bold))
                Text(d.sizeLabel).font(.caption2.monospaced()).opacity(0.8)
              }
              .foregroundStyle(isActive ? Color.white : Color.primary)
            )
            .frame(width: max(rect.width, 8), height: max(rect.height, 8))
            .offset(x: rect.minX, y: rect.minY)
            .contentShape(RoundedRectangle(cornerRadius: 6))
            .onTapGesture { select(d.id) }
            .help("\(d.name) · \(d.sizeLabel)")
        }
      }
    }
  }
}

/// Live stats, top-left (⌃⌥⌘S). Never takes input.
struct StatsPanel: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
    VStack {
      if model.showStats && model.phase == .streaming {
        Text(model.stats.isEmpty ? "…" : model.stats)
          .font(.system(size: 11, weight: .medium, design: .monospaced))
          .foregroundStyle(.white)
          .padding(.horizontal, 10)
          .padding(.vertical, 7)
          .background(.black.opacity(0.55), in: RoundedRectangle(cornerRadius: 8))
          // Clear the traffic lights, which show while the HUD is up.
          .padding(.top, model.hudVisible ? 26 : 0)
          .animation(.easeOut(duration: 0.2), value: model.hudVisible)
      }
    }
  }
}

/// Connecting card (interactive: has Cancel).
struct StreamStatus: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
    VStack {
      if model.phase == .connecting {
        VStack(spacing: 14) {
          ProgressView().controlSize(.large)
          Text("Connecting to \(model.hostName)…").font(.headline)
          Button("Cancel") { model.disconnect() }
            .keyboardShortcut(.cancelAction)
        }
        .padding(28)
        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 16))
      }
    }
    .preferredColorScheme(.dark)
  }
}

/// One-time hint after connecting. Never takes input.
struct StreamHint: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
    VStack {
      if model.showHint && !model.hudVisible {
        Label("Move the pointer to the top edge for controls  ·  ⌃⌥⌘M", systemImage: "chevron.compact.up")
          .font(.callout)
          .padding(.horizontal, 14)
          .padding(.vertical, 8)
          .background(.ultraThinMaterial, in: Capsule())
          .transition(.opacity)
      }
    }
    .animation(.easeInOut(duration: 0.3), value: model.showHint)
    .preferredColorScheme(.dark)
  }
}
