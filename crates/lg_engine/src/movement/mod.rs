//! Deterministic Quake/Source-style character movement.
//!
//! The heart is one **pure function**, [`step`]: `(state, input, config, world, dt) -> state`.
//! It reads nothing else (no clock, no randomness, no globals) and mutates nothing else.
//! That's what client-side prediction needs: the client runs `step` immediately with its
//! own input, the server later runs the *same* `step` with the *same* input, and both must
//! arrive at the same state, bit for bit. When the server's answer arrives the client can
//! compare, and if they differ, rewind to the server state and re-run `step` for the inputs
//! that are still in flight ("reconciliation").
//!
//! The model is the classic Quake 1/2/3 player movement (also used by Half-Life, CS and
//! Source), which is where shooter "feel" comes from:
//!
//! - **ground**: friction first, then acceleration toward the wished direction, capped so
//!   the speed *along the wish direction* never exceeds `max_speed`;
//! - **air**: same acceleration formula but the cap is tiny (`air_wish_speed_cap`), so you
//!   can't gain speed by holding forward... but you *can* by strafing sideways while turning,
//!   because the cap only limits speed projected onto the wish direction. That quirk is
//!   strafe-jumping / bunny-hopping; it is not coded explicitly, it emerges;
//! - **jump** skips friction for that tick, so chaining jumps keeps speed;
//! - **collide-and-slide**: when the box hits something, remove the velocity component that
//!   points into the surface and keep moving along it (bounded iterations);
//! - **step-up**: if blocked while on the ground, try again lifted by `step_height` and keep
//!   whichever attempt got farther (that's how stairs work without ramps).
//!
//! Conventions: meters, seconds, radians. +Y is up; yaw 0 looks down -Z; positive yaw turns
//! left (counter-clockwise from above); positive pitch looks up. The player is an
//! axis-aligned box whose *bottom center* is [`MoveState::position`] (the feet).
//!
//! Determinism: this module only uses IEEE-754 `+ - * / sqrt` (correctly rounded, so
//! bit-exact on every machine) and trig from [`sim_math`], which wraps the
//! pure-Rust `libm` crate instead of the platform's C math library. `std` trig, `powf`,
//! `mul_add`, and glam helpers that call trig internally (`Quat::from_rotation_y`, ...) are
//! forbidden here by `crates/lg_engine/clippy.toml`. See the "Determinism rules" section of
//! `docs/learn/04-game-loop-and-movement.md`.

mod collision;

pub use collision::{Aabb, AabbWorld, CONTACT_TOLERANCE, CollisionWorld, HalfSpace, SweepHit};

use std::f32::consts::{PI, TAU};

use lg_math::{Quat, Vec2, Vec3};

use crate::input::PlayerInput;
use crate::sim_math;

/// Distance kept between the player box and any surface after a collision (meters).
/// Staying a hair *outside* surfaces means the next sweep starts cleanly outside instead of
/// "exactly touching", which is where floating-point rounding causes snagging.
pub const SKIN: f32 = 0.01;

/// Max collide-and-slide iterations per move: floor + two walls of a corner + one spare.
/// Bounded so a degenerate geometry can never hang the server.
pub const MAX_SLIDE_ITERATIONS: usize = 4;

/// How far below the feet we look for ground when airborne (meters).
const GROUND_PROBE: f32 = 0.05;

