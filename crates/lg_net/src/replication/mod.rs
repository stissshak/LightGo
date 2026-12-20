//! Game replication: what the bytes mean. Snapshots, delta compression, client-side
//! prediction + reconciliation, interpolation of other players, and clock sync.
//!
//! This layer is **transport-agnostic**: it produces and consumes byte payloads and is told
//! about acks by method calls. It never opens a socket, so everything here is tested with
//! an in-memory fake link (see `tests.rs`). Read `docs/learn/06b-replication.md` first.
//!
//! # The model in one paragraph
//!
//! The server simulates at 64 Hz and is the only authority. Ticks are a shared clock: the
//! client's input for tick `t` is applied by the server *at* tick `t` (one input per player
//! per tick). The client therefore runs *ahead* of the server by about half an RTT plus a
//! small safety margin, so its input for `t` arrives just before the server simulates `t`
//! ([`ClockSync`]). The client simulates its own player immediately ([`Prediction`]); when
//! the server's snapshot for tick `s` arrives, it compares its own predicted state at `s`
//! bit for bit and, if different, rewinds and replays. Other players are drawn a little in
//! the *past*, between two snapshots it already has ([`InterpolationBuffer`]).
//!
//! # Pieces
//!
//! - [`InputMessage`], [`Snapshot`]: the wire messages (see [`messages`] for byte layouts).
//! - [`ServerReplication`]: per-client input buffers, one `movement::step` per player per
//!   tick, per-client delta snapshots, ack tracking.
//! - [`ClientReplication`]: the client side glued together (baselines, prediction,
//!   interpolation, clock). Built from the three pure pieces below, which are usable alone.
//! - [`Prediction`], [`InterpolationBuffer`], [`ClockSync`].
//!
//! Tick numbers are `u32` and are assumed not to wrap (at 64 Hz that takes ~2 years).

mod client;
mod clock;
mod codec;
mod interpolation;
pub mod messages;
mod prediction;
pub mod quant;
mod server;
pub mod welcome;

#[cfg(test)]
mod tests;

pub use client::{ClientConfig, ClientReplication, ClientStats, RemoteView, SnapshotEvent};
pub use clock::{ClockConfig, ClockSync};
pub use interpolation::{InterpConfig, InterpState, InterpolationBuffer};
pub use messages::{
    GameEvent, GameEventKind, InputMessage, ItemStates, MAX_INPUTS_PER_MESSAGE,
    MAX_SNAPSHOT_EVENTS, MAX_SNAPSHOT_PLAYERS, MAX_SNAPSHOT_PROJECTILES, MSG_HELLO, MSG_WELCOME,
    NetEntity, OwnCombat, ProjectileState, PublicCombat, ReliableMessage, RemotePlayer, Snapshot,
    move_state_bits_eq,
};
pub use welcome::{ComponentInfo, Hello, Welcome, WelcomeAssembler, WelcomeError};
pub use prediction::{Prediction, Reconcile};
pub use server::{ClientId, ClientStats as ServerClientStats, ServerConfig, ServerReplication};

use lg_core::Tick;

/// Why a replication message was rejected. Payloads come from the network, so malformed
/// bytes are an expected event (attack, bug, corruption the checksum missed), never a panic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("message truncated")]
    Truncated,
    #[error("malformed varint")]
    BadVarint,
    #[error("wrong message type {0}")]
    WrongMessageType(u8),
    #[error("{n} {what} exceeds the limit {max}")]
    TooMany {
        what: &'static str,
        n: usize,
        max: usize,
    },
    #[error("{0} unexpected trailing bytes")]
    TrailingBytes(usize),
    #[error("non-finite float")]
    NonFinite,
    #[error("unknown flag bits {0:#010b}")]
    UnknownBits(u8),
    #[error("tick out of range")]
    BadTick,
    #[error("value out of range")]
    BadValue,
    #[error("player list not sorted/unique or names unknown ids")]
    BadPlayerList,
    #[error("delta against baseline tick {} which we don't have", .0.0)]
    MissingBaseline(Tick),
    #[error("bad input: {0}")]
    Input(lg_engine::InputDecodeError),
}
