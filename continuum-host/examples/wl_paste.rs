//! Debug helper (Linux): print the Wayland clipboard's MIME types, then
//! write the selection in the given MIME type (default text) to stdout.
//!
//!   cargo run --example wl_paste -- image/png > out.png

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
  use std::io::{Read, Write};
  use std::os::fd::{AsFd, FromRawFd, OwnedFd};

  use wayland_client::globals::{GlobalListContents, registry_queue_init};
  use wayland_client::protocol::{wl_registry, wl_seat};
  use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop, event_created_child
  };
  use wayland_protocols::ext::data_control::v1::client::ext_data_control_device_v1::{
    self, ExtDataControlDeviceV1
  };
  use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
  use wayland_protocols::ext::data_control::v1::client::ext_data_control_offer_v1::{
    self, ExtDataControlOfferV1
  };

  #[derive(Default)]
  struct S {
    mimes: Vec<String>,
    sel: Option<ExtDataControlOfferV1>
  }
  impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for S {
    fn event(
      _: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents,
      _: &Connection, _: &QueueHandle<Self>
    ) {
    }
  }
  impl Dispatch<ExtDataControlDeviceV1, ()> for S {
    event_created_child!(S, ExtDataControlDeviceV1, [
      ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ())
    ]);

    fn event(
      s: &mut Self, _: &ExtDataControlDeviceV1, e: ext_data_control_device_v1::Event, _: &(),
      _: &Connection, _: &QueueHandle<Self>
    ) {
      if let ext_data_control_device_v1::Event::Selection { id } = e {
        s.sel = id;
      }
    }
  }
  impl Dispatch<ExtDataControlOfferV1, ()> for S {
    fn event(
      s: &mut Self, o: &ExtDataControlOfferV1, e: ext_data_control_offer_v1::Event, _: &(),
      _: &Connection, _: &QueueHandle<Self>
    ) {
      if let ext_data_control_offer_v1::Event::Offer { mime_type } = e {
        eprintln!("offer {:?}: {mime_type}", o.id());
        s.mimes.push(mime_type);
      }
    }
  }
  delegate_noop!(S: ignore wl_seat::WlSeat);
  delegate_noop!(S: ignore ExtDataControlManagerV1);

  let mime = std::env::args()
    .nth(1)
    .unwrap_or_else(|| "text/plain;charset=utf-8".into());
  let conn = Connection::connect_to_env()?;
  let (globals, mut q) = registry_queue_init::<S>(&conn)?;
  let qh = q.handle();
  let mgr = globals.bind::<ExtDataControlManagerV1, _, _>(&qh, 1..=1, ())?;
  let seat = globals.bind::<wl_seat::WlSeat, _, _>(&qh, 1..=1, ())?;
  let _dev = mgr.get_data_device(&seat, &qh, ());
  let mut s = S::default();
  q.roundtrip(&mut s)?;
  q.roundtrip(&mut s)?;
  let offer = s
    .sel
    .as_ref()
    .ok_or_else(|| anyhow::anyhow!("no selection"))?;
  let mut fds = [0; 2];
  unsafe { libc::pipe(fds.as_mut_ptr()) };
  let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
  offer.receive(mime, w.as_fd());
  drop(w);
  conn.flush()?;
  let mut data = Vec::new();
  std::fs::File::from(r).read_to_end(&mut data)?;
  eprintln!("{} bytes", data.len());
  std::io::stdout().write_all(&data)?;
  Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {}
