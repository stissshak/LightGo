//! Footsteps, jumps and landings from the local player's movement.
//!
//! Why derive them here instead of having the movement code emit "step" events? The
//! character controller is deterministic simulation (it runs identically on the client's
//! prediction and the server, and is replayed on corrections). Sound is presentation: it
//! must never feed back into the simulation, and a replayed tick must not play a second
//! footstep. So the client *observes* the player once per rendered frame (feet position +
//! on-ground flag) and this small state machine decides when a foot hits the floor.
//!
//! Rules:
//! - While on the ground, horizontal distance walked is accumulated; every
//!   [`FootstepConfig::stride`] meters is one [`Step`](MovementSound::Step).
//! - Leaving the ground while moving up fast is a [`Jump`](MovementSound::Jump); just
//!   walking off a ledge is silent.
//! - Touching the ground after a fall is a [`Land`](MovementSound::Land) (only if we were
//!   airborne long enough or fell fast enough: tiny stair bumps would otherwise "land"),
//!   and resets the stride so the first step after a landing is a full stride away.
//! - A teleport (respawn, correction snap: more than `teleport` meters in one update)
//!   resets everything and plays nothing.

use lg_math::Vec3;

/// A movement sound to play this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovementSound {
    Step,
    Jump,
    Land,
}

/// Tuning of [`FootstepTracker`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FootstepConfig {
    /// Horizontal meters per footstep (a running stride is ~1.5-2 m; at 7 m/s that is
    /// ~4 steps per second).
    pub stride: f32,
    /// Upward speed (m/s) at take-off that counts as a jump.
    pub jump_speed: f32,
    /// Airborne time (s) after which touching down is a landing.
    pub min_air_secs: f32,
    /// Movement in one update beyond this (m) is a teleport.
    pub teleport: f32,
}

impl Default for FootstepConfig {
    fn default() -> Self {
        Self {
            stride: 1.8,
            jump_speed: 2.0,
            min_air_secs: 0.2,
            teleport: 3.0,
        }
    }
}

/// The footstep state machine (see the module docs). Feed it once per frame.
#[derive(Debug, Clone, Default)]
pub struct FootstepTracker {
    cfg: FootstepConfig,
    /// Feet position and on-ground flag at the last update (`None` before the first).
    last: Option<(Vec3, bool)>,
    /// Horizontal distance since the last step.
    walked: f32,
    /// Seconds airborne.
    air_secs: f32,
}

impl FootstepTracker {
    #[must_use]
    pub fn new(cfg: FootstepConfig) -> Self {
        Self {
            cfg,
            ..Self::default()
        }
    }

    /// Forget the past (e.g. the player died or the session changed).
    pub fn reset(&mut self) {
        self.last = None;
        self.walked = 0.0;
        self.air_secs = 0.0;
    }

    /// One frame: `feet` position, `on_ground`, vertical velocity (m/s) and the frame time
    /// `dt` (s). Returns the sound to play, if any (at most one per frame: at frame rates
    /// above a few Hz no two of them ever fall into one frame).
    pub fn update(
        &mut self,
        feet: Vec3,
        on_ground: bool,
        vertical_speed: f32,
        dt: f32,
    ) -> Option<MovementSound> {
        // The first update only remembers where we are.
        let (prev, was_on_ground) = self.last.replace((feet, on_ground))?;
        if feet.distance(prev) > self.cfg.teleport || !feet.is_finite() {
            self.reset();
            self.last = Some((feet, on_ground));
            return None;
        }
        match (was_on_ground, on_ground) {
            (true, true) => {
                let d = Vec3::new(feet.x - prev.x, 0.0, feet.z - prev.z).length();
                self.walked += d;
                if self.walked >= self.cfg.stride {
                    self.walked -= self.cfg.stride;
                    return Some(MovementSound::Step);
                }
                None
            }
            (true, false) => {
                self.air_secs = 0.0;
                // Half a stride already "walked": the first step after landing comes soon,
                // like a real person catching themselves.
                self.walked = self.cfg.stride * 0.5;
                (vertical_speed >= self.cfg.jump_speed).then_some(MovementSound::Jump)
            }
            (false, false) => {
                self.air_secs += dt.max(0.0);
                None
            }
            (false, true) => {
                let landed = self.air_secs >= self.cfg.min_air_secs;
                self.air_secs = 0.0;
                landed.then_some(MovementSound::Land)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DT: f32 = 1.0 / 60.0;

    /// Walk at `speed` m/s for `secs` on the ground; count the steps.
    fn walk(t: &mut FootstepTracker, pos: &mut Vec3, speed: f32, secs: f32) -> usize {
        let mut steps = 0;
        let frames = (secs / DT).round() as usize;
        for _ in 0..frames {
            pos.x += speed * DT;
            if t.update(*pos, true, 0.0, DT) == Some(MovementSound::Step) {
                steps += 1;
            }
        }
        steps
    }

    #[test]
    fn steps_follow_distance_not_time() {
        let mut t = FootstepTracker::default();
        let mut p = Vec3::ZERO;
        assert_eq!(t.update(p, true, 0.0, DT), None, "first update only primes");
        // 7.2 m/s for 2.1 s = 15.12 m = 8 strides of 1.8 m (+1.32 m left over).
        assert_eq!(walk(&mut t, &mut p, 7.2, 2.1), 8);
        // Standing still: no steps.
        assert_eq!(walk(&mut t, &mut p, 0.0, 2.0), 0);
        // Half speed: half the steps per second (7.2 m + 1.32 m left over = 4 strides).
        assert_eq!(walk(&mut t, &mut p, 3.6, 2.0), 4);
    }

    #[test]
    fn jump_and_land() {
        let mut t = FootstepTracker::default();
        let mut p = Vec3::ZERO;
        t.update(p, true, 0.0, DT);
        // Take off fast: jump.
        p.y += 0.1;
        assert_eq!(t.update(p, false, 5.0, DT), Some(MovementSound::Jump));
        // Half a second in the air, then touch down: land.
        for _ in 0..30 {
            assert_eq!(t.update(p, false, 0.0, DT), None);
        }
        p.y = 0.0;
        assert_eq!(t.update(p, true, 0.0, DT), Some(MovementSound::Land));
    }

    #[test]
    fn walking_off_a_ledge_and_tiny_hops_are_quiet() {
        let mut t = FootstepTracker::default();
        let p = Vec3::ZERO;
        t.update(p, true, 0.0, DT);
        // Leaving the ground without upward speed (a ledge): no jump sound.
        assert_eq!(t.update(p, false, -0.5, DT), None);
        // Back on the ground after 2 frames (a stair bump): no landing.
        assert_eq!(t.update(p, false, 0.0, DT), None);
        assert_eq!(t.update(p, true, 0.0, DT), None);
    }

    #[test]
    fn teleports_are_silent() {
        let mut t = FootstepTracker::default();
        let mut p = Vec3::ZERO;
        t.update(p, true, 0.0, DT);
        walk(&mut t, &mut p, 7.0, 0.2);
        // Respawn 50 m away: nothing, and the stride starts over.
        p.x += 50.0;
        assert_eq!(t.update(p, true, 0.0, DT), None);
        assert_eq!(walk(&mut t, &mut p, 1.0, 1.7), 0, "1.7 m < one stride");
        assert_eq!(walk(&mut t, &mut p, 1.0, 0.2), 1);
    }
}
