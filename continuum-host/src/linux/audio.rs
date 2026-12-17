//! Host audio output capture: the default sink's monitor through PipeWire
//! (`stream.capture.sink`), 48 kHz stereo float, encoded to Opus in 10 ms
//! frames. The stream is paused whenever nobody is listening.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use anyhow::{Result, anyhow};
use continuum_core::audio::{CHANNELS, Encoder, FRAME, SAMPLE_RATE};
use continuum_core::now_us;
use pipewire as pw;
use pw::spa;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pw::spa::pod::Pod;

use crate::capture::audio::{AudioCapture, EncodedAudio};

pub fn start(bitrate: i32) -> Option<AudioCapture> {
  let (tx, rx) = mpsc::channel();
  let active = Arc::new(AtomicBool::new(false));
  let flag = active.clone();
  let spawned = std::thread::Builder::new()
    .name("audio".into())
    .spawn(move || {
      if let Err(e) = run(bitrate, &flag, tx) {
        log::warn!("audio capture stopped: {e:#}");
      }
    });
  match spawned {
    Ok(_) => Some(AudioCapture { frames: rx, active }),
    Err(e) => {
      log::warn!("audio capture unavailable: {e}");
      None
    }
  }
}

fn format_pod() -> Result<Vec<u8>> {
  let mut info = AudioInfoRaw::new();
  info.set_format(AudioFormat::F32LE);
  info.set_rate(SAMPLE_RATE);
  info.set_channels(CHANNELS as u32);
  let mut pos = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
  pos[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
  pos[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
  info.set_position(pos);
  let obj = spa::pod::Object {
    type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
    id: spa::param::ParamType::EnumFormat.as_raw(),
    properties: info.into()
  };
  Ok(
    spa::pod::serialize::PodSerializer::serialize(
      std::io::Cursor::new(Vec::new()),
      &spa::pod::Value::Object(obj)
    )
    .map_err(|e| anyhow!("serializing audio format: {e:?}"))?
    .0
    .into_inner()
  )
}

struct State {
  encoder: Encoder,
  /// Interleaved samples not yet encoded.
  pending: Vec<f32>,
  out: Vec<u8>,
  tx: mpsc::Sender<EncodedAudio>
}

fn run(bitrate: i32, active: &Arc<AtomicBool>, tx: mpsc::Sender<EncodedAudio>) -> Result<()> {
  pw::init();
  let mainloop = pw::main_loop::MainLoopRc::new(None)?;
  let context = pw::context::ContextRc::new(&mainloop, None)?;
  let core = context.connect_rc(None)?;
  let stream = pw::stream::StreamRc::new(
    core,
    "continuum-audio",
    pw::properties::properties! {
      *pw::keys::MEDIA_TYPE => "Audio",
      *pw::keys::MEDIA_CATEGORY => "Capture",
      *pw::keys::MEDIA_ROLE => "Music",
      // Record what the default output plays (its monitor).
      *pw::keys::STREAM_CAPTURE_SINK => "true",
      *pw::keys::NODE_LATENCY => "480/48000",
      *pw::keys::NODE_NAME => "continuum-audio",
    }
  )?;
  let state = State {
    encoder: Encoder::new(bitrate)?,
    pending: Vec::with_capacity(FRAME * CHANNELS * 4),
    out: Vec::new(),
    tx
  };
  let _listener = stream
    .add_local_listener_with_user_data(state)
    .state_changed(|_, _, old, new| log::info!("audio stream {old:?} → {new:?}"))
    .process(|stream, st| {
      let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
      };
      let now = now_us();
      let Some(d) = buffer.datas_mut().first_mut() else {
        return;
      };
      let (offset, size) = (d.chunk().offset() as usize, d.chunk().size() as usize);
      let Some(bytes) = d.data() else { return };
      let Some(bytes) = bytes.get(offset..offset + size) else {
        return;
      };
      st.pending.extend(
        bytes
          .chunks_exact(4)
          .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
      );
      let per_frame = FRAME * CHANNELS;
      while st.pending.len() >= per_frame {
        // Timestamp of this frame's first sample.
        let queued = (st.pending.len() / CHANNELS) as u64;
        let capture_us = now.saturating_sub(queued * 1_000_000 / SAMPLE_RATE as u64);
        if st
          .encoder
          .encode(&st.pending[..per_frame], &mut st.out)
          .is_ok()
        {
          let _ = st
            .tx
            .send(EncodedAudio { capture_us, data: st.out.clone() });
        }
        st.pending.drain(..per_frame);
      }
    })
    .register()?;

  let pod = format_pod()?;
  let mut params = [Pod::from_bytes(&pod).ok_or_else(|| anyhow!("bad audio format pod"))?];
  stream.connect(
    spa::utils::Direction::Input,
    None,
    pw::stream::StreamFlags::AUTOCONNECT |
      pw::stream::StreamFlags::MAP_BUFFERS |
      pw::stream::StreamFlags::INACTIVE,
    &mut params
  )?;
  log::info!(
    "audio capture ready (default output monitor, Opus {} kbps)",
    bitrate / 1000
  );

  // Follow the "anyone listening" switch.
  let running = Rc::new(Cell::new(false));
  let timer = mainloop.loop_().add_timer({
    let stream = stream.clone();
    let active = active.clone();
    let running = running.clone();
    move |_| {
      let want = active.load(Ordering::Relaxed);
      if want != running.get() {
        running.set(want);
        log::info!("audio capture {}", if want { "on" } else { "off" });
        if let Err(e) = stream.set_active(want) {
          log::warn!("audio stream set_active({want}): {e}");
        }
      }
    }
  });
  timer
    .update_timer(
      Some(Duration::from_millis(100)),
      Some(Duration::from_millis(100))
    )
    .into_result()
    .map_err(|e| anyhow!("audio timer: {e}"))?;
  mainloop.run();
  Ok(())
}
