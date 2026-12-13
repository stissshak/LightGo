//! Arena gameplay volumes: trigger boxes, jump pads and teleporters (Quake-style).
//!
//! ## The pieces
//!
//! - [`TriggerVolume`]: a box in the entity's local space (moved/rotated/scaled by its
//!   `Transform`, exactly like [`BoxCollider`](crate::BoxCollider)) that players *overlap*
//!   instead of colliding with. On its own it does nothing yet (a hook for later rules:
//!   capture zones, kill floors); the effect comes from a second component on the same
//!   entity:
//! - [`JumpPad`]: touching the volume sets the player's velocity to `launch_velocity`.
//! - [`Teleporter`]: touching the volume moves the player to the entity named
//!   `destination`, facing along that entity's -Z.
//!
//! ## Why this lives in the movement path (and not in a "game logic" system)
//!
//! A jump pad changes the player's *velocity*, which is predicted state. If only the
//! server applied it, the client would keep predicting "walk across the pad", the server
//! would say "you're 3 m up", and every pad use would be a visible correction (a rubber
//! band jump). So both sides run [`apply_volumes`] right after [`step`](crate::step), with
//! the same volumes built from the same level file, the same tick, and only
//! IEEE-754 `+ - * /` math (no trig at run time: the destination yaw is computed once when
//! the volumes are built, with `sim_math::atan2`). Then the client's predicted launch is
//! bit-identical to the server's and nothing is corrected.
//!
//! Everything a volume changes about a player lives in [`MoveState`]: the cooldown
//! (`trigger_cooldown`) and the teleport counter (`teleport_seq`). That is essential for
//! prediction: when the client rewinds to a server state and replays inputs, it must also
//! "rewind" the cooldown, otherwise a replay would launch from a pad the original run had
//! skipped (or vice versa).
//!
//! ## Why a velocity and not "target point + apex height"?
//!
//! [`JumpPad`] stores the launch velocity: applying it is one assignment, independent of
//! the movement config, so the effect never changes behind the level designer's back and
//! there is no extra float math in the tick. Designers usually think "land *there*, peak
//! *this* high" though, so [`JumpPad::launch_toward`] computes the velocity from a target
//! point and apex height with the movement gravity (the editor and tools call it at
//! authoring time). If the game's gravity changes, re-run the helper.
//!
//! See `docs/learn/16-arena-gameplay-volumes.md`.

use lg_ecs::{Entity, World};
use lg_math::{Transform, Vec3};

use crate::level::BoxCollider;
use crate::movement::{Aabb, MoveConfig, MoveState};
use crate::sim_math;

/// After a pad launch or a teleport, no volume affects that player for this long
/// (seconds). Why: a pad volume is a few cm thick and the player leaves it within a tick
/// or two, but without a cooldown the pad would keep re-setting the velocity while the
/// box still overlaps (killing any air control), and a teleporter whose destination sits
/// inside another teleporter would ping-pong forever.
pub const TRIGGER_COOLDOWN_SECONDS: f32 = 0.25;

/// A box players overlap (no collision), in the entity's **local** space.
///
/// Same conventions as [`BoxCollider`](crate::BoxCollider): `center` and `half_extents`
/// are before the `Transform`'s scale; a rotated `Transform` gives the axis-aligned box
/// around the rotated box.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct TriggerVolume {
    /// Box center in local space.
    pub center: Vec3,
    /// Half the box size along each local axis, before the `Transform`'s scale.
    pub half_extents: Vec3,
}

impl Default for TriggerVolume {
    /// A unit cube around the origin (scale it with the `Transform`).
    fn default() -> Self {
        Self {
            center: Vec3::ZERO,
            half_extents: Vec3::splat(0.5),
        }
    }
}

impl TriggerVolume {
    /// The world-space box of this volume placed by `transform`.
    #[must_use]
    pub fn world_aabb(&self, transform: &Transform) -> Aabb {
        // Same corner math as a collider: reuse it so both agree exactly.
        BoxCollider {
            center: self.center,
            half_extents: self.half_extents,
        }
        .world_aabb(transform)
    }
}

/// Launch players who touch this entity's [`TriggerVolume`].
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct JumpPad {
    /// The player's velocity right after touching the pad (m/s, world space). Replaces
    /// the old velocity entirely (Quake `trigger_push`), so every launch flies the same
    /// arc. Use [`JumpPad::launch_toward`] to compute it from a landing point.
    pub launch_velocity: Vec3,
}

impl Default for JumpPad {
    /// Straight up, about 3.6 m high with the default gravity (20 m/s²).
    fn default() -> Self {
        Self {
            launch_velocity: Vec3::new(0.0, 12.0, 0.0),
        }
    }
}