/// Tuning knobs. Defaults are roughly Counter-Strike/Quake values converted to meters.
///
/// Every client and the server must use the *same* config, or prediction will mispredict.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct MoveConfig {
    /// Max running speed on the ground (m/s). CS: 250 u/s ~ 6.35 m/s.
    pub max_speed: f32,
    /// Ground acceleration factor: each tick adds up to `ground_accel * max_speed * dt`.
    /// 10 means "0 to full speed in about 1/10 s, ignoring friction".
    pub ground_accel: f32,
    /// Friction factor: each tick removes `max(speed, stop_speed) * friction * dt`.
    pub friction: f32,
    /// Below this speed friction acts as if we were moving at `stop_speed`, so slow
    /// sliding ends quickly instead of decaying forever.
    pub stop_speed: f32,
    /// Air acceleration factor (same formula as ground).
    pub air_accel: f32,
    /// Max speed you can *add along the wish direction* in the air (m/s). Small (Quake: 30
    /// u/s ~ 0.76 m/s). This low cap is what makes air strafing work.
    pub air_wish_speed_cap: f32,
    /// m/s^2. Quake: 800 u/s^2 ~ 20 m/s^2 (snappier than real-world 9.81).
    pub gravity: f32,
    /// Apex height of a standing jump (m). Jump speed is derived: `sqrt(2 g h)`.
    pub jump_height: f32,
    /// If true, holding jump re-jumps on landing. If false you must release and press again.
    pub auto_bunnyhop: bool,
    /// Speed multiplier while crouched (applied to `max_speed`).
    pub crouch_speed_factor: f32,
    /// Half width of the player box on X and Z (m).
    pub half_width: f32,
    pub stand_height: f32,
    pub crouch_height: f32,
    /// Eye height above the feet when standing / crouched.
    pub stand_eye_height: f32,
    pub crouch_eye_height: f32,
    /// How fast the eye moves between the two heights (m/s), so crouching is not a snap.
    pub eye_height_speed: f32,
    /// Ledges up to this height are climbed automatically while walking.
    pub step_height: f32,
    /// A surface counts as walkable ground if its normal's Y component is at least this.
    /// 0.7 ~ slopes up to 45.6 deg (Quake's `MIN_STEP_NORMAL`).
    pub min_ground_normal_y: f32,
    /// Max |pitch| (radians), just under 90 deg so "up" stays well-defined.
    pub max_pitch: f32,
}

impl Default for MoveConfig {
    fn default() -> Self {
        Self {
            max_speed: 7.0,
            ground_accel: 10.0,
            friction: 6.0,
            stop_speed: 2.5,
            air_accel: 12.0,
            air_wish_speed_cap: 0.8,
            gravity: 20.0,
            jump_height: 1.0,
            auto_bunnyhop: false,
            crouch_speed_factor: 0.45,
            half_width: 0.4,
            stand_height: 1.8,
            crouch_height: 1.2,
            stand_eye_height: 1.65,
            crouch_eye_height: 1.05,
            eye_height_speed: 6.0,
            step_height: 0.45,
            min_ground_normal_y: 0.7,
            max_pitch: 89f32.to_radians(),
        }
    }
}

impl MoveConfig {
    /// Check the config can be simulated: [`step`] must never panic, whatever the values.
    ///
    /// Needed because a config can come from outside the program: the server sends its
    /// own in the welcome (`lg_net::replication::Welcome`), and a client predicts with it.
    /// Checked:
    /// - every number is finite (NaN/infinity would spread into every position);
    /// - `max_pitch` in `0..=pi/2` and `eye_height_speed >= 0`: `step` clamps with
    ///   `x.clamp(-limit, limit)`, and `f32::clamp` *panics* when its min is above its max,
    ///   so a negative limit would crash on the first tick (found by fuzzing, see
    ///   `docs/learn/31-fuzzing.md`);
    /// - the player box has a size: `half_width > 0`, `0 < crouch_height <= stand_height`
    ///   (a negative extent turns collision inside out).
    ///
    /// Gameplay choices stay free: zero or negative gravity, zero friction, odd speeds.
    ///
    /// # Errors
    /// A message naming the first bad field.
    pub fn validate(&self) -> Result<(), String> {
        let Self {
            max_speed,
            ground_accel,
            friction,
            stop_speed,
            air_accel,
            air_wish_speed_cap,
            gravity,
            jump_height,
            auto_bunnyhop: _,
            crouch_speed_factor,
            half_width,
            stand_height,
            crouch_height,
            stand_eye_height,
            crouch_eye_height,
            eye_height_speed,
            step_height,
            min_ground_normal_y,
            max_pitch,
        } = *self;
        let numbers = [
            ("max_speed", max_speed),
            ("ground_accel", ground_accel),
            ("friction", friction),
            ("stop_speed", stop_speed),
            ("air_accel", air_accel),
            ("air_wish_speed_cap", air_wish_speed_cap),
            ("gravity", gravity),
            ("jump_height", jump_height),
            ("crouch_speed_factor", crouch_speed_factor),
            ("half_width", half_width),
            ("stand_height", stand_height),
            ("crouch_height", crouch_height),
            ("stand_eye_height", stand_eye_height),
            ("crouch_eye_height", crouch_eye_height),
            ("eye_height_speed", eye_height_speed),
            ("step_height", step_height),
            ("min_ground_normal_y", min_ground_normal_y),
            ("max_pitch", max_pitch),
        ];
        if let Some((name, v)) = numbers.iter().find(|(_, v)| !v.is_finite()) {
            return Err(format!("{name} must be finite, is {v}"));
        }
        if !(0.0..=std::f32::consts::FRAC_PI_2).contains(&max_pitch) {
            return Err(format!(
                "max_pitch must be in 0..=pi/2 radians, is {max_pitch}"
            ));
        }
        if eye_height_speed < 0.0 {
            return Err(format!(
                "eye_height_speed must be >= 0, is {eye_height_speed}"
            ));
        }
        if half_width <= 0.0 {
            return Err(format!("half_width must be > 0, is {half_width}"));
        }
        if !(crouch_height > 0.0 && crouch_height <= stand_height) {
            return Err(format!(
                "need 0 < crouch_height <= stand_height, have {crouch_height} and {stand_height}"
            ));
        }
        Ok(())
    }

