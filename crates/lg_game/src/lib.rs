//! LightGo game rules shared by the dedicated server (`apps/server`) and the client
//! (`apps/client`).
//!
//! Why a separate crate? Client and server must agree on *everything* that affects the
//! simulation: tick rate, movement config, and the collision world built from the level.
//! If the client built its collision slightly differently (another box order, a missing
//! ground plane), prediction would disagree with the server on every wall touch and the
//! player would be corrected constantly. Putting those rules in one place that both binaries
//! call makes "the same" true by construction.
//!
//! It also holds the two network loops, so the real binaries, the headless test bot and the
//! in-process integration test all run the exact same code:
//!
//! - [`GameServer`]: one server tick = transport update -> acks -> inputs -> simulate ->
//!   snapshots -> flush.
//! - [`NetSession`]: one client frame = transport update -> snapshots -> clock -> predict +
//!   send inputs -> flush.
//!
//! Dependency rule: this crate never depends on `lg_render`/`lg_platform` (the server is
//! headless). `lg_engine` can't host the level conversion either, because it must not
//! depend on `lg_assets`; this crate sits above both.

pub mod client;
pub mod level;
pub mod server;
pub mod spawn;

pub use client::{NetSession, NetStatus, OwnView};
pub use level::{collision_from_scene, level_path};
pub use server::{GameServer, PlayerReport};
pub use spawn::spawn_point;

use lg_engine::MoveConfig;

/// Simulation rate of every LightGo game, offline or online. Client and server must use
/// the same value: tick `t` means the same moment on both.
pub const TICK_RATE_HZ: u32 = 64;

/// UDP port the dedicated server listens on by default (the classic Source engine port).
pub const DEFAULT_PORT: u16 = 27015;

/// Player slots on a server.
pub const MAX_PLAYERS: usize = 16;

/// The movement rules of the game. Server and client must use the *same* values or
/// prediction will never match; that's why both call this instead of building their own.
#[must_use]
pub fn move_config() -> MoveConfig {
    MoveConfig::default()
}
