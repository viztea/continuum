import AppKit
import Combine
import SwiftUI

/// The main window, laid out like Apple's own: a sidebar (All Hosts, This
/// Network, Recents) and a gallery of host tiles, each showing the last
/// frame seen from that host. A toolbar switches between icons and a list,
/// connects by address and searches. Streams open in their own window.
@MainActor
final class HomeWindowController: NSWindowController, NSWindowDelegate, NSToolbarDelegate {
  private let model: AppModel
  let state = HomeState()
  private var viewMode: NSToolbarItemGroup?
  private var watchers: Set<AnyCancellable> = []

  init(model: AppModel) {
    self.model = model
    let split = NSSplitViewController()
    let sidebarHost = NSHostingController(
      rootView: HomeSidebar(discovery: model.discovery).environmentObject(model).environmentObject(state))
    sidebarHost.sizingOptions = []
    let sidebar = NSSplitViewItem(sidebarWithViewController: sidebarHost)
    sidebar.minimumThickness = 170
    sidebar.maximumThickness = 260
    sidebar.canCollapse = true
    let galleryHost = NSHostingController(
      rootView: HomeGallery(discovery: model.discovery).environmentObject(model).environmentObject(state))
    galleryHost.sizingOptions = []
    let gallery = NSSplitViewItem(viewController: galleryHost)
    gallery.minimumThickness = 360
    split.addSplitViewItem(sidebar)
    split.addSplitViewItem(gallery)
    split.splitView.autosaveName = "ContinuumHomeSplit"

    let window = NSWindow(contentViewController: split)
    window.title = "Continuum"
    window.styleMask = [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView]
    window.toolbarStyle = .unified
    window.isReleasedWhenClosed = false
    window.contentMinSize = NSSize(width: 580, height: 360)
    if !window.setFrameUsingName("ContinuumHome") {
      window.setContentSize(NSSize(width: 780, height: 520))
      window.center()
    }
    window.setFrameAutosaveName("ContinuumHome")
    super.init(window: window)
    window.delegate = self

    let toolbar = NSToolbar(identifier: "ContinuumHome")
    toolbar.delegate = self
    toolbar.displayMode = .iconOnly
    toolbar.allowsUserCustomization = false
    window.toolbar = toolbar

    // Subtitle: what's happening, or how many hosts are around.
    Publishers.CombineLatest3(model.$phase, model.$hostName, model.discovery.$hosts)
      .sink { [weak window] phase, name, hosts in
        let name = name.replacingOccurrences(of: ":9870", with: "")
        window?.subtitle =
          switch phase {
          case .connecting: "Connecting to \(name)…"
          case .streaming: "Streaming \(name)"
          case .home:
            switch hosts.count {
            case 0: "Looking for hosts"
            case 1: "1 host on this network"
            default: "\(hosts.count) hosts on this network"
            }
          }
      }
      .store(in: &watchers)
    state.$asList
      .sink { [weak self] list in self?.viewMode?.selectedIndex = list ? 1 : 0 }
      .store(in: &watchers)
  }

  required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

  // MARK: toolbar

  private static let viewModeID = NSToolbarItem.Identifier("continuum.viewMode")
  private static let connectID = NSToolbarItem.Identifier("continuum.connect")
  private static let searchID = NSToolbarItem.Identifier("continuum.search")

