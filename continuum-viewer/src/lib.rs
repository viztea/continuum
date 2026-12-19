//! C ABI for the native viewers. See `include/continuum.h`.
//!
//! Threading: callbacks fire on the client's network thread. `cn_send_*` may be
//! called from any thread. `cn_client_free` must not be called from a callback.

pub mod annexb;
pub mod client;

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::PathBuf;

use client::{Client, Frame, Handler, State};
use continuum_core::clipboard;
use continuum_core::input::{InputEvent, MouseButton};
use continuum_core::wire::{DisplayList, StreamConfig, tiles};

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
  pub name: *const c_char,
  /// Host virtual display that follows the viewer's size (see
  /// `cn_send_viewer_size`).
  pub is_virtual: bool
}

/// Why lossless tiles were dropped, since connecting.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CnTileDrops {
  /// All of them: a frame was lost.
  pub all_lost: u32,
  /// All of them: the host said so (keyframe, recovery).
  pub all_host: u32,
  /// All of them: a new stream (size or display changed).
  pub all_stream: u32,
  /// Single tiles a frame changed.
  pub tiles: u32,
  /// Tiles kept by moves (scrolling) instead of dropped.
  pub moved: u32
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
    Option<extern "C" fn(ctx: *mut c_void, serial: u32, visible: bool, x: f32, y: f32)>,
  /// The host clipboard changed: `kind` 1 = UTF-8 text (not NUL-terminated).
  pub on_clipboard: Option<extern "C" fn(ctx: *mut c_void, kind: u8, data: *const u8, len: usize)>,
  /// Lossless tile: exact BGRA pixels (tightly packed) for the `w`×`h`
  /// region at (`x`, `y`) of the stream; draw them instead of the video
  /// there until dropped. Set to ask the host for tiles.
  pub on_tile:
    Option<extern "C" fn(ctx: *mut c_void, x: u32, y: u32, w: u32, h: u32, bgra: *const u8)>,
  /// Stop drawing tiles: `count` (column, row) byte pairs of 64 px tiles,
  /// or all of them when `tiles` is NULL. Comes before the frame that
  /// changes them.
  pub on_drop_tiles: Option<extern "C" fn(ctx: *mut c_void, tiles: *const u8, count: usize)>,
  /// Debug overlay (after `cn_set_debug_regions`): where and why the host
  /// encoded the frame delivered next. `kind`: 0 changed, 1 sharpened
  /// (refinement), 2 refresh wave, 3 keyframe. The frame is `cols`×`rows`
  /// cells of `cell` px; `runs` holds `count` (row, first column, length)
  /// triples, none meaning the whole frame. Valid only during the call.
  pub on_regions: Option<
    extern "C" fn(
      ctx: *mut c_void,
      frame_id: u32,
      kind: u8,
      cell: u32,
      cols: u32,
      rows: u32,
      runs: *const u16,
      count: usize
    )
  >,
  /// Content moved (scrolling), before the frame that shows it: shift the
  /// tile pixels in columns `x .. x + w` so rows `y .. y + h` show what rows
  /// `y - dy .. y + h - dy` showed (they may overlap). Then, of the tiles
  /// those rows overlap, draw exactly the `keep_count` (column, row) byte
  /// pairs in `keep` and drop the `drop_count` in `drop`. Set it to have the
  /// host move tiles with scrolled content instead of dropping them.
  pub on_move_tiles: Option<
    extern "C" fn(
      ctx: *mut c_void,
      x: u32,
      y: u32,
      w: u32,
      h: u32,
      dy: i32,
      keep: *const u8,
      keep_count: usize,
      drop: *const u8,
      drop_count: usize
    )
  >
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
  pub assembly_us: u64,
  /// Host audio jitter buffer: current level and target (ms; 0 = no audio).
  pub audio_buffered_ms: f32,
  pub audio_target_ms: f32,
  /// Lost audio packets concealed, and restored from redundancy (totals).
  pub audio_concealed: u32,
  pub audio_recovered: u32,
  pub audio_underruns: u32,
  /// Host's adaptive bitrate target (kbit/s; 0 = not reported).
  pub target_kbps: u32
}

/// The host's side of the pipeline (`cn_get_host_stats`).
#[repr(C)]
pub struct CnHostStats {
  /// NUL-terminated.
  pub encoder: [c_char; continuum_core::wire::MAX_ENCODER_NAME + 1],
  pub fps: f32,
  pub encode_avg_us: u32,
  pub encode_max_us: u32,
  pub wait_avg_us: u32,
  pub send_max_us: u32,
  pub fec_percent: f32,
  pub keyframes: u32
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
        name: n.as_ptr(),
        is_virtual: d.is_virtual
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