    /// Initial upward speed of a jump: from `v^2 = 2 g h` (energy conservation).
    #[must_use]
    pub fn jump_speed(&self) -> f32 {
        sim_math::sqrt(2.0 * self.gravity * self.jump_height)
    }

    /// Set the slope limit in degrees (converted to `min_ground_normal_y = cos(angle)`).
    #[must_use]
    pub fn with_max_slope_degrees(mut self, degrees: f32) -> Self {
        // `to_radians` is a single multiply (deterministic); `cos` goes through libm.
        self.min_ground_normal_y = sim_math::cos(degrees.to_radians());
        self
    }

    /// Half extents of the player box.
    #[must_use]
    pub fn half_extents(&self, crouched: bool) -> Vec3 {
        let h = if crouched {
            self.crouch_height
        } else {
            self.stand_height
        };
        Vec3::new(self.half_width, h * 0.5, self.half_width)
    }
}

/// Everything that persists between movement ticks for one player. This (plus the input)
/// is what client and server must agree on; it will be part of the network snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Default, lg_reflect::Reflect)]
#[reflect(default)]
pub struct MoveState {
    /// Feet: bottom center of the player box.
    pub position: Vec3,
    pub velocity: Vec3,
    /// Radians, wrapped to `[-pi, pi)`.
    pub yaw: f32,
    /// Radians, clamped to `+-max_pitch`.
    pub pitch: f32,
    pub on_ground: bool,
    /// Normal of the ground we stand on (zero when airborne).
    pub ground_normal: Vec3,
    pub crouched: bool,
    /// Current eye height above the feet (moves smoothly toward the stand/crouch value).
    pub eye_height: f32,
    /// Was jump held last tick? Used to require a fresh press per jump.
    pub jump_held: bool,
    /// Ticks until gameplay volumes (jump pads, teleporters) may affect this player
    /// again (see `gameplay::apply_volumes`). Part of the state, not a side table,
    /// because prediction must rewind and replay it with everything else.
    pub trigger_cooldown: u16,
    /// Teleports so far (wrapping). Replicated so other clients can tell "teleported"
    /// from "moved fast" and snap their interpolation instead of sliding across the map.
    pub teleport_seq: u8,
}

impl MoveState {
    /// A standing player at `position` (feet), not yet known to be on the ground; the first
    /// `step` will detect the ground.
    #[must_use]
    pub fn new(position: Vec3, cfg: &MoveConfig) -> Self {
        Self {
            position,
            eye_height: cfg.stand_eye_height,
            ..Self::default()
        }
    }

    /// Speed in the horizontal plane (what speedometers show).
    #[must_use]
    pub fn horizontal_speed(&self) -> f32 {
        Vec2::new(self.velocity.x, self.velocity.z).length()
    }

    /// Body rotation: yaw only (the body doesn't tilt when you look up).
    #[must_use]
    pub fn body_rotation(&self) -> Quat {
        sim_math::quat_from_rotation_y(self.yaw)
    }

    /// View rotation: yaw then pitch. The camera looks down its local -Z.
    #[must_use]
    pub fn view_rotation(&self) -> Quat {
        sim_math::quat_from_rotation_y(self.yaw) * sim_math::quat_from_rotation_x(self.pitch)
    }

    #[must_use]
    pub fn eye_position(&self) -> Vec3 {
        self.position + Vec3::Y * self.eye_height
    }
}

