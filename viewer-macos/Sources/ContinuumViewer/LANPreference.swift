import Foundation
import Network

/// Prefer a direct LAN address over a VPN one (Tailscale) for the same host.
/// A name like "archtea" may resolve only to its Tailscale address (MagicDNS),
/// which adds jitter and a WireGuard hop even when both machines share a LAN.
enum LANPreference {
  /// Tailscale's CGNAT range (100.64.0.0/10) or its IPv6 ULA (fd7a:115c:a1e0::/48).
  static func isVPN(_ ip: String) -> Bool {
    if let v4 = IPv4Address(ip) {
      let b = [UInt8](v4.rawValue)
      return b[0] == 100 && b[1] & 0xC0 == 64
    }
    if let v6 = IPv6Address(ip) {
      return [UInt8](v6.rawValue).starts(with: [0xfd, 0x7a, 0x11, 0x5c, 0xa1, 0xe0])
    }
    return false
  }

  /// "host:port" / "[v6]:port" → (host, port).
  static func split(_ address: String) -> (host: String, port: String) {
    if address.hasPrefix("["), let close = address.firstIndex(of: "]") {
      let host = String(address[address.index(after: address.startIndex)..<close])
      let rest = address[address.index(after: close)...]
      return (host, rest.hasPrefix(":") ? String(rest.dropFirst()) : "9870")
    }
    guard let colon = address.lastIndex(of: ":") else { return (address, "9870") }
    return (String(address[..<colon]), String(address[address.index(after: colon)...]))
  }

  static func join(_ host: String, _ port: String) -> String {
    host.contains(":") ? "[\(host)]:\(port)" : "\(host):\(port)"
  }

  /// Numeric addresses for `host`, IPv4 first (blocking: call off the main thread).
  static func resolve(_ host: String) -> [String] {
    var hints = addrinfo(
      ai_flags: AI_ADDRCONFIG, ai_family: AF_UNSPEC, ai_socktype: SOCK_DGRAM, ai_protocol: 0,
      ai_addrlen: 0, ai_canonname: nil, ai_addr: nil, ai_next: nil)
    var res: UnsafeMutablePointer<addrinfo>?
    guard getaddrinfo(host, nil, &hints, &res) == 0, let first = res else { return [] }
    defer { freeaddrinfo(first) }
    var v4: [String] = [], v6: [String] = []
    var p: UnsafeMutablePointer<addrinfo>? = first
    while let ai = p {
      var buf = [CChar](repeating: 0, count: Int(NI_MAXHOST))
      if getnameinfo(ai.pointee.ai_addr, ai.pointee.ai_addrlen, &buf, socklen_t(buf.count), nil, 0, NI_NUMERICHOST) == 0 {
        let s = String(cString: buf).split(separator: "%").first.map(String.init) ?? ""
        if ai.pointee.ai_family == AF_INET { v4.append(s) } else { v6.append(s) }
      }
      p = ai.pointee.ai_next
    }
    var seen = Set<String>()
    return (v4 + v6).filter { seen.insert($0).inserted }
  }

  /// Host-key fingerprint pinned for `label` in the viewer's known_hosts
  /// (same format as the host's TXT "fp": first 8 key bytes, grouped hex).
  static func pinnedFingerprint(label: String) -> String? {
    let url = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
      .appendingPathComponent("continuum/known_hosts")
    guard let text = try? String(contentsOf: url, encoding: .utf8) else { return nil }
    for line in text.split(separator: "\n") {
      let parts = line.split(separator: " ")
      guard parts.count == 2, parts[0] == label, parts[1].count >= 16 else { continue }
      let hex = Array(parts[1].prefix(16))
      return stride(from: 0, to: 16, by: 4).map { String(hex[$0..<$0 + 4]) }.joined(separator: "-")
    }
    return nil
  }

  /// The address to dial for `address`: unchanged unless it only reaches the
  /// host over a VPN and a direct path is known.
  @MainActor
  static func choose(_ address: String, discovery: Discovery) async -> String {
    let (host, port) = split(address)
    let addrs = await Task.detached { resolve(host) }.value
    guard !addrs.isEmpty, addrs.contains(where: isVPN) else { return address }
    // The name also has a LAN address: use it.
    if let lan = addrs.first(where: { !isVPN($0) }) {
      NSLog("continuum: %@ → %@ (LAN instead of VPN)", address, lan)
      return join(lan, port)
    }
    // Only a VPN address: find the same host (by pinned key) on Bonjour.
    guard let fp = pinnedFingerprint(label: address) else { return address }
    discovery.start()
    for _ in 0..<15 where !discovery.hosts.contains(where: { $0.fingerprint == fp }) {
      try? await Task.sleep(for: .milliseconds(100))
    }
    guard let match = discovery.hosts.first(where: { $0.fingerprint == fp }),
      let resolved = await Discovery.resolve(match.endpoint, timeout: 2),
      !isVPN(split(resolved).host)
    else { return address }
    NSLog("continuum: %@ → %@ (same host on the LAN, via Bonjour)", address, resolved)
    return resolved
  }
}
