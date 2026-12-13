//! Lag compensation: "rewind the other players to what the shooter saw".
//!
//! # The problem
//!
//! A client draws other players **in the past**: interpolated between two snapshots it
//! already has, about `RTT/2 + interpolation delay` behind the server (see `lg_net`'s
//! interpolation). Its own inputs, on the other hand, arrive at the server *ahead* of time.
//! So when you click on an enemy's head on your screen, by the time the server simulates
//! that click the enemy has moved on: with 100 ms RTT, ~180 ms in total, 1.3 m at running
//! speed. Without compensation you'd have to aim *ahead* of moving targets by an amount
//! that depends on your ping: unplayable.
//!
//! # The fix
//!
//! The server keeps a short history of every player's hitbox pose (one entry per tick,
//! [`HISTORY_TICKS`] = 1 s). Each input carries `view_age`: how far in the past (in quarter
//! ticks) the client was drawing other players when it sampled that input. When the input
//! fires, the server tests the shot against everyone's pose at `fire tick - view_age`,
//! interpolated exactly like the client interpolated it. The shooter hits what they saw.
//!
//! # The cost: "shot around the corner"
//!
//! The victim's view is the opposite: *they* are rewound. You run behind a wall, are safe
//! on your screen, and still die, because 150 ms ago on the shooter's screen you were in
//! the open. Every lag-compensated shooter has this trade-off ("favor the shooter"). The
//! cap ([`MAX_REWIND_TICKS`]) bounds it: a client with a terrible connection (or one that
//! *lies* about `view_age` to get a bigger window) gets at most 250 ms of rewind; beyond
//! that, they must lead their targets. The level itself is never rewound (walls don't
//! move), so a wall that was between you *at that moment* still blocks the shot.

use std::collections::{BTreeMap, VecDeque};

use lg_core::Tick;
use lg_engine::combat::{HitZone, Hitboxes, hitboxes, raycast_world};
use lg_engine::{AabbWorld, MoveConfig};
use lg_math::Vec3;
use lg_net::replication::InterpConfig;

/// Ticks of history kept: 1 s at 64 Hz.
pub const HISTORY_TICKS: usize = 64;

/// Longest rewind honored: 16 ticks = 250 ms.
///
/// Why 250 and not, say, 200? The rewind is not just the ping: it is
/// `RTT + input jitter margin (2 ticks) + interpolation delay (3+ ticks)`, about 80 ms on
/// top of the RTT. 250 ms fully compensates players up to ~170 ms RTT (cross-continent),
/// which keeps the corner problem bounded while not punishing ordinary connections.
pub const MAX_REWIND_TICKS: u32 = 16;

/// One player's hitbox-relevant state at one tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    pub feet: Vec3,
    pub crouched: bool,
    pub alive: bool,
}

/// What a lag-compensated shot hit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RayHit {
    pub victim: u32,
    pub zone: HitZone,
    pub distance: f32,
    pub point: Vec3,
}

/// Recent poses of every player, one map per tick, oldest first.
#[derive(Debug, Default)]
pub struct LagCompensation {
    ticks: VecDeque<(Tick, BTreeMap<u32, Pose>)>,
}

impl LagCompensation {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Store everyone's pose after simulating `tick` (call once per tick).
    pub fn record(&mut self, tick: Tick, poses: impl IntoIterator<Item = (u32, Pose)>) {
        if self.ticks.back().is_some_and(|(t, _)| *t >= tick) {
            return; // ticks only go forward; a repeat would break the lookup below
        }
        self.ticks.push_back((tick, poses.into_iter().collect()));
        while self.ticks.len() > HISTORY_TICKS {
            self.ticks.pop_front();
        }
    }

    /// The fractional server tick to test a shot from `fire_tick` against: the tick the
    /// shooter saw (`view_age` quarter ticks back), but never more than
    /// [`MAX_REWIND_TICKS`] back and never into the future.
    #[must_use]
    pub fn rewind_target(fire_tick: Tick, view_age: u8) -> f64 {
        let back = (f64::from(view_age) / 4.0).min(f64::from(MAX_REWIND_TICKS));
        f64::from(fire_tick.0) - back
    }