impl JumpPad {
    /// The launch velocity that flies a player from `from` (feet) through an apex
    /// `apex_height` meters above `from` and lands (feet) on `target`, under `gravity`
    /// (m/s², positive). Ignores air control and collisions on the way.
    ///
    /// Physics (constant gravity `g`): to rise `h = apex_height` the vertical speed must be
    /// `vy = sqrt(2 g h)` (energy: `v²/2 = g h`); rising takes `vy / g`; falling from the
    /// apex down to the target's height takes `sqrt(2 (apex - target.y) / g)`. The
    /// horizontal distance is covered at constant speed over the sum of the two times.
    ///
    /// The apex is raised to at least the target's height (you can't land above your
    /// highest point). `sqrt` is correctly rounded, so this is deterministic too.
    #[must_use]
    pub fn launch_toward(from: Vec3, target: Vec3, apex_height: f32, gravity: f32) -> Vec3 {
        let g = gravity.max(1e-3);
        let apex = (from.y + apex_height.max(0.0)).max(target.y);
        let up = apex - from.y;
        let vy = sim_math::sqrt(2.0 * g * up);
        let t_up = vy / g;
        let t_down = sim_math::sqrt(2.0 * (apex - target.y) / g);
        let flight = (t_up + t_down).max(1e-3);
        Vec3::new(
            (target.x - from.x) / flight,
            vy,
            (target.z - from.z) / flight,
        )
    }
}

/// Send players who touch this entity's [`TriggerVolume`] to another entity.
#[derive(Debug, Clone, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct Teleporter {
    /// Name of the destination entity. The player's feet land on its position and the
    /// player faces along its -Z (its "forward", like a camera or a spot light). Any
    /// entity works; an empty one with just a `Transform` makes a clean exit marker. Put
    /// the exit *outside* every trigger volume (or rely on the short cooldown).
    pub destination: String,
    /// `true`: keep the horizontal speed you came in with, now along the exit direction
    /// (exit speed is the larger of the two). `false`: leave at exactly `exit_speed`.
    pub keep_velocity: bool,
    /// Horizontal speed along the exit direction (m/s).
    pub exit_speed: f32,
}

impl Default for Teleporter {
    fn default() -> Self {
        Self {
            destination: String::new(),
            keep_velocity: false,
            exit_speed: 4.0,
        }
    }
}

/// What touching one volume does (resolved from the components, ready for the tick).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VolumeEffect {
    /// A plain [`TriggerVolume`]: nothing yet.
    None,
    JumpPad {
        launch_velocity: Vec3,
    },
    Teleport {
        /// Destination feet position.
        position: Vec3,
        /// Exit facing (radians, movement convention: 0 looks down -Z).
        yaw: f32,
        /// Unit horizontal exit direction (`(-sin yaw, 0, -cos yaw)`, precomputed).
        forward: Vec3,
        keep_velocity: bool,
        exit_speed: f32,
    },
}

/// One volume in world space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Volume {
    /// The entity it was built from (diagnostics, editor).
    pub entity: Entity,
    pub aabb: Aabb,
    pub effect: VolumeEffect,
}

/// Every gameplay volume of a level, ready for [`apply_volumes`]. Built from the level
/// entities like the collision world ([`GameplayVolumes::from_world`]), ordered by entity
/// so the "first touched volume wins" rule is the same on every machine.
///
/// Also a resource: the offline game and the editor's play mode keep it in sync with the
/// level entities (see `lg_game::gameplay_volumes_system`); online, client and server
/// build it once from the same level file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GameplayVolumes {
    pub volumes: Vec<Volume>,
    /// Teleporters whose destination name matched no entity (diagnostics; they are left
    /// out of `volumes`).
    pub unresolved: Vec<(Entity, String)>,
}

impl GameplayVolumes {
    /// Build from every entity with a [`TriggerVolume`] and a `Transform`.
    /// `find(world, name)` returns the `Transform` of the entity with that name (names
    /// live in `lg_command`, which `lg_engine` must not depend on, so the caller supplies
    /// the lookup). Pass `|_, _| None` when there are no teleporters.
    #[must_use]
    pub fn from_world(world: &World, find: &dyn Fn(&World, &str) -> Option<Transform>) -> Self {
        let mut found: Vec<(Entity, Transform, TriggerVolume)> = world
            .query_ref::<(Entity, &Transform, &TriggerVolume)>()
            .map(|(e, t, v)| (e, *t, *v))
            .collect();
        found.sort_by_key(|(e, _, _)| *e);
        let mut out = Self::default();
        for (entity, transform, volume) in found {
            let aabb = volume.world_aabb(&transform);
            let effect = if let Some(pad) = world.get::<JumpPad>(entity) {
                VolumeEffect::JumpPad {
                    launch_velocity: pad.launch_velocity,
                }
            } else if let Some(tp) = world.get::<Teleporter>(entity) {
                let Some(dest) = find(world, &tp.destination) else {
                    out.unresolved.push((entity, tp.destination.clone()));
                    continue;
                };
                let yaw = facing_yaw(&dest);
                let (sin, cos) = sim_math::sin_cos(yaw);
                VolumeEffect::Teleport {
                    position: dest.translation,
                    yaw,
                    forward: Vec3::new(-sin, 0.0, -cos),
                    keep_velocity: tp.keep_velocity,
                    exit_speed: tp.exit_speed.max(0.0),
                }
            } else {
                VolumeEffect::None
            };
            out.volumes.push(Volume {
                entity,
                aabb,
                effect,
            });
        }
        out
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.volumes.is_empty()
    }
}

