//! Priority for the threads frames and input pass through (capture, encode,
//! send, receive, decode, present, input). Under CPU load (a build, a game)
//! a normal thread waits its turn: in a nested-KWin test with 24 busy
//! processes on 12 CPUs, capture → shown p99 rose 19–44 ms over idle and
//! 7–43% of the frames never reached the screen. At SCHED_FIFO 1 it didn't
//! move; at nice −10 it rose 5–10 ms.
//!
//! On Linux: SCHED_FIFO at the lowest real-time priority, directly where
//! RLIMIT_RTPRIO allows, else SCHED_RR through rtkit; else nice −10,
//! directly or through rtkit. `CONTINUUM_REALTIME=nice` stops at the nice
//! level. A real-time thread that keeps a CPU busy (a stuck loop) would
//! starve normal threads there, so a watchdog demotes one that used over
//! 90% of a CPU in a second.
//!
//! On macOS: the user-interactive QoS class, which runs ahead of default
//! work and prefers Apple silicon's performance cores. (Not measured yet.)
//!
//! `CONTINUUM_REALTIME=0` leaves threads alone.

/// Raise the calling thread's scheduling priority. On Linux a watchdog
/// watches it while the returned guard lives: keep it for the thread's
/// lifetime. `what` names the thread in the log.
#[must_use]
pub fn promote(what: &'static str) -> Promotion {
  imp::promote(what)
}

/// Whether threads are promoted at all (`CONTINUUM_REALTIME` isn't `0`).
pub fn enabled() -> bool {
  std::env::var("CONTINUUM_REALTIME").map_or(true, |v| v != "0")
}

/// Log what a thread got: the first in the process at info, the rest at
/// debug.
fn report(what: &str, how: Result<&str, String>) {
  use std::sync::atomic::{AtomicBool, Ordering};
  static LOGGED: AtomicBool = AtomicBool::new(false);
  let line = match how {
    Ok(how) => format!("{what} thread: {how}"),
    Err(why) => format!("{what} thread: normal priority ({why})")
  };
  if LOGGED.swap(true, Ordering::Relaxed) {
    log::debug!("{line}");
  } else {
    log::info!("{line}");
  }
}

#[cfg(target_os = "linux")]
use linux as imp;

#[cfg(target_os = "macos")]
mod imp {
  /// QOS_CLASS_USER_INTERACTIVE (pthread/qos.h).
  const USER_INTERACTIVE: u32 = 0x21;

  unsafe extern "C" {
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
  }

  pub fn promote(what: &'static str) -> super::Promotion {
    if super::enabled() {
      let r = unsafe { pthread_set_qos_class_self_np(USER_INTERACTIVE, 0) };
      super::report(
        what,
        match r {
          0 => Ok("user-interactive QoS"),
          e => Err(std::io::Error::from_raw_os_error(e).to_string())
        }
      );
    }
    super::Promotion {}
  }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
  pub fn promote(_: &'static str) -> super::Promotion {
    super::Promotion {}
  }
}

pub struct Promotion {
  #[cfg(target_os = "linux")]
  tid: Option<i32>
}

#[cfg(target_os = "linux")]
impl Drop for Promotion {
  fn drop(&mut self) {
    if let Some(tid) = self.tid {
      linux::unwatch(tid);
    }
  }
}

#[cfg(target_os = "linux")]
mod linux {
  use std::process::{Command, Stdio};
  use std::sync::atomic::{AtomicU64, Ordering};
  use std::sync::{Mutex, Once, OnceLock};
  use std::time::{Duration, Instant};

  use super::Promotion;

  /// The lowest real-time priority: above every normal thread, below
  /// PipeWire's audio threads (83–88, or 20 through rtkit). KWin runs its
  /// compositor at SCHED_RR 1.
  const PRIORITY: i32 = 1;
  /// Without real-time scheduling.
  const NICE: i32 = -10;
  /// The watchdog demotes a real-time thread that used more of a CPU than
  /// this since its last look.
  const BUSY: f64 = 0.9;

  const RTKIT: [&str; 3] = [
    "org.freedesktop.RealtimeKit1",
    "/org/freedesktop/RealtimeKit1",
    "org.freedesktop.RealtimeKit1"
  ];

