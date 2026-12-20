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
    FireMode, HitscanDef, LAUNCHER, Loadout, MAX_WEAPONS, ProjectileDef, RIFLE, RecoilDef, Shot,
    WeaponDef, WeaponState, WeaponTable, shot_direction, view_direction, weapon_bit, weapon_step,
};

/// Health of a freshly spawned player, and the cap of normal health pickups.
pub const MAX_HEALTH: u8 = 100;

/// Health cap of "overheal" (mega health style) pickups. Health above [`MAX_HEALTH`]
/// decays by 1 point per second (see `lg_engine::pickup::decay_overheal`), so overheal is
/// a temporary advantage you must use, not a permanent one.
pub const MAX_OVERHEAL: u8 = 200;

/// Most armor a player can carry. Armor starts at 0 on every spawn.
pub const MAX_ARMOR: u8 = 100;

/// Armor absorbs `ARMOR_ABSORB_NUM / ARMOR_ABSORB_DEN` (2/3, like Quake 3) of every hit,
/// rounded up, as long as it lasts; the rest goes to health. See [`absorb_damage`].
pub const ARMOR_ABSORB_NUM: u16 = 2;
/// See [`ARMOR_ABSORB_NUM`].
pub const ARMOR_ABSORB_DEN: u16 = 3;

/// Split `damage` between armor and health: returns `(health_loss, armor_loss)`.
///
/// Rule: armor takes `ceil(damage * 2/3)` but never more than it has; health takes the
/// rest. Integer math only (exact everywhere). Examples: 25 damage with 100 armor ->
/// 8 health, 17 armor; 25 damage with 5 armor -> 20 health, 5 armor; 0 armor -> all
/// health.
#[must_use]
pub fn absorb_damage(damage: u8, armor: u8) -> (u8, u8) {
    let d = u16::from(damage);
    let share = (d * ARMOR_ABSORB_NUM).div_ceil(ARMOR_ABSORB_DEN);
    let armor_loss = share.min(u16::from(armor)) as u8;
    (damage - armor_loss, armor_loss)
}

/// Ticks a dead player waits before respawning by default: 3 s at 64 Hz. Game modes
/// change it (`lg_game::rules::RespawnRules`).
pub const RESPAWN_TICKS: u32 = 192;
