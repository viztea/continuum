//! ScreenCaptureKit capture: one `SCStream` per display at its native pixel
//! size, BGRA, cursor excluded. Each complete frame's IOSurface-backed pixel
//! buffer is published into the [`FrameSlot`] as is (no copy), with SCK's
//! dirty rects as damage. Idle frames (nothing changed) aren't published.
//! While no viewer is connected the streams are stopped ([`Capture::pause`]);
//! starting them again takes ~60 ms.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use continuum_core::now_us;
use continuum_core::wire::DisplayInfo;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{CFArray, CFDictionary, CFRetained, CFString, CFType, CGRect};
use objc2_core_graphics::{
  CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayIsBuiltin, CGDisplayMode,
  CGMainDisplayID, kCGColorSpaceSRGB
};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::{
  kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelFormatType_32BGRA,
  kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
  SCContentFilter, SCDisplay, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration,
  SCStreamDelegate, SCStreamFrameInfoContentRect, SCStreamFrameInfoDirtyRects,
  SCStreamFrameInfoDisplayTime, SCStreamFrameInfoScaleFactor, SCStreamFrameInfoStatus,
  SCStreamOutput, SCStreamOutputType
};

use super::sys::{PixelBuffer, as_f64, as_i64, as_rect, get, mach_now, mach_ticks_to_us};
use crate::capture::{Damage, Frame, FrameSlot, PixelLayout, Rect, add_damage};

/// A captured display: where it is on the desktop and its pixel size.
#[derive(Clone, Copy, Debug)]
pub struct Display {
  /// Desktop bounds in points (global, top-left origin).
  pub bounds: CGRect,
  /// Captured pixels per point.
  pub scale: f64
}

/// Sink for system audio sample buffers (the audio module).
pub type AudioSink = Box<dyn Fn(&CMSampleBuffer) + Send + Sync>;

pub struct Ivars {
  index: u32,
  slot: FrameSlot,
  width: u32,
  height: u32,
  /// Change accumulated over frames not published (standby displays).
  damage: Mutex<Damage>,
  last_publish_us: AtomicU64,
  logged: AtomicBool,
  layout: PixelLayout,
  /// The stream stopped (display asleep or gone); restart it.
  stopped: AtomicBool,
  audio: Option<AudioSink>
}

define_class!(
  // SAFETY: NSObject has no subclassing requirements and `StreamOutput`
  // doesn't implement Drop.
  #[unsafe(super(NSObject))]
  #[name = "ContinuumStreamOutput"]
  #[ivars = Ivars]
  pub struct StreamOutput;

  unsafe impl NSObjectProtocol for StreamOutput {}

  unsafe impl SCStreamOutput for StreamOutput {
    #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
    fn stream_did_output(
      &self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType
    ) {
      if kind == SCStreamOutputType::Screen {
        self.on_frame(sample);
      } else if kind == SCStreamOutputType::Audio &&
        let Some(a) = &self.ivars().audio
      {
        a(sample);
      }
    }
  }

  unsafe impl SCStreamDelegate for StreamOutput {
    #[unsafe(method(stream:didStopWithError:))]
    fn stream_did_stop(&self, _stream: &SCStream, error: &NSError) {
      self.ivars().stopped.store(true, Ordering::Relaxed);
      log::warn!(
        "display {} capture stopped: {}",
        self.ivars().index,
        error.localizedDescription()
      );
    }
  }
);

/// SCK's frame info keys are NSStrings; attachment dictionaries are CF.
fn key(k: &NSString) -> &CFString {
  // SAFETY: NSString and CFString are toll-free bridged.
  unsafe { &*(k as *const NSString as *const CFString) }
}

impl StreamOutput {
  fn new(ivars: Ivars) -> Retained<Self> {
    let this = Self::alloc().set_ivars(ivars);
    unsafe { msg_send![super(this), init] }
  }