    fn at(&self, tick: u32) -> Option<&BTreeMap<u32, Pose>> {
        let front = self.ticks.front()?.0.0;
        let i = tick.checked_sub(front)? as usize;
        self.ticks
            .get(i)
            .filter(|(t, _)| t.0 == tick)
            .map(|(_, m)| m)
    }

    /// Player `id`'s pose at fractional tick `at`, blended exactly like the client's
    /// interpolation (`lg_net` `InterpolationBuffer`): positions lerp; crouch and alive come
    /// from the nearer sample; a jump longer than the teleport distance doesn't glide. If
    /// `at` is older than the history, the oldest pose is used (the rewind is capped
    /// anyway); newer than the history: the newest.
    #[must_use]
    pub fn pose_at(&self, id: u32, at: f64) -> Option<Pose> {
        let newest = self.ticks.back()?.0.0;
        let oldest = self.ticks.front()?.0.0;
        let at = at.clamp(f64::from(oldest), f64::from(newest));
        let lo = at.floor() as u32;
        let alpha = (at - f64::from(lo)) as f32;
        let a = *self.at(lo)?.get(&id)?;
        if alpha <= 0.0 {
            return Some(a);
        }
        let Some(&b) = self.at(lo + 1).and_then(|m| m.get(&id)) else {
            return Some(a);
        };
        if a.feet.distance(b.feet) > InterpConfig::default().teleport_distance {
            return Some(a); // alpha < 1 here: before the jump
        }
        let near = if alpha < 0.5 { a } else { b };
        Some(Pose {
            feet: a.feet.lerp(b.feet, alpha),
            ..near
        })
    }

