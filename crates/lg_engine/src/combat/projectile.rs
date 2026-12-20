//! Projectiles (rockets): small entities moved every tick with **swept** collision.
//!
//! Why swept? A rocket at 25 m/s moves 39 cm per 64 Hz tick, a fast one several meters.
//! Checking only "is it inside something *now*?" each tick would let it jump straight
//! through a thin wall or a player between two ticks ("tunneling"). Instead each tick we
//! cast its path from the old position to the new one and stop at the first thing on it.
//!
//! The server owns projectiles. The client predicts *its own* rockets with this same
//! function (so they leave the barrel immediately), but only the server decides what they
//! hit: a predicted rocket is replaced by the server's as soon as that one arrives.

use lg_core::Tick;
use lg_math::Vec3;

use super::hitbox::Hitboxes;
use super::weapon::{ProjectileDef, WeaponTable};
use crate::movement::{Aabb, CollisionWorld};

/// A flying projectile.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Projectile {
    /// Server-assigned id (wraps; unique among live projectiles).
    pub id: u16,
    /// Index into the [`WeaponTable`] of the weapon that fired it.
    pub weapon: u8,
    /// Player id of the shooter.
    pub owner: u32,
    /// Tick it was fired on. (owner, spawn_tick) identifies it on the client before it
    /// knows the server id: that's how a predicted rocket finds its real twin.
    pub spawn_tick: Tick,
    pub position: Vec3,
    pub velocity: Vec3,
}

/// What a projectile ran into during a step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ImpactKind {
    /// Level geometry.
    World,
    /// A player (direct hit), by id.
    Player(u32),
    /// Lifetime over: it disappears without exploding.
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Impact {
    pub kind: ImpactKind,
    /// Where it stopped (the explosion center).
    pub point: Vec3,
}

impl Projectile {
    /// A projectile of weapon `weapon` fired by `owner` on `tick` from `origin` along the
    /// unit vector `dir`. `None` if that weapon doesn't fire projectiles.
    #[must_use]
    pub fn launch(
        table: &WeaponTable,
        id: u16,
        weapon: u8,
        owner: u32,
        tick: Tick,
        origin: Vec3,
        dir: Vec3,
    ) -> Option<Self> {
        let def = table.get(weapon)?.projectile()?;
        Some(Self {
            id,
            weapon,
            owner,
            spawn_tick: tick,
            position: origin,
            velocity: dir * def.speed,
        })
    }

    /// The parameters of the weapon that fired it (`None` if `table` has no projectile
    /// weapon at that slot).
    #[must_use]
    pub fn def<'t>(&self, table: &'t WeaponTable) -> Option<&'t ProjectileDef> {
        table.get(self.weapon)?.projectile()
    }
}

/// Move `p` by one tick (simulating `tick`). Returns the moved projectile and what it hit,
/// if anything; after an impact the projectile is gone (the caller removes it).
///
/// `players` are the hitboxes to test (the server passes the *current* positions: see
/// `docs/learn/07`, projectiles are not lag compensated). The owner is skipped: a rocket
/// can't hit its shooter directly (it starts inside their head), only with splash.
///
/// Gravity uses the same half-before / half-after trick as movement, so the path is the
/// exact parabola whatever the tick rate.
#[must_use]
pub fn step_projectile(
    table: &WeaponTable,
    p: &Projectile,
    tick: Tick,
    world: &dyn CollisionWorld,
    players: &[(u32, Hitboxes)],
    dt: f32,
) -> (Projectile, Option<Impact>) {
    let Some(def) = p.def(table) else {
        let gone = Impact {
            kind: ImpactKind::Expired,
            point: p.position,
        };
        return (*p, Some(gone));
    };
    if tick.0.saturating_sub(p.spawn_tick.0) > def.lifetime_ticks {
        let gone = Impact {
            kind: ImpactKind::Expired,
            point: p.position,
        };
        return (*p, Some(gone));
    }
    let mut next = *p;
    let half_g = 0.5 * def.gravity * dt;
    next.velocity.y -= half_g;
    let delta = next.velocity * dt;
    next.velocity.y -= half_g;

    // Level: sweep a small cube (the existing box sweep, so walls behave like they do for
    // players).
    let half = Vec3::splat(def.radius);
    let world_t = world
        .sweep_aabb(p.position, half, delta)
        .map(|h| h.toi * delta.length());

    // Players: a ray against each hitbox grown by the radius (Minkowski sum: a cube of
    // half size r touches a box exactly when its center touches the box grown by r).
    let len = delta.length();
    let mut player_hit: Option<(f32, u32)> = None;
    if len > 0.0 {
        let dir = delta / len;
        for &(id, boxes) in players {
            if id == p.owner {
                continue;
            }
            for b in [boxes.head, boxes.body] {
                let grown = Aabb::new(b.min - half, b.max + half);
                let t = super::ray_aabb(p.position, dir, len, &grown);
                if let Some(t) = t.filter(|&t| player_hit.is_none_or(|(best, _)| t < best)) {
                    player_hit = Some((t, id));
                }
            }
        }
    }

    let impact = match (world_t, player_hit) {
        (Some(w), Some((t, id))) if t < w => Some((t, ImpactKind::Player(id))),
        (Some(w), _) => Some((w, ImpactKind::World)),
        (None, Some((t, id))) => Some((t, ImpactKind::Player(id))),
        (None, None) => None,
    };
    match impact {
        Some((t, kind)) => {
            let point = if len > 0.0 {
                p.position + delta * (t / len)
            } else {
                p.position
            };
            next.position = point;
            (next, Some(Impact { kind, point }))
        }
        None => {
            next.position = p.position + delta;
            (next, None)
        }
    }
}