  fn clipboard(&mut self, kind: u8, data: &[u8]) {
    if let Some(cb) = self.cbs.on_clipboard {
      cb(self.cbs.ctx, kind, data.as_ptr(), data.len());
    }
  }

  fn wants_tiles(&self) -> bool {
    self.cbs.on_tile.is_some() && self.cbs.on_drop_tiles.is_some()
  }

  fn tile(&mut self, x: u32, y: u32, w: u32, h: u32, bgra: &[u8]) {
    if let Some(cb) = self.cbs.on_tile {
      cb(self.cbs.ctx, x, y, w, h, bgra.as_ptr());
    }
  }

  fn drop_tiles(&mut self, tiles: Option<&[(u8, u8)]>) {
    let Some(cb) = self.cbs.on_drop_tiles else {
      return;
    };
    match tiles {
      None => cb(self.cbs.ctx, std::ptr::null(), 0),
      Some(list) => {
        let flat: Vec<u8> = list.iter().flat_map(|&(c, r)| [c, r]).collect();
        cb(self.cbs.ctx, flat.as_ptr(), list.len());
      }
    }
  }

  fn moves_tiles(&self) -> bool {
    self.cbs.on_move_tiles.is_some()
  }

  fn move_tiles(&mut self, m: &tiles::Move, keep: &[(u8, u8)], drop: &[(u8, u8)]) {
    let Some(cb) = self.cbs.on_move_tiles else {
      return;
    };
    let keep: Vec<u8> = keep.iter().flat_map(|&(c, r)| [c, r]).collect();
    let drop: Vec<u8> = drop.iter().flat_map(|&(c, r)| [c, r]).collect();
    cb(
      self.cbs.ctx,
      m.x as u32,
      m.y as u32,
      m.w as u32,
      m.h as u32,
      m.dy as i32,
      keep.as_ptr(),
      keep.len() / 2,
      drop.as_ptr(),
      drop.len() / 2
    );
  }

  fn regions(&mut self, r: &continuum_core::wire::FrameRegions) {
    let Some(cb) = self.cbs.on_regions else {
      return;
    };
    let flat: Vec<u16> = r.runs.iter().flat_map(|&(a, b, c)| [a, b, c]).collect();
    cb(
      self.cbs.ctx,
      r.frame_id,
      r.kind as u8,
      r.cell as u32,
      r.cols as u32,
      r.rows as u32,
      flat.as_ptr(),
      r.runs.len()
    );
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

/// The viewer's video area in pixels and its backing scale. Send on connect
/// and (debounced) whenever it changes.
#[unsafe(no_mangle)]
pub extern "C" fn cn_send_viewer_size(
  client: *const CnClient, width: u32, height: u32, scale: f32, refresh_hz: u16
) {
  with(client, |c| c.viewer_size(width, height, scale, refresh_hz));
}

/// Pull `frames` samples of host audio (48 kHz) into two planar buffers.
/// Safe to call from the audio render thread; silence when there's none.
///
/// # Safety
/// `left` and `right` must each point to `frames` writable floats.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_audio_read(
  client: *const CnClient, left: *mut f32, right: *mut f32, frames: usize
) {
  if left.is_null() || right.is_null() {
    return;
  }
  // SAFETY: caller guarantees `frames` floats at each pointer.
  let (l, r) = unsafe {
    (
      std::slice::from_raw_parts_mut(left, frames),
      std::slice::from_raw_parts_mut(right, frames)
    )
  };
  if client.is_null() {
    l.fill(0.0);
    r.fill(0.0);
    return;
  }
  with(client, |c| c.read_audio(l, r));
}

/// Send local clipboard content to the host: `kind` 1 = UTF-8 text (up to
/// 512 KiB), 2 = PNG (up to 16 MiB). The bytes are copied.
///
/// # Safety
/// `data` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_send_clipboard(
  client: *const CnClient, kind: u8, data: *const u8, len: usize
) {
  if data.is_null() {
    return;
  }
  // SAFETY: caller guarantees `len` bytes.
  let bytes = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
  with(client, |c| c.send_clipboard(kind, bytes));
}

/// Old name for `cn_send_clipboard` with kind 1.
///
/// # Safety
/// `text` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_send_clipboard_text(
  client: *const CnClient, text: *const u8, len: usize
) {
  if text.is_null() {
    return;
  }
  // SAFETY: caller guarantees `len` bytes.
  let bytes = unsafe { std::slice::from_raw_parts(text, len) };
  with(client, |c| {
    c.send_clipboard(clipboard::KIND_TEXT, bytes.to_vec())
  });
}