  func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
    [
      .toggleSidebar, .sidebarTrackingSeparator, .flexibleSpace,
      Self.viewModeID, Self.connectID, Self.searchID,
    ]
  }

  func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
    toolbarDefaultItemIdentifiers(toolbar)
  }

  func toolbar(
    _ toolbar: NSToolbar, itemForItemIdentifier id: NSToolbarItem.Identifier,
    willBeInsertedIntoToolbar flag: Bool
  ) -> NSToolbarItem? {
    switch id {
    case Self.viewModeID:
      let group = NSToolbarItemGroup(
        itemIdentifier: id,
        images: [
          NSImage(systemSymbolName: "square.grid.2x2", accessibilityDescription: "Icons")!,
          NSImage(systemSymbolName: "list.bullet", accessibilityDescription: "List")!,
        ],
        selectionMode: .selectOne, labels: ["Icons", "List"], target: self,
        action: #selector(viewModeChanged(_:)))
      group.label = "View"
      group.toolTip = "Show hosts as icons or a list"
      group.selectedIndex = state.asList ? 1 : 0
      viewMode = group
      return group
    case Self.connectID:
      let item = NSToolbarItem(itemIdentifier: id)
      item.label = "Connect"
      item.toolTip = "Connect to a host by name or address"
      item.image = NSImage(systemSymbolName: "plus", accessibilityDescription: "Connect")
      item.isBordered = true
      item.target = self
      item.action = #selector(connect)
      return item
    case Self.searchID:
      let item = NSSearchToolbarItem(itemIdentifier: id)
      item.searchField.placeholderString = "Search"
      item.searchField.sendsSearchStringImmediately = true
      item.searchField.target = self
      item.searchField.action = #selector(search(_:))
      return item
    default:
      return nil
    }
  }

  @objc private func viewModeChanged(_ sender: NSToolbarItemGroup) {
    state.asList = sender.selectedIndex == 1
  }

  @objc private func search(_ sender: NSSearchField) {
    state.search = sender.stringValue
  }

  @objc func connect() {
    show()
    model.askAddress = true
  }

  func show() {
    showWindow(nil)
    window?.makeKeyAndOrderFront(nil)
    NSApp.activate()
  }
}

// MARK: - State

/// What the main window shows: the sidebar section, search, layout and the
/// selected host.
@MainActor
final class HomeState: ObservableObject {
  enum Section: String, CaseIterable, Identifiable {
    case all, network, recents
    var id: String { rawValue }
    var title: String {
      switch self {
      case .all: "All Hosts"
      case .network: "This Network"
      case .recents: "Recents"
      }
    }
    var symbol: String {
      switch self {
      case .all: "square.grid.2x2"
      case .network: "network"
      case .recents: "clock"
      }
    }
  }

  @Published var section: Section? = .all
  @Published var search = ""
  @Published var asList = UserDefaults.standard.bool(forKey: "homeAsList") {
    didSet { UserDefaults.standard.set(asList, forKey: "homeAsList") }
  }
  @Published var selection: String?
  @Published var info: HostItem?
  @Published var renaming: HostItem?
}

/// A host as the main window shows it: found on the network, remembered,
/// or both.
struct HostItem: Identifiable, Hashable {
  let name: String
  var found: Discovery.Host?
  var recent: RecentHost?

  var id: String { name }
  var online: Bool { found != nil }
  var title: String { name.replacingOccurrences(of: ":9870", with: "") }
  var address: String? { recent.map { $0.address.replacingOccurrences(of: ":9870", with: "") } }
  var fingerprint: String? { found?.fingerprint ?? recent?.fingerprint }
  var detail: String { online ? "On this network" : address ?? "" }

  /// Hosts on the network first (by name), then remembered ones (latest
  /// first).
  @MainActor
  static func all(_ discovery: Discovery, _ recents: [RecentHost]) -> [HostItem] {
    var items = discovery.hosts.map { h in
      HostItem(name: h.name, found: h, recent: recents.first { $0.name == h.name })
    }
    for r in recents where !items.contains(where: { $0.name == r.name }) {
      items.append(HostItem(name: r.name, recent: r))
    }
    return items
  }
}

// MARK: - Sidebar

private struct HomeSidebar: View {
  @EnvironmentObject var model: AppModel
  @EnvironmentObject var state: HomeState
  @ObservedObject var discovery: Discovery

  var body: some View {
    let items = HostItem.all(discovery, model.recents)
    List(selection: $state.section) {
      Section("Hosts") {
        ForEach(HomeState.Section.allCases) { section in
          Label(section.title, systemImage: section.symbol)
            .badge(count(section, items))
            .tag(section)
        }
      }
    }
    .listStyle(.sidebar)
    // A section is always selected (clicking empty space would clear it).
    .onChange(of: state.section) { old, new in
      if new == nil { state.section = old ?? .all }
    }
  }

  private func count(_ section: HomeState.Section, _ items: [HostItem]) -> Int {
    switch section {
    case .all: items.count
    case .network: items.filter(\.online).count
    case .recents: items.filter { $0.recent != nil }.count
    }
  }
}

