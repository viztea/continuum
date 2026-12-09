//! Finds hosts advertising `_continuum._udp` on the LAN (mDNS), with the
//! host-key fingerprint from their TXT record.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent};

const SERVICE: &str = "_continuum._udp.local.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
  pub name: String,
  pub fingerprint: Option<String>,
  /// IPv4 first.
  pub addresses: Vec<IpAddr>,
  pub port: u16
}

impl Host {
  /// "ip:port" to dial, IPv4 preferred.
  pub fn dial(&self) -> Option<String> {
    self.addresses.first().map(|ip| match ip {
      IpAddr::V4(a) => format!("{a}:{}", self.port),
      IpAddr::V6(a) => format!("[{a}]:{}", self.port)
    })
  }
}

pub struct Discovery {
  hosts: Arc<Mutex<BTreeMap<String, Host>>>,
  stop: Arc<AtomicBool>
}

impl Discovery {
  /// Browse in the background; `changed` runs (on the browse thread) when
  /// the list changes.
  pub fn start(changed: impl Fn() + Send + 'static) -> Self {
    let hosts = Arc::new(Mutex::new(BTreeMap::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let (h, s) = (hosts.clone(), stop.clone());
    let _ = std::thread::Builder::new()
      .name("discovery".into())
      .spawn(move || {
        if let Err(e) = browse(&h, &s, &changed) {
          log::warn!("mDNS discovery: {e}");
        }
      });
    Self { hosts, stop }
  }

  /// Sorted by name. A host advertised on several interfaces (each
  /// advertisement after the first renamed "name (n)") is listed once, by
  /// its key fingerprint, with every address.
  pub fn hosts(&self) -> Vec<Host> {
    let subnets = local_subnets();
    merge(self.hosts.lock().unwrap().values().cloned(), &subnets)
  }
}

impl Drop for Discovery {
  fn drop(&mut self) {
    self.stop.store(true, Ordering::Relaxed);
  }
}

fn browse(
  hosts: &Mutex<BTreeMap<String, Host>>, stop: &AtomicBool, changed: &dyn Fn()
) -> mdns_sd::Result<()> {
  let daemon = ServiceDaemon::new()?;
  let rx = daemon.browse(SERVICE)?;
  while !stop.load(Ordering::Relaxed) {
    let Ok(event) = rx.recv_timeout(Duration::from_millis(500)) else {
      continue;
    };
    match event {
      ServiceEvent::ServiceResolved(info) => {
        let name = instance_name(&info.fullname);
        let mut addresses: Vec<IpAddr> = info
          .get_addresses()
          .iter()
          .map(|a| a.to_ip_addr())
          .collect();
        addresses.sort_by_key(|a| (a.is_ipv6(), *a));
        let host = Host {
          name: name.clone(),
          fingerprint: info.get_property_val_str("fp").map(str::to_string),
          addresses,
          port: info.get_port()
        };
        let mut map = hosts.lock().unwrap();
        if map.get(&name) != Some(&host) {
          map.insert(name, host);
          drop(map);
          changed();
        }
      }
      ServiceEvent::ServiceRemoved(_, fullname) => {
        let removed = hosts
          .lock()
          .unwrap()
          .remove(&instance_name(&fullname))
          .is_some();
        if removed {
          changed();
        }
      }
      _ => {}
    }
  }
  let _ = daemon.shutdown();
  Ok(())
}

/// One entry per fingerprint (entries without one stay as they are): the
/// shortest name, all addresses, best first ([`rank`]).
fn merge(hosts: impl Iterator<Item = Host>, subnets: &[(u32, u32)]) -> Vec<Host> {
  let mut out: Vec<Host> = Vec::new();
  for h in hosts {
    let same = out
      .iter_mut()
      .find(|o| o.fingerprint.is_some() && o.fingerprint == h.fingerprint);
    match same {
      Some(o) => {
        if h.name.len() < o.name.len() {
          o.name = h.name.clone();
        }
        for a in h.addresses {
          if !o.addresses.contains(&a) {
            o.addresses.push(a);
          }
        }
      }
      None => out.push(h)
    }
  }
  for h in &mut out {
    h.addresses.sort_by_key(|a| (rank(*a, subnets), *a));
  }
  out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
  out
}

/// Lower is better: IPv4 on one of this PC's subnets, other IPv4, IPv6,
/// then VPN addresses.
fn rank(a: IpAddr, subnets: &[(u32, u32)]) -> u8 {
  if crate::lan::is_vpn(a) {
    return 3;
  }
  match a {
    IpAddr::V4(v4) => {
      let ip = u32::from(v4);
      if subnets.iter().any(|&(net, mask)| ip & mask == net & mask) {
        0
      } else {
        1
      }
    }
    IpAddr::V6(_) => 2
  }
}

/// (address, netmask) of this PC's IPv4 interfaces that are up.
fn local_subnets() -> Vec<(u32, u32)> {
  let mut out = Vec::new();
  let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
  // SAFETY: getifaddrs/freeifaddrs pair; the list is only read in between.
  unsafe {
    if libc::getifaddrs(&mut list) != 0 {
      return out;
    }
    let mut p = list;
    while !p.is_null() {
      let ifa = &*p;
      p = ifa.ifa_next;
      if ifa.ifa_addr.is_null() ||
        ifa.ifa_netmask.is_null() ||
        ifa.ifa_flags & libc::IFF_UP as u32 == 0 ||
        ifa.ifa_flags & libc::IFF_LOOPBACK as u32 != 0 ||
        (*ifa.ifa_addr).sa_family as i32 != libc::AF_INET
      {
        continue;
      }
      let addr = &*(ifa.ifa_addr as *const libc::sockaddr_in);
      let mask = &*(ifa.ifa_netmask as *const libc::sockaddr_in);
      out.push((
        u32::from_be(addr.sin_addr.s_addr),
        u32::from_be(mask.sin_addr.s_addr)
      ));
    }
    libc::freeifaddrs(list);
  }
  out
}

/// "Desk PC._continuum._udp.local." → "Desk PC".
fn instance_name(fullname: &str) -> String {
  fullname
    .strip_suffix(&format!(".{SERVICE}"))
    .unwrap_or(fullname)
    .replace("\\ ", " ")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn merges_by_fingerprint() {
    let host = |name: &str, fp: Option<&str>, ip: &str| Host {
      name: name.into(),
      fingerprint: fp.map(Into::into),
      addresses: vec![ip.parse().unwrap()],
      port: 9870
    };
    let lan = (u32::from(std::net::Ipv4Addr::new(10, 0, 0, 1)), 0xffff_ff00);
    let merged = merge(
      [
        host("pc (2)", Some("ab"), "172.22.0.1"),
        host("pc", Some("ab"), "10.0.0.60"),
        host("other", None, "10.0.0.7"),
        host("other (2)", None, "10.0.0.8")
      ]
      .into_iter(),
      &[lan]
    );
    assert_eq!(merged.len(), 3);
    let pc = merged.iter().find(|h| h.fingerprint.is_some()).unwrap();
    assert_eq!(pc.name, "pc");
    assert_eq!(pc.dial().as_deref(), Some("10.0.0.60:9870"));
  }

  #[test]
  fn names() {
    assert_eq!(instance_name("Desk PC._continuum._udp.local."), "Desk PC");
  }
}
