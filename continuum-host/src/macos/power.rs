//! Keep the display awake for a viewer. ScreenCaptureKit lists no displays
//! while they sleep, and a sleeping display sends no frames. Capture itself
//! only runs while a viewer is connected (and a few seconds after).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use objc2_core_foundation::CFString;
use objc2_io_kit::{
  IOPMAssertionCreateWithName, IOPMAssertionDeclareUserActivity, IOPMAssertionID,
  IOPMAssertionRelease, IOPMUserActiveType, kIOPMAssertionLevelOn
};

use super::capture::Capture;
use crate::capture::StreamHooks;

/// Wake the display now, as remote user activity does.
pub fn wake_display() {
  let name = CFString::from_static_str("Continuum viewer connected");
  let mut id: IOPMAssertionID = 0;
  let r =
    unsafe { IOPMAssertionDeclareUserActivity(Some(&name), IOPMUserActiveType::Remote, &mut id) };
  if r == 0 {
    // The activity itself wakes the display; the assertion it returns
    // times out on its own, release it anyway.
    IOPMAssertionRelease(id);
  } else {
    log::debug!("IOPMAssertionDeclareUserActivity: {r:#x}");
  }
}

/// Capture keeps running this long after the last viewer leaves, so a
/// quick reconnect doesn't wait for it to start again.
const IDLE_GRACE: Duration = Duration::from_secs(5);

/// Holds the display awake while a viewer watches, restarts capture that
/// stopped while the display slept, and pauses capture while nobody watches.
pub struct KeepAwake {
  assertion: Mutex<Option<IOPMAssertionID>>,
  capture: Arc<Capture>
}

impl KeepAwake {
  pub fn start(capture: Arc<Capture>) -> Arc<Self> {
    let this = Arc::new(Self {
      assertion: Mutex::new(None),
      capture: capture.clone()
    });
    let spawned = std::thread::Builder::new()
      .name("capture-watch".into())
      .spawn(move || {
        let mut watched_at = Instant::now();
        loop {
          if capture.watched() {
            watched_at = Instant::now();
            // Normally done already when the viewer connected.
            capture.resume();
            if capture.any_stopped() {
              wake_display();
              std::thread::sleep(Duration::from_millis(300));
              capture.restart_stopped();
            }
          } else if watched_at.elapsed() >= IDLE_GRACE {
            capture.pause();
          }
          std::thread::sleep(Duration::from_millis(500));
        }
      });
    if let Err(e) = spawned {
      log::warn!("capture watchdog: {e}");
    }
    this
  }
}

impl StreamHooks for KeepAwake {
  fn streaming(&self, display: Option<u32>) {
    let mut a = self.assertion.lock().unwrap();
    match (display, *a) {
      (Some(_), None) => {
        wake_display();
        let kind = CFString::from_static_str("PreventUserIdleDisplaySleep");
        let name = CFString::from_static_str("Continuum: a viewer is watching this screen");
        let mut id: IOPMAssertionID = 0;
        let r = unsafe {
          IOPMAssertionCreateWithName(Some(&kind), kIOPMAssertionLevelOn, Some(&name), &mut id)
        };
        if r == 0 {
          log::info!("keeping the display awake while streaming");
          *a = Some(id);
        } else {
          log::warn!("can't keep the display awake: IOReturn {r:#x}");
        }
      }
      (None, Some(id)) => {
        IOPMAssertionRelease(id);
        *a = None;
        log::info!("display may sleep again");
      }
      _ => {}
    }
    drop(a);
    if display.is_some() {
      // After waking the display: a paused capture starts again.
      self.capture.resume();
    }
  }
}