/// Advance one player by one tick. Pure and deterministic: see the module docs.
#[must_use]
pub fn step(
    state: &MoveState,
    input: &PlayerInput,
    cfg: &MoveConfig,
    world: &dyn CollisionWorld,
    dt: f32,
) -> MoveState {
    let mut s = *state;

    // --- 1. View angles: accumulate look input. ---------------------------------------
    let look = finite_or_zero(input.look_delta);
    s.yaw = wrap_angle(s.yaw + look.x);
    s.pitch = (s.pitch + look.y).clamp(-cfg.max_pitch, cfg.max_pitch);

    // --- 2. Crouch: shrink instantly, stand up only if there is headroom. --------------
    update_crouch(&mut s, input.crouch, cfg, world);
    let eye_target = if s.crouched {
        cfg.crouch_eye_height
    } else {
        cfg.stand_eye_height
    };
    let max_eye_change = cfg.eye_height_speed * dt;
    s.eye_height += (eye_target - s.eye_height).clamp(-max_eye_change, max_eye_change);

    // --- 3. Wish direction/speed from the move axis, relative to where we look. --------
    let mut axis = finite_or_zero(input.move_axis).clamp(Vec2::NEG_ONE, Vec2::ONE);
    if axis.length_squared() > 1.0 {
        // Diagonal (W+D) must not be faster than straight: that was a famous Doom bug.
        axis = axis.normalize();
    }
    let (forward, right) = flat_basis(s.yaw);
    let wish = right * axis.x + forward * axis.y;
    let wish_len = wish.length();
    let wish_dir = if wish_len > 0.0 {
        wish / wish_len
    } else {
        Vec3::ZERO
    };
    let max_speed = if s.crouched {
        cfg.max_speed * cfg.crouch_speed_factor
    } else {
        cfg.max_speed
    };
    let wish_speed = wish_len * max_speed;

    // --- 4. Jump. Leaving the ground *before* friction is what preserves bhop speed. ----
    let mut jumped = false;
    if s.on_ground && input.jump && (cfg.auto_bunnyhop || !s.jump_held) {
        s.velocity.y = cfg.jump_speed();
        s.on_ground = false;
        jumped = true;
    }
    s.jump_held = input.jump;

    // --- 5. Accelerate and move. -----------------------------------------------------
    let half = cfg.half_extents(s.crouched);
    let was_on_ground = s.on_ground;
    if was_on_ground {
        // On the ground we move horizontally; slopes/steps are handled by collision and the
        // ground snap below, which keeps the math (and the feel) simple and stable.
        s.velocity.y = 0.0;
        apply_friction(&mut s.velocity, cfg, dt);
        let speed_before = s.velocity.length();
        accelerate(
            &mut s.velocity,
            wish_dir,
            wish_speed,
            wish_speed,
            cfg.ground_accel,
            dt,
        );
        // Acceleration alone must never push the *total* ground speed past `max_speed`
        // (like Source's WalkMove clamp). Without this, running diagonally into a wall is
        // faster than running freely: the wall removes the into-wall part each tick, the
        // along-wish-direction cap never triggers, and speed along the wall keeps growing.
        // We clamp to `max(max_speed, speed_before)` so landing from a fast bhop keeps its
        // speed (friction alone bleeds it off).
        let limit = max_speed.max(speed_before);
        let speed = s.velocity.length();
        if speed > limit {
            s.velocity *= limit / speed;
        }
        (s.position, s.velocity) =
            step_slide_move(world, cfg, half, s.position, s.velocity, dt, true);
    } else {
        accelerate(
            &mut s.velocity,
            wish_dir,
            wish_speed.min(cfg.air_wish_speed_cap),
            wish_speed,
            cfg.air_accel,
            dt,
        );
        // Half the gravity before the move and half after: the position then follows the
        // exact parabola `y0 + v t - g t^2 / 2`, so jump height doesn't depend on tick rate.
        s.velocity.y -= 0.5 * cfg.gravity * dt;
        (s.position, s.velocity) =
            step_slide_move(world, cfg, half, s.position, s.velocity, dt, false);
    }

    // --- 6. Ground check. ------------------------------------------------------------
    // Walking: look down as far as a step, so walking down stairs/slopes stays glued.
    // Falling: look down a little. Rising (just jumped): never grounded.
    let probe = if jumped {
        None
    } else if was_on_ground {
        Some(cfg.step_height)
    } else if s.velocity.y <= 0.0 {
        Some(GROUND_PROBE)
    } else {
        None
    };
    match probe.and_then(|d| probe_ground(world, cfg, half, s.position, d)) {
        Some((gap, normal)) => {
            // Snap so we hover exactly SKIN above the ground. The dead zone avoids
            // re-snapping by rounding noise every tick (standing still must stay still).
            if (gap - SKIN).abs() > 0.5 * SKIN {
                s.position.y -= gap - SKIN;
            }
            s.on_ground = true;
            s.ground_normal = normal;
            s.velocity.y = 0.0;
        }
        None => {
            s.on_ground = false;
            s.ground_normal = Vec3::ZERO;
            if !was_on_ground {
                s.velocity.y -= 0.5 * cfg.gravity * dt; // second half of gravity
            }
        }
    }

    s
}

