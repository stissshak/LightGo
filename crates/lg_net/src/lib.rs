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

pub mod replication;
pub mod transport;
