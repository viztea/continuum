//! Capture sources publish frames into a display-aware, latest-wins
//! [`FrameSlot`]. The encoder only ever sees the active display, and never
//! queues behind a stale frame.

pub mod audio;
pub mod clipboard;
pub mod cursor;
pub mod testpattern;

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use continuum_core::wire::{DisplayInfo, ViewerSize};

/// Packed 32-bit pixel layouts (byte order in memory).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelLayout {
  Bgra,
  Bgrx,
  Rgba,
  Rgbx,
  /// Biplanar 4:2:0, video range (macOS `--capture-yuv`; only in a native
  /// frame, never in `data`).
  #[cfg(target_os = "macos")]
  Nv12
}

/// A changed area of a frame, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
  pub x: u32,
  pub y: u32,
  pub w: u32,
  pub h: u32
}

impl Rect {
  pub fn bounds(self, o: Rect) -> Rect {
    let (x, y) = (self.x.min(o.x), self.y.min(o.y));
    let r = (self.x + self.w).max(o.x + o.w);
    let b = (self.y + self.h).max(o.y + o.h);
    Rect { x, y, w: r - x, h: b - y }
  }
}

/// What changed since the previous frame; `None` when unknown (all of it).
pub type Damage = Option<Vec<Rect>>;

/// Most rects kept while merging damage; beyond that, their bounding box.
const MAX_DAMAGE_RECTS: usize = 64;

/// Add `more` to `into`. Unknown damage stays unknown.
pub fn add_damage(into: &mut Damage, more: &Damage) {
  match (into.as_mut(), more) {
    (Some(v), Some(m)) => {
      v.extend_from_slice(m);
      if v.len() > MAX_DAMAGE_RECTS {
        let b = v.iter().copied().reduce(Rect::bounds);
        *v = b.into_iter().collect();
      }
    }
    _ => *into = None
  }
}

/// A platform frame the platform encoder takes without copying.
#[cfg(target_os = "macos")]
pub type NativeFrame = crate::macos::sys::PixelBuffer;
#[cfg(not(target_os = "macos"))]
#[derive(Debug)]
pub enum NativeFrame {}

pub struct Frame {
  pub width: u32,
  pub height: u32,
  pub stride: usize,
  pub layout: PixelLayout,
  /// Host monotonic clock (`continuum_core::now_us`) at capture.
  pub capture_us: u64,
  /// Packed pixels in CPU memory (empty when `gpu` is set).
  pub data: Vec<u8>,
  /// Zero-copy path: a hardware frame (e.g. CUDA) the encoder takes as-is.
  pub gpu: Option<ffmpeg_next::frame::Video>,
  /// Zero-copy path on macOS: the capture's IOSurface-backed pixel buffer,
  /// handed to VideoToolbox as-is.
  #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
  pub native: Option<NativeFrame>,
  /// What changed since the previous frame the source produced.
  pub damage: Damage
}

// SAFETY: the hardware frame is a refcounted handle; it is only read (encoded)
// after being handed over, never mutated concurrently.
unsafe impl Sync for Frame {}

/// How often inactive displays (and every display while no viewer is
/// connected) refresh their standby frame, so switching or connecting to a
/// static screen shows current content immediately.
pub const STANDBY_INTERVAL_US: u64 = 500_000;

struct Entry {
  frame: Arc<Frame>,
  fresh: bool,
  /// Change since the consumer last took this display's frame.
  damage: Damage
}

#[derive(Default)]
struct SlotInner {
  frames: HashMap<u32, Entry>,
  active: u32,
  free: Vec<Vec<u8>>,
  closed: bool,
  /// A viewer is connected (and watches the active display).
  watched: bool,
  /// Wake the consumer without a new frame (a viewer connected).
  woken: bool,
  /// Frames captured before this (host clock) are out of date: capture
  /// paused while nobody watched.
  stale_before_us: u64
}

/// Latest frame per display; the consumer takes the active display's.
#[derive(Clone, Default)]
pub struct FrameSlot {
  inner: Arc<(Mutex<SlotInner>, Condvar)>
}

impl FrameSlot {
  pub fn new(active: u32) -> Self {
    let slot = Self::default();
    slot.inner.0.lock().unwrap().active = active;
    slot
  }

  /// Get a recycled buffer (or a new one) to capture into.
  pub fn buffer(&self) -> Vec<u8> {
    self.inner.0.lock().unwrap().free.pop().unwrap_or_default()
  }