// MARK: - Gallery

private struct HomeGallery: View {
  @EnvironmentObject var model: AppModel
  @EnvironmentObject var state: HomeState
  @ObservedObject var discovery: Discovery
  @State private var columns = 1

  private static let tileWidth: CGFloat = 190
  private static let spacing: CGFloat = 20

  private var items: [HostItem] {
    let all = HostItem.all(discovery, model.recents)
    let shown: [HostItem] =
      switch state.section ?? .all {
      case .all: all
      case .network: all.filter(\.online)
      case .recents:
        model.recents.compactMap { r in all.first { $0.name == r.name } }
      }
    let query = state.search.trimmingCharacters(in: .whitespaces)
    guard !query.isEmpty else { return shown }
    return shown.filter {
      $0.title.localizedCaseInsensitiveContains(query)
        || ($0.address ?? "").localizedCaseInsensitiveContains(query)
    }
  }

  var body: some View {
    let items = self.items
    Group {
      if items.isEmpty {
        empty
      } else if state.asList {
        list(items)
      } else {
        grid(items)
      }
    }
    .frame(maxWidth: .infinity, maxHeight: .infinity)
    .onAppear { model.discovery.start() }
    .sheet(isPresented: $model.askAddress) {
      ConnectSheet(recents: model.recents) { address in
        model.askAddress = false
        model.connect(address: address)
      } cancel: {
        model.askAddress = false
      }
    }
    .sheet(item: $state.info) { item in
      HostInfoSheet(item: item) { state.info = nil }
    }
    .sheet(item: $state.renaming) { item in
      RenameSheet(name: item.title) { name in
        if let recent = item.recent { model.rename(recent, to: name) }
        state.renaming = nil
      } cancel: {
        state.renaming = nil
      }
    }
    .alert(
      model.errorTitle.isEmpty ? "Connection Problem" : model.errorTitle,
      isPresented: Binding(get: { model.error != nil }, set: { if !$0 { model.error = nil } })
    ) {
      Button("OK") { model.error = nil }
    } message: {
      Text(model.error ?? "")
    }
  }

  // MARK: icons

  private func grid(_ items: [HostItem]) -> some View {
    GeometryReader { geo in
      ScrollView {
        LazyVGrid(
          columns: [
            GridItem(.adaptive(minimum: Self.tileWidth, maximum: 280), spacing: Self.spacing)
          ],
          spacing: 24
        ) {
          ForEach(items) { item in
            HostTile(item: item, selected: state.selection == item.id, connecting: connecting(item))
              .onTapGesture(count: 2) { open(item) }
              .simultaneousGesture(TapGesture().onEnded { state.selection = item.id })
              .contextMenu { menu(item) }
          }
        }
        .padding(Self.spacing)
      }
      .contentShape(Rectangle())
      .onTapGesture { state.selection = nil }
      .focusable()
      .focusEffectDisabled()
      .onKeyPress(.return) {
        guard let item = items.first(where: { $0.id == state.selection }) else { return .ignored }
        open(item)
        return .handled
      }
      .onKeyPress(keys: [.leftArrow, .rightArrow, .upArrow, .downArrow]) { press in
        move(press.key, in: items)
        return .handled
      }
      .onAppear { columns = Self.columns(geo.size.width) }
      .onChange(of: geo.size.width) { _, w in columns = Self.columns(w) }
    }
  }

  /// How many tiles the adaptive grid fits in a row.
  private static func columns(_ width: CGFloat) -> Int {
    max(1, Int((width - spacing) / (tileWidth + spacing)))
  }

  private func move(_ key: KeyEquivalent, in items: [HostItem]) {
    guard let current = items.firstIndex(where: { $0.id == state.selection }) else {
      state.selection = items.first?.id
      return
    }
    let step =
      switch key {
      case .leftArrow: -1
      case .rightArrow: 1
      case .upArrow: -columns
      default: columns
      }
    let next = current + step
    if items.indices.contains(next) { state.selection = items[next].id }
  }

  // MARK: list