/// Quake friction: remove `max(speed, stop_speed) * friction * dt` of speed, never below 0.
fn apply_friction(velocity: &mut Vec3, cfg: &MoveConfig, dt: f32) {
    let speed = velocity.length();
    if speed < 1e-4 {
        *velocity = Vec3::ZERO;
        return;
    }
    let control = speed.max(cfg.stop_speed);
    let new_speed = (speed - control * cfg.friction * dt).max(0.0);
    *velocity *= new_speed / speed;
}

/// Quake acceleration. `cap` limits the speed *along `wish_dir`* (not total speed!);
/// `wish_speed` scales how fast we get there. On the ground `cap == wish_speed`; in the air
/// the cap is tiny, which is the whole secret of air strafing.
fn accelerate(velocity: &mut Vec3, wish_dir: Vec3, cap: f32, wish_speed: f32, accel: f32, dt: f32) {
    let current = velocity.dot(wish_dir);
    let add = cap - current;
    if add <= 0.0 {
        return;
    }
    let accel_speed = (accel * wish_speed * dt).min(add);
    *velocity += wish_dir * accel_speed;
}

/// Horizontal forward and right vectors for a yaw angle.
fn flat_basis(yaw: f32) -> (Vec3, Vec3) {
    let (sin, cos) = sim_math::sin_cos(yaw);
    (Vec3::new(-sin, 0.0, -cos), Vec3::new(cos, 0.0, -sin))
}

/// Wrap to `[-pi, pi)` so yaw never grows large (large floats lose precision).
///
/// `rem_euclid` is built on float `%` (C `fmod`), whose exact result is always
/// representable, so every correct implementation returns the same bits: deterministic.
fn wrap_angle(a: f32) -> f32 {
    (a + PI).rem_euclid(TAU) - PI
}

fn finite_or_zero(v: Vec2) -> Vec2 {
    if v.is_finite() { v } else { Vec2::ZERO }
}

fn box_center(feet: Vec3, half: Vec3) -> Vec3 {
    feet + Vec3::Y * half.y
}

fn update_crouch(
    s: &mut MoveState,
    want_crouch: bool,
    cfg: &MoveConfig,
    world: &dyn CollisionWorld,
) {
    if want_crouch {
        // Shrinking is always safe. Feet stay put; the head comes down.
        s.crouched = true;
    } else if s.crouched {
        // Standing up grows the box upward: only allowed if nothing is above our head.
        let half = cfg.half_extents(true);
        let rise = cfg.stand_height - cfg.crouch_height;
        let blocked = world
            .sweep_aabb(box_center(s.position, half), half, Vec3::Y * (rise + SKIN))
            .is_some();
        if !blocked {
            s.crouched = false;
        }
    }
}

/// Look straight down up to `dist`; return (gap to the surface, its normal) if it is
/// walkable ground.
fn probe_ground(
    world: &dyn CollisionWorld,
    cfg: &MoveConfig,
    half: Vec3,
    feet: Vec3,
    dist: f32,
) -> Option<(f32, Vec3)> {
    let len = dist + SKIN;
    let hit = world.sweep_aabb(box_center(feet, half), half, Vec3::NEG_Y * len)?;
    (hit.normal.y >= cfg.min_ground_normal_y).then_some((hit.toi * len, hit.normal))
}

/// Remove the part of `v` that points into the surface with normal `n`.
fn clip_velocity(v: Vec3, n: Vec3) -> Vec3 {
    v - n * v.dot(n)
}