  pub fn active(&self) -> u32 {
    self.inner.0.lock().unwrap().active
  }

  /// Should `display` capture this frame? Always for the display a viewer
  /// watches; throttled to a standby refresh otherwise (other displays, and
  /// all of them while no viewer is connected).
  pub fn wants(&self, display: u32, last_publish_us: u64, now_us: u64) -> bool {
    self.watched() == Some(display) || now_us.saturating_sub(last_publish_us) >= STANDBY_INTERVAL_US
  }

  /// A viewer connected (`true`) or the last one left. The consumer wakes
  /// at once, so a connecting viewer gets the last frame without delay.
  pub fn set_watched(&self, watched: bool) {
    let (m, cv) = &*self.inner;
    let mut g = m.lock().unwrap();
    g.watched = watched;
    g.woken = true;
    cv.notify_all();
  }

  /// The display a viewer watches; `None` while no viewer is connected.
  pub fn watched(&self) -> Option<u32> {
    let g = self.inner.0.lock().unwrap();
    g.watched.then_some(g.active)
  }

  /// Capture paused: drop every display's frame and mark everything
  /// captured until now out of date (see [`Self::is_stale`]), so a viewer
  /// connecting later waits for a current picture instead of an old one.
  #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
  pub fn discard(&self) {
    let mut g = self.inner.0.lock().unwrap();
    g.stale_before_us = continuum_core::now_us();
    g.frames.clear();
  }

  /// Was `frame` captured before capture last paused?
  pub fn is_stale(&self, frame: &Frame) -> bool {
    frame.capture_us < self.inner.0.lock().unwrap().stale_before_us
  }

  /// Publish `display`'s newest frame, replacing any unconsumed one.
  pub fn publish(&self, display: u32, frame: Frame) {
    let (m, cv) = &*self.inner;
    let mut g = m.lock().unwrap();
    let old = g.frames.remove(&display);
    let mut damage = frame.damage.clone();
    if let Some(o) = old.as_ref().filter(|o| o.fresh) {
      // The replaced frame was never taken: its change still counts.
      let mut d = o.damage.clone();
      add_damage(&mut d, &damage);
      damage = d;
    }
    let entry = Entry { frame: Arc::new(frame), fresh: true, damage };
    g.frames.insert(display, entry);
    if let Some(old) = old &&
      let Ok(f) = Arc::try_unwrap(old.frame) &&
      g.free.len() < 4
    {
      g.free.push(f.data);
    }
    if g.active == display {
      cv.notify_one();
    }
  }

  /// Switch the active display. Its last known frame becomes due at once.
  pub fn select(&self, display: u32) {
    let (m, cv) = &*self.inner;
    let mut g = m.lock().unwrap();
    g.active = display;
    if let Some(e) = g.frames.get_mut(&display) {
      e.fresh = true;
      e.damage = None; // the viewer was showing another display
    }
    cv.notify_one();
  }

  /// Wait up to `timeout` for a new frame of the active display, with what
  /// changed since the last one taken. Returns early (maybe with nothing)
  /// when a viewer connects or leaves.
  pub fn take(&self, timeout: Duration) -> Option<(Arc<Frame>, Damage)> {
    let (m, cv) = &*self.inner;
    let g = m.lock().unwrap();
    let (mut g, _) = cv
      .wait_timeout_while(g, timeout, |s| {
        !s.closed && !s.woken && !s.frames.get(&s.active).is_some_and(|e| e.fresh)
      })
      .unwrap();
    g.woken = false;
    let active = g.active;
    let e = g.frames.get_mut(&active).filter(|e| e.fresh)?;
    e.fresh = false;
    let damage = std::mem::replace(&mut e.damage, Some(Vec::new()));
    Some((e.frame.clone(), damage))
  }

  /// Return a consumed frame; its buffer is reused if nothing else holds it.
  pub fn recycle(&self, frame: Arc<Frame>) {
    if let Ok(f) = Arc::try_unwrap(frame) {
      let mut g = self.inner.0.lock().unwrap();
      if g.free.len() < 4 && !f.data.is_empty() {
        g.free.push(f.data);
      }
    }
  }

  #[allow(dead_code)]
  pub fn close(&self) {
    let (m, cv) = &*self.inner;
    m.lock().unwrap().closed = true;
    cv.notify_all();
  }

  pub fn is_closed(&self) -> bool {
    self.inner.0.lock().unwrap().closed
  }
}

