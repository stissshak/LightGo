//! LightGo networking.
//!
//! Two layers, deliberately independent of each other:
//!
//! - [`transport`]: moves bytes between a client and the server over UDP: connection
//!   handshake, sequence numbers + acks, channels (unreliable, reliable-ordered), RTT, and a
//!   network simulator (latency, jitter, loss) for testing on one machine. It knows nothing
//!   about the game.
//! - [`replication`]: what those bytes *mean* for the game: snapshots of the world, delta
//!   compression, client-side prediction + reconciliation, and interpolation of other
//!   players. It works on plain byte payloads and "this packet was acked" events, so it can
//!   be tested without sockets.
//!
//! See the Networking section of the architecture doc and `docs/learn/06-netcode.md`.
//!
//! A small taste of the transport: packet sequence numbers are 16 bits and wrap around,
//! so "newer than" is decided modulo 2^16.
//!
//! ```
//! use lg_net::transport::sequence_greater_than;
//!
//! assert!(sequence_greater_than(5, 3));
//! assert!(sequence_greater_than(1, 65_535), "1 comes right after 65535");
//! assert!(!sequence_greater_than(65_535, 1));
//! ```

pub mod replication;
pub mod transport;
