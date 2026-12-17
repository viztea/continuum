//! Host clipboard on Wayland through `ext_data_control_v1` (KWin ≥ 6.3,
//! wlroots): read the selection when it changes, and own it when the viewer
//! sends something. No portal round-trip or approval dialog, which matters
//! on a host whose screen may be off. UTF-8 text, or PNG images.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use continuum_core::clipboard::{KIND_PNG, KIND_TEXT, fingerprint, max_size};
use wayland_client::backend::ObjectId;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{
  Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_device_v1::{
  self, ExtDataControlDeviceV1
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
use wayland_protocols::ext::data_control::v1::client::ext_data_control_offer_v1::{
  self, ExtDataControlOfferV1
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_source_v1::{
  self, ExtDataControlSourceV1
};

use crate::capture::clipboard::{ClipboardChannel, Content};

/// Text MIME types, most preferred first.
const TEXT_MIMES: [&str; 5] = [
  "text/plain;charset=utf-8",
  "UTF8_STRING",
  "text/plain",
  "TEXT",
  "STRING"
];
const PNG_MIME: &str = "image/png";

/// MIME types to offer for content of `kind`.
fn mimes_for(kind: u8) -> &'static [&'static str] {
  match kind {
    KIND_PNG => &[PNG_MIME],
    _ => &TEXT_MIMES
  }
}

pub fn start() -> Option<ClipboardChannel> {
  let (local_tx, local_rx) = mpsc::channel();
  let (remote_tx, remote_rx) = mpsc::channel();
  let (ready_tx, ready_rx) = mpsc::channel();
  std::thread::Builder::new()
    .name("clipboard".into())
    .spawn(move || {
      if let Err(e) = run(&local_tx, &remote_rx, &ready_tx) {
        let _ = ready_tx.send(Err(format!("{e:#}")));
      }
    })
    .ok()?;
  match ready_rx.recv_timeout(Duration::from_secs(2)) {
    Ok(Ok(())) => Some(ClipboardChannel { local: local_rx, remote: remote_tx }),
    Ok(Err(e)) => {
      log::info!("clipboard sync unavailable: {e}");
      None
    }
    Err(_) => {
      log::info!("clipboard sync unavailable: no answer from the compositor");
      None
    }
  }
}

#[derive(Default)]
struct State {
  /// MIME types announced per offer.
  mimes: HashMap<ObjectId, Vec<String>>,
  /// Latest selection event, not handled yet (`Some(None)`: cleared).
  selection: Option<Option<ExtDataControlOfferV1>>,
  /// Requests to write our selection out (from `send` events).
  sends: Vec<OwnedFd>,
  cancelled: bool
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
  fn event(
    _: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents,
    _: &Connection, _: &QueueHandle<Self>
  ) {
  }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for State {
  event_created_child!(State, ExtDataControlDeviceV1, [
    ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ())
  ]);

  fn event(
    state: &mut Self, _: &ExtDataControlDeviceV1, event: ext_data_control_device_v1::Event, _: &(),
    _: &Connection, _: &QueueHandle<Self>
  ) {
    match event {
      ext_data_control_device_v1::Event::DataOffer { id } => {
        state.mimes.insert(id.id(), Vec::new());
      }
      ext_data_control_device_v1::Event::Selection { id } => {
        if let Some(Some(old)) = state.selection.replace(id) {
          state.mimes.remove(&old.id());
          old.destroy();
        }
      }
      ext_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
        state.mimes.remove(&offer.id());
        offer.destroy();
      }
      _ => {}
    }
  }
}

impl Dispatch<ExtDataControlOfferV1, ()> for State {
  fn event(
    state: &mut Self, offer: &ExtDataControlOfferV1, event: ext_data_control_offer_v1::Event,
    _: &(), _: &Connection, _: &QueueHandle<Self>
  ) {
    if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
      state.mimes.entry(offer.id()).or_default().push(mime_type);
    }
  }
}

impl Dispatch<ExtDataControlSourceV1, ()> for State {
  fn event(
    state: &mut Self, _: &ExtDataControlSourceV1, event: ext_data_control_source_v1::Event, _: &(),
    _: &Connection, _: &QueueHandle<Self>
  ) {
    match event {
      ext_data_control_source_v1::Event::Send { fd, .. } => state.sends.push(fd),
      ext_data_control_source_v1::Event::Cancelled => state.cancelled = true,
      _ => {}
    }
  }
}

delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ignore ExtDataControlManagerV1);

fn pipe() -> Result<(OwnedFd, OwnedFd)> {
  let mut fds = [0; 2];
  // SAFETY: two-element array for pipe2.
  if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
    return Err(std::io::Error::last_os_error().into());
  }
  // SAFETY: freshly created, owned by us.
  Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Read a transfer (another client writes into the pipe), with a deadline