/// Id of the virtual display that follows the viewer's window (physical
/// displays are numbered from 0).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const VIRTUAL_DISPLAY_ID: u32 = 1000;

#[derive(Default)]
struct RegistryInner {
  list: Vec<DisplayInfo>,
  generation: u64
}

/// The displays a source can stream. Changes at runtime when a virtual
/// display comes and goes; the generation lets the server notice and
/// re-send the list.
#[derive(Clone, Default)]
pub struct DisplayRegistry {
  inner: Arc<Mutex<RegistryInner>>
}

impl DisplayRegistry {
  pub fn new(list: Vec<DisplayInfo>) -> Self {
    let r = Self::default();
    r.inner.lock().unwrap().list = list;
    r
  }

  pub fn snapshot(&self) -> (Vec<DisplayInfo>, u64) {
    let g = self.inner.lock().unwrap();
    (g.list.clone(), g.generation)
  }

  pub fn get(&self, id: u32) -> Option<DisplayInfo> {
    let g = self.inner.lock().unwrap();
    g.list.iter().find(|d| d.id == id).cloned()
  }

  /// Add or replace a display. Virtual displays are listed first.
  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  pub fn upsert(&self, d: DisplayInfo) {
    let mut g = self.inner.lock().unwrap();
    if let Some(cur) = g.list.iter_mut().find(|x| x.id == d.id) {
      if *cur == d {
        return;
      }
      *cur = d;
    } else if d.is_virtual {
      g.list.insert(0, d);
    } else {
      g.list.push(d);
    }
    g.generation += 1;
  }

  /// First physical display (fallback when a virtual one goes away).
  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  pub fn first_physical(&self) -> Option<u32> {
    let g = self.inner.lock().unwrap();
    g.list.iter().find(|d| !d.is_virtual).map(|d| d.id)
  }
}

/// Told what's being streamed: `Some(display)` while a viewer watches it,
/// `None` when nobody is.
pub trait StreamHooks: Send + Sync {
  fn streaming(&self, display: Option<u32>);
}

/// A host display that follows the viewer's window size (a compositor
/// virtual output), so the stream is pixel-exact and keeps working while
/// the physical monitors are off.
pub trait VirtualDisplay: Send + Sync {
  /// The viewer reported its video area. `first` is the first report of a
  /// new connection: the virtual display then becomes the active one.
  fn viewer_size(&self, size: ViewerSize, first: bool);
  /// The viewer went away; the display is removed after a grace period.
  fn viewer_left(&self);
}

pub struct Source {
  pub slot: FrameSlot,
  pub description: String,
  pub displays: DisplayRegistry,
  pub virtual_display: Option<Arc<dyn VirtualDisplay>>,
  /// Host audio output, when the platform can capture it.
  pub audio: Option<audio::AudioCapture>,
  /// Host clipboard, when the platform can watch it.
  pub clipboard: Option<clipboard::ClipboardChannel>,
  /// Platform reactions to what's streamed (VRR off on that monitor).
  pub hooks: Option<Arc<dyn StreamHooks>>,
  /// Set when the cursor is captured as metadata (not baked into frames),
  /// so the viewer should draw it.
  pub cursor: Option<cursor::CursorFeed>
}

#[cfg(test)]
mod tests {
  use super::*;

  fn frame(w: u32) -> Frame {
    Frame {
      width: w,
      height: 1,
      stride: 4,
      layout: PixelLayout::Bgra,
      capture_us: 0,
      data: vec![0; 4],
      gpu: None,
      native: None,
      damage: Some(vec![Rect { x: w, y: 0, w: 1, h: 1 }])
    }
  }

  #[test]
  fn damage_accumulates_until_taken() {
    let slot = FrameSlot::new(0);
    slot.publish(0, frame(1));
    slot.publish(0, frame(2));
    let (f, d) = slot.take(Duration::ZERO).unwrap();
    assert_eq!(f.width, 2);
    assert_eq!(d.unwrap().len(), 2);
    slot.publish(0, frame(3));
    assert_eq!(slot.take(Duration::ZERO).unwrap().1.unwrap().len(), 1);
    // switching back: the viewer saw something else, so all of it changed
    slot.select(0);
    assert!(slot.take(Duration::ZERO).unwrap().1.is_none());
  }

