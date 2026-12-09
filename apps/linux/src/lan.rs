//! Prefer a direct LAN address over a VPN one (Tailscale) for the same host.
//! A name may resolve only to its Tailscale address (MagicDNS), which adds
//! jitter and a WireGuard hop even when both machines share a LAN.

use std::net::{IpAddr, ToSocketAddrs};

use crate::discovery::Host;
use crate::settings;

/// Tailscale's CGNAT range (100.64.0.0/10) or its IPv6 ULA
/// (fd7a:115c:a1e0::/48).
pub fn is_vpn(ip: IpAddr) -> bool {
  match ip {
    IpAddr::V4(a) => {
      let o = a.octets();
      o[0] == 100 && o[1] & 0xc0 == 64
    }
    IpAddr::V6(a) => a
      .octets()
      .starts_with(&[0xfd, 0x7a, 0x11, 0x5c, 0xa1, 0xe0])
  }
}

/// "host:port" / "[v6]:port" → (host, port).
pub fn split(address: &str) -> (String, u16) {
  if let Some(rest) = address.strip_prefix('[') &&
    let Some((host, tail)) = rest.split_once(']')
  {
    let port = tail.strip_prefix(':').and_then(|p| p.parse().ok());
    return (host.to_string(), port.unwrap_or(9870));
  }
  match address.rsplit_once(':') {
    Some((h, p)) if !h.contains(':') => (h.to_string(), p.parse().unwrap_or(9870)),
    _ => (address.to_string(), 9870)
  }
}

pub fn join(ip: IpAddr, port: u16) -> String {
  match ip {
    IpAddr::V4(a) => format!("{a}:{port}"),
    IpAddr::V6(a) => format!("[{a}]:{port}")
  }
}

/// Add the default port when missing.
pub fn normalize(address: &str) -> String {
  let a = address.trim();
  let has_port = if a.starts_with('[') {
    a.contains("]:")
  } else {
    a.matches(':').count() == 1
  };
  if has_port || a.is_empty() {
    a.to_string()
  } else if a.contains(':') {
    format!("[{a}]:9870")
  } else {
    format!("{a}:9870")
  }
}

/// Host-key fingerprint pinned for `label` in the viewer's known_hosts (same
/// format as the host's TXT "fp": first 8 key bytes, grouped hex).
pub fn pinned_fingerprint(label: &str) -> Option<String> {
  let text = std::fs::read_to_string(settings::config_dir().join("known_hosts")).ok()?;
  text.lines().find_map(|line| {
    let (l, key) = line.split_once(' ')?;
    (l == label && key.len() >= 16).then(|| {
      (0..4)
        .map(|i| &key[i * 4..i * 4 + 4])
        .collect::<Vec<_>>()
        .join("-")
    })
  })
}

/// The address to dial for `address`: unchanged unless it only reaches the
/// host over a VPN and a direct path is known (blocking: resolves names).
pub fn choose(address: &str, discovered: &[Host]) -> String {
  let (host, port) = split(address);
  let addrs: Vec<IpAddr> = (host.as_str(), port)
    .to_socket_addrs()
    .map(|it| it.map(|a| a.ip()).collect())
    .unwrap_or_default();
  if addrs.is_empty() || !addrs.iter().any(|a| is_vpn(*a)) {
    return address.to_string();
  }
  if let Some(lan) = addrs.iter().find(|a| !is_vpn(**a)) {
    log::info!("{address} → {lan} (LAN instead of VPN)");
    return join(*lan, port);
  }
  // Only a VPN address: find the same host (by pinned key) on mDNS.
  let Some(fp) = pinned_fingerprint(address) else {
    return address.to_string();
  };
  let found = discovered
    .iter()
    .filter(|h| h.fingerprint.as_deref() == Some(fp.as_str()))
    .flat_map(|h| h.addresses.iter().map(move |a| (*a, h.port)))
    .find(|(a, _)| !is_vpn(*a));
  match found {
    Some((ip, p)) => {
      log::info!("{address} → {ip} (same host on the LAN, via mDNS)");
      join(ip, p)
    }
    None => address.to_string()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn vpn_ranges() {
    assert!(is_vpn("100.101.102.103".parse().unwrap()));
    assert!(!is_vpn("100.128.0.1".parse().unwrap()));
    assert!(!is_vpn("192.168.1.2".parse().unwrap()));
    assert!(is_vpn("fd7a:115c:a1e0::1".parse().unwrap()));
  }

  #[test]
  fn addresses() {
    assert_eq!(split("pc:1234"), ("pc".into(), 1234));
    assert_eq!(split("[::1]:99"), ("::1".into(), 99));
    assert_eq!(normalize("pc"), "pc:9870");
    assert_eq!(normalize("pc:1"), "pc:1");
    assert_eq!(normalize("::1"), "[::1]:9870");
    assert_eq!(normalize("[::1]:5"), "[::1]:5");
  }
}
