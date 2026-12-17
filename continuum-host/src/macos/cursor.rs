//! Cursor as data: frames are captured without it, and a thread reports its
//! position (CGEvent location, normalized to the active display) and shape
//! (the system cursor's image at the display's pixel scale) to the
//! [`CursorFeed`], like PipeWire cursor metadata on Linux.

use std::time::{Duration, Instant};

use objc2::AnyThread;
use objc2::rc::autoreleasepool;
use objc2_app_kit::{
  NSBitmapImageRep, NSCompositingOperation, NSCursor, NSDeviceRGBColorSpace, NSGraphicsContext
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGEvent;

use super::capture::Display;
use crate::capture::FrameSlot;
use crate::capture::cursor::{CursorFeed, CursorPos, to_bgra};

/// Position poll interval; the viewer draws the pointer locally, so this
/// only matters when the host moves it.
const POS_INTERVAL: Duration = Duration::from_millis(4);
/// Shape poll interval.
const SHAPE_INTERVAL: Duration = Duration::from_millis(33);

pub fn start(feed: CursorFeed, slot: FrameSlot, displays: Vec<Display>) {
  let spawned = std::thread::Builder::new()
    .name("cursor".into())
    .spawn(move || {
      let mut last_shape = Instant::now() - SHAPE_INTERVAL;
      let mut shape_ok = true;
      while !slot.is_closed() {
        let Some(d) = displays.get(slot.active() as usize) else {
          std::thread::sleep(Duration::from_millis(100));
          continue;
        };
        let p = CGEvent::new(None)
          .map(|e| CGEvent::location(Some(&e)))
          .unwrap_or_default();
        let b = d.bounds;
        let inside = p.x >= b.origin.x &&
          p.y >= b.origin.y &&
          p.x < b.origin.x + b.size.width &&
          p.y < b.origin.y + b.size.height;
        // Deprecated but still answers whether an app hid the cursor (video
        // players, games); there's no replacement for another app's cursor.
        #[allow(deprecated)]
        let shown = objc2_core_graphics::CGCursorIsVisible();
        feed.set_pos(CursorPos {
          visible: inside && shown,
          x: ((p.x - b.origin.x) / b.size.width) as f32,
          y: ((p.y - b.origin.y) / b.size.height) as f32
        });
        if last_shape.elapsed() >= SHAPE_INTERVAL {
          last_shape = Instant::now();
          let ok = autoreleasepool(|_| update_shape(&feed, d.scale));
          if ok != shape_ok {
            shape_ok = ok;
            if !ok {
              log::warn!("can't read the system cursor's shape");
            }
          }
        }
        std::thread::sleep(POS_INTERVAL);
      }
    });
  if let Err(e) = spawned {
    log::warn!("cursor thread: {e}");
  }
}

/// Render the current system cursor at `scale` pixels per point.
fn update_shape(feed: &CursorFeed, scale: f64) -> bool {
  // Deprecated in favour of capturing the cursor in the video, which is
  // what we avoid; it still returns the system-wide cursor.
  #[allow(deprecated)]
  let cursor = NSCursor::currentSystemCursor();
  let Some(cursor) = cursor else {
    return false;
  };
  let image = cursor.image();
  let size = image.size();
  let hot = cursor.hotSpot();
  let (w, h) = (
    (size.width * scale).round() as usize,
    (size.height * scale).round() as usize
  );
  if w == 0 || h == 0 || w > 256 || h > 256 {
    return false;
  }
  let Some(rep) = (unsafe {
    NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
      NSBitmapImageRep::alloc(),
      std::ptr::null_mut(),
      w as isize,
      h as isize,
      8,
      4,
      true,
      false,
      NSDeviceRGBColorSpace,
      (w * 4) as isize,
      32
    )
  }) else {
    return false;
  };
  let Some(ctx) = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep) else {
    return false;
  };
  NSGraphicsContext::saveGraphicsState_class();
  NSGraphicsContext::setCurrentContext(Some(&ctx));
  let rect = CGRect::new(CGPoint::ZERO, CGSize::new(w as f64, h as f64));
  image.drawInRect_fromRect_operation_fraction(
    rect,
    CGRect::ZERO,
    NSCompositingOperation::Copy,
    1.0
  );
  ctx.flushGraphics();
  NSGraphicsContext::restoreGraphicsState_class();
  let data = rep.bitmapData();
  if data.is_null() {
    return false;
  }
  // RGBA, premultiplied (AppKit's default bitmap format) → BGRA.
  let rgba = unsafe { std::slice::from_raw_parts(data, w * h * 4) };
  feed.set_shape(
    w as u16,
    h as u16,
    (hot.x * scale).round().clamp(0.0, w as f64 - 1.0) as u16,
    (hot.y * scale).round().clamp(0.0, h as f64 - 1.0) as u16,
    to_bgra(rgba, w, h, w * 4, [2, 1, 0, 3])
  );
  true
}
