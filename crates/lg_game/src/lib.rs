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
//! And the combat rules (milestone 6): [`combat`] (server-only: damage, deaths, respawns,
//! rockets), [`lagcomp`] (rewinding hitboxes for hitscan), the client's weapon prediction
//! and effects inside [`NetSession`], [`CombatHud`] for the HUD, and [`AimBot`] for test
//! bots. See `docs/learn/07-weapons-and-lag-compensation.md`.
//!
//! The game project API lives here too ([`project`]: [`Game`], [`GamePlugin`]): what a
//! game built on the engine says about itself (level, folders, starting weapons, its own
//! components), read by the rules above so server and clients agree. Games use it through
//! the `lightgo` facade crate (`docs/learn/21-game-projects.md`).
//!
//! Dependency rule: this crate never depends on `lg_render`/`lg_platform` (the server is
//! headless). `lg_engine` can't host the level conversion either, because it must not
//! depend on `lg_assets`; this crate sits above both.
//!
//! Spawn points, for example, are a shared rule: free spots on a ring around the origin,
//! facing the center.
//!
//! ```
//! use lg_engine::{Aabb, AabbWorld, MoveConfig};
//! use lg_math::Vec3;
//!
//! // A 40 x 40 m floor whose top is at y = 0.
//! let level = AabbWorld::from_aabbs([Aabb::new(
//!     Vec3::new(-20.0, -0.5, -20.0),
//!     Vec3::new(20.0, 0.0, 20.0),
//! )]);
//! let (feet, _yaw) = lg_game::spawn_point(0, &level, &MoveConfig::default());
//! assert_eq!(feet.y, 0.0);
//! assert!((feet.length() - 3.0).abs() < 1e-4, "3 m from the origin");
//! ```

pub mod bot;
pub mod client;
pub mod client_combat;
pub mod combat;
pub mod gameplay;
pub mod hot_reload;
pub mod hud;
pub mod lagcomp;
pub mod level;
pub mod local;
pub mod pickups;
pub mod project;
pub mod replicate;
pub mod rules;
pub mod server;
pub mod spawn;
pub mod testing;

pub use bot::{AimBot, BotConfig};
pub use client::{NetSession, NetStatus, OwnView};
pub use client_combat::{
    ClientCombat, ClientCombatStats, ExplosionView, GameSound, ProjectileView, Tracer,
};
pub use combat::{Combat, CombatStats, Fighter};
pub use gameplay::{
    find_named_transform, gameplay_volumes_system, level_pickups, level_simulation,
    level_volume_names, volumes_from_world,
};
pub use hud::{CombatHud, DamageTaken, HitMarker, KillFeedEntry};
pub use level::{
    DEFAULT_SUN_NAME, LibraryInfo, LoadedLevel, MeshLibrary, add_default_sun, collision_from_scene,
    ensure_default_lighting, is_scene_path, level_path, load_level, load_level_with,
    load_mesh_libraries, project_root, reload_meshes, reload_scene, spawn_gltf_nodes, spawn_level,
};
pub use local::LocalHost;
pub use pickups::{PickupTaken, ServerPickups};
pub use project::{Game, GamePlugin};
pub use rules::{
    DamageEvent, DamageVerdict, KillEvent, MatchPhase, MatchState, PlayerInfo, PlayerScore,
    Scoreboard, ServerCtx, TriggerEvent,
};
pub use server::{GameServer, PlayerReport};
pub use spawn::{respawn_point, spawn_point};

use lg_engine::MoveConfig;

/// Simulation rate of every LightGo game, offline or online. Client and server must use
/// the same value: tick `t` means the same moment on both.
pub const TICK_RATE_HZ: u32 = 64;

/// UDP port the dedicated server listens on by default (the classic Source engine port).
pub const DEFAULT_PORT: u16 = 27015;

/// Player slots on a server.
pub const MAX_PLAYERS: usize = 16;

/// The movement rules of this process's game (the installed game's, else the engine
/// default). Server and client must use the *same* values or prediction never matches:
/// online the client uses the *server's* values from the welcome message
/// (`NetSession::move_config`), this is what the server (and offline tools) start from.
#[must_use]
pub fn move_config() -> MoveConfig {
    project::installed().map_or_else(MoveConfig::default, |g| g.movement)
}

/// The weapon table of this process's game (the installed game's, else the engine's
/// built-in rifle + launcher). The server uses it and sends it to clients in the
/// welcome; an online client predicts with the server's (`NetSession::weapons`).
#[must_use]
pub fn weapons() -> std::sync::Arc<lg_engine::combat::WeaponTable> {
    static BUILTIN: std::sync::OnceLock<std::sync::Arc<lg_engine::combat::WeaponTable>> =
        std::sync::OnceLock::new();
    match project::installed() {
        Some(g) => {
            static GAME: std::sync::OnceLock<std::sync::Arc<lg_engine::combat::WeaponTable>> =
                std::sync::OnceLock::new();
            GAME.get_or_init(|| std::sync::Arc::new(g.weapons.clone()))
                .clone()
        }
        None => BUILTIN
            .get_or_init(|| std::sync::Arc::new(lg_engine::combat::WeaponTable::builtin()))
            .clone(),
    }
}

/// The weapons players (re)spawn with: the installed game's ([`project::install`]),
/// else the engine default (rifle only). Like [`move_config`], the server's `Combat` and
/// every client's `ClientCombat` call this, so they agree by construction.
#[must_use]
pub fn loadout() -> lg_engine::combat::Loadout {
    project::installed().map_or_else(Default::default, |g| g.loadout)
}
