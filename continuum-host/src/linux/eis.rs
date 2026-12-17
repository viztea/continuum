//! Input through libei: the RemoteDesktop portal hands us an EIS socket
//! (`ConnectToEIS`) and events go straight to the compositor over it, with
//! no D-Bus round trip per event. Protocol handling is `reis`; a thread runs
//! the handshake and tracks the seat's devices, and the input sink writes
//! events from its own thread.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use enumflags2::BitFlags;
use reis::ei;
use reis::event::{Connection, Device, DeviceCapability, EiEvent};

struct Dev {
  device: Device,
  resumed: bool,
  emulating: bool
}

#[derive(Default)]
struct Inner {
  devices: HashMap<ei::Device, Dev>,
  sequence: u32
}

pub struct Eis {
  conn: Connection,
  inner: Arc<Mutex<Inner>>,
  alive: Arc<AtomicBool>
}

/// Track the seat's devices (binding the capabilities we send).
fn run_events(
  events: impl Iterator<Item = Result<EiEvent, reis::Error>>, conn: &Connection,
  inner: &Mutex<Inner>
) {
  for event in events {
    match event {
      Ok(EiEvent::SeatAdded(s)) => {
        let caps: BitFlags<DeviceCapability> = DeviceCapability::Pointer |
          DeviceCapability::PointerAbsolute |
          DeviceCapability::Keyboard |
          DeviceCapability::Button |
          DeviceCapability::Scroll;
        s.seat.bind_capabilities(caps);
        let _ = conn.flush();
      }
      Ok(EiEvent::DeviceAdded(d)) => {
        log::info!(
          "libei device \"{}\" ({:?}), {} region(s)",
          d.device.name().unwrap_or("?"),
          d.device.device_type(),
          d.device.regions().len()
        );
        inner.lock().unwrap().devices.insert(
          d.device.device().clone(),
          Dev { device: d.device, resumed: false, emulating: false }
        );
      }
      Ok(EiEvent::DeviceResumed(d)) => {
        if let Some(x) = inner.lock().unwrap().devices.get_mut(d.device.device()) {
          x.resumed = true;
        }
      }
      Ok(EiEvent::DevicePaused(d)) => {
        if let Some(x) = inner.lock().unwrap().devices.get_mut(d.device.device()) {
          x.resumed = false;
          x.emulating = false;
        }
      }
      Ok(EiEvent::DeviceRemoved(d)) => {
        inner.lock().unwrap().devices.remove(d.device.device());
      }
      Ok(EiEvent::Disconnected(_)) => break,
      Ok(_) => {}
      Err(e) => {
        log::warn!("libei: {e}");
        break;
      }
    }
  }
}

/// CLOCK_MONOTONIC in microseconds (the timestamp EI frames carry).
fn monotonic_us() -> u64 {
  let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
  // SAFETY: valid timespec out-pointer.
  unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
  ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
}

impl Eis {
  pub fn start(fd: OwnedFd) -> Result<Eis> {
    let inner = Arc::new(Mutex::new(Inner::default()));
    let alive = Arc::new(AtomicBool::new(true));
    // The event iterator isn't Send: handshake and event loop share one
    // thread, which hands the connection back.
    let (tx, rx) = std::sync::mpsc::channel::<Result<Connection>>();
    {
      let inner = inner.clone();
      let alive = alive.clone();
      std::thread::Builder::new()
        .name("eis".into())
        .spawn(move || {
          let setup = (|| -> Result<_> {
            let context = ei::Context::new(UnixStream::from(fd)).context("EIS socket")?;
            context
              .handshake_blocking("continuum", ei::handshake::ContextType::Sender)
              .context("EIS handshake")
          })();
          let (conn, events) = match setup {
            Ok(x) => x,
            Err(e) => {
              alive.store(false, Ordering::Relaxed);
              let _ = tx.send(Err(e));
              return;
            }
          };
          let _ = tx.send(Ok(conn.clone()));
          run_events(events, &conn, &inner);
          alive.store(false, Ordering::Relaxed);
          log::warn!("libei connection closed; viewers' input is dropped until the host restarts");
        })?;
    }
    let conn = rx
      .recv_timeout(std::time::Duration::from_secs(3))
      .context("EIS handshake timed out")??;
    log::info!("input via libei (portal ConnectToEIS)");
    Ok(Eis { conn, inner, alive })
  }

