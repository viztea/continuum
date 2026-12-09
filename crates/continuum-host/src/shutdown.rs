//! Clean exit on SIGTERM/SIGINT (`systemctl stop`, Ctrl-C): registered
//! restores run first (VRR policy, windows moved to the virtual display),
//! so stopping the host leaves the desktop as it found it.
//!
//! A panic on any thread exits the same way (code 101): a host whose `net`
//! thread died would otherwise keep advertising with no viewer able to
//! connect. The supervisor (systemd, the Mac app) then starts a fresh one.

use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

type Hook = Box<dyn FnOnce() + Send>;
static HOOKS: Mutex<Vec<Hook>> = Mutex::new(Vec::new());

/// Some thread has started [`exit`].
static EXITING: AtomicBool = AtomicBool::new(false);
thread_local! {
  /// This thread is inside [`exit`] (a hook panicked, or called it again).
  static EXITING_HERE: Cell<bool> = const { Cell::new(false) };
}

/// Hooks that take longer than this are abandoned: a panicking thread
/// still holds its locks, and a hook waiting on one would hang the exit.
const HOOKS_TIMEOUT: Duration = Duration::from_secs(5);

/// Run `f` when the host is asked to exit.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn on_exit(f: impl FnOnce() + Send + 'static) {
  HOOKS
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .push(Box::new(f));
}

/// Call first in `main`, before any other thread exists: the signals are
/// blocked everywhere and taken by one thread with `sigwait`.
#[cfg(unix)]
pub fn install() {
  // SAFETY: plain libc signal-mask calls on a local sigset.
  unsafe {
    let mut set: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut set);
    libc::sigaddset(&mut set, libc::SIGTERM);
    libc::sigaddset(&mut set, libc::SIGINT);
    libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    let _ = std::thread::Builder::new()
      .name("signals".into())
      .spawn(move || {
        let mut sig = 0;
        libc::sigwait(&set, &mut sig);
        log::info!("signal {sig}: cleaning up");
        exit(0);
      });
  }
}

#[cfg(not(unix))]
pub fn install() {}

/// A panic on any thread logs it (thread, message, location), prints the
/// default report, then [`exit`]s with 101 so the exit hooks run and the
/// supervisor restarts the host.
pub fn install_panic_hook() {
  let default = std::panic::take_hook();
  std::panic::set_hook(Box::new(move |info| {
    let thread = std::thread::current();
    let payload = info.payload();
    let msg = payload
      .downcast_ref::<&str>()
      .copied()
      .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
      .unwrap_or("Box<dyn Any>");
    let at = info
      .location()
      .map_or_else(|| "?".to_string(), |l| l.to_string());
    log::error!(
      "thread '{}' panicked at {at}: {msg}; exiting",
      thread.name().unwrap_or("<unnamed>")
    );
    default(info);
    exit(101);
  }));
}

/// Run the exit hooks and end the process with `code`. `_exit`, not
/// `exit`: C atexit handlers (CUDA, NVENC, PipeWire, the NVIDIA GL driver)
/// can deadlock or crash against threads still using them.
///
/// Runs once: called again on the same thread (a hook panicked) it ends
/// the process at once; on another thread it waits for the first call to.
pub fn exit(code: i32) -> ! {
  if EXITING_HERE.try_with(|e| e.replace(true)).unwrap_or(true) {
    hard_exit(code);
  }
  if EXITING.swap(true, Ordering::SeqCst) {
    loop {
      std::thread::park();
    }
  }
  let _ = std::thread::Builder::new()
    .name("exit-timeout".into())
    .spawn(move || {
      std::thread::sleep(HOOKS_TIMEOUT);
      log::error!("exit hooks still running after {HOOKS_TIMEOUT:?}; exiting anyway");
      hard_exit(code);
    });
  // The lock is held only to take the hooks, never while they run.
  let hooks = std::mem::take(&mut *HOOKS.lock().unwrap_or_else(|e| e.into_inner()));
  for h in hooks {
    h();
  }
  hard_exit(code)
}

fn hard_exit(code: i32) -> ! {
  // _exit skips Rust's own flush too.
  use std::io::Write;
  let _ = std::io::stdout().flush();
  let _ = std::io::stderr().flush();
  // SAFETY: ends the process without running atexit handlers.
  unsafe { libc::_exit(code) }
}

/// With `CONTINUUM_EXIT_WITH_PARENT` set (the Mac app sets it), exit
/// cleanly once the process that started the host is gone. A host left
/// behind by an app that was force-quit or crashed kept UDP 9870, and the
/// next one failed with "binding UDP socket".
#[cfg(unix)]
pub fn exit_with_parent() {
  if std::env::var_os("CONTINUUM_EXIT_WITH_PARENT").is_none() {
    return;
  }
  // SAFETY: getppid has no preconditions.
  let parent = unsafe { libc::getppid() };
  let _ = std::thread::Builder::new()
    .name("parent-watch".into())
    .spawn(move || {
      loop {
        std::thread::sleep(std::time::Duration::from_millis(500));
        // Reparented (to launchd/init): the parent has exited.
        if unsafe { libc::getppid() } != parent {
          log::info!("parent process {parent} exited: stopping");
          exit(0);
        }
      }
    });
}

#[cfg(not(unix))]
pub fn exit_with_parent() {}