    /// Test a shot from `origin` along unit `dir` (fired by `shooter` on `fire_tick` with
    /// `view_age`) against the level and the rewound players.
    ///
    /// Order matters: the level first (walls are not rewound and block everything behind
    /// them), then every other player's rewound hitboxes, nearest hit wins. `can_be_hit`
    /// filters victims by their *current* state (someone who already died this tick, or
    /// respawned since, is not a target even if they were alive back then).
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn hitscan(
        &self,
        world: &AabbWorld,
        cfg: &MoveConfig,
        shooter: u32,
        origin: Vec3,
        dir: Vec3,
        range: f32,
        fire_tick: Tick,
        view_age: u8,
        can_be_hit: &dyn Fn(u32) -> bool,
    ) -> Option<RayHit> {
        let max_dist = raycast_world(world, origin, dir, range).unwrap_or(range);
        let at = Self::rewind_target(fire_tick, view_age);
        let newest = self.ticks.back()?;
        let mut best: Option<RayHit> = None;
        for &id in newest.1.keys() {
            if id == shooter || !can_be_hit(id) {
                continue;
            }
            let Some(pose) = self.pose_at(id, at) else {
                continue;
            };
            if !pose.alive {
                continue;
            }
            let boxes: Hitboxes = hitboxes(pose.feet, pose.crouched, cfg);
            let hit = boxes
                .ray_hit(origin, dir, max_dist)
                .filter(|&(d, _)| best.is_none_or(|b| d < b.distance));
            if let Some((distance, zone)) = hit {
                best = Some(RayHit {
                    victim: id,
                    zone,
                    distance,
                    point: origin + dir * distance,
                });
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_engine::Aabb;

    const SPEED: f32 = 7.0; // m/s, running
    const HZ: f32 = 64.0;

    /// Target (id 2) strafing along +x at 7 m/s, z = -10; shooter (id 1) still at the
    /// origin. History for ticks 1..=100.
    fn strafing() -> LagCompensation {
        let mut h = LagCompensation::new();
        for t in 1..=100u32 {
            let x = -5.0 + SPEED * t as f32 / HZ;
            h.record(
                Tick(t),
                [
                    (
                        1,
                        Pose {
                            feet: Vec3::ZERO,
                            crouched: false,
                            alive: true,
                        },
                    ),
                    (
                        2,
                        Pose {
                            feet: Vec3::new(x, 0.0, -10.0),
                            crouched: false,
                            alive: true,
                        },
                    ),
                ],
            );
        }
        h
    }

    fn eye() -> Vec3 {
        Vec3::new(0.0, 1.65, 0.0)
    }

    /// Unit vector from the shooter's eye to the target's chest at fractional tick `at`.
    fn aim_at(at: f32) -> Vec3 {
        let x = -5.0 + SPEED * at / HZ;
        (Vec3::new(x, 1.0, -10.0) - eye()).normalize()
    }

    fn shoot(h: &LagCompensation, world: &AabbWorld, dir: Vec3, age: u8) -> Option<RayHit> {
        h.hitscan(
            world,
            &MoveConfig::default(),
            1,
            eye(),
            dir,
            100.0,
            Tick(100),
            age,
            &|_| true,
        )
    }

    #[test]
    fn shooter_with_100ms_rtt_hits_where_they_saw_the_target() {
        let h = strafing();
        let world = AabbWorld::new();
        // 100 ms RTT = 6.4 ticks, + 2 ticks input margin + 3 ticks interpolation:
        // the client drew the target 11.5 ticks (180 ms) before the fire tick.
        let age = 46; // quarter ticks
        let seen_at = 100.0 - 11.5;
        let hit = shoot(&h, &world, aim_at(seen_at), age).expect("hits what it saw");
        assert_eq!((hit.victim, hit.zone), (2, HitZone::Body));
        // The target had moved 1.26 m since: aiming at the *current* position misses
        // the rewound target...
        assert!(shoot(&h, &world, aim_at(100.0), age).is_none());
        // ...and without compensation the shot the player actually took would miss.
        assert!(shoot(&h, &world, aim_at(seen_at), 0).is_none());
        // The fractional part matters: half a tick later is 5.5 cm, still a hit; the
        // interpolation is exact enough to hit the head's edge too.
        let head = (Vec3::new(-5.0 + SPEED * seen_at / HZ, 1.7, -10.0) - eye()).normalize();
        assert_eq!(shoot(&h, &world, head, age).unwrap().zone, HitZone::Head);
    }

    #[test]
    fn walls_are_not_rewound() {
        let h = strafing();
        // A wall between shooter and target.
        let world = AabbWorld::from_aabbs([Aabb::new(
            Vec3::new(-20.0, 0.0, -6.0),
            Vec3::new(20.0, 3.0, -5.5),
        )]);
        assert!(shoot(&h, &world, aim_at(88.5), 46).is_none());
    }

    #[test]
    fn rewind_is_capped() {
        let h = strafing();
        let world = AabbWorld::new();
        // A (lying) client claims it saw the world 50 ticks ago: only 16 are honored.
        let age = 200;
        assert!(shoot(&h, &world, aim_at(50.0), age).is_none());
        assert!(shoot(&h, &world, aim_at(100.0 - MAX_REWIND_TICKS as f32), age).is_some());
        assert_eq!(LagCompensation::rewind_target(Tick(100), 255), 84.0);
    }

    #[test]
    fn dead_and_filtered_players_are_not_hit() {
        let mut h = strafing();
        let world = AabbWorld::new();
        let dir = aim_at(100.0);
        assert!(shoot(&h, &world, dir, 0).is_some());
        let none = h.hitscan(
            &world,
            &MoveConfig::default(),
            1,
            eye(),
            dir,
            100.0,
            Tick(100),
            0,
            &|id| id != 2,
        );
        assert!(none.is_none());
        h.record(
            Tick(101),
            [(
                2,
                Pose {
                    feet: Vec3::new(-5.0 + SPEED * 101.0 / HZ, 0.0, -10.0),
                    crouched: false,
                    alive: false,
                },
            )],
        );
        assert!(
            h.hitscan(
                &world,
                &MoveConfig::default(),
                1,
                eye(),
                aim_at(101.0),
                100.0,
                Tick(101),
                0,
                &|_| true
            )
            .is_none()
        );
    }
}
