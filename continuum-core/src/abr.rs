//! Adaptive bitrate: an AIMD controller driven by the viewer's ~200 ms
//! feedback (datagram loss and capture → received delay).
//!
//! - **Congestion** is loss in two of the last three windows, or queueing delay
//!   (delay above its recent minimum) past 20 ms for two windows in a row. A
//!   single lossy window is treated as a Wi-Fi blackout (AWDL, a scan), which
//!   no bitrate fixes, and ignored.
//! - On congestion the target drops to 0.7× a base: the target, lowered to 1.2×
//!   the rate actually sent but never below half the target. NVENC's CBR sends
//!   well under target on easy content, so cutting the target alone may change
//!   nothing; but an idle desktop (sending ~nothing) mustn't collapse the
//!   target to the floor on one burst either.
//! - After a calm second it climbs back 3% of the ceiling per second: floor to
//!   ceiling takes ~20 s, so a marginal link isn't probed into collapse.
//! - Smoothed loss also sets the FEC parity ratio.

use std::collections::VecDeque;

/// One feedback window as the controller sees it.
#[derive(Clone, Copy, Debug)]
pub struct Report {
  pub now_us: u64,
  /// Datagram loss, 0..=1.
  pub loss: f32,
  /// Mean capture → received delay, if known.
  pub delay_us: Option<u32>,
  /// Video bitrate actually sent over the window (host-measured).
  pub sent_bps: Option<u64>
}

/// How readily the controller treats loss and queueing as congestion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Sensitivity {
  /// Loss over 3% in 2 of the last 3 windows, or over 20 ms of queueing for
  /// 2 windows; cut ×0.7.
  #[default]
  Sensitive,
  /// For flaky Wi-Fi: loss over 8% in 3 of the last 4 windows, or over
  /// 40 ms of queueing for 3 windows; cut ×0.85.
  Relaxed
}

#[derive(Clone, Copy)]
struct Params {
  lossy: f32,
  /// Lossy windows needed among the last `loss_window` (current included).
  loss_needed: u32,
  loss_window: u32,
  queue_us: u32,
  queue_windows: u32,
  decrease: f64
}

impl Sensitivity {
  fn params(self) -> Params {
    match self {
      Sensitivity::Sensitive => Params {
        lossy: 0.03,
        loss_needed: 2,
        loss_window: 3,
        queue_us: 20_000,
        queue_windows: 2,
        decrease: 0.7
      },
      Sensitivity::Relaxed => Params {
        lossy: 0.08,
        loss_needed: 3,
        loss_window: 4,
        queue_us: 40_000,
        queue_windows: 3,
        decrease: 0.85
      }
    }
  }
}

const BLACKOUT_LOSS: f32 = 0.5;
const CALM_QUEUE_US: u32 = 8_000;
const DECREASE_HOLD_US: u64 = 400_000;
const INCREASE_EVERY_US: u64 = 1_000_000;
const INCREASE_STEP: f64 = 0.03;
/// Delay baseline: the minimum over this long.
const BASELINE_US: u64 = 30_000_000;
/// Cuts start from at most this multiple of the rate actually sent.
const CUT_FROM_SENT: f64 = 1.2;
/// ...but from at least this fraction of the target.
const CUT_MIN_BASE: f64 = 0.5;

pub struct RateController {
  params: Params,
  max: u64,
  min: u64,
  target: u64,
  /// Bit 0: latest window lossy, bit 1: the one before, ...
  lossy_history: u8,
  queued_windows: u32,
  delays: VecDeque<(u64, u32)>,
  last_decrease_us: u64,
  calm_since_us: Option<u64>,
  loss_ewma: f32
}

impl RateController {
  /// Starts at the ceiling; the floor is a tenth of it (at least 2 Mbps).
  pub fn new(max_bps: u64) -> Self {
    Self::with_sensitivity(max_bps, Sensitivity::default())
  }

  pub fn with_sensitivity(max_bps: u64, sensitivity: Sensitivity) -> Self {
    let min = (max_bps / 10).max(2_000_000).min(max_bps);
    Self {
      params: sensitivity.params(),
      max: max_bps,
      min,
      target: max_bps,
      lossy_history: 0,
      queued_windows: 0,
      delays: VecDeque::new(),
      last_decrease_us: 0,
      calm_since_us: None,
      loss_ewma: 0.0
    }
  }

  pub fn target(&self) -> u64 {
    self.target
  }