  fn on_frame(&self, sample: &CMSampleBuffer) {
    let iv = self.ivars();
    let Some(attachments) = (unsafe { sample.sample_attachments_array(false) }) else {
      return;
    };
    // SAFETY: one attachment dictionary per sample.
    let attachments: &CFArray<CFDictionary> = unsafe { attachments.cast_unchecked() };
    let Some(info) = attachments.get(0) else {
      return;
    };
    let status = get(&info, key(unsafe { SCStreamFrameInfoStatus }))
      .and_then(as_i64)
      .unwrap_or(-1);
    if status != SCFrameStatus::Complete.0 as i64 {
      return; // idle (nothing changed), blank, suspended...
    }
    let Some(image) = (unsafe { sample.image_buffer() }) else {
      return;
    };
    let now = now_us();
    // How long ago the frame was on the display: true capture time.
    let capture_us = get(&info, key(unsafe { SCStreamFrameInfoDisplayTime }))
      .and_then(as_i64)
      .map(|t| {
        let age = mach_ticks_to_us(mach_now().saturating_sub(t as u64));
        now.saturating_sub(age.min(1_000_000))
      })
      .unwrap_or(now);
    let damage = dirty_rects(&info, iv.width, iv.height);
    if !iv.logged.swap(true, Ordering::Relaxed) {
      let content = get(&info, key(unsafe { SCStreamFrameInfoContentRect })).and_then(as_rect);
      let scale = get(&info, key(unsafe { SCStreamFrameInfoScaleFactor })).and_then(as_f64);
      log::info!(
        "display {}: first frame {}x{} (content {content:?}, scale {scale:?}), {}",
        iv.index,
        iv.width,
        iv.height,
        if get(&info, key(unsafe { SCStreamFrameInfoDirtyRects })).is_some() {
          "dirty rects reported"
        } else {
          "no dirty rects; whole frames count as changed"
        }
      );
    }
    let mut acc = iv.damage.lock().unwrap();
    add_damage(&mut acc, &damage);
    if !iv
      .slot
      .wants(iv.index, iv.last_publish_us.load(Ordering::Relaxed), now)
    {
      return;
    }
    let damage = acc.replace(Vec::new());
    drop(acc);
    let pb = PixelBuffer::new(image);
    if pb.width() != iv.width || pb.height() != iv.height {
      log::debug!(
        "display {}: frame {}x{}, expected {}x{}",
        iv.index,
        pb.width(),
        pb.height(),
        iv.width,
        iv.height
      );
    }
    iv.last_publish_us.store(now, Ordering::Relaxed);
    iv.slot.publish(
      iv.index,
      Frame {
        width: pb.width(),
        height: pb.height(),
        stride: pb.stride(),
        layout: iv.layout,
        capture_us,
        data: Vec::new(),
        gpu: None,
        native: Some(pb),
        damage
      }
    );
  }
}

/// SCK's dirty rects, clipped to the frame; `None` when the frame doesn't
/// carry any. They're in frame pixels (checked by capturing at half the
/// display's size: rects spanned the 1280 px frame, not the 2560 pt display).
/// A complete frame with no rects (the first one) counts as all changed.
fn dirty_rects(info: &CFDictionary, w: u32, h: u32) -> Damage {
  let v = get(info, key(unsafe { SCStreamFrameInfoDirtyRects }))?;
  let arr = v.downcast_ref::<CFArray>()?;
  // SAFETY: an array of CGRect dictionary representations.
  let arr: &CFArray<CFType> = unsafe { arr.cast_unchecked() };
  let mut out = Vec::with_capacity(arr.len());
  for r in arr.iter() {
    let r = as_rect(&r)?;
    let x0 = r.origin.x.floor().clamp(0.0, w as f64) as u32;
    let y0 = r.origin.y.floor().clamp(0.0, h as f64) as u32;
    let x1 = (r.origin.x + r.size.width).ceil().clamp(0.0, w as f64) as u32;
    let y1 = (r.origin.y + r.size.height).ceil().clamp(0.0, h as f64) as u32;
    if x1 > x0 && y1 > y0 {
      out.push(Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 });
    }
  }
  (!out.is_empty()).then_some(out)
}

