//! Continuum for Linux: view remote hosts and host this PC, with the same
//! ergonomics as the Mac app.
//!
//! - A home window lists hosts found on the network and recent ones (`ui`,
//!   GPUI).
//! - Each stream opens in its own Wayland window (see `stream`).
//! - Settings has the Mac app's groups, including Hosting.
//! - Hosting runs `continuum-host` as a child process (`host_service`), with a
//!   tray item while it's on (`tray`).
//!
//! `continuum [host[:port]]` connects straight away; `--background` starts
//! in the tray when hosting is on (for the autostart entry).

mod desktop;
mod discovery;
mod host_service;
mod lan;
mod settings;
mod stream;
mod tray;
mod ui;

/// SIGINT/SIGTERM quit like the Quit button (the host is stopped, the
/// stream closed). Blocked here, so every thread inherits the mask, and
/// waited for on one thread. Child processes start with a clean mask.
fn quit_on_signals() {
  // SAFETY: plain signal-mask calls on initialized sets.
  unsafe {
    let mut set: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut set);
    libc::sigaddset(&mut set, libc::SIGINT);
    libc::sigaddset(&mut set, libc::SIGTERM);
    libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    let _ = std::thread::Builder::new()
      .name("signals".into())
      .spawn(move || {
        let mut sig = 0;
        libc::sigwait(&set, &mut sig);
        log::info!("signal {sig}: quitting");
        ui::post(ui::Msg::Quit);
      });
  }
}

/// One app per user: a second one would start a second host on the same
/// port. Returns the lock to hold.
fn single_instance() -> Option<std::fs::File> {
  use std::os::fd::AsRawFd;
  let dir = settings::config_dir();
  let _ = std::fs::create_dir_all(&dir);
  let f = std::fs::File::create(dir.join("linux-app.lock")).ok()?;
  // SAFETY: flock on a file we own.
  let ok = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
  ok.then_some(f)
}

fn main() {
  env_logger::Builder::from_env(
    env_logger::Env::default().default_filter_or("info,zbus=warn,tracing=warn")
  )
  .init();
  let args: Vec<String> = std::env::args().skip(1).collect();
  if args.iter().any(|a| a == "--install-desktop-file") {
    match desktop::install() {
      Ok(p) => println!("installed {}", p.display()),
      Err(e) => {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
      }
    }
    return;
  }
  let background = args.iter().any(|a| a == "--background");
  let address = args.iter().find(|a| !a.starts_with('-')).cloned();

  let Some(_lock) = single_instance() else {
    eprintln!("Continuum is already running (look for it in the tray).");
    std::process::exit(1);
  };

  quit_on_signals();
  // Before GPUI's renderer makes its own Vulkan instance.
  stream::init_vulkan();
  gpui_kit::application()
    .with_assets(gpui_kit::assets::Assets)
    .run(move |cx| ui::start(cx, background, address));
}
