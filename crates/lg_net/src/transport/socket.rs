//! The "socket" abstraction the transport sends through.
//!
//! The client/server code only needs two operations: send a datagram to an address, and
//! receive one if any is waiting. Putting them behind a trait lets us swap in:
//! - [`UdpSocket`]: a real, non-blocking `std::net::UdpSocket`;
//! - [`MemorySocket`]: an in-process fake network (tests run with no OS sockets, no ports,
//!   and fully controlled time);
//! - [`SimulatedSocket`](super::SimulatedSocket): wraps either one and adds latency, loss,
//!   duplication and reordering.
//!
//! Every call takes `now`: real sockets ignore it, but the simulator needs to know the
//! time to decide when a delayed packet is "delivered". Time is always passed in (never
//! read from the clock here) so tests can fast-forward.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// A datagram socket. Implementations must never block.
pub trait Socket: Send {
    /// Send one datagram. Errors are reported but the transport treats them as packet loss
    /// (UDP is unreliable anyway).
    fn send_to(&mut self, now: Instant, data: &[u8], to: SocketAddr) -> io::Result<()>;

    /// Receive one datagram into `buf` if one is ready: `Ok(Some((len, from)))`, or
    /// `Ok(None)` if nothing is waiting. A datagram longer than `buf` is truncated (or
    /// reported as an error, depending on the OS); the transport then drops it because its
    /// buffer is one byte bigger than the largest valid packet.
    fn recv_from(
        &mut self,
        now: Instant,
        buf: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>>;

    /// The local address, if it has one.
    fn local_addr(&self) -> io::Result<SocketAddr>;
}

/// A real UDP socket in non-blocking mode.
///
/// Non-blocking means `recv_from` returns immediately with "would block" when nothing has
/// arrived, instead of freezing the game loop until a packet comes in. We poll it once per
/// tick.
#[derive(Debug)]
pub struct UdpSocket {
    inner: std::net::UdpSocket,
}

impl UdpSocket {
    pub fn bind(addr: SocketAddr) -> io::Result<Self> {
        let inner = std::net::UdpSocket::bind(addr)?;
        inner.set_nonblocking(true)?;
        Ok(Self { inner })
    }
}

impl Socket for UdpSocket {
    fn send_to(&mut self, _now: Instant, data: &[u8], to: SocketAddr) -> io::Result<()> {
        self.inner.send_to(data, to).map(|_| ())
    }

    fn recv_from(
        &mut self,
        _now: Instant,
        buf: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        match self.inner.recv_from(buf) {
            Ok(r) => Ok(Some(r)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

/// Max datagrams queued per in-memory socket; beyond that new ones are dropped, like a
/// full OS receive buffer. Keeps memory bounded if a test never reads.
const MEMORY_QUEUE_LIMIT: usize = 4096;

type Inbox = VecDeque<(SocketAddr, Vec<u8>)>;

/// An in-process "network": a set of mailboxes keyed by address. Cheap to clone (shared).
#[derive(Debug, Clone, Default)]
pub struct MemoryNetwork {
    inboxes: Arc<Mutex<HashMap<SocketAddr, Inbox>>>,
}

impl MemoryNetwork {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a socket "bound" to `addr`. Datagrams to an address with no socket vanish.
    pub fn socket(&self, addr: SocketAddr) -> MemorySocket {
        self.lock().entry(addr).or_default();
        MemorySocket {
            net: self.clone(),
            addr,
        }
    }

    /// Inject raw bytes "from" any address (for spoofing / fuzz tests).
    pub fn inject(&self, from: SocketAddr, to: SocketAddr, data: &[u8]) {
        if let Some(q) = self.lock().get_mut(&to)
            && q.len() < MEMORY_QUEUE_LIMIT
        {
            q.push_back((from, data.to_vec()));
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SocketAddr, Inbox>> {
        // A poisoned mutex only means another test thread panicked mid-push; the queue data
        // is still consistent, so keep going.
        self.inboxes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One endpoint on a [`MemoryNetwork`].
#[derive(Debug)]
pub struct MemorySocket {
    net: MemoryNetwork,
    addr: SocketAddr,
}

impl Socket for MemorySocket {
    fn send_to(&mut self, _now: Instant, data: &[u8], to: SocketAddr) -> io::Result<()> {
        self.net.inject(self.addr, to, data);
        Ok(())
    }

    fn recv_from(
        &mut self,
        _now: Instant,
        buf: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        let item = self
            .net
            .lock()
            .get_mut(&self.addr)
            .and_then(|q| q.pop_front());
        Ok(item.map(|(from, data)| {
            // Truncate like a real UDP socket does.
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            (n, from)
        }))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.addr)
    }
}

impl Drop for MemorySocket {
    fn drop(&mut self) {
        // "Close" the port so later datagrams to it are dropped.
        self.net.lock().remove(&self.addr);
    }
}
