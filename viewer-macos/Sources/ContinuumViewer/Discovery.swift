import Foundation
import Network

/// Finds hosts advertising `_continuum._udp` on the LAN (Bonjour), with the
/// host-key fingerprint from their TXT record.
@MainActor
final class Discovery: ObservableObject {
  struct Host: Identifiable, Hashable {
    let name: String
    let fingerprint: String?
    let endpoint: NWEndpoint
    var id: String { name }
  }

  @Published private(set) var hosts: [Host] = []
  @Published private(set) var failed: String?
  private var browser: NWBrowser?

  func start() {
    guard browser == nil else { return }
    let browser = NWBrowser(
      for: .bonjourWithTXTRecord(type: "_continuum._udp", domain: nil), using: .udp)
    browser.browseResultsChangedHandler = { [weak self] results, _ in
      let hosts = results.compactMap { r -> Host? in
        guard case .service(let name, _, _, _) = r.endpoint else { return nil }
        var fp: String?
        if case .bonjour(let txt) = r.metadata { fp = txt["fp"] }
        return Host(name: name, fingerprint: fp, endpoint: r.endpoint)
      }
      .sorted { $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending }
      MainActor.assumeIsolated { self?.hosts = hosts }
    }
    browser.stateUpdateHandler = { [weak self] state in
      MainActor.assumeIsolated {
        switch state {
        case .failed(let e), .waiting(let e): self?.failed = e.localizedDescription
        case .ready: self?.failed = nil
        default: break
        }
      }
    }
    browser.start(queue: .main)
    self.browser = browser
  }

  func stop() {
    browser?.cancel()
    browser = nil
  }

  /// Resolve a Bonjour service to "ip:port" (IPv4 preferred).
  nonisolated static func resolve(_ endpoint: NWEndpoint, timeout: TimeInterval = 4) async -> String? {
    await withCheckedContinuation { (cont: CheckedContinuation<String?, Never>) in
      let params = NWParameters.udp
      if let ip = params.defaultProtocolStack.internetProtocol as? NWProtocolIP.Options {
        ip.version = .v4
      }
      let connection = NWConnection(to: endpoint, using: params)
      let once = Once()
      let finish: @Sendable (String?) -> Void = { result in
        guard once.claim() else { return }
        connection.cancel()
        cont.resume(returning: result)
      }
      connection.stateUpdateHandler = { state in
        switch state {
        case .ready:
          if case .hostPort(let host, let port)? = connection.currentPath?.remoteEndpoint {
            finish(format(host, port))
          } else {
            finish(nil)
          }
        case .failed, .cancelled:
          finish(nil)
        default:
          break
        }
      }
      connection.start(queue: .main)
      DispatchQueue.main.asyncAfter(deadline: .now() + timeout) { finish(nil) }
    }
  }

  nonisolated private static func format(_ host: NWEndpoint.Host, _ port: NWEndpoint.Port) -> String {
    switch host {
    case .ipv4(let a):
      let s = "\(a)".split(separator: "%").first.map(String.init) ?? "\(a)"
      return "\(s):\(port.rawValue)"
    case .ipv6(let a):
      return "[\(a)]:\(port.rawValue)"
    case .name(let n, _):
      return "\(n):\(port.rawValue)"
    @unknown default:
      return "\(host):\(port.rawValue)"
    }
  }
}

/// Thread-safe "first caller wins".
private final class Once: @unchecked Sendable {
  private let lock = NSLock()
  private var done = false
  func claim() -> Bool {
    lock.lock()
    defer { lock.unlock() }
    if done { return false }
    done = true
    return true
  }
}
