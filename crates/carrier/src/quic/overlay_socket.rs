//! quinn's socket over an overlay route's datagram flow (rjyo/moshi#829).
//!
//! One connected peer: every datagram goes to, and comes from, the logical
//! peer address the dialer reported. No GSO/GRO, no ECN, never fragments
//! (the endpoint's MTU discovery is capped at the flow's datagram budget).
//! The flow's liveness socket ending, or a dead-flow errno on the datagram
//! socket, ends the endpoint like the stuck-socket rule in `udp.rs` does,
//! and the link redials through the dialer.

use std::fmt;
use std::future::Future;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{ready, Context, Poll};

use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};

use super::udp::MAX_MISSES;
use crate::overlay::{dead_flow, Dialed};

/// Counters, for tests and diagnostics.
#[derive(Debug, Default)]
pub struct OverlayStats {
    pub sent: AtomicU64,
    pub received: AtomicU64,
    pub dropped_enobufs: AtomicU64,
    pub dropped_oversize: AtomicU64,
    pub dropped_wrong_peer: AtomicU64,
}

pub struct OverlaySocket {
    io: tokio::net::UnixDatagram,
    ctl: tokio::net::UnixStream,
    local: SocketAddr,
    peer: SocketAddr,
    max: usize,
    misses: AtomicU32,
    pub stats: Arc<OverlayStats>,
}

impl fmt::Debug for OverlaySocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OverlaySocket").field("peer", &self.peer).field("max", &self.max).finish_non_exhaustive()
    }
}

impl OverlaySocket {
    /// Wraps a UDP dial to `port`. Must run within a tokio runtime.
    pub fn new(d: Dialed, port: u16) -> io::Result<OverlaySocket> {
        let ctl = d.ctl.ok_or_else(|| io::Error::other("overlay UDP dial without a liveness fd"))?;
        let io = UnixDatagram::from(d.fd);
        io.set_nonblocking(true)?;
        let ctl = UnixStream::from(ctl);
        ctl.set_nonblocking(true)?;
        let peer = SocketAddr::new(d.peer_ip, port);
        // A logical local address of the peer's family: quinn reads it.
        let local: SocketAddr = if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse().expect("literal");
        Ok(OverlaySocket {
            io: tokio::net::UnixDatagram::from_std(io)?,
            ctl: tokio::net::UnixStream::from_std(ctl)?,
            local,
            peer,
            max: d.max_datagram,
            misses: AtomicU32::new(0),
            stats: Arc::default(),
        })
    }

    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    pub fn max_datagram(&self) -> usize {
        self.max
    }

    /// A second handle on the liveness socket, for a watcher that closes
    /// the connection as soon as the flow ends (the endpoint driver alone
    /// would leave the connection to its idle timeout).
    pub fn liveness(&self) -> io::Result<tokio::net::UnixStream> {
        use std::os::fd::{AsFd, BorrowedFd};
        let fd: BorrowedFd<'_> = self.ctl.as_fd();
        let dup = UnixStream::from(fd.try_clone_to_owned()?);
        dup.set_nonblocking(true)?;
        tokio::net::UnixStream::from_std(dup)
    }

    /// EOF (or anything) on the liveness socket: the runtime ended the flow.
    fn ctl_ended(&self, cx: &mut Context) -> bool {
        if self.ctl.poll_read_ready(cx).is_ready() {
            let mut b = [0u8; 1];
            !matches!(self.ctl.try_read(&mut b), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
        } else {
            false
        }
    }
}

impl AsyncUdpSocket for OverlaySocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(Writable { sock: self, fut: None })
    }

    fn try_send(&self, t: &Transmit) -> io::Result<()> {
        if t.destination != self.peer {
            self.stats.dropped_wrong_peer.fetch_add(1, Ordering::Relaxed);
            debug_assert!(false, "overlay socket asked to send to {}", t.destination);
            return Ok(());
        }
        if t.contents.len() > self.max {
            // MTU discovery is capped at max; a probe can't exceed it.
            self.stats.dropped_oversize.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        match self.io.try_send(t.contents) {
            Ok(_) => {
                self.stats.sent.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            // Darwin: a full runtime queue is ENOBUFS while the socket
            // keeps polling writable; waiting would spin. Drop, as UDP does.
            Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => {
                self.stats.dropped_enobufs.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn poll_recv(&self, cx: &mut Context, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
        loop {
            if self.ctl_ended(cx) {
                return Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, "quic: overlay flow ended")));
            }
            ready!(self.io.poll_recv_ready(cx))?;
            match self.io.try_recv(&mut bufs[0]) {
                Ok(n) => {
                    self.misses.store(0, Ordering::Relaxed);
                    self.stats.received.fetch_add(1, Ordering::Relaxed);
                    meta[0] = RecvMeta { addr: self.peer, len: n, stride: n, ..Default::default() };
                    return Poll::Ready(Ok(1));
                }
                Err(e) if dead_flow(&e) => {
                    return Poll::Ready(Err(io::Error::new(e.kind(), format!("quic: overlay flow ended: {e}"))));
                }
                Err(e) => {
                    // The stuck-socket rule (udp.rs): reads that keep
                    // yielding nothing end the endpoint instead of spinning.
                    if self.misses.fetch_add(1, Ordering::Relaxed) + 1 >= MAX_MISSES {
                        let kind = if e.kind() == io::ErrorKind::WouldBlock { io::ErrorKind::BrokenPipe } else { e.kind() };
                        return Poll::Ready(Err(io::Error::new(kind, format!("quic: overlay socket stuck: {e}"))));
                    }
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    fn max_transmit_segments(&self) -> usize {
        1
    }

    fn max_receive_segments(&self) -> usize {
        1
    }

    fn may_fragment(&self) -> bool {
        false
    }
}

type WritableFut = Pin<Box<dyn Future<Output = io::Result<()>> + Send + Sync>>;

/// A connection's wait for the socket to take a send (see udp.rs: one
/// future per waiter, not poll_send_ready's single waker).
struct Writable {
    sock: Arc<OverlaySocket>,
    fut: Option<WritableFut>,
}

impl fmt::Debug for Writable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Writable").finish_non_exhaustive()
    }
}

impl UdpPoller for Writable {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let fut = this.fut.get_or_insert_with(|| {
            let sock = this.sock.clone();
            Box::pin(async move { sock.io.writable().await })
        });
        let r = fut.as_mut().poll(cx);
        if r.is_ready() {
            this.fut = None;
        }
        r
    }
}
