//! C ABI for the native viewers. See `include/continuum.h`.
//!
//! Threading: callbacks fire on the client's network thread. `cn_send_*` may be
//! called from any thread. `cn_client_free` must not be called from a callback.

pub mod annexb;
pub mod client;

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::PathBuf;

use client::{Client, Frame, Handler, State};
use continuum_core::input::{InputEvent, MouseButton};
use continuum_core::wire::{DisplayList, StreamConfig};

#[repr(C)]
pub struct CnFrame {
  pub codec: u8,
  pub keyframe: bool,
  pub recovered: bool,
  pub refresh: bool,
  pub frame_id: u32,
  pub param_sets: *const *const u8,
  pub param_set_sizes: *const usize,
  pub param_set_count: usize,
  pub data: *const u8,
  pub len: usize,
  pub capture_local_us: u64,
  pub first_shard_us: u64,
  pub completed_us: u64
}

#[repr(C)]
pub struct CnStreamConfig {
  pub codec: u8,
  pub width: u16,
  pub height: u16,
  pub fps: u16
}

#[repr(C)]
pub struct CnDisplay {
  pub id: u32,
  pub x: i32,
  pub y: i32,
  pub width: u32,
  pub height: u32,
  /// UTF-8, NUL-terminated; valid only during the callback.
  pub name: *const c_char
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CnCallbacks {
  pub ctx: *mut c_void,
  pub on_state: Option<extern "C" fn(ctx: *mut c_void, state: i32, message: *const c_char)>,
  pub on_config: Option<extern "C" fn(ctx: *mut c_void, config: *const CnStreamConfig)>,
  pub on_frame: Option<extern "C" fn(ctx: *mut c_void, frame: *const CnFrame)>,
  pub on_displays:
    Option<extern "C" fn(ctx: *mut c_void, displays: *const CnDisplay, count: usize, active: u32)>,
  pub on_cursor_shape: Option<extern "C" fn(ctx: *mut c_void, shape: *const CnCursorShape)>,
  pub on_cursor_state:
    Option<extern "C" fn(ctx: *mut c_void, serial: u32, visible: bool, x: f32, y: f32)>
}

#[repr(C)]
pub struct CnCursorShape {
  pub serial: u32,
  pub width: u16,
  pub height: u16,
  pub hot_x: u16,
  pub hot_y: u16,
  /// Premultiplied BGRA, top-down, `width * 4` bytes per row.
  pub bgra: *const u8,
  pub len: usize
}

#[repr(C)]
#[derive(Default)]
pub struct CnStats {
  pub rtt_us: u64,
  pub fps: f32,
  pub mbps: f32,
  pub frames_lost: u32,
  pub frames_recovered: u32,
  pub frames_skipped: u32,
  pub network_latency_us: u64,
  pub assembly_us: u64
}

struct FfiHandler {
  cbs: CnCallbacks,
  ptrs: Vec<*const u8>,
  sizes: Vec<usize>
}

// The callback context is owned by the caller, who promises it can be used
// from the network thread.
unsafe impl Send for FfiHandler {}

impl Handler for FfiHandler {
  fn state(&mut self, state: State, message: &str) {
    if let Some(cb) = self.cbs.on_state {
      let msg = CString::new(message.replace('\0', " ")).unwrap_or_default();
      cb(self.cbs.ctx, state as i32, msg.as_ptr());
    }
  }

  fn stream_config(&mut self, c: StreamConfig) {
    if let Some(cb) = self.cbs.on_config {
      let c = CnStreamConfig {
        codec: c.codec as u8,
        width: c.width,
        height: c.height,
        fps: c.fps
      };
      cb(self.cbs.ctx, &c);
    }
  }

  fn displays(&mut self, list: &DisplayList) {
    let Some(cb) = self.cbs.on_displays else {
      return;
    };
    let names: Vec<CString> = list
      .displays
      .iter()
      .map(|d| CString::new(d.name.replace('\0', " ")).unwrap_or_default())
      .collect();
    let items: Vec<CnDisplay> = list
      .displays
      .iter()
      .zip(&names)
      .map(|(d, n)| CnDisplay {
        id: d.id,
        x: d.x,
        y: d.y,
        width: d.width,
        height: d.height,
        name: n.as_ptr()
      })
      .collect();
    cb(self.cbs.ctx, items.as_ptr(), items.len(), list.active);
  }

  fn cursor_shape(&mut self, s: &client::CursorShape) {
    let Some(cb) = self.cbs.on_cursor_shape else {
      return;
    };
    let shape = CnCursorShape {
      serial: s.serial,
      width: s.width,
      height: s.height,
      hot_x: s.hot_x,
      hot_y: s.hot_y,
      bgra: s.bgra.as_ptr(),
      len: s.bgra.len()
    };
    cb(self.cbs.ctx, &shape);
  }

  fn cursor_state(&mut self, s: continuum_core::wire::CursorState) {
    if let Some(cb) = self.cbs.on_cursor_state {
      cb(self.cbs.ctx, s.serial, s.visible, s.x, s.y);
    }
  }