/// Collide-and-slide (Quake 2 `PM_StepSlideMove_`): move, and on every hit clip the
/// velocity against all surfaces touched so far, up to [`MAX_SLIDE_ITERATIONS`] times.
/// Returns (new feet position, new velocity, whether anything was hit).
fn slide_move(
    world: &dyn CollisionWorld,
    half: Vec3,
    mut feet: Vec3,
    mut velocity: Vec3,
    dt: f32,
) -> (Vec3, Vec3, bool) {
    let original = velocity;
    let mut planes = [Vec3::ZERO; MAX_SLIDE_ITERATIONS];
    let mut plane_count = 0;
    let mut time_left = dt;
    let mut hit_any = false;

    for _ in 0..MAX_SLIDE_ITERATIONS {
        let delta = velocity * time_left;
        if delta.length_squared() < 1e-12 {
            break;
        }
        let Some(hit) = world.sweep_aabb(box_center(feet, half), half, delta) else {
            feet += delta;
            break;
        };
        hit_any = true;
        // Move up to the contact, then step back off the surface by SKIN.
        feet += delta * hit.toi + hit.normal * SKIN;
        time_left -= time_left * hit.toi;

        // The same plane again (e.g. a floor made of two boxes): just keep sliding.
        if planes[..plane_count]
            .iter()
            .any(|p| p.dot(hit.normal) > 0.99)
        {
            velocity = clip_velocity(velocity, hit.normal);
            continue;
        }
        planes[plane_count] = hit.normal;
        plane_count += 1;

        velocity = clip_against_planes(original, &planes[..plane_count]);
        // If the result points backwards we're wedged in a corner: stop dead rather than
        // jitter back and forth.
        if velocity.dot(original) <= 0.0 {
            velocity = Vec3::ZERO;
            break;
        }
    }
    (feet, velocity, hit_any)
}

/// Find a velocity that doesn't go into any of `planes`.
fn clip_against_planes(v: Vec3, planes: &[Vec3]) -> Vec3 {
    // Try sliding along each plane; accept the first result that also respects the others.
    for (i, &n) in planes.iter().enumerate() {
        let clipped = clip_velocity(v, n);
        let ok = planes
            .iter()
            .enumerate()
            .all(|(j, &m)| j == i || clipped.dot(m) >= -1e-6);
        if ok {
            return clipped;
        }
    }
    // Two surfaces block each single-plane slide (an inside corner / crease): slide along
    // the line where they meet.
    if planes.len() == 2 {
        let dir = planes[0].cross(planes[1]).normalize_or_zero();
        return dir * dir.dot(v);
    }
    Vec3::ZERO // three or more: boxed in
}

/// Slide move with automatic step-up (Quake 3 `PM_StepSlideMove`).
fn step_slide_move(
    world: &dyn CollisionWorld,
    cfg: &MoveConfig,
    half: Vec3,
    feet: Vec3,
    velocity: Vec3,
    dt: f32,
    can_step: bool,
) -> (Vec3, Vec3) {
    let (down_pos, down_vel, hit) = slide_move(world, half, feet, velocity, dt);
    if !hit || !can_step {
        return (down_pos, down_vel);
    }

    // Try again from `step_height` higher (or as high as the ceiling allows)...
    let up = Vec3::Y * cfg.step_height;
    let up_dist = match world.sweep_aabb(box_center(feet, half), half, up) {
        Some(h) => (cfg.step_height * h.toi - SKIN).max(0.0),
        None => cfg.step_height,
    };
    if up_dist <= 0.0 {
        return (down_pos, down_vel);
    }
    let raised = feet + Vec3::Y * up_dist;
    let (step_pos, step_vel, _) = slide_move(world, half, raised, velocity, dt);

    // ...then put the feet back down onto whatever is there.
    let len = up_dist + SKIN;
    let Some(land) = world.sweep_aabb(box_center(step_pos, half), half, Vec3::NEG_Y * len) else {
        return (down_pos, down_vel); // nothing below: we'd be stepping into the air
    };
    if land.normal.y < cfg.min_ground_normal_y {
        return (down_pos, down_vel); // landed on something too steep to stand on
    }
    let landed = step_pos + Vec3::NEG_Y * (len * land.toi) + Vec3::Y * SKIN;

    // Keep whichever attempt went farther horizontally.
    let horizontal = |p: Vec3| Vec2::new(p.x - feet.x, p.z - feet.z).length_squared();
    if horizontal(landed) > horizontal(down_pos) + 1e-8 {
        (landed, Vec3::new(step_vel.x, down_vel.y, step_vel.z))
    } else {
        (down_pos, down_vel)
    }
}

#[cfg(test)]
mod tests;
