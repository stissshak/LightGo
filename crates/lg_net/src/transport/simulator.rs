//! Network simulator: makes a perfect local connection behave like the internet.
//!
//! On loopback (or the in-memory network) packets arrive instantly, in order, and never
//! get lost, so bugs in acks, resends or interpolation stay hidden. Real players have
//! 20-150 ms of latency, jitter (latency that varies packet to packet), a few % loss,
//! the occasional duplicate, and reordering. [`SimulatedSocket`] wraps any [`Socket`] and
//! applies those effects in both directions, using a seeded RNG so runs are reproducible.
//!
//! Enable it from the environment without recompiling:
//!
//! ```text
//! LIGHTGO_NETSIM="latency=80,jitter=10,loss=5,dup=1,reorder=2,seed=7"
//! ```
//!
//! `latency`/`jitter` are milliseconds **per direction** (so `latency=50` adds ~100 ms of
//! round trip when applied to both directions), `loss`/`dup`/`reorder` are percentages.
//! See [`SimConfig::from_env`].

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use super::rng::SimRng;
use super::socket::Socket;

/// The conditions of one direction of a link.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkConditions {
    /// Base one-way delay.
    pub latency: Duration,
    /// Each packet gets an extra delay uniformly in `[-jitter, +jitter]` (never below 0).
    /// Jitter alone already causes reordering when it exceeds the gap between packets.
    pub jitter: Duration,
    /// Probability (0..=1) that a packet is dropped.
    pub loss: f64,
    /// Probability that a packet is delivered twice.
    pub duplicate: f64,
    /// Probability that a packet is held back an extra `reorder_delay`, so packets sent
    /// after it overtake it.
    pub reorder: f64,
    pub reorder_delay: Duration,
}

impl Default for LinkConditions {
    fn default() -> Self {
        Self {
            latency: Duration::ZERO,
            jitter: Duration::ZERO,
            loss: 0.0,
            duplicate: 0.0,
            reorder: 0.0,
            reorder_delay: Duration::from_millis(40),
        }
    }
}

/// Simulator settings for both directions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SimConfig {
    /// Applied to packets this endpoint sends.
    pub outgoing: LinkConditions,
    /// Applied to packets this endpoint receives.
    pub incoming: LinkConditions,
    /// RNG seed. The two directions use different streams derived from it.
    pub seed: u64,
}

impl SimConfig {
    /// Same conditions both ways.
    pub fn symmetric(link: LinkConditions, seed: u64) -> Self {
        Self {
            outgoing: link,
            incoming: link,
            seed,
        }
    }

    /// Read `LIGHTGO_NETSIM` (see module docs). `None` if unset or empty. Unknown keys and
    /// bad values are logged and ignored rather than aborting the game.
    pub fn from_env() -> Option<Self> {
        let s = std::env::var("LIGHTGO_NETSIM").ok()?;
        Self::parse(&s)
    }

    /// Parse the `key=value,key=value` format of `LIGHTGO_NETSIM`.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.is_empty() || s == "0" || s.eq_ignore_ascii_case("off") {
            return None;
        }
        let mut link = LinkConditions::default();
        let mut seed = 0x4C47_5345_4544_u64;
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let Some((k, v)) = part.split_once('=') else {
                log::warn!("LIGHTGO_NETSIM: ignoring '{part}' (expected key=value)");
                continue;
            };
            let Ok(n) = v.trim().parse::<f64>() else {
                log::warn!("LIGHTGO_NETSIM: ignoring '{part}' (not a number)");
                continue;
            };
            let n = n.max(0.0);
            let ms = || Duration::from_secs_f64(n / 1000.0);
            match k.trim() {
                "latency" => link.latency = ms(),
                "jitter" => link.jitter = ms(),
                "loss" => link.loss = (n / 100.0).min(1.0),
                "dup" | "duplicate" => link.duplicate = (n / 100.0).min(1.0),
                "reorder" => link.reorder = (n / 100.0).min(1.0),
                "reorder_delay" => link.reorder_delay = ms(),
                "seed" => seed = n as u64,
                other => log::warn!("LIGHTGO_NETSIM: unknown key '{other}'"),
            }
        }
        Some(Self::symmetric(link, seed))
    }
}

/// A packet waiting for its delivery time. Ordered by `(deliver_at, order)` so packets
/// with equal times keep their send order (and the heap pops the earliest first).
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Delayed {
    deliver_at: Instant,
    order: u64,
    addr: SocketAddr,
    data: Vec<u8>,
}

/// One direction: decides the fate of each packet and holds delayed ones.
#[derive(Debug)]
struct Link {
    cond: LinkConditions,
    rng: SimRng,
    queue: BinaryHeap<Reverse<Delayed>>,
    order: u64,
}

/// Cap on packets held in a simulated link (bounded memory, like a router queue).
const LINK_QUEUE_LIMIT: usize = 8192;

impl Link {
    fn new(cond: LinkConditions, seed: u64) -> Self {
        Self {
            cond,
            rng: SimRng::new(seed),
            queue: BinaryHeap::new(),
            order: 0,
        }
    }

