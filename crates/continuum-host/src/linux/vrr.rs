//! Variable refresh off on a physical monitor while it's streamed. Under VRR
//! the output's refresh (and so the capture cadence) follows whatever is
//! drawing, which makes frame pacing irregular. The original policy is put
//! back when the viewer switches away, disconnects, or the host exits.

use std::sync::{Arc, Mutex};

use continuum_core::wire::DisplayInfo;

use crate::capture::StreamHooks;

pub struct VrrGuard {
  /// Physical display id → logical position and size (matched to a KScreen
  /// output).
  displays: Vec<(u32, i32, i32, u32, u32)>,
  /// Output we changed, and its original policy.
  changed: Mutex<Option<(String, &'static str)>>
}

/// KScreen's VrrPolicy: 0 never, 1 always, 2 automatic.
fn policy_name(v: u64) -> &'static str {
  match v {
    0 => "never",
    1 => "always",
    _ => "automatic"
  }
}

/// (connector, policy) of the enabled output that is this display: same
/// logical size (either orientation), nearest to its position. Positions
/// alone aren't reliable: the portal reports them as of session start and
/// the layout can move since.
fn output_for(x: i32, y: i32, w: u32, h: u32) -> Option<(String, Option<u64>)> {
  let out = std::process::Command::new("kscreen-doctor")
    .arg("-j")
    .output()
    .map_err(|e| log::warn!("kscreen-doctor -j: {e}"))
    .ok()?;
  let json: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
  let near = |a: f64, b: f64| (a - b).abs() <= 2.0;
  json["outputs"]
    .as_array()?
    .iter()
    .filter(|o| o["enabled"].as_bool() == Some(true))
    .filter_map(|o| {
      let scale = o["scale"].as_f64().unwrap_or(1.0).max(0.1);
      let pw = o["size"]["width"].as_f64()? / scale;
      let ph = o["size"]["height"].as_f64()? / scale;
      let (w, h) = (w as f64, h as f64);
      let fits = (near(pw, w) && near(ph, h)) || (near(pw, h) && near(ph, w));
      if !fits {
        return None;
      }
      let dx = o["pos"]["x"].as_f64()? - x as f64;
      let dy = o["pos"]["y"].as_f64()? - y as f64;
      Some((
        dx * dx + dy * dy,
        o["name"].as_str()?.to_string(),
        o["vrrPolicy"].as_u64()
      ))
    })
    .min_by(|a, b| a.0.total_cmp(&b.0))
    .map(|(_, name, policy)| (name, policy))
}

fn set_policy(output: &str, policy: &str) -> bool {
  std::process::Command::new("kscreen-doctor")
    .arg(format!("output.{output}.vrrpolicy.{policy}"))
    .output()
    .is_ok_and(|o| o.status.success())
}

impl VrrGuard {
  pub fn new(displays: &[DisplayInfo]) -> Arc<VrrGuard> {
    let guard = Arc::new(VrrGuard {
      displays: displays
        .iter()
        .filter(|d| !d.is_virtual)
        .map(|d| (d.id, d.x, d.y, d.width, d.height))
        .collect(),
      changed: Mutex::new(None)
    });
    let g = guard.clone();
    crate::shutdown::on_exit(move || g.restore());
    guard
  }

  fn restore(&self) {
    if let Some((output, policy)) = self.changed.lock().unwrap().take() {
      if set_policy(&output, policy) {
        log::info!("VRR on {output} back to {policy}");
      }
    }
  }
}

impl StreamHooks for VrrGuard {
  fn streaming(&self, display: Option<u32>) {
    let pos = display.and_then(|id| self.displays.iter().find(|d| d.0 == id));
    let target = pos.and_then(|&(_, x, y, w, h)| output_for(x, y, w, h));
    if let (Some(&(id, ..)), None) = (pos, &target) {
      log::warn!("VRR: no KScreen output matches display {id}");
    }
    let same = {
      let g = self.changed.lock().unwrap();
      g.as_ref().map(|c| &c.0) == target.as_ref().map(|t| &t.0)
    };
    if same {
      return;
    }
    self.restore();
    // Outputs without VRR report no policy.
    let Some((output, Some(policy))) = target else {
      return;
    };
    if policy == 0 {
      return; // already off
    }
    if set_policy(&output, "never") {
      log::info!(
        "VRR off on {output} while it's streamed (was {})",
        policy_name(policy)
      );
      *self.changed.lock().unwrap() = Some((output, policy_name(policy)));
    }
  }
}
