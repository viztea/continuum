//! Clean exit on SIGTERM/SIGINT (`systemctl stop`, Ctrl-C): registered
//! restores run first (VRR policy, windows moved to the virtual display),
//! so stopping the host leaves the desktop as it found it.

use std::sync::Mutex;

type Hook = Box<dyn FnOnce() + Send>;
static HOOKS: Mutex<Vec<Hook>> = Mutex::new(Vec::new());

/// Run `f` when the host is asked to exit.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn on_exit(f: impl FnOnce() + Send + 'static) {
  HOOKS.lock().unwrap().push(Box::new(f));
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

/// Run the exit hooks and end the process with `code`. `_exit`, not
/// `exit`: C atexit handlers (CUDA, NVENC, PipeWire, the NVIDIA GL driver)
/// can deadlock or crash against threads still using them.
pub fn exit(code: i32) -> ! {
  let hooks = std::mem::take(&mut *HOOKS.lock().unwrap());
  for h in hooks {
    h();
  }
  // _exit skips Rust's own flush too.
  use std::io::Write;
  let _ = std::io::stdout().flush();
  let _ = std::io::stderr().flush();
  // SAFETY: ends the process without running atexit handlers.
  unsafe { libc::_exit(code) }
}

#[cfg(not(unix))]
pub fn install() {}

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