/// Clipboard sync on/off for this session (both directions).
#[unsafe(no_mangle)]
pub extern "C" fn cn_set_clipboard_sync(client: *const CnClient, enabled: bool) {
  with(client, |c| c.set_clipboard_sync(enabled));
}

/// Mute/unmute host audio (muted: the host stops capturing and sending).
#[unsafe(no_mangle)]
pub extern "C" fn cn_set_audio_enabled(client: *const CnClient, enabled: bool) {
  with(client, |c| c.set_audio_enabled(enabled));
}

/// Reset the host desktop's zoom (KWin's Zoom effect, which ⌘ + scroll
/// triggers since ⌘ arrives as Meta).
#[unsafe(no_mangle)]
pub extern "C" fn cn_reset_zoom(client: *const CnClient) {
  with(client, |c| c.reset_zoom());
}

/// Ask the host for exact pixels (lossless tiles) over the whole screen now,
/// e.g. before a screenshot. Needs `on_tile`.
#[unsafe(no_mangle)]
pub extern "C" fn cn_sharpen_all(client: *const CnClient) {
  with(client, |c| c.sharpen_all());
}

/// Why lossless tiles were dropped, since connecting (a debug panel).
///
/// # Safety
/// `out` must point to a writable `CnTileDrops`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_get_tile_drops(client: *const CnClient, out: *mut CnTileDrops) {
  if out.is_null() {
    return;
  }
  let mut d = CnTileDrops::default();
  with(client, |c| {
    let t = c.tile_drops();
    d = CnTileDrops {
      all_lost: t.all_lost,
      all_host: t.all_host,
      all_stream: t.all_stream,
      tiles: t.tiles,
      moved: t.moved
    };
  });
  // SAFETY: the caller passes a valid, writable CnTileDrops.
  unsafe { *out = d };
}

/// Debug overlay: ask the host where and why it encodes each frame
/// (`on_regions`), or stop. Kept across reconnects.
#[unsafe(no_mangle)]
pub extern "C" fn cn_set_debug_regions(client: *const CnClient, enabled: bool) {
  with(client, |c| c.set_debug_regions(enabled));
}

#[unsafe(no_mangle)]
pub extern "C" fn cn_request_keyframe(client: *const CnClient) {
  with(client, |c| c.request_keyframe());
}

/// Frame timing: this display's refresh period, its next refresh
/// (`cn_now_us` clock) and capture → ready-to-present (a high percentile).
/// Call a few times a second while frame timing is on.
#[unsafe(no_mangle)]
pub extern "C" fn cn_report_display_timing(
  client: *const CnClient, period_us: u32, next_vsync_us: u64, ready_us: u32
) {
  with(client, |c| {
    c.display_timing(period_us, next_vsync_us, ready_us)
  });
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
      assembly_us: s.assembly_us,
      audio_buffered_ms: 0.0,
      audio_target_ms: 0.0,
      audio_concealed: 0,
      audio_recovered: 0,
      audio_underruns: 0,
      target_kbps: c.target_bitrate() / 1000
    };
    if let Some(a) = c.audio_stats() {
      out.audio_buffered_ms = a.buffered_ms;
      out.audio_target_ms = a.target_ms;
      out.audio_concealed = a.concealed as u32;
      out.audio_recovered = a.recovered as u32;
      out.audio_underruns = a.underruns as u32;
    }
  });
}

/// The host's latest report of its side; false from a host that doesn't
/// send them, or when none came in the last 3 s.
///
/// # Safety
/// `client` must be from `cn_client_connect` (or null); `out` valid or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_get_host_stats(client: *const CnClient, out: *mut CnHostStats) -> bool {
  let Some(out) = (unsafe { out.as_mut() }) else {
    return false;
  };
  let mut found = false;
  with(client, |c| {
    let Some(h) = c.host_stats() else { return };
    let mut encoder = [0 as c_char; continuum_core::wire::MAX_ENCODER_NAME + 1];
    for (dst, &b) in encoder.iter_mut().zip(
      h.encoder
        .as_bytes()
        .iter()
        .take(continuum_core::wire::MAX_ENCODER_NAME)
    ) {
      *dst = b as c_char;
    }
    *out = CnHostStats {
      encoder,
      fps: h.fps_x10 as f32 / 10.0,
      encode_avg_us: h.encode_avg_us,
      encode_max_us: h.encode_max_us,
      wait_avg_us: h.wait_avg_us,
      send_max_us: h.send_max_us,
      fec_percent: h.fec_permille as f32 / 10.0,
      keyframes: h.keyframes as u32
    };
    found = true;
  });
  found
}

/// The clock used for every `*_us` timestamp in this API.
#[unsafe(no_mangle)]
pub extern "C" fn cn_now_us() -> u64 {
  continuum_core::now_us()
}
