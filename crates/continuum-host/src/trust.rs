//! Allow-list of viewer static keys (`~/.config/continuum/viewers`, one hex
//! key per line).

use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::Result;
use continuum_core::crypto::fingerprint;

pub struct TrustStore {
  path: PathBuf,
  keys: HashSet<[u8; 32]>,
  pair: bool,
  trust_any: bool
}

fn to_hex(k: &[u8]) -> String {
  k.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(s: &str) -> Option<[u8; 32]> {
  let s = s.trim();
  if s.len() != 64 {
    return None;
  }
  let mut out = [0u8; 32];
  for (i, o) in out.iter_mut().enumerate() {
    *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
  }
  Some(out)
}

impl TrustStore {
  pub fn load(path: PathBuf, pair: bool, trust_any: bool) -> Result<Self> {
    let keys = std::fs::read_to_string(&path)
      .map(|s| s.lines().filter_map(from_hex).collect())
      .unwrap_or_default();
    let store = Self { path, keys, pair, trust_any };
    log::info!(
      "{} trusted viewer(s){}",
      store.keys.len(),
      if pair {
        "; pairing mode: new viewers will be remembered"
      } else {
        ""
      }
    );
    if trust_any {
      log::warn!("--trust-any: accepting every viewer");
    }
    Ok(store)
  }

  pub fn admit(&mut self, key: &[u8; 32]) -> bool {
    let fp = fingerprint(key);
    if self.keys.contains(key) {
      return true;
    }
    if self.trust_any {
      log::warn!("admitting untrusted viewer {fp} (--trust-any)");
      return true;
    }
    if self.pair {
      self.keys.insert(*key);
      if let Err(e) = self.save() {
        log::error!("saving {}: {e}", self.path.display());
      }
      log::info!("paired new viewer {fp}");
      return true;
    }
    log::warn!("rejected unknown viewer {fp}; restart the host with --pair to accept it");
    false
  }

  fn save(&self) -> std::io::Result<()> {
    if let Some(dir) = self.path.parent() {
      std::fs::create_dir_all(dir)?;
    }
    let body: String = self.keys.iter().map(|k| to_hex(k) + "\n").collect();
    std::fs::write(&self.path, body)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn hex_roundtrip() {
    let k = [0xabu8; 32];
    assert_eq!(from_hex(&to_hex(&k)), Some(k));
    assert_eq!(from_hex("zz"), None);
  }
}
