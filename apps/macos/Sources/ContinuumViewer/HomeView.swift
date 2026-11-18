import AppKit
import SwiftUI

/// The main window: a compact list of hosts on the window background, with
/// a toolbar for connecting by address, refreshing discovery, settings and
/// quitting. Streams open in their own window.
@MainActor
final class HomeWindowController: NSWindowController, NSWindowDelegate, NSToolbarDelegate {
  private let model: AppModel

  init(model: AppModel) {
    self.model = model
    let host = NSHostingController(rootView: HomeView().environmentObject(model))
    // SwiftUI's .navigationTitle sets the window title and subtitle. The
    // toolbar is AppKit's: bordered items get Liquid Glass capsules on
    // macOS 26+ (SwiftUI's bridged toolbar items come out borderless).
    host.sceneBridgingOptions = [.title]
    let window = NSWindow(contentViewController: host)
    // Fixed size: wide enough for the title and both toolbar groups, not
    // wider. Not resizable.
    window.styleMask = [.titled, .closable, .miniaturizable, .fullSizeContentView]
    window.toolbarStyle = .unified
    window.titlebarAppearsTransparent = true
    window.isReleasedWhenClosed = false
    window.center()
    // Remember where it was, but always at the fixed size.
    window.setFrameAutosaveName("ContinuumHomeWindow")
    window.setContentSize(Self.size)
    super.init(window: window)
    window.delegate = self
    let toolbar = NSToolbar(identifier: "ContinuumHome")
    toolbar.delegate = self
    toolbar.displayMode = .iconOnly
    toolbar.allowsUserCustomization = false
    window.toolbar = toolbar
  }

  required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

  static let size = NSSize(width: 440, height: 600)

  // MARK: toolbar

  private enum Item: String, CaseIterable {
    case connect, refresh, settings, quit
    var id: NSToolbarItem.Identifier { .init("continuum.\(rawValue)") }
  }

