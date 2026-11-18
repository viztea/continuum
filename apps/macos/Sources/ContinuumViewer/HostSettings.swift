import SwiftUI

/// Rows of Settings → Hosting that show live state rather than one stored
/// value: the host's status, macOS permissions, paired viewers, login item.

struct HostStatusRow: View {
  @ObservedObject private var host = HostService.shared
  @AppStorage(HostDefaults.enabled) private var enabled = false

  var body: some View {
    LabeledContent {
      VStack(alignment: .trailing, spacing: 2) {
        Text(status).foregroundStyle(color)
        if enabled, let fp = host.fingerprint {
          Text("\(host.address) · \(fp)")
            .font(.caption)
            .monospaced()
            .foregroundStyle(.secondary)
            .textSelection(.enabled)
        }
      }
    } label: {
      Text("Status")
    }
  }

  private var status: String {
    guard enabled else { return "Off" }
    switch host.state {
    case .off, .starting: return "Starting…"
    case .running where host.viewers.isEmpty: return "Waiting for viewers"
    case .running: return "Streaming to " + host.viewers.map(\.fingerprint).joined(separator: ", ")
    case .failed(let why): return why
    }
  }

  private var color: Color {
    if case .failed = host.state, enabled { return .red }
    return .secondary
  }
}

/// A macOS permission the host needs, with a button to grant it. Rechecked
/// every few seconds while shown (granting happens in System Settings).
struct HostPermissionRow: View {
  let title: String
  let help: String
  let granted: () -> Bool
  let request: () -> Void
  @State private var isGranted = true

  var body: some View {
    LabeledContent {
      if isGranted {
        Label("Allowed", systemImage: "checkmark.circle.fill")
          .foregroundStyle(.green)
      } else {
        Button("Allow…", action: request)
      }
    } label: {
      Text(title)
      Text(help)
    }
    .task {
      while !Task.isCancelled {
        isGranted = granted()
        try? await Task.sleep(for: .seconds(2))
      }
    }
  }
}

struct HostLoginRow: View {
  @State private var on = HostService.opensAtLogin

  var body: some View {
    Toggle(isOn: $on) {
      Text("Open at login")
      Text("Start Continuum when you log in, so this Mac can be reached without opening it first. It starts in the menu bar.")
    }
    .onChange(of: on) { _, new in
      HostService.opensAtLogin = new
      on = HostService.opensAtLogin
    }
  }
}

struct HostPairedViewers: View {
  @ObservedObject private var host = HostService.shared

  var body: some View {
    let paired = host.pairedViewers()
    if paired.isEmpty {
      Text("No paired viewers yet. Turn on Accept new viewers, then connect from the other Mac.")
        .foregroundStyle(.secondary)
    } else {
      ForEach(paired, id: \.self) { fp in
        LabeledContent {
          Button("Forget") { host.forget(fingerprint: fp) }
        } label: {
          Text(fp).monospaced()
          if host.viewers.contains(where: { $0.fingerprint == fp }) {
            Text("Connected")
          }
        }
      }
    }
  }
}
