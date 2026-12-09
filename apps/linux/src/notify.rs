//! Desktop notifications about hosting (org.freedesktop.Notifications): a
//! viewer started streaming this PC, or an unpaired one was turned away.
//! Each is shown from its own thread; D-Bus calls block.

use notify_rust::{Hint, Notification};

use crate::desktop::APP_ID;

fn base(summary: &str, body: &str) -> Notification {
  let mut n = Notification::new();
  n.appname("Continuum")
    .summary(summary)
    .body(body)
    .icon(APP_ID)
    .hint(Hint::DesktopEntry(APP_ID.into()));
  n
}

/// The host part of "host:port".
fn host(address: &str) -> &str {
  address.rsplit_once(':').map_or(address, |(h, _)| h)
}

/// A viewer connected to this PC.
pub fn viewer_connected(address: &str, fingerprint: &str) {
  let n = base(
    "Someone is viewing this PC",
    &format!(
      "A viewer at {} is streaming this screen (key {fingerprint}).",
      host(address)
    )
  );
  std::thread::spawn(move || {
    if let Err(e) = n.show() {
      log::debug!("notification: {e}");
    }
  });
}

/// An unpaired viewer was turned away; its "Accept new viewers" button
/// runs `accept`.
pub fn viewer_refused(fingerprint: &str, accept: impl FnOnce() + Send + 'static) {
  let mut n = base(
    "A viewer was turned away",
    &format!(
      "It isn't paired with this PC (key {fingerprint}). To pair it, accept new viewers, then \
       connect again from it."
    )
  );
  n.action("accept", "Accept new viewers");
  std::thread::spawn(move || match n.show() {
    Ok(handle) => handle.wait_for_action(|action| {
      if action == "accept" {
        accept();
      }
    }),
    Err(e) => log::debug!("notification: {e}")
  });
}