  func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
    [.flexibleSpace, Item.connect.id, Item.refresh.id, .space, Item.settings.id, Item.quit.id]
  }

  func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
    toolbarDefaultItemIdentifiers(toolbar)
  }

  func toolbar(
    _ toolbar: NSToolbar, itemForItemIdentifier id: NSToolbarItem.Identifier,
    willBeInsertedIntoToolbar flag: Bool
  ) -> NSToolbarItem? {
    guard let item = Item.allCases.first(where: { $0.id == id }) else { return nil }
    let (label, symbol, tip, action): (String, String, String, Selector) =
      switch item {
      case .connect: ("Connect", "plus", "Connect to a host by name or address", #selector(connect))
      case .refresh: ("Refresh", "arrow.clockwise", "Look for hosts on this network again", #selector(refresh))
      case .settings: ("Settings", "gearshape", "Settings", #selector(settings))
      case .quit: ("Quit", "power", "Quit Continuum", #selector(quit))
      }
    let t = NSToolbarItem(itemIdentifier: id)
    t.label = label
    t.toolTip = tip
    t.image = NSImage(systemSymbolName: symbol, accessibilityDescription: label)
    t.isBordered = true
    t.target = self
    t.action = action
    return t
  }

  @objc private func connect() { model.askAddress = true }

  @objc private func refresh() {
    model.discovery.stop()
    model.discovery.start()
  }

  @objc private func settings() { SettingsWindowController.shared.show() }
  @objc private func quit() { NSApp.terminate(nil) }

  func show() {
    showWindow(nil)
    window?.makeKeyAndOrderFront(nil)
    NSApp.activate()
  }
}

struct HomeView: View {
  @EnvironmentObject var model: AppModel

  var body: some View {
    HostList(discovery: model.discovery)
      .onAppear { model.discovery.start() }
  }
}

private struct HostList: View {
  @EnvironmentObject var model: AppModel
  @ObservedObject var discovery: Discovery

  /// Recents that aren't also on the network right now.
  private var recents: [RecentHost] {
    model.recents.filter { r in !discovery.hosts.contains { $0.name == r.name } }
  }

  var body: some View {
    ZStack {
      Color(nsColor: .windowBackgroundColor).ignoresSafeArea()
      if discovery.hosts.isEmpty && recents.isEmpty {
        emptyState
      } else {
        list
      }
    }
    .safeAreaInset(edge: .top, spacing: 0) {
      if let error = model.error {
        ErrorBanner(text: error) { withAnimation { model.error = nil } }
          .padding(.horizontal, 14)
          .padding(.top, 6)
          .transition(.move(edge: .top).combined(with: .opacity))
      }
    }
    .animation(.smooth(duration: 0.25), value: model.error)
    .navigationTitle("Continuum")
    .navigationSubtitle(subtitle)
    .sheet(isPresented: $model.askAddress) {
      ConnectSheet(recents: model.recents) { address in
        model.askAddress = false
        model.connect(address: address)
      } cancel: {
        model.askAddress = false
      }
    }
  }

  private var subtitle: String {
    switch model.phase {
    case .connecting: "Connecting to \(model.hostName)…"
    case .streaming: "Streaming \(model.hostName)"
    case .home:
      discovery.hosts.isEmpty
        ? "Looking for hosts"
        : "\(discovery.hosts.count) on this network"
    }
  }

  private var list: some View {
    // Each row is its own glass shape: grouped in a GlassEffectContainer the
    // rows (8 pt apart, under its blend distance) pinched together into dark
    // blobs and rims.
    ScrollView {
      LazyVStack(alignment: .leading, spacing: 8, pinnedViews: []) {
        if !discovery.hosts.isEmpty {
          SectionHeader("On this network")
          ForEach(discovery.hosts) { host in
            HostRow(
              name: host.name,
              detail: host.fingerprint.map { "Key \($0)" } ?? "Continuum host",
              symbol: "desktopcomputer",
              live: true,
              connecting: model.phase == .connecting && model.hostName == host.name
            ) {
              model.connect(to: host)
            }
          }
        }
        if !recents.isEmpty {
          SectionHeader("Recent")
            .padding(.top, discovery.hosts.isEmpty ? 0 : 10)
          ForEach(recents) { host in
            HostRow(
              name: host.name.replacingOccurrences(of: ":9870", with: ""),
              detail: host.name == host.address ? "Entered address" : host.address,
              symbol: "clock.arrow.circlepath",
              live: false,
              connecting: model.phase == .connecting && model.hostName == host.name
            ) {
              model.connect(address: host.address, name: host.name)
            }
            .contextMenu {
              Button("Forget", role: .destructive) { model.forget(host) }
            }
          }
        }
      }
      .padding(.horizontal, 14)
      .padding(.vertical, 12)
    }
    .scrollIndicators(.automatic)
  }

  private var emptyState: some View {
    VStack(spacing: 14) {
      Image(systemName: "antenna.radiowaves.left.and.right")
        .font(.system(size: 30, weight: .regular))
        .symbolEffect(.variableColor.iterative, options: .repeating, isActive: discovery.failed == nil)
        .foregroundStyle(.secondary)
        .frame(width: 76, height: 76)
        .liquidGlass(in: Circle(), tint: .blue.opacity(0.25))
      VStack(spacing: 4) {
        Text(discovery.failed == nil ? "Looking for hosts" : "Discovery unavailable")
          .font(.title3.weight(.semibold))
        Text(
          discovery.failed
            ?? "Computers running continuum-host on this network appear here."
        )
        .font(.callout)
        .foregroundStyle(.secondary)
        .multilineTextAlignment(.center)
        .frame(maxWidth: 260)
      }
      Button("Connect to Address…") { model.askAddress = true }
        .glassButton(prominent: true)
        .controlSize(.large)
    }
    .padding(28)
    .liquidGlass(in: RoundedRectangle(cornerRadius: 28, style: .continuous))
    .padding(24)
  }
}

private struct SectionHeader: View {
  let title: String
  init(_ title: String) { self.title = title }

  var body: some View {
    Text(title)
      .font(.subheadline.weight(.semibold))
      .foregroundStyle(.secondary)
      .padding(.leading, 6)
      .padding(.bottom, 2)
  }
}

private struct HostRow: View {
  let name: String
  let detail: String
  let symbol: String
  /// Found on the network right now (vs a remembered address).
  let live: Bool
  let connecting: Bool
  let action: () -> Void
  @State private var hovering = false

  var body: some View {
    Button(action: action) {
      HStack(spacing: 12) {
        ZStack(alignment: .bottomTrailing) {
          // A plain tile: glass on glass (the row) renders dark lensed rims.
          Image(systemName: symbol)
            .font(.system(size: 17, weight: .medium))
            .foregroundStyle(live ? .white : .secondary)
            .frame(width: 40, height: 40)
            .background(
              live
                ? AnyShapeStyle(
                  .linearGradient(
                    colors: [Color(red: 0.25, green: 0.55, blue: 1.0), Color(red: 0.1, green: 0.4, blue: 0.95)],
                    startPoint: .top, endPoint: .bottom))
                : AnyShapeStyle(.white.opacity(0.10)),
              in: RoundedRectangle(cornerRadius: 11, style: .continuous))
          if live {
            Circle()
              .fill(.green)
              .frame(width: 9, height: 9)
              .overlay(Circle().strokeBorder(.background, lineWidth: 1.5))
              .offset(x: 2, y: 2)
          }
        }
        VStack(alignment: .leading, spacing: 2) {
          Text(name)
            .font(.body.weight(.medium))
            .lineLimit(1)
          Text(detail)
            .font(.caption.monospaced())
            .foregroundStyle(.secondary)
            .lineLimit(1)
            .truncationMode(.middle)
        }
        Spacer(minLength: 8)
        if connecting {
          ProgressView().controlSize(.small)
        } else {
          Image(systemName: "chevron.right")
            .font(.footnote.weight(.semibold))
            .foregroundStyle(.tertiary)
            .opacity(hovering ? 1 : 0.6)
        }
      }
      .padding(.horizontal, 10)
      .padding(.vertical, 9)
      .contentShape(RoundedRectangle(cornerRadius: 20, style: .continuous))
      .liquidGlass(in: RoundedRectangle(cornerRadius: 20, style: .continuous), interactive: true)
    }
    .buttonStyle(.plain)
    .onHover { h in withAnimation(.snappy(duration: 0.15)) { hovering = h } }
    .accessibilityLabel("Connect to \(name)")
  }
}

private struct ConnectSheet: View {
  let recents: [RecentHost]
  let connect: (String) -> Void
  let cancel: () -> Void
  @State private var address = ""
  @FocusState private var focused: Bool

  private var trimmed: String { address.trimmingCharacters(in: .whitespaces) }

  var body: some View {
    VStack(alignment: .leading, spacing: 14) {
      Text("Connect to Host").font(.headline)
      TextField("Name or address, e.g. 10.0.0.60", text: $address)
        .textFieldStyle(.roundedBorder)
        .font(.body.monospaced())
        .focused($focused)
        .onSubmit { if !trimmed.isEmpty { connect(trimmed) } }
      if !recents.isEmpty {
        VStack(alignment: .leading, spacing: 4) {
          Text("Recent").font(.caption).foregroundStyle(.secondary)
          ForEach(recents.prefix(4)) { r in
            Button {
              address = r.address
            } label: {
              Label("\(r.name) — \(r.address)", systemImage: "clock")
                .lineLimit(1)
            }
            .buttonStyle(.link)
          }
        }
      }
      HStack {
        Spacer()
        Button("Cancel", role: .cancel, action: cancel)
          .keyboardShortcut(.cancelAction)
        Button("Connect") { connect(trimmed) }
          .keyboardShortcut(.defaultAction)
          .disabled(trimmed.isEmpty)
      }
    }
    .padding(20)
    .frame(width: 360)
    .onAppear { focused = true }
  }
}

private struct ErrorBanner: View {
  let text: String
  let dismiss: () -> Void

  var body: some View {
    HStack(alignment: .top, spacing: 10) {
      Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.orange)
      Text(text).font(.callout).fixedSize(horizontal: false, vertical: true)
      Spacer(minLength: 4)
      Button(action: dismiss) {
        Image(systemName: "xmark").font(.caption.weight(.semibold))
      }
      .buttonStyle(.plain)
      .foregroundStyle(.secondary)
      .accessibilityLabel("Dismiss")
    }
    .padding(12)
    .liquidGlass(in: RoundedRectangle(cornerRadius: 18, style: .continuous), tint: .orange.opacity(0.18))
  }
}

// MARK: Liquid Glass (macOS 26+), with a material fallback

extension View {
  /// Liquid Glass in `shape`; regular material before macOS 26.
  @ViewBuilder
  func liquidGlass(in shape: some Shape, tint: Color? = nil, interactive: Bool = false) -> some View {
    if #available(macOS 26, *) {
      self.glassEffect(
        { () -> Glass in
          var g = Glass.regular
          if let tint { g = g.tint(tint) }
          if interactive { g = g.interactive() }
          return g
        }(), in: shape)
    } else {
      self.background(.regularMaterial, in: shape)
    }
  }

  @ViewBuilder
  func glassButton(prominent: Bool = false) -> some View {
    if #available(macOS 26, *) {
      if prominent {
        self.buttonStyle(.glassProminent)
      } else {
        self.buttonStyle(.glass)
      }
    } else if prominent {
      self.buttonStyle(.borderedProminent)
    } else {
      self.buttonStyle(.bordered)
    }
  }
}

/// Groups glass shapes so they blend and morph together (macOS 26+).
struct GlassGroup<Content: View>: View {
  let spacing: CGFloat
  @ViewBuilder let content: Content

  var body: some View {
    if #available(macOS 26, *) {
      GlassEffectContainer(spacing: spacing) { content }
    } else {
      content
    }
  }
}
