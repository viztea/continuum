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

fn open(client: Arc<Client>) -> anyhow::Result<cpal::Stream> {
  let device = cpal::default_host()
    .default_output_device()
    .ok_or_else(|| anyhow::anyhow!("no output device"))?;
  let config = cpal::StreamConfig {
    channels: 2,
    sample_rate: 48_000,
    buffer_size: cpal::BufferSize::Default
  };
  let (mut left, mut right) = (Vec::new(), Vec::new());
  let stream = device.build_output_stream(
    config,
    move |out: &mut [f32], _| {
      let frames = out.len() / 2;
      left.resize(frames, 0.0);
      right.resize(frames, 0.0);
      client.read_audio(&mut left, &mut right);
      for (i, px) in out.chunks_exact_mut(2).enumerate() {
        px[0] = left[i];
        px[1] = right[i];
      }
    },
    |e| log::warn!("audio output: {e}"),
    None
  )?;
  stream.play()?;
  Ok(stream)
}