  #[test]
  fn many_rects_collapse_to_bounds() {
    let mut d: Damage = Some(Vec::new());
    for i in 0..(MAX_DAMAGE_RECTS as u32 + 1) {
      add_damage(&mut d, &Some(vec![Rect { x: i, y: i, w: 1, h: 1 }]));
    }
    let n = MAX_DAMAGE_RECTS as u32 + 1;
    assert_eq!(d.unwrap(), vec![Rect { x: 0, y: 0, w: n, h: n }]);
    let mut d: Damage = Some(Vec::new());
    add_damage(&mut d, &None);
    assert!(d.is_none());
  }

  #[test]
  fn only_active_display_is_taken() {
    let slot = FrameSlot::new(0);
    slot.publish(1, frame(11));
    assert!(slot.take(Duration::ZERO).is_none());
    slot.publish(0, frame(10));
    assert_eq!(slot.take(Duration::ZERO).unwrap().0.width, 10);
    assert!(slot.take(Duration::ZERO).is_none());
  }

  #[test]
  fn switching_resurfaces_last_frame() {
    let slot = FrameSlot::new(0);
    slot.publish(0, frame(10));
    slot.publish(1, frame(11));
    assert_eq!(slot.take(Duration::ZERO).unwrap().0.width, 10);
    slot.select(1);
    assert_eq!(slot.take(Duration::ZERO).unwrap().0.width, 11);
    // back to a display that was already consumed and is static
    slot.select(0);
    assert_eq!(slot.take(Duration::ZERO).unwrap().0.width, 10);
  }

  fn info(id: u32, is_virtual: bool) -> DisplayInfo {
    DisplayInfo {
      id,
      name: String::new(),
      x: 0,
      y: 0,
      width: 1,
      height: 1,
      is_virtual
    }
  }

  #[test]
  fn registry_lists_virtual_first_and_tracks_changes() {
    let r = DisplayRegistry::new(vec![info(0, false), info(1, false)]);
    let g0 = r.snapshot().1;
    r.upsert(info(VIRTUAL_DISPLAY_ID, true));
    assert_eq!(r.snapshot().0[0].id, VIRTUAL_DISPLAY_ID);
    assert!(r.snapshot().1 > g0);
    let g1 = r.snapshot().1;
    r.upsert(info(VIRTUAL_DISPLAY_ID, true)); // unchanged
    assert_eq!(r.snapshot().1, g1);
    assert_eq!(r.first_physical(), Some(0));
  }

  #[test]
  fn standby_throttle() {
    let slot = FrameSlot::new(0);
    // Nobody watching: every display only refreshes its standby frame.
    assert_eq!(slot.watched(), None);
    assert!(!slot.wants(0, 0, 1));
    assert!(slot.wants(0, 0, STANDBY_INTERVAL_US));
    slot.set_watched(true);
    assert_eq!(slot.watched(), Some(0));
    assert!(slot.wants(0, 0, 1));
    assert!(!slot.wants(1, 0, 1));
    assert!(slot.wants(1, 0, STANDBY_INTERVAL_US));
    slot.select(1);
    assert!(slot.wants(1, 0, 1));
    slot.set_watched(false);
    assert!(!slot.wants(1, 0, 1));
  }

  #[test]
  fn connecting_wakes_the_consumer() {
    let slot = FrameSlot::new(0);
    let s = slot.clone();
    let t = std::thread::spawn(move || {
      let start = std::time::Instant::now();
      assert!(s.take(Duration::from_secs(10)).is_none());
      start.elapsed()
    });
    std::thread::sleep(Duration::from_millis(20));
    slot.set_watched(true);
    assert!(t.join().unwrap() < Duration::from_secs(5));
    // The wake is used up: the next wait times out normally.
    assert!(slot.take(Duration::from_millis(1)).is_none());
  }

  #[test]
  fn discarded_frames_are_stale() {
    let slot = FrameSlot::new(0);
    let mut old = frame(1);
    old.capture_us = continuum_core::now_us();
    slot.publish(0, old);
    let (taken, _) = slot.take(Duration::ZERO).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    slot.discard();
    assert!(slot.is_stale(&taken));
    slot.select(0); // nothing left to resurface
    assert!(slot.take(Duration::ZERO).is_none());
    let mut new = frame(2);
    new.capture_us = continuum_core::now_us() + 1;
    slot.publish(0, new);
    let (taken, _) = slot.take(Duration::ZERO).unwrap();
    assert!(!slot.is_stale(&taken));
  }
}
