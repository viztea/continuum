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

  /// Sorted by name.
  pub fn hosts(&self) -> Vec<Host> {
    self.hosts.lock().unwrap().values().cloned().collect()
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
  fn names() {
    assert_eq!(instance_name("Desk PC._continuum._udp.local."), "Desk PC");
  }
}