  private func list(_ items: [HostItem]) -> some View {
    List(selection: $state.selection) {
      ForEach(items) { item in
        HStack(spacing: 12) {
          HostPicture(item: item, cornerRadius: 4)
            .frame(width: 64, height: 40)
          VStack(alignment: .leading, spacing: 2) {
            HStack(spacing: 5) {
              if item.online { OnlineDot() }
              Text(item.title).lineLimit(1)
            }
            Text(item.detail)
              .font(.subheadline)
              .foregroundStyle(.secondary)
              .lineLimit(1)
          }
          Spacer()
          if connecting(item) {
            ProgressView().controlSize(.small)
          } else if let date = item.recent?.lastConnected {
            Text(date, format: .relative(presentation: .named))
              .font(.subheadline)
              .foregroundStyle(.secondary)
          }
        }
        .padding(.vertical, 3)
        .tag(item.id)
      }
    }
    .listStyle(.inset)
    .alternatingRowBackgrounds()
    .contextMenu(forSelectionType: String.self) { ids in
      if let id = ids.first, let item = items.first(where: { $0.id == id }) {
        menu(item)
      }
    } primaryAction: { ids in
      if let id = ids.first, let item = items.first(where: { $0.id == id }) { open(item) }
    }
  }

  // MARK: shared

  @ViewBuilder
  private func menu(_ item: HostItem) -> some View {
    Button("Connect") { open(item) }
      .disabled(model.phase != .home)
    Divider()
    Button("Get Info") { state.info = item }
    if item.recent != nil {
      Button("Rename…") { state.renaming = item }
    }
    if let address = item.address {
      Button("Copy Address") {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(address, forType: .string)
      }
    }
    if let recent = item.recent {
      Divider()
      Button("Remove from Recents") { model.forget(recent) }
    }
  }

  private func connecting(_ item: HostItem) -> Bool {
    model.phase == .connecting && model.hostName == item.name
  }

  private func open(_ item: HostItem) {
    guard model.phase == .home else { return }
    state.selection = item.id
    if let found = item.found {
      model.connect(to: found)
    } else if let recent = item.recent {
      model.connect(address: recent.address, name: recent.name)
    }
  }

  @ViewBuilder
  private var empty: some View {
    if !state.search.trimmingCharacters(in: .whitespaces).isEmpty {
      ContentUnavailableView.search(text: state.search)
    } else if state.section == .recents {
      ContentUnavailableView(
        "No Recent Hosts", systemImage: "clock",
        description: Text("Hosts you connect to appear here."))
    } else {
      ContentUnavailableView {
        Label(
          discovery.failed == nil ? "No Hosts Found" : "Discovery Unavailable",
          systemImage: "desktopcomputer")
      } description: {
        Text(discovery.failed ?? "Computers running the Continuum host on this network appear here.")
      } actions: {
        Button("Connect to Address…") { model.askAddress = true }
      }
    }
  }
}

// MARK: - Tiles

private struct HostTile: View {
  let item: HostItem
  let selected: Bool
  let connecting: Bool

  var body: some View {
    VStack(spacing: 6) {
      HostPicture(item: item, cornerRadius: 8)
        .aspectRatio(16 / 10, contentMode: .fit)
        .overlay {
          if connecting {
            ZStack {
              RoundedRectangle(cornerRadius: 8, style: .continuous).fill(.ultraThinMaterial)
              ProgressView()
            }
          }
        }
        .padding(3)
        .overlay(
          RoundedRectangle(cornerRadius: 11, style: .continuous)
            .strokeBorder(selected ? Color.accentColor : .clear, lineWidth: 3))
      HStack(spacing: 5) {
        if item.online { OnlineDot() }
        Text(item.title)
          .lineLimit(1)
          .truncationMode(.middle)
      }
      .padding(.horizontal, 6)
      .padding(.vertical, 1)
      .foregroundStyle(selected ? Color.white : Color.primary)
      .background(
        selected ? Color.accentColor : .clear, in: RoundedRectangle(cornerRadius: 4, style: .continuous))
      Text(item.detail)
        .font(.subheadline)
        .foregroundStyle(.secondary)
        .lineLimit(1)
        .truncationMode(.middle)
    }
    .contentShape(Rectangle())
    .accessibilityElement(children: .combine)
    .accessibilityAddTraits(selected ? [.isButton, .isSelected] : .isButton)
  }
}