  pub fn promote(what: &'static str) -> Promotion {
    if !super::enabled() {
      return Promotion { tid: None };
    }
    let tid = unsafe { libc::gettid() };
    let nice_only = std::env::var("CONTINUUM_REALTIME").is_ok_and(|v| v == "nice");
    let realtime = (!nice_only).then(|| realtime(tid)).flatten();
    super::report(
      what,
      realtime.or_else(|| nice(tid)).ok_or_else(|| {
        "real-time and negative nice levels aren't allowed, and rtkit didn't help".into()
      })
    );
    Promotion { tid: realtime.and_then(|_| watch(tid, what)) }
  }

  fn realtime(tid: libc::pid_t) -> Option<&'static str> {
    let param = libc::sched_param { sched_priority: PRIORITY };
    // Reset on fork: threads and programs started from this one start
    // normal.
    let policy = libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK;
    if unsafe { libc::sched_setscheduler(0, policy, &param) } == 0 {
      return Some("SCHED_FIFO 1");
    }
    // rtkit only serves processes whose hard RLIMIT_RTTIME is within its
    // maximum.
    limit_rttime(rtkit_rttime_max()?);
    rtkit(
      "MakeThreadRealtimeWithPID",
      "ttu",
      tid,
      &PRIORITY.to_string()
    )
    .then_some("SCHED_RR 1 through rtkit")
  }

  fn nice(tid: libc::pid_t) -> Option<&'static str> {
    let param = libc::sched_param { sched_priority: 0 };
    // As above: programs started from this thread start at nice 0.
    unsafe { libc::sched_setscheduler(0, libc::SCHED_OTHER | libc::SCHED_RESET_ON_FORK, &param) };
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, NICE) } == 0 {
      return Some("nice -10");
    }
    rtkit_rttime_max()?;
    rtkit(
      "MakeThreadHighPriorityWithPID",
      "tti",
      tid,
      &NICE.to_string()
    )
    .then_some("nice -10 through rtkit")
  }

  /// Back to normal, nice −10 where allowed. Async-signal-safe.
  fn demote(tid: libc::pid_t) {
    let param = libc::sched_param { sched_priority: 0 };
    unsafe {
      libc::sched_setscheduler(tid, libc::SCHED_OTHER | libc::SCHED_RESET_ON_FORK, &param);
      libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, NICE);
    }
  }

  struct Watched {
    tid: libc::pid_t,
    what: &'static str,
    clock: libc::clockid_t,
    cpu_ns: u64
  }

  static WATCHED: Mutex<Vec<Watched>> = Mutex::new(Vec::new());

  fn cpu_ns(clock: libc::clockid_t) -> Option<u64> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    (unsafe { libc::clock_gettime(clock, &mut ts) } == 0)
      .then(|| ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64)
  }

  /// Watch the calling thread (`tid`) for running away.
  fn watch(tid: libc::pid_t, what: &'static str) -> Option<libc::pid_t> {
    let mut clock: libc::clockid_t = 0;
    if unsafe { libc::pthread_getcpuclockid(libc::pthread_self(), &mut clock) } != 0 {
      return None;
    }
    let cpu_ns = cpu_ns(clock)?;
    WATCHED
      .lock()
      .unwrap()
      .push(Watched { tid, what, clock, cpu_ns });
    static START: Once = Once::new();
    START.call_once(|| {
      let _ = std::thread::Builder::new()
        .name("sched-watchdog".into())
        .spawn(watchdog);
    });
    Some(tid)
  }

  pub fn unwatch(tid: libc::pid_t) {
    WATCHED.lock().unwrap().retain(|w| w.tid != tid);
  }

  fn watchdog() {
    let mut last = Instant::now();
    loop {
      std::thread::sleep(Duration::from_secs(1));
      let secs = last.elapsed().as_secs_f64();
      last = Instant::now();
      WATCHED.lock().unwrap().retain_mut(|w| {
        let Some(ns) = cpu_ns(w.clock) else {
          return false;
        };
        let busy = (ns - w.cpu_ns) as f64 / 1e9 / secs;
        w.cpu_ns = ns;
        if busy <= BUSY {
          return true;
        }
        demote(w.tid);
        log::warn!(
          "{} thread kept {:.0}% of a CPU busy: normal priority from now on",
          w.what,
          busy * 100.0
        );
        false
      });
    }
  }

  /// The soft RLIMIT_RTTIME for the SIGXCPU handler to restore (the kernel
  /// raises it by a second each time it signals).
  static SOFT_US: AtomicU64 = AtomicU64::new(libc::RLIM_INFINITY);

  /// For rtkit: the hard RLIMIT_RTTIME at most `max` (past it, without
  /// sleeping, the kernel kills the process), the soft limit at half of it
  /// (past that, SIGXCPU: the thread is demoted instead).
  fn limit_rttime(max: u64) {
    static HANDLER: Once = Once::new();
    HANDLER.call_once(|| unsafe {
      let mut sa: libc::sigaction = std::mem::zeroed();
      sa.sa_sigaction = on_sigxcpu as extern "C" fn(libc::c_int) as libc::sighandler_t;
      sa.sa_flags = libc::SA_RESTART;
      libc::sigemptyset(&mut sa.sa_mask);
      libc::sigaction(libc::SIGXCPU, &sa, std::ptr::null_mut());
    });
    let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { libc::getrlimit(libc::RLIMIT_RTTIME, &mut lim) } != 0 {
      return;
    }
    lim.rlim_max = lim.rlim_max.min(max);
    lim.rlim_cur = lim.rlim_cur.min(lim.rlim_max / 2);
    SOFT_US.store(lim.rlim_cur, Ordering::Relaxed);
    if unsafe { libc::setrlimit(libc::RLIMIT_RTTIME, &lim) } != 0 {
      log::debug!("RLIMIT_RTTIME: {}", std::io::Error::last_os_error());
    }
  }

  /// A real-time thread ran past the soft RLIMIT_RTTIME (the signal goes to
  /// the thread that did): it carries on as a normal thread. System calls
  /// only, as in any signal handler.
  extern "C" fn on_sigxcpu(_: libc::c_int) {
    unsafe {
      demote(libc::gettid());
      let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
      if libc::getrlimit(libc::RLIMIT_RTTIME, &mut lim) == 0 {
        lim.rlim_cur = SOFT_US.load(Ordering::Relaxed).min(lim.rlim_max);
        libc::setrlimit(libc::RLIMIT_RTTIME, &lim);
      }
      let msg = b"continuum: a real-time thread ran too long without sleeping; \
        it continues at normal priority\n";
      libc::write(2, msg.as_ptr().cast(), msg.len());
    }
  }

  /// rtkit's RTTimeUSecMax, if rtkit answers.
  fn rtkit_rttime_max() -> Option<u64> {
    static MAX: OnceLock<Option<u64>> = OnceLock::new();
    *MAX.get_or_init(|| {
      let out = busctl(&[
        "get-property",
        RTKIT[0],
        RTKIT[1],
        RTKIT[2],
        "RTTimeUSecMax"
      ])?;
      // "x 200000"
      out.split_whitespace().nth(1)?.parse().ok()
    })
  }

  fn rtkit(method: &str, signature: &str, tid: libc::pid_t, value: &str) -> bool {
    let (pid, tid) = (std::process::id().to_string(), tid.to_string());
    // `--`: the nice level is negative.
    busctl(&[
      "call", "--", RTKIT[0], RTKIT[1], RTKIT[2], method, signature, &pid, &tid, value
    ])
    .is_some()
  }

  /// D-Bus through systemd's `busctl` (rtkit's `…WithPID` methods take the
  /// process, so the call can come from another one).
  fn busctl(args: &[&str]) -> Option<String> {
    let out = Command::new("busctl")
      .args(["--system", "--timeout=2"])
      .args(args)
      .stdin(Stdio::null())
      .stderr(Stdio::piped())
      .output();
    match out {
      Ok(o) if o.status.success() => Some(String::from_utf8_lossy(&o.stdout).into_owned()),
      Ok(o) => {
        let err = String::from_utf8_lossy(&o.stderr);
        log::debug!("busctl {}: {}", args.join(" "), err.trim());
        None
      }
      Err(e) => {
        log::debug!("busctl: {e}");
        None
      }
    }
  }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
  use std::time::{Duration, Instant};

  fn policy() -> i32 {
    let policy = unsafe { libc::sched_getscheduler(0) };
    policy & !libc::SCHED_RESET_ON_FORK
  }

  /// Needs real-time scheduling to be allowed (RLIMIT_RTPRIO or rtkit);
  /// passes trivially where it isn't.
  #[test]
  fn a_runaway_realtime_thread_is_demoted() {
    std::thread::spawn(|| {
      let _rt = super::promote("test");
      if policy() == libc::SCHED_OTHER {
        return;
      }
      let start = Instant::now();
      while policy() != libc::SCHED_OTHER {
        assert!(start.elapsed() < Duration::from_secs(5), "still real-time");
      }
    })
    .join()
    .unwrap();
  }
}