/// Shareable content (displays), waiting for SCK's completion handler.
fn shareable_content() -> Result<Retained<SCShareableContent>> {
  let (tx, rx) = mpsc::channel();
  let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
    let r = match unsafe { Retained::retain(content) } {
      Some(c) => Ok(c),
      None => Err(match unsafe { err.as_ref() } {
        Some(e) => anyhow!("{}", e.localizedDescription()),
        None => anyhow!("no shareable content")
      })
    };
    let _ = tx.send(r);
  });
  unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
  rx.recv_timeout(Duration::from_secs(10))
    .context("ScreenCaptureKit didn't answer")?
}

fn display_pixels(id: CGDirectDisplayID, bounds: CGRect) -> (u32, u32) {
  let mode: Option<CFRetained<CGDisplayMode>> = CGDisplayCopyDisplayMode(id);
  let (w, h) = mode
    .as_deref()
    .map(|m| {
      (
        CGDisplayMode::pixel_width(Some(m)),
        CGDisplayMode::pixel_height(Some(m))
      )
    })
    .unwrap_or((bounds.size.width as usize, bounds.size.height as usize));
  // Even sizes for 4:2:0 encoding.
  ((w as u32) & !1, (h as u32) & !1)
}

pub struct Capture {
  pub displays: Vec<Display>,
  pub info: Vec<DisplayInfo>,
  slot: FrameSlot,
  streams: Vec<(Retained<SCStream>, Retained<StreamOutput>)>,
  /// The streams are stopped because nobody watches. Held while streams
  /// start or stop, so pausing, resuming and restarting don't interleave.
  paused: Mutex<bool>,
  _queues: Vec<DispatchRetained<DispatchQueue>>
}

// SAFETY: SCStream is thread-safe (its methods complete asynchronously on
// SCK's own queues); the outputs only hold thread-safe ivars.
unsafe impl Send for Capture {}
unsafe impl Sync for Capture {}

impl Capture {
  /// Have any streams stopped (display slept)?
  pub fn any_stopped(&self) -> bool {
    self
      .streams
      .iter()
      .any(|(_, o)| o.ivars().stopped.load(Ordering::Relaxed))
  }

  /// Is a viewer connected?
  pub fn watched(&self) -> bool {
    self.slot.watched().is_some()
  }

  /// Stop every stream while no viewer is connected: SCK's work (the
  /// WindowServer rendering each frame for us) is wasted then. What was
  /// captured so far becomes out of date. No-op if paused or watched.
  pub fn pause(&self) {
    let mut paused = self.paused.lock().unwrap();
    if *paused || self.watched() {
      return;
    }
    let calls: Vec<_> = self
      .streams
      .iter()
      .map(|(stream, _)| {
        let (done, rx) = completion();
        unsafe { stream.stopCaptureWithCompletionHandler(Some(&done)) };
        (done, rx)
      })
      .collect();
    for ((_, out), (_, rx)) in self.streams.iter().zip(&calls) {
      if let Err(e) = wait(rx) {
        // Already stopped (display asleep): stays stopped.
        log::debug!("display {} stop: {e:#}", out.ivars().index);
      }
    }
    *paused = true;
    self.slot.discard();
    log::info!("no viewer: capture paused");
  }

  /// Start the streams again for a viewer (all at once: ~60 ms to the first
  /// frame). Each display's next frame is complete and counts as all new.
  /// No-op unless paused.
  pub fn resume(&self) {
    let mut paused = self.paused.lock().unwrap();
    if !*paused {
      return;
    }
    let t0 = Instant::now();
    let calls: Vec<_> = self
      .streams
      .iter()
      .map(|(stream, _)| {
        let (done, rx) = completion();
        unsafe { stream.startCaptureWithCompletionHandler(Some(&done)) };
        (done, rx)
      })
      .collect();
    for ((_, out), (_, rx)) in self.streams.iter().zip(&calls) {
      let iv = out.ivars();
      *iv.damage.lock().unwrap() = None;
      match wait(rx) {
        Ok(()) => iv.stopped.store(false, Ordering::Relaxed),
        Err(e) => {
          // Display asleep: the capture watchdog wakes it and retries.
          log::debug!("display {} resume: {e:#}", iv.index);
          iv.stopped.store(true, Ordering::Relaxed);
        }
      }
    }
    *paused = false;
    log::info!(
      "viewer connected: capture resumed in {} ms",
      t0.elapsed().as_millis()
    );
  }