/// How strongly an explosion at `center` affects a player with these hitboxes: 1 at the
/// center, falling linearly to `splash_min_factor` at `splash_radius`, 0 beyond.
///
/// Distance is to the *closest point of the player's box*, not to their feet or center: a
/// rocket hitting the floor next to someone's feet, or the wall they lean on, should hurt
/// as much as one hitting them.
#[must_use]
pub fn splash_factor(center: Vec3, target: &Hitboxes, def: &ProjectileDef) -> f32 {
    let b = target.bounds();
    let closest = center.clamp(b.min, b.max);
    let d = closest.distance(center);
    if d >= def.splash_radius {
        return 0.0;
    }
    let t = d / def.splash_radius.max(1e-3);
    1.0 + (def.splash_min_factor - 1.0) * t
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::combat::{LAUNCHER, RIFLE, hitboxes};
    use crate::movement::{AabbWorld, MoveConfig};

    const DT: f32 = 1.0 / 64.0;

    fn table() -> WeaponTable {
        WeaponTable::builtin()
    }

    fn rocket(dir: Vec3) -> Projectile {
        Projectile::launch(
            &table(),
            1,
            LAUNCHER,
            7,
            Tick(10),
            Vec3::new(0.0, 1.5, 0.0),
            dir,
        )
        .unwrap()
    }

    #[test]
    fn only_launchers_launch() {
        assert!(Projectile::launch(&table(), 1, RIFLE, 0, Tick(0), Vec3::ZERO, Vec3::X).is_none());
    }

    #[test]
    fn flies_straight_and_hits_a_wall_without_tunneling() {
        // A wall 10 cm thick, 5 m away; the rocket moves 39 cm per tick.
        let world = AabbWorld::from_aabbs([Aabb::new(
            Vec3::new(-5.0, 0.0, -5.1),
            Vec3::new(5.0, 3.0, -5.0),
        )]);
        let mut p = rocket(Vec3::NEG_Z);
        let mut tick = Tick(10);
        loop {
            tick = tick.next();
            let (next, impact) = step_projectile(&table(), &p, tick, &world, &[], DT);
            p = next;
            if let Some(i) = impact {
                assert_eq!(i.kind, ImpactKind::World);
                // Stopped with its front (radius 0.1) touching the wall's face.
                assert!((i.point.z - (-5.0 + 0.1)).abs() < 1e-3, "{}", i.point);
                break;
            }
            assert!(tick.0 < 100, "went through the wall");
        }
    }

    #[test]
    fn hits_players_but_not_the_owner() {
        let cfg = MoveConfig::default();
        let world = AabbWorld::new();
        let owner_boxes = hitboxes(Vec3::ZERO, false, &cfg);
        let target = hitboxes(Vec3::new(0.0, 0.0, -3.0), false, &cfg);
        let players = [(7, owner_boxes), (2, target)];
        let mut p = rocket(Vec3::NEG_Z);
        for t in 11..40 {
            let (next, impact) = step_projectile(&table(), &p, Tick(t), &world, &players, DT);
            p = next;
            if let Some(i) = impact {
                assert_eq!(i.kind, ImpactKind::Player(2));
                assert!((i.point.z - (-3.0 + cfg.half_width + 0.1)).abs() < 1e-3);
                return;
            }
        }
        panic!("never hit");
    }

    #[test]
    fn expires() {
        let mut p = rocket(Vec3::Y);
        let world = AabbWorld::new();
        let life = p.def(&table()).unwrap().lifetime_ticks;
        for t in 11..=10 + life {
            let (next, impact) = step_projectile(&table(), &p, Tick(t), &world, &[], DT);
            assert!(impact.is_none());
            p = next;
        }
        let (_, impact) = step_projectile(&table(), &p, Tick(11 + life), &world, &[], DT);
        assert_eq!(impact.unwrap().kind, ImpactKind::Expired);
    }

    #[test]
    fn splash_falls_off() {
        let cfg = MoveConfig::default();
        let def = *table().def(LAUNCHER).projectile().unwrap();
        let target = hitboxes(Vec3::ZERO, false, &cfg);
        // At the feet: full.
        assert_eq!(splash_factor(Vec3::new(0.0, 0.0, 0.0), &target, &def), 1.0);
        let edge = Vec3::new(cfg.half_width + def.splash_radius * 0.5, 0.5, 0.0);
        assert!((splash_factor(edge, &target, &def) - 0.6).abs() < 1e-5);
        let far = Vec3::new(cfg.half_width + def.splash_radius + 0.01, 0.5, 0.0);
        assert_eq!(splash_factor(far, &target, &def), 0.0);
    }
}
