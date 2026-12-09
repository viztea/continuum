//! Debug helper (Linux): own the Wayland clipboard with the given text
//! (through `ext_data_control_v1`, like the host) and serve it until
//! something else takes the selection, or for at most `seconds`.
//!
//!   cargo run --example wl_copy -- "some text" [seconds]

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
  use std::io::Write;
  use std::os::fd::OwnedFd;
  use std::time::{Duration, Instant};

  use wayland_client::globals::{GlobalListContents, registry_queue_init};
  use wayland_client::protocol::{wl_registry, wl_seat};
  use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
  use wayland_protocols::ext::data_control::v1::client::ext_data_control_device_v1::{
    self, ExtDataControlDeviceV1
  };
  use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
  use wayland_protocols::ext::data_control::v1::client::ext_data_control_offer_v1::ExtDataControlOfferV1;
  use wayland_protocols::ext::data_control::v1::client::ext_data_control_source_v1::{
    self, ExtDataControlSourceV1
  };

  #[derive(Default)]
  struct S {
    sends: Vec<OwnedFd>,
    cancelled: bool
  }
  impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for S {
    fn event(
      _: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents,
      _: &Connection, _: &QueueHandle<Self>
    ) {
    }
  }
  impl Dispatch<ExtDataControlSourceV1, ()> for S {
    fn event(
      s: &mut Self, _: &ExtDataControlSourceV1, e: ext_data_control_source_v1::Event, _: &(),
      _: &Connection, _: &QueueHandle<Self>
    ) {
      match e {
        ext_data_control_source_v1::Event::Send { fd, .. } => s.sends.push(fd),
        ext_data_control_source_v1::Event::Cancelled => s.cancelled = true,
        _ => {}
      }
    }
  }
  impl Dispatch<ExtDataControlDeviceV1, ()> for S {
    wayland_client::event_created_child!(S, ExtDataControlDeviceV1, [
      ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ())
    ]);

    fn event(
      _: &mut Self, _: &ExtDataControlDeviceV1, _: ext_data_control_device_v1::Event, _: &(),
      _: &Connection, _: &QueueHandle<Self>
    ) {
    }
  }
  delegate_noop!(S: ignore wl_seat::WlSeat);
  delegate_noop!(S: ignore ExtDataControlManagerV1);
  delegate_noop!(S: ignore ExtDataControlOfferV1);

  let mut args = std::env::args().skip(1);
  let text = args.next().unwrap_or_default();
  let seconds: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(30);
  let conn = Connection::connect_to_env()?;
  let (globals, mut q) = registry_queue_init::<S>(&conn)?;
  let qh = q.handle();
  let mgr = globals.bind::<ExtDataControlManagerV1, _, _>(&qh, 1..=1, ())?;
  let seat = globals.bind::<wl_seat::WlSeat, _, _>(&qh, 1..=1, ())?;
  let dev = mgr.get_data_device(&seat, &qh, ());
  let source = mgr.create_data_source(&qh, ());
  for mime in [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "TEXT",
    "STRING"
  ] {
    source.offer(mime.into());
  }
  dev.set_selection(Some(&source));
  let mut s = S::default();
  q.roundtrip(&mut s)?;
  eprintln!("owning the clipboard: {} bytes", text.len());
  let deadline = Instant::now() + Duration::from_secs(seconds);
  while !s.cancelled && Instant::now() < deadline {
    q.flush()?;
    q.dispatch_pending(&mut s)?;
    if let Some(guard) = q.prepare_read() {
      // Poll so the deadline is honoured.
      let mut fd = libc::pollfd {
        fd: std::os::fd::AsRawFd::as_raw_fd(&guard.connection_fd()),
        events: libc::POLLIN,
        revents: 0
      };
      if unsafe { libc::poll(&mut fd, 1, 200) } > 0 {
        let _ = guard.read();
      }
    }
    q.dispatch_pending(&mut s)?;
    for fd in s.sends.drain(..) {
      let _ = std::fs::File::from(fd).write_all(text.as_bytes());
      eprintln!("served a paste");
    }
  }
  eprintln!("{}", if s.cancelled { "replaced" } else { "timed out" });
  Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {}
