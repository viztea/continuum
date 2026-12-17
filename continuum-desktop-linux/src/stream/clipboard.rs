//! Two-way clipboard sync (text and images) through arboard, using the
//! Wayland data-control protocol so it works without focus. The local
//! clipboard is polled; content either side has already seen isn't sent
//! back (fingerprints, as on the Mac).

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use continuum_core::clipboard::{KIND_PNG, KIND_TEXT, fingerprint};
use continuum_viewer::client::Client;

pub enum Msg {
  Client(Arc<Client>),
  Enabled(bool),
  FromHost(u8, Vec<u8>),
  Stop
}

pub struct ClipboardSync {
  tx: Sender<Msg>,
  thread: Option<JoinHandle<()>>
}

impl ClipboardSync {
  pub fn start() -> Self {
    let (tx, rx) = channel();
    let thread = std::thread::Builder::new()
      .name("clipboard".into())
      .spawn(move || run(rx))
      .ok();
    Self { tx, thread }
  }

  pub fn sender(&self) -> Sender<Msg> {
    self.tx.clone()
  }

  pub fn attach(&self, client: Arc<Client>) {
    let _ = self.tx.send(Msg::Client(client));
  }

  pub fn set_enabled(&self, on: bool) {
    let _ = self.tx.send(Msg::Enabled(on));
  }

  pub fn stop(mut self) {
    let _ = self.tx.send(Msg::Stop);
    if let Some(t) = self.thread.take() {
      let _ = t.join();
    }
  }
}

enum Local {
  Text(String),
  Image(arboard::ImageData<'static>)
}

impl Local {
  /// Fingerprint of the content as read here (cheap: no PNG encoding).
  fn fingerprint(&self) -> u64 {
    match self {
      Local::Text(t) => fingerprint(KIND_TEXT, t.as_bytes()),
      Local::Image(i) => fingerprint(KIND_PNG, &i.bytes)
    }
  }

  /// What the host gets: UTF-8 text, or the image as PNG.
  fn encode(self) -> Option<(u8, Vec<u8>)> {
    match self {
      Local::Text(t) => Some((KIND_TEXT, t.into_bytes())),
      Local::Image(img) => {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, img.width as u32, img.height as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().ok()?.write_image_data(&img.bytes).ok()?;
        Some((KIND_PNG, out))
      }
    }
  }
}

/// The local clipboard: text, else an image.
fn read_local(cb: &mut arboard::Clipboard) -> Option<Local> {
  if let Ok(text) = cb.get_text() {
    return (!text.is_empty()).then_some(Local::Text(text));
  }
  cb.get_image().ok().map(Local::Image)
}

fn decode_png(data: &[u8]) -> Option<arboard::ImageData<'static>> {
  let mut dec = png::Decoder::new(std::io::Cursor::new(data));
  dec
    .set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
  let mut reader = dec.read_info().ok()?;
  let mut buf = vec![0; reader.output_buffer_size()?];
  let info = reader.next_frame(&mut buf).ok()?;
  buf.truncate(info.buffer_size());
  let rgba = match info.color_type {
    png::ColorType::Rgba => buf,
    png::ColorType::GrayscaleAlpha => buf
      .as_chunks::<2>()
      .0
      .iter()
      .flat_map(|p| [p[0], p[0], p[0], p[1]])
      .collect(),
    _ => return None
  };
  Some(arboard::ImageData {
    width: info.width as usize,
    height: info.height as usize,
    bytes: rgba.into()
  })
}

fn run(rx: Receiver<Msg>) {
  let mut cb = match arboard::Clipboard::new() {
    Ok(c) => c,
    Err(e) => {
      log::warn!("clipboard unavailable: {e}");
      // Keep draining so senders don't fail.
      while !matches!(rx.recv(), Ok(Msg::Stop) | Err(_)) {}
      return;
    }
  };
  let mut client: Option<Arc<Client>> = None;
  let mut enabled = false;
  // Fingerprint of the local clipboard as last seen (or just set from the
  // host): only changes after that are sent.
  let mut last: Option<u64> = None;
  loop {
    match rx.recv_timeout(Duration::from_millis(400)) {
      Ok(Msg::Client(c)) => client = Some(c),
      Ok(Msg::Enabled(on)) => {
        if on && !enabled {
          // Don't push what's already on the clipboard when sync starts.
          last = read_local(&mut cb).map(|l| l.fingerprint());
        }
        enabled = on;
      }
      Ok(Msg::FromHost(kind, data)) => {
        if !enabled {
          continue;
        }
        let r = match kind {
          KIND_TEXT => cb.set_text(String::from_utf8_lossy(&data).into_owned()),
          KIND_PNG => match decode_png(&data) {
            Some(img) => cb.set_image(img),
            None => continue
          },
          _ => continue
        };
        match r {
          // Not echoed back: remember it as read here.
          Ok(()) => last = read_local(&mut cb).map(|l| l.fingerprint()),
          Err(e) => log::warn!("setting the clipboard: {e}")
        }
      }
      Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
      Err(RecvTimeoutError::Timeout) => {
        let (Some(c), true) = (&client, enabled) else {
          continue;
        };
        if let Some(local) = read_local(&mut cb) {
          let fp = local.fingerprint();
          if last != Some(fp) {
            last = Some(fp);
            if let Some((kind, data)) = local.encode() {
              c.send_clipboard(kind, data);
            }
          }
        }
      }
    }
  }
}
