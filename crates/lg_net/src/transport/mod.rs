//! UDP transport: moves messages between the game server and its clients.
//!
//! Why UDP and not TCP? TCP delivers every byte, in order. If one packet is lost, every
//! later packet waits behind it until the resend arrives (head-of-line blocking): a 1%
//! loss turns into regular 100+ ms freezes. For a shooter most data (player positions,
//! inputs) is only interesting if it is the *newest*: a lost snapshot should simply be
//! skipped. UDP gives us raw datagrams, and we add exactly the reliability we need on top:
//!
//! - **Connection handshake** with anti-spoofing salts ([`Server`], [`Client`],
//!   `packet.rs`).
//! - **Sequence numbers + acks** on every packet: each packet says which of the last 33
//!   packets it received (`sequence.rs`). From that we get RTT, packet loss, and
//!   "your message was delivered" notifications ([`SendTicket`]).
//! - **Two channels** ([`Channel`]): `Unreliable` (snapshots, inputs: newest wins) and
//!   `Reliable` (ordered and guaranteed: chat, kills, match events).
//! - **Network simulator** ([`SimulatedSocket`], `LIGHTGO_NETSIM`) to test bad networks on
//!   one machine, and an in-memory [`MemoryNetwork`] so tests need no real sockets.
//!
//! # Typical tick (server; the client is the same with `Client`)
//!
//! ```no_run
//! # use lg_net::transport::*;
//! # use std::time::Instant;
//! let mut server = Server::bind("0.0.0.0:27015".parse().unwrap(), ServerConfig::default()).unwrap();
//! loop {
//!     let now = Instant::now();
//!     server.update(now); // read packets, handshakes, timeouts
//!     while let Some(event) = server.receive() {
//!         match event {
//!             ServerEvent::Connected(id) => println!("{id:?} joined"),
//!             ServerEvent::Disconnected(id, why) => println!("{id:?} left: {why:?}"),
//!             ServerEvent::Message(id, channel, bytes) => { /* inputs, chat... */ }
//!         }
//!     }
//!     // ... simulate one tick ...
//!     server.send_to_all(Channel::Unreliable, b"snapshot bytes").unwrap();
//!     server.flush(now); // actually put packets on the wire
//! #   break;
//! }
//! ```
//!
//! `update` and `flush` are separate so messages queued during the tick go out in the
//! same tick instead of waiting for the next `update`.
//!
//! See `docs/learn/06-netcode.md` (part 1) for a beginner walkthrough.

mod client;
pub mod codec;
mod connection;
pub mod packet;
mod rng;
pub mod sequence;
mod server;
mod simulator;
mod socket;

use std::time::Duration;

pub use client::{Client, ClientEvent, ClientState};
pub use connection::RELIABLE_WINDOW;
pub use packet::DenyReason;
pub use rng::SimRng;
pub use sequence::{sequence_diff, sequence_greater_than, sequence_less_than};
pub use server::{Server, ServerEvent};
pub use simulator::{LinkConditions, SimConfig, SimulatedSocket};
pub use socket::{MemoryNetwork, MemorySocket, Socket, UdpSocket};

/// Magic + version at the start of every packet. Bump the low byte whenever the wire
/// format changes, so old and new builds ignore each other instead of misreading bytes.
/// `0x4C47` is "LG".
///
/// History: 4 = pickups; 5 = gameplay framework (welcome handshake with the game's weapon
/// table and movement config, replicated components in snapshots, 3-bit weapon slot in
/// inputs, per-weapon ammo count in the own combat state).
pub const PROTOCOL_ID: u32 = 0x4C47_0005;

/// Largest packet we ever send or accept, in bytes (UDP payload).
///
/// The internet's guaranteed minimum MTU for IPv6 is 1280 bytes, minus 40 (IPv6 header)
/// and 8 (UDP header) = 1232. Staying at 1200 means routers never have to split our
/// packets into IP fragments: a fragmented packet is lost if *any* fragment is lost, and
/// some networks drop fragments entirely.
pub const MAX_PACKET_SIZE: usize = 1200;

/// Largest single message: a packet minus the payload header and one message header.
/// Bigger data must be split by the caller (the transport does not fragment).
pub const MAX_MESSAGE_SIZE: usize =
    MAX_PACKET_SIZE - packet::PAYLOAD_HEADER_SIZE - packet::MAX_MESSAGE_HEADER_SIZE;

/// Which delivery guarantee a message gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Channel {
    /// Sent once. May be lost, duplicated packets are filtered, may arrive out of order
    /// relative to other packets. Use for data where only the newest matters
    /// (snapshots, inputs). Never stalls.
    Unreliable = 0,
    /// Re-sent until acknowledged, delivered exactly once and in the order sent. One lost
    /// packet delays later reliable messages until the resend arrives, so keep the volume
    /// small (chat, kills, round start, spawn info).
    Reliable = 1,
}

impl Channel {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Unreliable),
            1 => Some(Self::Reliable),
            _ => None,
        }
    }
}