    fn push(&mut self, now: Instant, addr: SocketAddr, data: &[u8]) {
        if self.rng.chance(self.cond.loss) {
            return;
        }
        let copies = if self.rng.chance(self.cond.duplicate) {
            2
        } else {
            1
        };
        for _ in 0..copies {
            if self.queue.len() >= LINK_QUEUE_LIMIT {
                return;
            }
            let jitter = self.cond.jitter.as_secs_f64() * self.rng.next_signed();
            let mut delay = (self.cond.latency.as_secs_f64() + jitter).max(0.0);
            if self.rng.chance(self.cond.reorder) {
                delay += self.cond.reorder_delay.as_secs_f64();
            }
            self.order += 1;
            self.queue.push(Reverse(Delayed {
                deliver_at: now + Duration::from_secs_f64(delay),
                order: self.order,
                addr,
                data: data.to_vec(),
            }));
        }
    }

    fn pop_due(&mut self, now: Instant) -> Option<Delayed> {
        if self.queue.peek()?.0.deliver_at <= now {
            self.queue.pop().map(|r| r.0)
        } else {
            None
        }
    }
}

/// Wraps a [`Socket`] and applies [`SimConfig`].
///
/// Outgoing packets are held until their delivery time and handed to the inner socket on
/// the next call (any `send_to`/`recv_from`), so delays have the granularity of how often
/// you call `update`/`flush`. Incoming packets are read from the inner socket immediately
/// and released by `recv_from` once due.
pub struct SimulatedSocket<S: Socket> {
    inner: S,
    out: Link,
    inc: Link,
    recv_buf: Vec<u8>,
}

impl<S: Socket> SimulatedSocket<S> {
    pub fn new(inner: S, config: SimConfig) -> Self {
        Self {
            inner,
            out: Link::new(config.outgoing, config.seed),
            inc: Link::new(config.incoming, config.seed ^ 0xA5A5_A5A5_5A5A_5A5A),
            // Room for any datagram the OS can deliver.
            recv_buf: vec![0; 65_536],
        }
    }

    pub fn inner(&self) -> &S {
        &self.inner
    }

    /// Hand every outgoing packet whose time has come to the real socket.
    fn release_outgoing(&mut self, now: Instant) {
        while let Some(p) = self.out.pop_due(now) {
            // Errors here are just more packet loss.
            let _ = self.inner.send_to(now, &p.data, p.addr);
        }
    }
}

impl<S: Socket> Socket for SimulatedSocket<S> {
    fn send_to(&mut self, now: Instant, data: &[u8], to: SocketAddr) -> io::Result<()> {
        self.out.push(now, to, data);
        self.release_outgoing(now);
        Ok(())
    }

    fn recv_from(
        &mut self,
        now: Instant,
        buf: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        self.release_outgoing(now);
        // Drain the real socket into the incoming delay queue (bounded per call).
        for _ in 0..1024 {
            match self.inner.recv_from(now, &mut self.recv_buf)? {
                Some((n, from)) => {
                    let n = n.min(self.recv_buf.len());
                    self.inc.push(now, from, &self.recv_buf[..n]);
                }
                None => break,
            }
        }
        Ok(self.inc.pop_due(now).map(|p| {
            let n = p.data.len().min(buf.len());
            buf[..n].copy_from_slice(&p.data[..n]);
            (n, p.addr)
        }))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::socket::MemoryNetwork;

    fn addr(p: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], p))
    }

    #[test]
    fn parse_env_string() {
        let c = SimConfig::parse("latency=80, jitter=10,loss=5,dup=1,reorder=2,seed=7").unwrap();
        assert_eq!(c.outgoing.latency, Duration::from_millis(80));
        assert_eq!(c.incoming.jitter, Duration::from_millis(10));
        assert!((c.outgoing.loss - 0.05).abs() < 1e-9);
        assert_eq!(c.seed, 7);
        assert!(SimConfig::parse("off").is_none());
        assert!(SimConfig::parse("").is_none());
        // Garbage is ignored, not fatal.
        assert!(SimConfig::parse("latency=abc,foo").is_some());
    }

    #[test]
    fn latency_loss_and_determinism() {
        let run = |seed| {
            let net = MemoryNetwork::new();
            let link = LinkConditions {
                latency: Duration::from_millis(50),
                loss: 0.25,
                ..Default::default()
            };
            let cfg = SimConfig {
                outgoing: link,
                incoming: LinkConditions::default(),
                seed,
            };
            let mut a = SimulatedSocket::new(net.socket(addr(1)), cfg);
            let mut b = net.socket(addr(2));
            let t0 = Instant::now();
            for i in 0..1000u32 {
                a.send_to(t0, &i.to_le_bytes(), addr(2)).unwrap();
            }
            let mut buf = [0u8; 8];
            // Nothing before 50 ms.
            a.recv_from(t0 + Duration::from_millis(49), &mut buf)
                .unwrap();
            assert!(b.recv_from(t0, &mut buf).unwrap().is_none());
            a.recv_from(t0 + Duration::from_millis(50), &mut buf)
                .unwrap();
            let mut got = Vec::new();
            while let Some((n, _)) = b.recv_from(t0, &mut buf).unwrap() {
                got.push(u32::from_le_bytes(buf[..n].try_into().unwrap()));
            }
            got
        };
        let a = run(1);
        assert!((650..850).contains(&a.len()), "~25% loss, got {}", a.len());
        assert_eq!(a, run(1), "same seed, same result");
        assert_ne!(a, run(2));
    }
}
