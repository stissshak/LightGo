//! Deterministic combat building blocks: weapons as data, the per-tick weapon state
//! machine, shot directions (recoil + seeded spread), hitboxes, ray casts and projectiles.
//!
//! # Why this lives in `lg_engine` (and is pure)
//!
//! The client *predicts* its own weapon (ammo, fire cooldown, reload) so that clicking
//! fires instantly instead of one round trip later, and it predicts its own rockets so
//! they leave the barrel the moment you click. Prediction only works if client and server
//! compute the same thing from the same inputs, bit for bit, exactly like movement (see
//! [`movement`](crate::movement)). So everything here is:
//!
//! - **pure**: `(state, input, tick, player id) -> new state`; no clock, no global RNG;
//! - **deterministic**: integers where possible (ammo, timers in ticks), and floats only
//!   through `+ - * / sqrt` and [`sim_math`](crate::sim_math) (libm). The crate's
//!   `clippy.toml` forbids platform trig here, as in movement;
//! - **randomness is a hash** of `(tick, player id)`: "random" spread that both sides
//!   compute identically, with no RNG state to keep in sync.
//!
//! What is *not* here: who gets damaged, deaths, respawns, lag compensation. Those are
//! server-only decisions (the client never applies damage), so they live in `lg_game`.
//!
//! Read `docs/learn/07-weapons-and-lag-compensation.md` for the big picture.

mod hitbox;
mod projectile;
mod ray;
mod weapon;

pub use hitbox::{HEAD_FRACTION, HitZone, Hitboxes, hitboxes};
pub use projectile::{Impact, ImpactKind, Projectile, splash_factor, step_projectile};
pub use ray::{ray_aabb, raycast_world};
pub use weapon::{
    FireMode, HitscanDef, LAUNCHER, NUM_WEAPONS, ProjectileDef, RIFLE, RecoilDef, Shot, WEAPONS,
    WeaponDef, WeaponState, shot_direction, view_direction, weapon_step,
};

/// Health of a freshly spawned player. No armor (yet).
pub const MAX_HEALTH: u8 = 100;

/// Ticks a dead player waits before respawning: 3 s at 64 Hz.
pub const RESPAWN_TICKS: u32 = 192;
