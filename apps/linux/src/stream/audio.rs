//! Host audio out through cpal (48 kHz stereo). The output callback pulls
//! from the viewer core's jitter buffer. The stream lives on its own thread
//! (cpal streams aren't `Send` everywhere).

use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;

use continuum_viewer::client::Client;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

enum Cmd {
  Play(bool),
  Stop
}

pub struct Audio {
  tx: Sender<Cmd>,
  thread: Option<JoinHandle<()>>
}

impl Audio {
  /// Starts silent: the output opens on the first `set_playing(true)`.
  pub fn start(client: Arc<Client>) -> Self {
    let (tx, rx) = channel();
    let thread = std::thread::Builder::new()
      .name("audio".into())
      .spawn(move || {
        // Muting closes the output rather than pausing it: PipeWire's ALSA
        // device can't pause.
        let mut stream: Option<cpal::Stream> = None;
        while let Ok(cmd) = rx.recv() {
          match cmd {
            Cmd::Play(true) if stream.is_none() => match open(client.clone()) {
              Ok(s) => stream = Some(s),
              Err(e) => log::warn!("audio output: {e}")
            },
            Cmd::Play(false) => stream = None,
            Cmd::Play(true) => {}
            Cmd::Stop => break
          }
        }
      })
      .ok();
    Self { tx, thread }
  }

  pub fn set_playing(&self, on: bool) {
    let _ = self.tx.send(Cmd::Play(on));
  }

  pub fn stop(mut self) {
    let _ = self.tx.send(Cmd::Stop);
    if let Some(t) = self.thread.take() {
      let _ = t.join();
    }
  }
}

/// Frames per output callback: 5 ms. Measured through PipeWire's ALSA
/// device, samples then reach the speakers 11 ms after the callback
/// instead of 24 ms with the device's default (512 frames), with no
/// underruns. `CONTINUUM_AUDIO_FRAMES` overrides it (0: the default).
const FRAMES: u32 = 240;

fn open(client: Arc<Client>) -> anyhow::Result<cpal::Stream> {
  let device = cpal::default_host()
    .default_output_device()
    .ok_or_else(|| anyhow::anyhow!("no output device"))?;
  let frames = std::env::var("CONTINUUM_AUDIO_FRAMES")
    .ok()
    .and_then(|v| v.parse().ok())
    .unwrap_or(FRAMES);
  let build = |buffer_size| {
    let config = cpal::StreamConfig { channels: 2, sample_rate: 48_000, buffer_size };
    device.build_output_stream(
      config,
      callback(client.clone()),
      |e| log::warn!("audio output: {e}"),
      None
    )
  };
  let stream = match frames {
    0 => build(cpal::BufferSize::Default)?,
    n => build(cpal::BufferSize::Fixed(n)).or_else(|e| {
      log::info!("audio output: {n} frames per callback refused ({e}); the device's default");
      build(cpal::BufferSize::Default)
    })?
  };
  stream.play()?;
  Ok(stream)
}

/// Fills the output from the stream's audio, interleaving its channels.
fn callback(client: Arc<Client>) -> impl FnMut(&mut [f32], &cpal::OutputCallbackInfo) {
  let (mut left, mut right) = (Vec::new(), Vec::new());
  // How far ahead of the speakers the callback writes, logged once.
  let mut calls = 0u32;
  move |out, info| {
    calls += 1;
    if calls == 200 {
      let t = info.timestamp();
      let ahead = t.playback.duration_since(t.callback);
      log::info!(
        "audio output: {} frames per callback, {:.1} ms before playback",
        out.len() / 2,
        ahead.as_secs_f64() * 1000.0
      );
    }
    let frames = out.len() / 2;
    left.resize(frames, 0.0);
    right.resize(frames, 0.0);
    client.read_audio(&mut left, &mut right);
    for (i, px) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
      px[0] = left[i];
      px[1] = right[i];
    }
  }
}