/// Server-assigned player slot, `0..max_clients`. Reused after a client leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClientId(pub u16);

/// Identifies one sent message. When a packet carrying it is acknowledged by the peer,
/// the ticket shows up in `drain_acked()`. Replication uses this for delta compression:
/// "the client has snapshot N, so encode snapshot N+5 relative to it".
///
/// Tickets increase by one per message on a connection (both channels share the counter).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SendTicket(pub u64);

/// Why a connection ended (or never started).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectReason {
    /// No packets from the peer for `ConnectionConfig::timeout`.
    TimedOut,
    /// The handshake did not finish within `ClientConfig::connect_timeout`.
    ConnectTimedOut,
    /// The server refused the connection.
    Denied(DenyReason),
    /// The peer sent a Disconnect packet.
    PeerDisconnected,
    /// We called `disconnect` (or `Server::shutdown`).
    Local,
}

/// Error from `send`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SendError {
    #[error("message of {size} bytes exceeds the maximum of {max}")]
    MessageTooLarge { size: usize, max: usize },
    /// The reliable channel already has `reliable_send_queue` unacknowledged messages. The
    /// peer is not acking (gone, or the link is terrible); usually disconnect it.
    #[error("reliable send queue is full")]
    ReliableQueueFull,
    #[error("not connected")]
    NotConnected,
}

/// Settings for an established connection (same for client and server).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionConfig {
    /// Disconnect after this long without a valid packet from the peer.
    pub timeout: Duration,
    /// If we sent nothing for this long, `flush` sends an empty packet. Keeps the
    /// connection (and NAT mappings in home routers) alive and keeps acks flowing.
    pub keepalive_interval: Duration,
    /// Cap on packets per connection per `flush` (bandwidth safety valve).
    pub max_packets_per_flush: usize,
    /// Max unacknowledged reliable messages (clamped to [`RELIABLE_WINDOW`]).
    pub reliable_send_queue: usize,
    /// Lower bound for the reliable resend delay (which otherwise follows RTT).
    pub min_resend_delay: Duration,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(5),
            keepalive_interval: Duration::from_millis(100),
            max_packets_per_flush: 8,
            reliable_send_queue: RELIABLE_WINDOW,
            min_resend_delay: Duration::from_millis(20),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ServerConfig {
    /// Player slots. Extra connection attempts get `Denied(ServerFull)`.
    pub max_clients: usize,
    /// Max half-finished handshakes remembered at once (bounds memory under a flood).
    pub max_pending: usize,
    /// Forget a half-finished handshake after this long.
    pub handshake_timeout: Duration,
    pub connection: ConnectionConfig,
    /// Wrap the socket in the network simulator. Use `SimConfig::from_env()` to drive it
    /// from `LIGHTGO_NETSIM`.
    pub sim: Option<SimConfig>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            max_clients: 16,
            max_pending: 1024,
            handshake_timeout: Duration::from_secs(5),
            connection: ConnectionConfig::default(),
            sim: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClientConfig {
    /// Give up connecting after this long.
    pub connect_timeout: Duration,
    /// Resend the handshake packet this often until the server answers.
    pub handshake_resend_interval: Duration,
    pub connection: ConnectionConfig,
    pub sim: Option<SimConfig>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            handshake_resend_interval: Duration::from_millis(100),
            connection: ConnectionConfig::default(),
            sim: None,
        }
    }
}

/// Numbers about one connection, for debug overlays and tuning.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ConnectionStats {
    /// Smoothed round-trip time (0 until the first ack).
    pub rtt: Duration,
    /// How much RTT samples typically deviate from `rtt` (a jitter indicator).
    pub rtt_variance: Duration,
    /// Estimated fraction (0..=1) of our packets that do not arrive, averaged over roughly
    /// the last 100 packets.
    pub packet_loss: f32,
    pub packets_sent: u64,
    pub packets_received: u64,
    pub packets_acked: u64,
    pub packets_lost: u64,
    /// Incoming packets dropped as duplicates or too old.
    pub packets_dropped: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub reliable_resends: u64,
    /// Reliable messages queued but not acked yet.
    pub reliable_pending: usize,
    /// Unreliable messages dropped because a flush hit `max_packets_per_flush`.
    pub unreliable_dropped: u64,
}

/// Disconnect packets are not acked, so send several and hope one arrives (if none do,
/// the peer's timeout catches it).
const DISCONNECT_REDUNDANCY: usize = 3;

/// Max datagrams processed per `update`, so a flood cannot freeze the game loop.
const MAX_RECV_PER_UPDATE: usize = 4096;

/// Open a (possibly simulated) UDP socket.
fn open_socket(
    addr: std::net::SocketAddr,
    sim: Option<SimConfig>,
) -> std::io::Result<Box<dyn Socket>> {
    let udp = UdpSocket::bind(addr)?;
    Ok(match sim {
        Some(cfg) => Box::new(SimulatedSocket::new(udp, cfg)),
        None => Box::new(udp),
    })
}
