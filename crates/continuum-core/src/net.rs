//! Socket setup shared by host and viewer.

use std::io;
use std::net::{SocketAddr, UdpSocket};

use socket2::{Domain, Protocol, Socket, Type};

/// DSCP AF41 (interactive video) in the TOS byte.
const TOS_AF41: u32 = 0x88;

/// Bind a UDP socket with large kernel buffers (keyframes arrive as bursts of
/// hundreds of datagrams) and an interactive-video DSCP mark.
pub fn bind_udp(addr: SocketAddr, buffer_bytes: usize) -> io::Result<UdpSocket> {
  let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
  if addr.is_ipv6() {
    let _ = socket.set_only_v6(false);
  }
  if let Err(e) = socket.set_recv_buffer_size(buffer_bytes) {
    log::warn!("SO_RCVBUF {buffer_bytes}: {e}");
  }
  if let Err(e) = socket.set_send_buffer_size(buffer_bytes) {
    log::warn!("SO_SNDBUF {buffer_bytes}: {e}");
  }
  if addr.is_ipv4() {
    let _ = socket.set_tos_v4(TOS_AF41);
  }
  socket.bind(&addr.into())?;
  Ok(socket.into())
}