/// Yaw (movement convention) of a transform's -Z axis flattened onto the ground. A
/// destination looking straight up/down gives yaw 0.
///
/// Rotating a vector by a quaternion is only `+ - *` (deterministic); the angle comes
/// from `sim_math::atan2` (libm).
#[must_use]
pub fn facing_yaw(t: &Transform) -> f32 {
    let f = t.rotation * Vec3::NEG_Z;
    if f.x * f.x + f.z * f.z < 1e-12 {
        return 0.0;
    }
    // forward = (-sin yaw, 0, -cos yaw)  =>  yaw = atan2(-f.x, -f.z).
    sim_math::atan2(-f.x, -f.z)
}

/// Cooldown in ticks for a tick length `dt`. `ceil` of a division: exact and
/// deterministic.
#[must_use]
pub fn cooldown_ticks(dt: f32) -> u16 {
    let ticks = (TRIGGER_COOLDOWN_SECONDS / dt.max(1e-4)).ceil();
    ticks.clamp(1.0, f32::from(u16::MAX)) as u16
}

/// What [`apply_volumes`] did this tick (tests, effects, logs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeHit {
    Launched(Entity),
    Teleported(Entity),
}

/// Apply the gameplay volumes to one player after a movement [`step`](crate::step).
/// Pure and deterministic like `step`. Returns the new state and what happened.
///
/// Rules:
/// 1. the cooldown counts down by one tick;
/// 2. while it is not zero, nothing happens;
/// 3. otherwise the *first* volume (in entity order) whose box overlaps the player's box
///    and has an effect fires, and the cooldown restarts.
#[must_use]
pub fn apply_volumes(
    state: &MoveState,
    cfg: &MoveConfig,
    volumes: &GameplayVolumes,
    dt: f32,
) -> (MoveState, Option<VolumeHit>) {
    let mut s = *state;
    s.trigger_cooldown = s.trigger_cooldown.saturating_sub(1);
    if s.trigger_cooldown > 0 || volumes.volumes.is_empty() {
        return (s, None);
    }
    let half = cfg.half_extents(s.crouched);
    let player = Aabb::new(
        s.position - Vec3::new(half.x, 0.0, half.z),
        s.position + Vec3::new(half.x, 2.0 * half.y, half.z),
    );
    for v in &volumes.volumes {
        if !overlaps(&player, &v.aabb) {
            continue;
        }
        match v.effect {
            VolumeEffect::None => {}
            VolumeEffect::JumpPad { launch_velocity } => {
                s.velocity = launch_velocity;
                // Leave the ground *now*: a grounded player's next step zeroes the
                // vertical velocity (ground move), which would eat the launch.
                s.on_ground = false;
                s.ground_normal = Vec3::ZERO;
                s.trigger_cooldown = cooldown_ticks(dt);
                return (s, Some(VolumeHit::Launched(v.entity)));
            }
            VolumeEffect::Teleport {
                position,
                yaw,
                forward,
                keep_velocity,
                exit_speed,
            } => {
                let speed = if keep_velocity {
                    sim_math::sqrt(s.velocity.x * s.velocity.x + s.velocity.z * s.velocity.z)
                        .max(exit_speed)
                } else {
                    exit_speed
                };
                s.position = position;
                s.velocity = forward * speed;
                s.yaw = yaw;
                s.on_ground = false;
                s.ground_normal = Vec3::ZERO;
                // Wrapping counter, replicated to everyone: "this player jumped through
                // space, don't interpolate across the gap" (see lg_net interpolation).
                s.teleport_seq = s.teleport_seq.wrapping_add(1);
                s.trigger_cooldown = cooldown_ticks(dt);
                return (s, Some(VolumeHit::Teleported(v.entity)));
            }
        }
    }
    (s, None)
}

/// Overlap test with closed intervals on both sides? No: touching faces don't count,
/// so a player standing *next to* a volume is not inside it.
fn overlaps(a: &Aabb, b: &Aabb) -> bool {
    a.min.x < b.max.x
        && a.max.x > b.min.x
        && a.min.y < b.max.y
        && a.max.y > b.min.y
        && a.min.z < b.max.z
        && a.max.z > b.min.z
}

/// [`step`](crate::step) followed by [`apply_volumes`]: the full per-tick player update
/// the client prediction and the server both run.
#[must_use]
pub fn step_with_volumes(
    state: &MoveState,
    input: &crate::PlayerInput,
    cfg: &MoveConfig,
    world: &dyn crate::CollisionWorld,
    volumes: &GameplayVolumes,
    dt: f32,
) -> MoveState {
    let moved = crate::step(state, input, cfg, world, dt);
    apply_volumes(&moved, cfg, volumes, dt).0
}

#[cfg(test)]
mod tests;