/// and a size cap. `None` if it's too big or doesn't finish.
fn read_transfer(fd: OwnedFd, cap: usize) -> Option<Vec<u8>> {
  let deadline = Instant::now() + Duration::from_secs(3);
  let mut file = std::fs::File::from(fd);
  let mut out = Vec::new();
  let mut buf = [0u8; 16 * 1024];
  loop {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
      return None;
    }
    let mut pfd = libc::pollfd {
      fd: file.as_raw_fd(),
      events: libc::POLLIN,
      revents: 0
    };
    // SAFETY: one valid pollfd.
    if unsafe { libc::poll(&mut pfd, 1, left.as_millis() as i32) } <= 0 {
      return None;
    }
    match file.read(&mut buf) {
      Ok(0) => return Some(out),
      Ok(n) => {
        out.extend_from_slice(&buf[..n]);
        if out.len() > cap {
          return None;
        }
      }
      Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
      Err(_) => return None
    }
  }
}

fn run(
  local: &mpsc::Sender<Content>, remote: &mpsc::Receiver<Content>,
  ready: &mpsc::Sender<Result<(), String>>
) -> Result<()> {
  let conn = Connection::connect_to_env().context("no Wayland session")?;
  let (globals, mut queue): (_, EventQueue<State>) = registry_queue_init(&conn)?;
  let qh = queue.handle();
  let manager = globals
    .bind::<ExtDataControlManagerV1, _, _>(&qh, 1..=1, ())
    .context("compositor lacks ext_data_control_v1")?;
  let seat = globals
    .bind::<wl_seat::WlSeat, _, _>(&qh, 1..=1, ())
    .context("no wl_seat")?;
  let device = manager.get_data_device(&seat, &qh, ());
  let mut state = State::default();
  queue.roundtrip(&mut state)?;
  let _ = ready.send(Ok(()));
  log::info!("clipboard sync available (ext_data_control_v1)");

  // What the viewer last gave us (served while we own the selection), and
  // the fingerprint of the last content either side has seen, so neither
  // echoes the other's change back.
  let mut source: Option<(ExtDataControlSourceV1, Content)> = None;
  let mut last_seen: Option<u64> = None;
  // We just took the selection: its selection event is our own content.
  let mut own_selection_pending = false;
  // The selection present at startup isn't a change.
  let mut initial = true;

  loop {
    conn.flush()?;
    if let Some(guard) = queue.prepare_read() {
      let mut pfd = libc::pollfd {
        fd: guard.connection_fd().as_fd().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0
      };
      // SAFETY: one valid pollfd.
      if unsafe { libc::poll(&mut pfd, 1, 50) } > 0 {
        match guard.read() {
          Ok(_) => {}
          Err(wayland_client::backend::WaylandError::Io(e))
            if e.kind() == std::io::ErrorKind::WouldBlock => {}
          Err(e) => return Err(e.into())
        }
      }
    }
    queue.dispatch_pending(&mut state)?;

    // Serve our selection to whoever pastes.
    for fd in state.sends.drain(..) {
      if let Some((_, (_, data))) = &source {
        let mut f = std::fs::File::from(fd);
        let _ = f.write_all(data);
      }
    }
    if std::mem::take(&mut state.cancelled) &&
      let Some((s, _)) = source.take()
    {
      s.destroy();
    }

    // Selection changed on the host.
    if let Some(sel) = state.selection.take() {
      let was_initial = std::mem::take(&mut initial);
      if std::mem::take(&mut own_selection_pending) {
        if let Some(o) = sel {
          state.mimes.remove(&o.id());
          o.destroy();
        }
      } else if let Some(offer) = sel {
        let mimes = state.mimes.remove(&offer.id()).unwrap_or_default();
        // Text when there is any (a copied image often also offers HTML or
        // a URL, but rarely plain text); otherwise a PNG.
        let pick = TEXT_MIMES
          .iter()
          .find(|m| mimes.iter().any(|x| x == *m))
          .map(|m| (KIND_TEXT, *m))
          .or_else(|| {
            mimes
              .iter()
              .any(|x| x == PNG_MIME)
              .then_some((KIND_PNG, PNG_MIME))
          });
        if let Some((kind, mime)) = pick {
          let (r, w) = pipe()?;
          offer.receive(mime.to_string(), w.as_fd());
          drop(w);
          conn.flush()?;
          if let Some(data) = read_transfer(r, max_size(kind)) {
            let fp = fingerprint(kind, &data);
            if last_seen != Some(fp) {
              last_seen = Some(fp);
              if !was_initial && !data.is_empty() {
                log::debug!("host clipboard changed ({mime}, {} bytes)", data.len());
                let _ = local.send((kind, data));
              }
            }
          }
        }
        offer.destroy();
      }
    }

    // Text from the viewer: take the selection.
    loop {
      match remote.try_recv() {
        Ok((kind, data)) => {
          let fp = fingerprint(kind, &data);
          if last_seen == Some(fp) {
            continue;
          }
          last_seen = Some(fp);
          let s = manager.create_data_source(&qh, ());
          for m in mimes_for(kind) {
            s.offer(m.to_string());
          }
          device.set_selection(Some(&s));
          own_selection_pending = true;
          log::debug!("host clipboard set from viewer ({} bytes)", data.len());
          if let Some((old, _)) = source.replace((s, (kind, data))) {
            old.destroy();
          }
        }
        Err(mpsc::TryRecvError::Empty) => break,
        Err(mpsc::TryRecvError::Disconnected) => return Ok(())
      }
    }
  }
}
