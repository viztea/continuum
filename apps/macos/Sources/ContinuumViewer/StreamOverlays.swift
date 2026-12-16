import AppKit
import SwiftUI

/// Floating control bar in full screen, revealed at the top edge (or
/// ⌃⌥⌘M). A window has the same controls in its toolbar.
struct StreamHUD: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
    VStack {
      if model.hudVisible && model.fullScreen && model.phase == .streaming {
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

      StreamTitle()
        .padding(.trailing, 6)

      Divider().frame(height: 22)

      StreamControls(pickerOpen: $model.displayPickerOpen)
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

/// Host name over display, size and the adaptive bitrate.
struct StreamTitle: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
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
  }
}

/// The stream's buttons, shared by the toolbar and the full-screen bar.
struct StreamControls: View {
  @EnvironmentObject var model: AppModel
  /// The display picker popover (its own per bar).
  @Binding var pickerOpen: Bool

  var body: some View {
    HStack(spacing: 6) {
      if model.displays.count > 1 {
        HUDButton(systemImage: "display.2", help: "Displays (⌃⌥⌘1–9)", active: pickerOpen) {
          pickerOpen.toggle()
        }
        .popover(isPresented: $pickerOpen, arrowEdge: .bottom) {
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
        systemImage: model.keyboardCaptured ? "keyboard.fill" : "keyboard",
        help: model.keyboardCaptured
          ? "Keys go to the host: click to keep them on this Mac (or click the toolbar)"
          : "Keys stay on this Mac: click to send them to the host (or click the stream)",
        active: model.keyboardCaptured
      ) {
        model.toggleKeyboardCapture()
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
      Menu {
        Button("Save Screenshot  ⌃⌥⌘P") { model.takeScreenshot() }
        Button("Copy Screenshot  ⌃⌥⇧⌘P") { model.takeScreenshot(toClipboard: true) }
        Divider()
        Button("Copy Region…  ⌃⌥⌘R") { model.takeRegionScreenshot(toClipboard: true) }
        Button("Save Region…  ⌃⌥⇧⌘R") { model.takeRegionScreenshot(toClipboard: false) }
      } label: {
        Image(systemName: "camera")
          .font(.system(size: 13, weight: .medium))
          .frame(width: 30, height: 28)
          .contentShape(Rectangle())
      }
      .menuStyle(.button)
      .buttonStyle(.plain)
      .menuIndicator(.hidden)
      .frame(width: 30, height: 28)
      .help("Screenshot of the stream")
      if model.recordingSince == nil {
        Menu {
          Button("Record to File  ⌃⌥⌘V") { model.toggleRecording() }
          Button("Record to Clipboard  ⌃⌥⇧⌘V") { model.toggleRecording(toClipboard: true) }
          Divider()
          Button("Record Region to File…  ⌃⌥⌘B") { model.toggleRecording(region: true) }
          Button("Record Region to Clipboard…  ⌃⌥⇧⌘B") {
            model.toggleRecording(toClipboard: true, region: true)
          }
          Divider()
          RecordingOptionToggles()
        } label: {
          Image(systemName: "record.circle")
            .font(.system(size: 13, weight: .medium))
            .frame(width: 30, height: 28)
            .contentShape(Rectangle())
        }
        .menuStyle(.button)
        .buttonStyle(.plain)
        .menuIndicator(.hidden)
        .frame(width: 30, height: 28)
        .help("Record the stream")
      } else {
        HUDButton(
          systemImage: "stop.circle.fill", help: "Stop recording and save (⌃⌥⌘V)", tint: .red
        ) {
          model.stopRecording()
        }
      }
      HUDButton(
        systemImage: model.fullScreen
          ? "arrow.down.right.and.arrow.up.left" : "arrow.up.left.and.arrow.down.right",
        help: model.fullScreen ? "Exit full screen (⌃⌥⌘F)" : "Full screen (⌃⌥⌘F)"
      ) {
        model.toggleFullScreen()
      }
      Divider().frame(height: 22)
      HUDButton(systemImage: "xmark", help: "Disconnect (⌃⌥⌘D)", tint: .red) {
        model.disconnect()
      }
    }
  }
}

/// Toolbar, left of the title bar (after the window buttons): the host.
struct ToolbarTitle: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
    // One line: two don't fit a title bar's height.
    HStack(spacing: 6) {
      Text(model.hostName).font(.system(size: 13, weight: .semibold)).lineLimit(1)
      if let d = model.activeDisplayInfo {
        Text(
          model.targetMbps > 0
            ? "\(d.name) · \(d.sizeLabel) · \(String(format: "%.1f", model.targetMbps)) Mbps"
            : "\(d.name) · \(d.sizeLabel)"
        )
        .font(.system(size: 12)).foregroundStyle(.secondary).lineLimit(1)
        .help("Display, size, and the host's adaptive video bitrate")
      }
    }
    .frame(maxWidth: 420, alignment: .leading)
    .padding(.leading, 8)
    .frame(maxHeight: .infinity)
    .preferredColorScheme(.dark)
  }
}

