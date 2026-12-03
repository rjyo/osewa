//! Route dialers: carriers over an in-app overlay network (rjyo/moshi#829)
//! instead of the OS network stack.
//!
//! A [`Dialer`] is bound to one route (an opaque identity the app owns).
//! The carriers never resolve the host or open an OS socket for such a
//! route: the WebSocket's TCP and QUIC's UDP both come from the dialer, and
//! a dial failure is final for that attempt (no direct fallback).
//!
//! Fd contract (the overlay runtime's, `moshi_overlay.h`):
//! - TCP: `fd` is a connected SOCK_STREAM socket.
//! - UDP: `fd` is a connected AF_UNIX SOCK_DGRAM socket, one datagram per
//!   send/recv of at most `max_datagram` bytes, and `ctl` is a SOCK_STREAM
//!   liveness socket: EOF there (or ECONNRESET / ENOTCONN / ECONNREFUSED on
//!   `fd`) means the flow is gone. ENOBUFS on send is a dropped datagram.
//!
//! The trait shape matches rt-core's `rt_util::dialer`, and the C struct
//! (osewa.h `osewa_dialer`) matches its `RtDialer`, so an app hands both
//! libraries the same dialer.

use std::fmt;
use std::io;
use std::net::IpAddr;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::Duration;

/// Values match `MO_PROTO_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Proto {
    Tcp = 1,
    Udp = 2,
}

/// A dialled flow; the fds are owned.
#[derive(Debug)]
pub struct Dialed {
    pub fd: OwnedFd,
    pub ctl: Option<OwnedFd>,
    pub max_datagram: usize,
    /// The logical peer address: a label, never dialled.
    pub peer_ip: IpAddr,
}

/// A typed dial failure (`MO_E_*` code and its name).
#[derive(Debug, Clone)]
pub struct DialError {
    pub code: i32,
    pub name: String,
    pub msg: String,
}

impl fmt::Display for DialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.msg.is_empty() {
            write!(f, "overlay dial failed: {}", self.name)
        } else {
            write!(f, "overlay dial failed: {}: {}", self.name, self.msg)
        }
    }
}

impl std::error::Error for DialError {}

impl From<DialError> for io::Error {
    fn from(e: DialError) -> Self {
        let kind = match e.code {
            3 => io::ErrorKind::Interrupted,
            4 => io::ErrorKind::TimedOut,
            _ => io::ErrorKind::ConnectionRefused,
        };
        io::Error::new(kind, e)
    }
}

/// One in-flight dial with its own cancel handle.
pub trait DialOp: Send + Sync {
    fn dial(&self, proto: Proto, port: u16, timeout: Duration) -> Result<Dialed, DialError>;
    /// Safe from any thread, idempotent; a blocked `dial` returns promptly.
    fn cancel(&self);
}

/// A dialer bound to one route.
pub trait Dialer: Send + Sync + fmt::Debug {
    fn route(&self) -> &str;
    fn op(&self) -> Box<dyn DialOp>;
}

struct CancelOnDrop(Arc<Box<dyn DialOp>>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Dials on a blocking thread. Dropping the future (a race lost, a
/// timeout) cancels the dial, so no worker stays blocked; a flow that
/// lands after that is closed when its result is dropped.
pub async fn dial(dialer: &Arc<dyn Dialer>, proto: Proto, port: u16, timeout: Duration) -> io::Result<Dialed> {
    let op = Arc::new(dialer.op());
    let _cancel = CancelOnDrop(op.clone());
    let worker = op.clone();
    tokio::task::spawn_blocking(move || worker.dial(proto, port, timeout))
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::from)
}

/// Whether an error on an overlay datagram socket means the flow is gone.
pub fn dead_flow(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ECONNRESET) | Some(libc::ENOTCONN) | Some(libc::ECONNREFUSED) | Some(libc::EPIPE)
    )
}