  /// FEC parity as a fraction of data shards: 10% plus 1.5× smoothed loss,
  /// capped at 40%.
  pub fn fec_ratio(&self) -> f32 {
    (0.10 + 1.5 * self.loss_ewma).clamp(0.10, 0.40)
  }

  /// Delay above the recent minimum.
  fn queueing(&mut self, now: u64, delay: Option<u32>) -> Option<u32> {
    let d = delay?;
    while self
      .delays
      .front()
      .is_some_and(|&(t, _)| now.saturating_sub(t) > BASELINE_US)
    {
      self.delays.pop_front();
    }
    // Monotonic deque: the front is the window's minimum.
    while self.delays.back().is_some_and(|&(_, v)| v >= d) {
      self.delays.pop_back();
    }
    self.delays.push_back((now, d));
    Some(d - self.delays.front().unwrap().1)
  }

  /// Feed one report; returns the new target if it changed.
  pub fn update(&mut self, r: Report) -> Option<u64> {
    let now = r.now_us;
    let p = self.params;
    let lossy = r.loss > p.lossy;
    let previous = self.lossy_history;
    self.lossy_history = (self.lossy_history << 1) | lossy as u8;
    // A lone total-loss window is a blackout: don't let it drive FEC up.
    let blackout = r.loss > BLACKOUT_LOSS && previous & 1 == 0;
    if !blackout {
      self.loss_ewma = 0.8 * self.loss_ewma + 0.2 * r.loss.min(1.0);
    }

    let queue = self.queueing(now, r.delay_us);
    self.queued_windows = match queue {
      Some(q) if q > p.queue_us => self.queued_windows + 1,
      _ => 0
    };
    let window_mask = (1u8 << p.loss_window) - 1;
    let persistent_loss = lossy && (self.lossy_history & window_mask).count_ones() >= p.loss_needed;
    let congested = persistent_loss || self.queued_windows >= p.queue_windows;
    let decrease = p.decrease;

    let before = self.target;
    if congested {
      self.calm_since_us = None;
      if now.saturating_sub(self.last_decrease_us) >= DECREASE_HOLD_US {
        let floor = (self.target as f64 * CUT_MIN_BASE) as u64;
        let base = r.sent_bps.map_or(self.target, |s| {
          ((s as f64 * CUT_FROM_SENT) as u64).clamp(floor, self.target)
        });
        self.target = ((base as f64 * decrease) as u64).max(self.min);
        self.last_decrease_us = now;
      }
    } else if !lossy && queue.is_none_or(|q| q < CALM_QUEUE_US) {
      let since = *self.calm_since_us.get_or_insert(now);
      if now.saturating_sub(since) >= INCREASE_EVERY_US {
        let step = ((self.max as f64 * INCREASE_STEP) as u64).max(250_000);
        self.target = (self.target + step).min(self.max);
        self.calm_since_us = Some(now);
      }
    } else {
      self.calm_since_us = None;
    }
    (self.target != before).then_some(self.target)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const MS: u64 = 1000;

  fn run(c: &mut RateController, t: &mut u64, n: usize, loss: f32, delay_us: u32) {
    for _ in 0..n {
      *t += 200 * MS;
      c.update(Report {
        now_us: *t,
        loss,
        delay_us: Some(delay_us),
        sent_bps: None
      });
    }
  }

  #[test]
  fn sustained_loss_backs_off_fast() {
    let mut c = RateController::new(20_000_000);
    let mut t = 0;
    run(&mut c, &mut t, 5, 0.0, 5_000);
    run(&mut c, &mut t, 5, 0.10, 5_000); // 1 s of 10% loss
    assert!(c.target() <= 10_000_000, "{}", c.target());
    assert!(c.fec_ratio() > 0.15);
  }

  #[test]
  fn isolated_blackouts_are_ignored() {
    let mut c = RateController::new(20_000_000);
    let mut t = 0;
    for _ in 0..10 {
      run(&mut c, &mut t, 4, 0.0, 5_000);
      run(&mut c, &mut t, 1, 1.0, 5_000); // AWDL-style total loss, once a second
    }
    assert_eq!(c.target(), 20_000_000);
    assert!(c.fec_ratio() < 0.11);
  }

  #[test]
  fn growing_queue_backs_off_then_recovers_slowly() {
    let mut c = RateController::new(20_000_000);
    let mut t = 0;
    run(&mut c, &mut t, 10, 0.0, 5_000); // baseline 5 ms
    run(&mut c, &mut t, 5, 0.0, 40_000); // +35 ms queue
    let low = c.target();
    assert!(low < 20_000_000);
    run(&mut c, &mut t, 10, 0.0, 5_000); // 2 s calm
    let mid = c.target();
    assert!(mid > low && mid < 20_000_000);
    run(&mut c, &mut t, 200, 0.0, 5_000); // 40 s calm
    assert_eq!(c.target(), 20_000_000);
  }

  #[test]
  fn cuts_bite_even_when_the_encoder_undershoots() {
    let mut c = RateController::new(20_000_000);
    let mut t = 0;
    let feed = |c: &mut RateController, t: &mut u64, n: usize, delay: u32, sent: u64| {
      for _ in 0..n {
        *t += 200 * MS;
        c.update(Report {
          now_us: *t,
          loss: 0.0,
          delay_us: Some(delay),
          sent_bps: Some(sent)
        });
      }
    };
    feed(&mut c, &mut t, 10, 5_000, 4_000_000); // easy content: 4 Mbps of 20
    assert_eq!(c.target(), 20_000_000, "no reason to cut");
    feed(&mut c, &mut t, 3, 40_000, 4_000_000); // a queue builds
    assert_eq!(
      c.target(),
      7_000_000,
      "0.7 × half the target (above 1.2 × 4 Mbps)"
    );
    feed(&mut c, &mut t, 1, 40_000, 4_000_000); // still queueing, 400 ms later
    assert_eq!(
      c.target(),
      3_360_000,
      "0.7 × 1.2 × the 4 Mbps actually sent"
    );
    feed(&mut c, &mut t, 50, 5_000, 2_000_000); // calm: probes up regardless
    assert!(c.target() > 3_360_000);
  }

  #[test]
  fn idle_desktop_doesnt_collapse_on_one_burst() {
    let mut c = RateController::new(20_000_000);
    let mut t = 0;
    let feed = |c: &mut RateController, t: &mut u64, n: usize, delay: u32| {
      for _ in 0..n {
        *t += 200 * MS;
        c.update(Report {
          now_us: *t,
          loss: 0.0,
          delay_us: Some(delay),
          sent_bps: Some(200_000)
        });
      }
    };
    feed(&mut c, &mut t, 10, 5_000);
    feed(&mut c, &mut t, 2, 60_000); // one big change
    assert_eq!(c.target(), 7_000_000);
  }

  fn run_mode(c: &mut RateController, t: &mut u64, n: usize, loss: f32, delay_us: u32) {
    for _ in 0..n {
      *t += 200 * MS;
      c.update(Report {
        now_us: *t,
        loss,
        delay_us: Some(delay_us),
        sent_bps: None
      });
    }
  }

  #[test]
  fn relaxed_rides_out_moderate_loss_and_queueing() {
    let mut c = RateController::with_sensitivity(20_000_000, Sensitivity::Relaxed);
    let mut t = 0;
    run_mode(&mut c, &mut t, 5, 0.0, 5_000);
    run_mode(&mut c, &mut t, 10, 0.05, 5_000); // 5% loss: sensitive would cut
    run_mode(&mut c, &mut t, 10, 0.0, 35_000); // +30 ms queue: also under 40
    assert_eq!(c.target(), 20_000_000);

    let mut s = RateController::new(20_000_000);
    let mut t = 0;
    run_mode(&mut s, &mut t, 5, 0.0, 5_000);
    run_mode(&mut s, &mut t, 10, 0.05, 5_000);
    assert!(s.target() < 20_000_000, "sensitive cuts at 5%");
  }

  #[test]
  fn relaxed_cuts_gently_on_heavy_loss() {
    let mut c = RateController::with_sensitivity(20_000_000, Sensitivity::Relaxed);
    let mut t = 0;
    run_mode(&mut c, &mut t, 5, 0.0, 5_000);
    run_mode(&mut c, &mut t, 2, 0.12, 5_000);
    assert_eq!(c.target(), 20_000_000, "needs 3 lossy windows of 4");
    run_mode(&mut c, &mut t, 1, 0.12, 5_000);
    assert_eq!(c.target(), 17_000_000, "×0.85");
  }

  #[test]
  fn never_below_floor() {
    let mut c = RateController::new(20_000_000);
    let mut t = 0;
    run(&mut c, &mut t, 100, 0.5, 5_000);
    assert_eq!(c.target(), 2_000_000);
  }
}
