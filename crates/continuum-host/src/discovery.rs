//! LAN discovery: advertise `_continuum._udp` over mDNS with the host key
//! fingerprint in TXT so viewers can show/verify it before connecting.

use anyhow::Result;
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};

pub const SERVICE_TYPE: &str = "_continuum._udp.local.";

pub fn default_name() -> String {
  hostname().unwrap_or_else(|| "continuum-host".into())
}

fn hostname() -> Option<String> {
  let mut buf = [0u8; 256];
  let r = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
  if r != 0 {
    return None;
  }
  let end = buf.iter().position(|&b| b == 0)?;
  let name = String::from_utf8_lossy(&buf[..end]);
  Some(name.trim_end_matches(".local").to_string())
}

pub fn advertise(name: &str, port: u16, fingerprint: &str) -> Result<ServiceDaemon> {
  let daemon = ServiceDaemon::new()?;
  // Don't advertise VPN addresses (Tailscale, WireGuard, ...): a viewer on
  // the same LAN would otherwise sometimes resolve the host to its VPN
  // address and take the slower, jitterier path.
  for name in vpn_interfaces() {
    log::debug!("mDNS: not advertising on {name}");
    let _ = daemon.disable_interface(IfKind::Name(name));
  }
  let host = format!(
    "{}.local.",
    hostname().unwrap_or_else(|| "continuum".into())
  );
  let props = [("fp", fingerprint), ("v", "1")];
  let info = ServiceInfo::new(SERVICE_TYPE, name, &host, "", port, &props[..])?.enable_addr_auto();
  daemon.register(info)?;
  log::info!("advertising \"{name}\" as {SERVICE_TYPE} on port {port}");
  Ok(daemon)
}

/// Network interfaces that are VPN tunnels, by name.
fn vpn_interfaces() -> Vec<String> {
  const PREFIXES: [&str; 6] = ["tailscale", "wg", "tun", "zt", "utun", "ts"];
  let Ok(dir) = std::fs::read_dir("/sys/class/net") else {
    return Vec::new();
  };
  dir
    .filter_map(|e| e.ok()?.file_name().into_string().ok())
    .filter(|n| PREFIXES.iter().any(|p| n.starts_with(p)))
    .collect()
}
