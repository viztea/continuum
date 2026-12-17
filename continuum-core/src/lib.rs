//! Continuum core: sans-IO protocol shared by host and viewer.
//!
//! - [`wire`]: datagram + message encoding
//! - [`crypto`]: Noise XX handshake and stateless (loss-tolerant) transport
//! - [`fec`]: frame → Reed-Solomon shards, and shard reassembly
//! - [`session`]: reliable control channel, acks, ping/clock sync on top of a
//!   transport
//! - [`input`]: input event model (USB HID key usages)
//! - `audio` (feature `opus`): Opus codec and the viewer's jitter buffer
//! - [`sched`]: priority for the threads frames and input pass through

pub mod abr;
#[cfg(feature = "opus")]
pub mod audio;
pub mod clipboard;
pub mod clock;
pub mod crypto;
pub mod fec;
pub mod input;
pub mod net;
pub mod sched;
pub mod session;
pub mod wire;

pub use clock::now_us;
