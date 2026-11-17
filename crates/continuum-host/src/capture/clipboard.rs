//! Host clipboard plumbing between the platform watcher and the server.

use std::sync::mpsc;

/// Clipboard content: kind (`continuum_core::clipboard::KIND_*`) and bytes.
pub type Content = (u8, Vec<u8>);

pub struct ClipboardChannel {
  /// Copied on the host, to send to the viewer.
  pub local: mpsc::Receiver<Content>,
  /// From the viewer, to put on the host clipboard.
  pub remote: mpsc::Sender<Content>
}
