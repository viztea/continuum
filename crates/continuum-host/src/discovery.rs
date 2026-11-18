//! LAN discovery: advertise `_continuum._udp` over mDNS with the host key
//! fingerprint in TXT so viewers can show/verify it before connecting.
//!
//! The advertisement must go away when the host does: a record left behind
//! makes the next start see its own name as taken and rename itself
//! ("name-2", "name-3", ...). On macOS the system's responder
//! (mDNSResponder, through `DNSServiceRegister`) owns the registration and
//! withdraws it when the process exits, however it exits; it also answers
//! for the Mac's own hostname, which a second responder in this process
//! would fight over (macOS then renames the Mac itself). Elsewhere a
//! responder in this process (`mdns-sd`) advertises, and withdraws the
//! service on SIGTERM/SIGINT.

use anyhow::Result;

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

/// Keeps the advertisement alive.
pub struct Advert {
  #[cfg(not(target_os = "macos"))]
  _daemon: mdns_sd::ServiceDaemon
}

#[cfg(target_os = "macos")]
pub fn advertise(name: &str, port: u16, fingerprint: &str) -> Result<Advert> {
  dnssd::register(name, port, &[("fp", fingerprint), ("v", "1")])?;
  log::info!("advertising \"{name}\" as {SERVICE_TYPE} on port {port}");
  Ok(Advert {})
}

#[cfg(not(target_os = "macos"))]
pub fn advertise(name: &str, port: u16, fingerprint: &str) -> Result<Advert> {
  use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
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
  let fullname = info.get_fullname().to_string();
  daemon.register(info)?;
  log::info!("advertising \"{name}\" as {SERVICE_TYPE} on port {port}");
  // The process ends with `_exit`, which would skip the goodbye packets.
  let d = daemon.clone();
  crate::shutdown::on_exit(move || {
    if let Ok(rx) = d.unregister(&fullname) {
      let _ = rx.recv_timeout(std::time::Duration::from_millis(500));
    }
  });
  Ok(Advert { _daemon: daemon })
}

/// Network interfaces that are VPN tunnels, by name.
#[cfg(not(target_os = "macos"))]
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

/// Registration with the system's mDNSResponder (`dns_sd.h`, in libSystem;
/// there is no objc2 binding for it).
#[cfg(target_os = "macos")]
mod dnssd {
  use std::ffi::{CStr, CString, c_char, c_void};

  use anyhow::{Result, bail};

  type ServiceRef = *mut c_void;
  type RegisterReply = unsafe extern "C" fn(
    sd: ServiceRef,
    flags: u32,
    error: i32,
    name: *const c_char,
    regtype: *const c_char,
    domain: *const c_char,
    context: *mut c_void
  );

  unsafe extern "C" {
    fn DNSServiceRegister(
      sd: *mut ServiceRef, flags: u32, interface: u32, name: *const c_char, regtype: *const c_char,
      domain: *const c_char, host: *const c_char, port_be: u16, txt_len: u16, txt: *const c_void,
      callback: Option<RegisterReply>, context: *mut c_void
    ) -> i32;
    fn DNSServiceProcessResult(sd: ServiceRef) -> i32;
  }

  unsafe extern "C" fn registered(
    _sd: ServiceRef, _flags: u32, error: i32, name: *const c_char, _regtype: *const c_char,
    _domain: *const c_char, _context: *mut c_void
  ) {
    if error != 0 {
      log::warn!("mDNS registration failed: DNSServiceErrorType {error}");
    } else if !name.is_null() {
      let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
      log::info!("registered on the local network as \"{name}\"");
    }
  }

  /// TXT record data: each `key=value` prefixed by its length.
  pub fn txt(props: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in props {
      let item = format!("{k}={v}");
      let n = item.len().min(255);
      out.push(n as u8);
      out.extend_from_slice(&item.as_bytes()[..n]);
    }
    out
  }

  /// Register the service; it lasts until the process exits.
  pub fn register(name: &str, port: u16, props: &[(&str, &str)]) -> Result<()> {
    let name = CString::new(name)?;
    let regtype = CString::new("_continuum._udp")?;
    let txt = txt(props);
    let mut sd: ServiceRef = std::ptr::null_mut();
    let err = unsafe {
      DNSServiceRegister(
        &mut sd,
        0,
        0,
        name.as_ptr(),
        regtype.as_ptr(),
        std::ptr::null(),
        std::ptr::null(),
        port.to_be(),
        txt.len() as u16,
        txt.as_ptr().cast(),
        Some(registered),
        std::ptr::null_mut()
      )
    };
    if err != 0 {
      bail!("DNSServiceRegister: error {err}");
    }
    // Deliver the reply (and later conflict renames) to `registered`. The
    // reference is never deallocated: mDNSResponder withdraws the service
    // when this process's connection closes.
    let sd = sd as usize;
    std::thread::Builder::new()
      .name("mdns".into())
      .spawn(move || while unsafe { DNSServiceProcessResult(sd as ServiceRef) } == 0 {})?;
    Ok(())
  }

  #[cfg(test)]
  mod tests {
    #[test]
    fn txt_is_length_prefixed() {
      assert_eq!(super::txt(&[("fp", "ab"), ("v", "1")]), b"\x05fp=ab\x03v=1");
    }
  }
}