  /// Start stopped streams again; true if all run.
  pub fn restart_stopped(&self) -> bool {
    let paused = self.paused.lock().unwrap();
    if *paused {
      return false; // resumed as a whole
    }
    let mut all = true;
    for (stream, out) in &self.streams {
      let iv = out.ivars();
      if !iv.stopped.load(Ordering::Relaxed) {
        continue;
      }
      match start_stream(stream) {
        Ok(()) => {
          iv.stopped.store(false, Ordering::Relaxed);
          // The next frame is complete either way: treat it as all new.
          *iv.damage.lock().unwrap() = None;
          log::info!("display {} capture restarted", iv.index);
        }
        Err(e) => {
          log::debug!("display {} restart: {e:#}", iv.index);
          all = false;
        }
      }
    }
    all
  }
}

/// Where an SCStream call's outcome arrives: its error, if any.
type Outcome = mpsc::Receiver<Option<String>>;

/// A completion handler for SCStream calls, and where its outcome arrives.
fn completion() -> (RcBlock<dyn Fn(*mut NSError)>, Outcome) {
  let (tx, rx) = mpsc::channel();
  let done = RcBlock::new(move |err: *mut NSError| {
    let _ = tx.send(unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string()));
  });
  (done, rx)
}

fn wait(rx: &Outcome) -> Result<()> {
  match rx.recv_timeout(Duration::from_secs(10)) {
    Ok(None) => Ok(()),
    Ok(Some(e)) => bail!("{e}"),
    Err(_) => bail!("no answer")
  }
}

fn start_stream(stream: &SCStream) -> Result<()> {
  let (done, rx) = completion();
  unsafe { stream.startCaptureWithCompletionHandler(Some(&done)) };
  wait(&rx)
}

