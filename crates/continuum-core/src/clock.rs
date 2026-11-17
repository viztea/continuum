use std::sync::OnceLock;
use std::time::Instant;

static EPOCH: OnceLock<Instant> = OnceLock::new();

/// Monotonic microseconds since first use in this process.
///
/// Host and viewer clocks are unrelated; [`ClockSync`] estimates the offset.
pub fn now_us() -> u64 {
  EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
}

#[derive(Clone, Copy, Debug)]
struct Sample {
  rtt_us: u64,
  offset_us: i64
}

/// NTP-style offset estimator. Keeps a window of samples and trusts the one
/// with the lowest RTT (least queueing → least asymmetric delay).
#[derive(Debug, Default)]
pub struct ClockSync {
  samples: Vec<Sample>,
  best: Option<Sample>,
  smoothed_rtt_us: Option<u64>
}

const WINDOW: usize = 32;

impl ClockSync {
  /// `t0` local send, `t1` remote receive/send, `t2` local receive.
  pub fn add_sample(&mut self, t0: u64, t1: u64, t2: u64) {
    if t2 < t0 {
      return;
    }
    let rtt_us = t2 - t0;
    let offset_us = t1 as i64 - (t0 as i64 + rtt_us as i64 / 2);
    let s = Sample { rtt_us, offset_us };
    if self.samples.len() == WINDOW {
      self.samples.remove(0);
    }
    self.samples.push(s);
    self.best = self.samples.iter().copied().min_by_key(|s| s.rtt_us);
    self.smoothed_rtt_us = Some(match self.smoothed_rtt_us {
      None => rtt_us,
      Some(prev) => (prev * 7 + rtt_us) / 8
    });
  }

  /// remote_clock - local_clock, in microseconds.
  pub fn offset_us(&self) -> Option<i64> {
    self.best.map(|s| s.offset_us)
  }

  pub fn rtt_us(&self) -> Option<u64> {
    self.smoothed_rtt_us
  }

  pub fn min_rtt_us(&self) -> Option<u64> {
    self.best.map(|s| s.rtt_us)
  }

  /// Convert a timestamp from the local clock into the remote clock.
  pub fn local_to_remote(&self, local_us: u64) -> Option<u64> {
    self
      .offset_us()
      .map(|off| (local_us as i64 + off).max(0) as u64)
  }

  /// Convert a timestamp from the remote clock into the local clock.
  pub fn remote_to_local(&self, remote_us: u64) -> Option<u64> {
    self
      .offset_us()
      .map(|off| (remote_us as i64 - off).max(0) as u64)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn offset_from_symmetric_path() {
    let mut c = ClockSync::default();
    // remote is 1_000_000us ahead; one-way delay 500us each direction.
    c.add_sample(10_000, 1_010_500, 11_000);
    assert_eq!(c.offset_us(), Some(1_000_000));
    assert_eq!(c.remote_to_local(1_020_000), Some(20_000));
  }

  #[test]
  fn prefers_lowest_rtt() {
    let mut c = ClockSync::default();
    c.add_sample(0, 5_000, 8_000); // queued, asymmetric
    c.add_sample(10_000, 10_500, 11_000);
    assert_eq!(c.min_rtt_us(), Some(1_000));
    assert_eq!(c.offset_us(), Some(0));
  }
}