  fn frame(&mut self, f: &Frame<'_>) {
    let Some(cb) = self.cbs.on_frame else { return };
    self.ptrs.clear();
    self.sizes.clear();
    for p in &f.au.params {
      self.ptrs.push(p.as_ptr());
      self.sizes.push(p.len());
    }
    let frame = CnFrame {
      codec: f.codec as u8,
      keyframe: f.keyframe,
      recovered: f.recovered,
      refresh: f.refresh,
      frame_id: f.frame_id,
      param_sets: self.ptrs.as_ptr(),
      param_set_sizes: self.sizes.as_ptr(),
      param_set_count: self.ptrs.len(),
      data: f.au.sample.as_ptr(),
      len: f.au.sample.len(),
      capture_local_us: f.capture_local_us.unwrap_or(0),
      first_shard_us: f.first_shard_us,
      completed_us: f.completed_us
    };
    cb(self.cbs.ctx, &frame);
  }
}

pub struct CnClient(Client);

fn default_config_dir() -> PathBuf {
  dirs::config_dir()
    .unwrap_or_else(|| PathBuf::from("."))
    .join("continuum")
}

/// Start connecting to `addr` ("host:port"). Returns NULL if `addr` is invalid
/// or can't be resolved; later failures arrive through `on_state`.
///
/// # Safety
/// `addr` must be a valid C string; `config_dir` may be NULL (platform
/// default).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_client_connect(
  addr: *const c_char, config_dir: *const c_char, callbacks: CnCallbacks
) -> *mut CnClient {
  let _ =
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).try_init();
  if addr.is_null() {
    return std::ptr::null_mut();
  }
  let addr = unsafe { CStr::from_ptr(addr) }
    .to_string_lossy()
    .into_owned();
  let dir = if config_dir.is_null() {
    default_config_dir()
  } else {
    PathBuf::from(
      unsafe { CStr::from_ptr(config_dir) }
        .to_string_lossy()
        .into_owned()
    )
  };
  let handler = FfiHandler {
    cbs: callbacks,
    ptrs: Vec::new(),
    sizes: Vec::new()
  };
  match Client::connect(&addr, &dir, handler) {
    Ok(c) => Box::into_raw(Box::new(CnClient(c))),
    Err(e) => {
      log::error!("connect {addr}: {e:#}");
      std::ptr::null_mut()
    }
  }
}

/// Disconnect and free. Blocks until the network thread exits.
///
/// # Safety
/// `client` must come from `cn_client_connect` and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_client_free(client: *mut CnClient) {
  if !client.is_null() {
    drop(unsafe { Box::from_raw(client) });
  }
}

fn with(client: *const CnClient, f: impl FnOnce(&Client)) {
  if let Some(c) = unsafe { client.as_ref() } {
    f(&c.0)
  }
}

#[unsafe(no_mangle)]
pub extern "C" fn cn_send_key(client: *const CnClient, hid_usage: u16, down: bool) {
  with(client, |c| {
    c.send_input(InputEvent::Key { usage: hid_usage, down })
  });
}

/// `button`: 1 left, 2 right, 3 middle, 4 back, 5 forward.
#[unsafe(no_mangle)]
pub extern "C" fn cn_send_button(client: *const CnClient, button: u8, down: bool) {
  if let Some(button) = MouseButton::from_u8(button) {
    with(client, |c| {
      c.send_input(InputEvent::Button { button, down })
    });
  }
}

/// Normalized position within the video (0..1, origin top-left).
#[unsafe(no_mangle)]
pub extern "C" fn cn_send_motion_abs(client: *const CnClient, x: f32, y: f32) {
  with(client, |c| c.send_input(InputEvent::MoveAbs { x, y }));
}

#[unsafe(no_mangle)]
pub extern "C" fn cn_send_motion_rel(client: *const CnClient, dx: f32, dy: f32) {
  with(client, |c| c.send_input(InputEvent::MoveRel { dx, dy }));
}

/// Positive `dy` scrolls content down (Linux/Wayland axis convention).
/// `precise`: pixel deltas (trackpad); otherwise 120 units per wheel notch.
#[unsafe(no_mangle)]
pub extern "C" fn cn_send_scroll(client: *const CnClient, dx: f32, dy: f32, precise: bool) {
  with(client, |c| {
    c.send_input(InputEvent::Scroll { dx, dy, precise })
  });
}

#[unsafe(no_mangle)]
pub extern "C" fn cn_release_all(client: *const CnClient) {
  with(client, |c| c.send_input(InputEvent::ReleaseAll));
}

/// Switch the streamed display to `id` (from `on_displays`).
#[unsafe(no_mangle)]
pub extern "C" fn cn_select_display(client: *const CnClient, id: u32) {
  with(client, |c| c.select_display(id));
}

#[unsafe(no_mangle)]
pub extern "C" fn cn_request_keyframe(client: *const CnClient) {
  with(client, |c| c.request_keyframe());
}

#[unsafe(no_mangle)]
pub extern "C" fn cn_report_decode_time(client: *const CnClient, micros: u64) {
  with(client, |c| c.report_decode_time(micros));
}

/// # Safety
/// `out` must point to a writable `CnStats`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_get_stats(client: *const CnClient, out: *mut CnStats) {
  let Some(out) = (unsafe { out.as_mut() }) else {
    return;
  };
  with(client, |c| {
    let s = c.stats();
    *out = CnStats {
      rtt_us: s.rtt_us,
      fps: s.fps,
      mbps: s.mbps,
      frames_lost: s.frames_lost,
      frames_recovered: s.frames_recovered,
      frames_skipped: s.frames_skipped,
      network_latency_us: s.network_latency_us,
      assembly_us: s.assembly_us
    }
  });
}

/// The clock used for every `*_us` timestamp in this API.
#[unsafe(no_mangle)]
pub extern "C" fn cn_now_us() -> u64 {
  continuum_core::now_us()
}