/// The host's last frame, or a computer symbol before there is one. Offline
/// hosts are drawn muted.
private struct HostPicture: View {
  let item: HostItem
  let cornerRadius: CGFloat
  @ObservedObject private var thumbnails = Thumbnails.shared

  var body: some View {
    let shape = RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
    ZStack {
      shape.fill(.quaternary)
      if let image = thumbnails.image(for: item.name) {
        Image(nsImage: image)
          .resizable()
          .scaledToFill()
          .saturation(item.online ? 1 : 0.35)
          .opacity(item.online ? 1 : 0.8)
      } else {
        Image(systemName: "desktopcomputer")
          .font(.system(size: 28, weight: .light))
          .foregroundStyle(.secondary)
      }
    }
    .clipShape(shape)
    .overlay(shape.strokeBorder(.separator, lineWidth: 0.5))
  }
}

private struct OnlineDot: View {
  var body: some View {
    Circle()
      .fill(.green)
      .frame(width: 7, height: 7)
      .accessibilityLabel("Online")
  }
}

// MARK: - Sheets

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
      Text("Enter the host's name or IP address.")
        .foregroundStyle(.secondary)
      TextField("Name or address", text: $address, prompt: Text("desk-pc or 10.0.0.60"))
        .textFieldStyle(.roundedBorder)
        .focused($focused)
        .onSubmit { if !trimmed.isEmpty { connect(trimmed) } }
      HStack {
        if !recents.isEmpty {
          Menu("Recent") {
            ForEach(recents.prefix(8)) { r in
              Button(r.name.replacingOccurrences(of: ":9870", with: "")) { address = r.address }
            }
          }
          .fixedSize()
        }
        Spacer()
        Button("Cancel", role: .cancel, action: cancel)
          .keyboardShortcut(.cancelAction)
        Button("Connect") { connect(trimmed) }
          .keyboardShortcut(.defaultAction)
          .disabled(trimmed.isEmpty)
      }
    }
    .padding(20)
    .frame(width: 380)
    .onAppear { focused = true }
  }
}

private struct HostInfoSheet: View {
  let item: HostItem
  let done: () -> Void

  var body: some View {
    VStack(spacing: 16) {
      HostPicture(item: item, cornerRadius: 8)
        .aspectRatio(16 / 10, contentMode: .fit)
        .frame(width: 300)
      Text(item.title).font(.title3.weight(.semibold))
      Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 10, verticalSpacing: 6) {
        row("Status:", item.online ? "On this network" : "Not found on this network")
        if let address = item.address { row("Address:", address) }
        if let fp = item.fingerprint { row("Host key:", fp, mono: true) }
        if let date = item.recent?.lastConnected {
          row("Last connected:", date.formatted(date: .abbreviated, time: .shortened))
        }
      }
      HStack {
        Spacer()
        Button("OK", action: done).keyboardShortcut(.defaultAction)
      }
    }
    .padding(20)
    .frame(width: 360)
  }

  private func row(_ label: String, _ value: String, mono: Bool = false) -> some View {
    GridRow {
      Text(label)
        .foregroundStyle(.secondary)
        .gridColumnAlignment(.trailing)
      Text(value)
        .font(mono ? .body.monospaced() : .body)
        .textSelection(.enabled)
        .fixedSize(horizontal: false, vertical: true)
    }
  }
}

private struct RenameSheet: View {
  @State var name: String
  let rename: (String) -> Void
  let cancel: () -> Void
  @FocusState private var focused: Bool

  var body: some View {
    VStack(alignment: .leading, spacing: 14) {
      Text("Rename Host").font(.headline)
      TextField("Name", text: $name)
        .textFieldStyle(.roundedBorder)
        .focused($focused)
        .onSubmit { rename(name) }
      HStack {
        Spacer()
        Button("Cancel", role: .cancel, action: cancel)
          .keyboardShortcut(.cancelAction)
        Button("Rename") { rename(name) }
          .keyboardShortcut(.defaultAction)
          .disabled(name.trimmingCharacters(in: .whitespaces).isEmpty)
      }
    }
    .padding(20)
    .frame(width: 320)
    .onAppear { focused = true }
  }
}
