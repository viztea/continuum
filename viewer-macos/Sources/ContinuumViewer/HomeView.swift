import SwiftUI

/// Connect screen: hosts found on the LAN, manual address, recents.
struct HomeView: View {
  @EnvironmentObject var model: AppModel
  @State private var address = ""
  @FocusState private var addressFocused: Bool

  var body: some View {
    HomeContent(discovery: model.discovery, address: $address, addressFocused: $addressFocused)
      .onAppear { model.discovery.start() }
  }
}

private struct HomeContent: View {
  @EnvironmentObject var model: AppModel
  @ObservedObject var discovery: Discovery
  @Binding var address: String
  var addressFocused: FocusState<Bool>.Binding

  var body: some View {
    ZStack {
      LinearGradient(
        colors: [Color(red: 0.05, green: 0.06, blue: 0.08), Color(red: 0.08, green: 0.10, blue: 0.14)],
        startPoint: .top, endPoint: .bottom
      )
      .ignoresSafeArea()

      ScrollView {
        VStack(spacing: 22) {
          header
            .padding(.top, 44)
          if let error = model.error {
            ErrorBanner(text: error) { model.error = nil }
          }
          nearby
          manual
          if !model.recents.isEmpty {
            recents
          }
        }
        .frame(maxWidth: 460)
        .padding(.horizontal, 24)
        .padding(.bottom, 32)
        .frame(maxWidth: .infinity)
      }
      .scrollIndicators(.never)
    }
    .preferredColorScheme(.dark)
  }

  private var header: some View {
    VStack(spacing: 10) {
      Image(systemName: "display.2")
        .font(.system(size: 38, weight: .light))
        .foregroundStyle(.linearGradient(colors: [.cyan, .blue], startPoint: .top, endPoint: .bottom))
      Text("Continuum")
        .font(.system(size: 28, weight: .semibold, design: .rounded))
      Text("Low-latency desktop streaming on your network")
        .font(.callout)
        .foregroundStyle(.secondary)
    }
  }

  private var nearby: some View {
    Card(title: "On this network", systemImage: "wifi") {
      if discovery.hosts.isEmpty {
        HStack(spacing: 10) {
          ProgressView().controlSize(.small)
          Text(discovery.failed.map { "Discovery unavailable: \($0)" } ?? "Looking for hosts…")
            .foregroundStyle(.secondary)
          Spacer()
        }
        .padding(.vertical, 6)
      } else {
        VStack(spacing: 4) {
          ForEach(discovery.hosts) { host in
            HostRow(
              title: host.name,
              subtitle: host.fingerprint.map { "key \($0)" } ?? "Continuum host",
              icon: "desktopcomputer"
            ) {
              model.connect(to: host)
            }
          }
        }
      }
    }
  }

  private var manual: some View {
    Card(title: "Connect to address", systemImage: "network") {
      HStack(spacing: 8) {
        TextField("hostname or IP, e.g. 10.0.0.60", text: $address)
          .textFieldStyle(.plain)
          .font(.system(.body, design: .monospaced))
          .padding(.horizontal, 10)
          .padding(.vertical, 8)
          .background(Color.white.opacity(0.06), in: RoundedRectangle(cornerRadius: 8))
          .focused(addressFocused)
          .onSubmit(connectManual)
        Button("Connect", action: connectManual)
          .buttonStyle(.borderedProminent)
          .controlSize(.large)
          .disabled(address.trimmingCharacters(in: .whitespaces).isEmpty)
      }
    }
  }

  private var recents: some View {
    Card(title: "Recent", systemImage: "clock") {
      VStack(spacing: 4) {
        ForEach(model.recents) { host in
          HostRow(title: host.name, subtitle: host.address, icon: "clock.arrow.circlepath") {
            model.connect(address: host.address, name: host.name)
          }
          .contextMenu {
            Button("Forget", role: .destructive) { model.forget(host) }
          }
        }
      }
    }
  }

  private func connectManual() {
    model.connect(address: address)
  }
}

private struct Card<Content: View>: View {
  let title: String
  let systemImage: String
  @ViewBuilder let content: Content

  var body: some View {
    VStack(alignment: .leading, spacing: 12) {
      Label(title, systemImage: systemImage)
        .font(.caption.weight(.semibold))
        .textCase(.uppercase)
        .foregroundStyle(.secondary)
      content
    }
    .padding(16)
    .frame(maxWidth: .infinity, alignment: .leading)
    .background(Color.white.opacity(0.04), in: RoundedRectangle(cornerRadius: 14))
    .overlay(RoundedRectangle(cornerRadius: 14).strokeBorder(Color.white.opacity(0.07)))
  }
}

private struct HostRow: View {
  let title: String
  let subtitle: String
  let icon: String
  let action: () -> Void
  @State private var hovering = false

  var body: some View {
    Button(action: action) {
      HStack(spacing: 12) {
        Image(systemName: icon)
          .font(.title3)
          .frame(width: 28)
          .foregroundStyle(.cyan)
        VStack(alignment: .leading, spacing: 2) {
          Text(title).font(.body.weight(.medium))
          Text(subtitle)
            .font(.caption.monospaced())
            .foregroundStyle(.secondary)
            .lineLimit(1)
        }
        Spacer()
        Image(systemName: "arrow.right.circle.fill")
          .font(.title3)
          .foregroundStyle(hovering ? Color.accentColor : Color.secondary.opacity(0.5))
      }
      .padding(.horizontal, 10)
      .padding(.vertical, 8)
      .contentShape(Rectangle())
      .background(
        RoundedRectangle(cornerRadius: 9).fill(Color.white.opacity(hovering ? 0.07 : 0)))
    }
    .buttonStyle(.plain)
    .onHover { hovering = $0 }
  }
}

private struct ErrorBanner: View {
  let text: String
  let dismiss: () -> Void

  var body: some View {
    HStack(alignment: .top, spacing: 10) {
      Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.orange)
      Text(text).font(.callout).fixedSize(horizontal: false, vertical: true)
      Spacer()
      Button(action: dismiss) { Image(systemName: "xmark") }.buttonStyle(.plain)
        .foregroundStyle(.secondary)
    }
    .padding(12)
    .background(Color.orange.opacity(0.12), in: RoundedRectangle(cornerRadius: 10))
    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(Color.orange.opacity(0.3)))
  }
}