/// Toolbar, right of the title bar: a live summary (click for the full
/// stats) and the controls.
struct ToolbarControls: View {
  @EnvironmentObject var model: AppModel
  @State private var pickerOpen = false

  var body: some View {
    HStack(spacing: 10) {
      if let since = model.recordingSince {
        TimelineView(.periodic(from: since, by: 1)) { context in
          let s = max(Int(context.date.timeIntervalSince(since)), 0)
          Label(
            String(format: "%d:%02d", s / 60, s % 60), systemImage: "record.circle.fill"
          )
          .font(.system(size: 11, weight: .semibold, design: .monospaced))
          .foregroundStyle(.red)
        }
        .help("Recording (⌃⌥⌘V stops)")
      }
      Button {
        model.showStats.toggle()
      } label: {
        Text(model.summary)
          .font(.system(size: 11, weight: .medium, design: .monospaced))
          .foregroundStyle(.secondary)
          .lineLimit(1)
          .frame(width: 200, alignment: .trailing)
      }
      .buttonStyle(.plain)
      .help("Frame rate, bitrate and round trip. Click for all stats (⌃⌥⌘S)")
      StreamControls(pickerOpen: $pickerOpen)
    }
    // As far from the right edge as the window buttons are from the left.
    .padding(.trailing, 12)
    .frame(maxHeight: .infinity)
    .preferredColorScheme(.dark)
  }
}

struct HUDButton: View {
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
      if model.showHint && model.fullScreen && !model.hudVisible {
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

/// Brief note over the stream (e.g. a screenshot was saved). Never takes input.
struct StreamToast: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
    VStack {
      if let text = model.toast {
        Label(text, systemImage: "camera")
          .font(.callout)
          .padding(.horizontal, 14)
          .padding(.vertical, 8)
          .background(.ultraThinMaterial, in: Capsule())
          .transition(.opacity.combined(with: .scale(scale: 0.96)))
      }
    }
    .animation(.easeOut(duration: 0.2), value: model.toast)
    .preferredColorScheme(.dark)
  }
}

/// Recording options, as checkable menu items.
struct RecordingOptionToggles: View {
  @AppStorage("recordCursor") private var cursor = true
  @AppStorage("recordClicks") private var clicks = false
  @AppStorage("recordKeys") private var keys = false
  @AppStorage("recordAudio") private var audio = true

  var body: some View {
    Toggle("Show Cursor", isOn: $cursor)
    Toggle("Show Clicks", isOn: $clicks)
    Toggle("Show Keystrokes", isOn: $keys)
    Toggle("Include Audio", isOn: $audio)
  }
}

/// Over a recording: a red dot, how long, and Stop.
struct RecordingPill: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
    HStack(spacing: 8) {
      Circle().fill(.red).frame(width: 8, height: 8)
      if let since = model.recordingSince {
        TimelineView(.periodic(from: since, by: 1)) { context in
          let s = max(Int(context.date.timeIntervalSince(since)), 0)
          Text(String(format: "%d:%02d", s / 60, s % 60))
            .font(.system(size: 12, weight: .semibold, design: .monospaced))
        }
      }
      Button("Stop") { model.stopRecording() }
        .buttonStyle(.borderless)
        .font(.system(size: 12, weight: .semibold))
        .foregroundStyle(.white)
        .padding(.horizontal, 8)
        .padding(.vertical, 2)
        .background(Capsule().fill(.red))
    }
    .foregroundStyle(.white)
    .padding(.leading, 12)
    .padding(.trailing, 5)
    .padding(.vertical, 5)
    .background(Capsule().fill(.black.opacity(0.75)))
    .overlay(Capsule().strokeBorder(.white.opacity(0.15)))
    .fixedSize()
  }
}