/// Start one stream per display; the main display is index 0. `audio`
/// receives system audio from the first stream.
/// `yuv`: frames in 4:2:0 (cheapest to encode, but no exact pixels for
/// lossless tiles) instead of BGRA.
pub fn start(slot: &FrameSlot, fps: u32, yuv: bool, audio: Option<AudioSink>) -> Result<Capture> {
  let content = shareable_content().context(
    "listing displays (grant Screen Recording to this app or terminal in System Settings → \
     Privacy & Security)"
  )?;
  let mut sc_displays: Vec<Retained<SCDisplay>> = unsafe { content.displays() }.to_vec();
  // Sleeping displays aren't listed: wake them and look again.
  for _ in 0..20 {
    if !sc_displays.is_empty() {
      break;
    }
    log::info!("no displays listed (asleep?); waking them");
    super::power::wake_display();
    std::thread::sleep(Duration::from_millis(500));
    sc_displays = unsafe { shareable_content()?.displays() }.to_vec();
  }
  if sc_displays.is_empty() {
    bail!("no displays to capture");
  }
  let main = CGMainDisplayID();
  sc_displays.sort_by_key(|d| unsafe { d.displayID() } != main);
  let mut displays = Vec::new();
  let mut info = Vec::new();
  let mut streams = Vec::new();
  let mut queues = Vec::new();
  let mut audio = audio;
  for (i, d) in sc_displays.iter().enumerate() {
    let id = unsafe { d.displayID() };
    let bounds = CGDisplayBounds(id);
    let (width, height) = display_pixels(id, bounds);
    let disp = Display {
      bounds,
      scale: width as f64 / bounds.size.width.max(1.0)
    };
    let name = if CGDisplayIsBuiltin(id) {
      "Built-in Display".to_string()
    } else {
      format!("Display {id}")
    };
    let config = unsafe { SCStreamConfiguration::new() };
    let captures_audio = audio.is_some();
    unsafe {
      config.setWidth(width as usize);
      config.setHeight(height as usize);
      config.setPixelFormat(if yuv {
        // BT.709 matrix, as the encoder signals.
        config.setColorMatrix(kCVImageBufferYCbCrMatrix_ITU_R_709_2);
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
      } else {
        kCVPixelFormatType_32BGRA
      });
      config.setShowsCursor(false);
      config.setMinimumFrameInterval(CMTime {
        value: 1,
        timescale: fps.max(1) as i32,
        flags: CMTimeFlags::Valid,
        epoch: 0
      });
      // Frames we hold: the slot's latest, one being encoded, the last one
      // kept for re-encodes. More would delay nothing, fewer starves SCK.
      config.setQueueDepth(6);
      config.setColorSpaceName(kCGColorSpaceSRGB);
      if captures_audio {
        config.setCapturesAudio(true);
        config.setSampleRate(continuum_core::audio::SAMPLE_RATE as isize);
        config.setChannelCount(continuum_core::audio::CHANNELS as isize);
        config.setExcludesCurrentProcessAudio(true);
      }
    }
    let filter = unsafe {
      SCContentFilter::initWithDisplay_excludingWindows(
        SCContentFilter::alloc(),
        d,
        &NSArray::new()
      )
    };
    let output = StreamOutput::new(Ivars {
      index: i as u32,
      slot: slot.clone(),
      width,
      height,
      damage: Mutex::new(Some(Vec::new())),
      last_publish_us: AtomicU64::new(0),
      logged: AtomicBool::new(false),
      layout: if yuv {
        PixelLayout::Nv12
      } else {
        PixelLayout::Bgra
      },
      stopped: AtomicBool::new(false),
      audio: if captures_audio { audio.take() } else { None }
    });
    let delegate = ProtocolObject::from_ref(&*output);
    let stream = unsafe {
      SCStream::initWithFilter_configuration_delegate(
        SCStream::alloc(),
        &filter,
        &config,
        Some(delegate)
      )
    };
    // Frames arrive at the priority the threads they go on to run at
    // (`continuum_core::sched`).
    let attr = continuum_core::sched::enabled().then(|| {
      DispatchQueueAttr::with_qos_class(DispatchQueueAttr::SERIAL, DispatchQoS::UserInteractive, 0)
    });
    let queue = DispatchQueue::new(&format!("continuum.capture.{i}"), attr.as_deref());
    let out = ProtocolObject::from_ref(&*output);
    unsafe {
      stream.addStreamOutput_type_sampleHandlerQueue_error(
        out,
        SCStreamOutputType::Screen,
        Some(&queue)
      )
    }
    .map_err(|e| anyhow!("adding stream output: {}", e.localizedDescription()))?;
    if captures_audio {
      unsafe {
        stream.addStreamOutput_type_sampleHandlerQueue_error(
          out,
          SCStreamOutputType::Audio,
          Some(&queue)
        )
      }
      .map_err(|e| anyhow!("adding audio output: {}", e.localizedDescription()))?;
    }
    start_stream(&stream).with_context(|| format!("starting capture of display {id}"))?;
    log::info!(
      "display {i} ({name}, id {id}): {width}x{height} px, {}x{} pt at ({}, {}){}",
      bounds.size.width,
      bounds.size.height,
      bounds.origin.x,
      bounds.origin.y,
      if captures_audio { ", system audio" } else { "" }
    );
    info.push(DisplayInfo {
      id: i as u32,
      name,
      x: bounds.origin.x as i32,
      y: bounds.origin.y as i32,
      width,
      height,
      is_virtual: false
    });
    displays.push(disp);
    streams.push((stream, output));
    queues.push(queue);
  }
  Ok(Capture {
    displays,
    info,
    slot: slot.clone(),
    streams,
    paused: Mutex::new(false),
    _queues: queues
  })
}