  /// Origin (logical, global) of the absolute device's region for a
  /// `w`×`h` output, nearest to `(x, y)` if several match. Regions track the
  /// live layout; portal stream positions are as of session start.
  pub fn region_origin(&self, x: f64, y: f64, w: f64, h: f64) -> Option<(f64, f64)> {
    let g = self.inner.lock().unwrap();
    g.devices
      .values()
      .filter(|d| d.device.has_capability(DeviceCapability::PointerAbsolute))
      .flat_map(|d| d.device.regions())
      .filter(|r| (r.width as f64 - w).abs() <= 2.0 && (r.height as f64 - h).abs() <= 2.0)
      .map(|r| {
        let (dx, dy) = (r.x as f64 - x, r.y as f64 - y);
        (dx * dx + dy * dy, (r.x as f64, r.y as f64))
      })
      .min_by(|a, b| a.0.total_cmp(&b.0))
      .map(|(_, o)| o)
  }

  pub fn alive(&self) -> bool {
    self.alive.load(Ordering::Relaxed)
  }

  /// Run `f` on a resumed device with `cap` (and, if given, accepting the
  /// point), inside an emulation frame. False if there's no such device.
  fn emit(
    &self, cap: DeviceCapability, point: Option<(f32, f32)>, f: impl FnOnce(&Device)
  ) -> bool {
    let mut g = self.inner.lock().unwrap();
    let Inner { devices, sequence } = &mut *g;
    let inside = |d: &Device| {
      point.is_none_or(|(x, y)| {
        d.regions().is_empty() ||
          d.regions().iter().any(|r| {
            x >= r.x as f32 &&
              y >= r.y as f32 &&
              x < (r.x + r.width) as f32 &&
              y < (r.y + r.height) as f32
          })
      })
    };
    let Some(dev) = devices
      .values_mut()
      .find(|d| d.resumed && d.device.has_capability(cap) && inside(&d.device))
    else {
      return false;
    };
    let serial = self.conn.serial();
    if !dev.emulating {
      dev.device.device().start_emulating(serial, *sequence);
      *sequence = sequence.wrapping_add(1);
      dev.emulating = true;
    }
    f(&dev.device);
    dev.device.device().frame(serial, monotonic_us());
    self.conn.flush().is_ok()
  }

  pub fn key(&self, evdev: u32, down: bool) -> bool {
    self.emit(DeviceCapability::Keyboard, None, |d| {
      if let Some(k) = d.interface::<ei::Keyboard>() {
        k.key(
          evdev,
          if down {
            ei::keyboard::KeyState::Press
          } else {
            ei::keyboard::KeyState::Released
          }
        );
      }
    })
  }

  pub fn button(&self, evdev: u32, down: bool) -> bool {
    self.emit(DeviceCapability::Button, None, |d| {
      if let Some(b) = d.interface::<ei::Button>() {
        b.button(
          evdev,
          if down {
            ei::button::ButtonState::Press
          } else {
            ei::button::ButtonState::Released
          }
        );
      }
    })
  }

  /// Absolute position in compositor (logical, global) coordinates. False
  /// if no absolute device covers the point.
  pub fn motion_abs(&self, x: f32, y: f32) -> bool {
    self.emit(DeviceCapability::PointerAbsolute, Some((x, y)), |d| {
      if let Some(p) = d.interface::<ei::PointerAbsolute>() {
        p.motion_absolute(x, y);
      }
    })
  }

  pub fn motion_rel(&self, dx: f32, dy: f32) -> bool {
    self.emit(DeviceCapability::Pointer, None, |d| {
      if let Some(p) = d.interface::<ei::Pointer>() {
        p.motion_relative(dx, dy);
      }
    })
  }

  /// Smooth scroll in logical pixels.
  pub fn scroll(&self, dx: f32, dy: f32) -> bool {
    self.emit(DeviceCapability::Scroll, None, |d| {
      if let Some(s) = d.interface::<ei::Scroll>() {
        s.scroll(dx, dy);
      }
    })
  }

  /// Wheel clicks (120 per detent).
  pub fn scroll_discrete(&self, x: i32, y: i32) -> bool {
    self.emit(DeviceCapability::Scroll, None, |d| {
      if let Some(s) = d.interface::<ei::Scroll>() {
        s.scroll_discrete(x, y);
      }
    })
  }
}
