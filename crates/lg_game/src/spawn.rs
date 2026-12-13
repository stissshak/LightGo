//! Where players appear.
//!
//! Every player slot gets its own spot on a ring around the origin (the test level keeps
//! the origin clear for spawning, see `apps/levelgen`), facing the center so players see
//! each other when they join. Candidates that would put the player inside a box, or that
//! have no floor under them, are skipped.

use lg_engine::{AabbWorld, MoveConfig, sim_math};
use lg_math::Vec3;

/// Spots on the ring. 16 = one per player slot on a full server.
const RING_SLOTS: usize = 16;
/// Ring radii tried in order. 3 m keeps everyone in the open middle of the test level.
const RADII: [f32; 4] = [3.0, 2.0, 4.5, 1.25];
/// Floor surface height the ring sits on (the test level's floor top).
const FLOOR_Y: f32 = 0.0;

/// Spawn position (feet) and yaw (radians) for player slot `slot`.
///
/// Slots are spread around the ring by stepping 5/16 of a turn per slot (5 and 16 share no
/// factor, so all 16 spots are used once), so the first few players are far apart instead
/// of shoulder to shoulder.
#[must_use]
pub fn spawn_point(slot: usize, world: &AabbWorld, cfg: &MoveConfig) -> (Vec3, f32) {
    let index = (slot * 5) % RING_SLOTS;
    let angle = std::f32::consts::TAU * index as f32 / RING_SLOTS as f32;
    for radius in RADII {
        // The angle is server-side only (the result travels to the client in the
        // snapshot), but we use the deterministic sin/cos anyway: it costs nothing.
        let (sin, cos) = sim_math::sin_cos(angle);
        let pos = Vec3::new(radius * sin, FLOOR_Y, radius * cos);
        if is_free(pos, world, cfg) {
            // Face the center. At yaw `y` a player looks along (-sin y, 0, -cos y); we
            // want that to be -pos/|pos|, which gives y = atan2(x, z).
            return (pos, sim_math::atan2(pos.x, pos.z));
        }
    }
    log::warn!("No free spawn spot for slot {slot} on the ring; using the origin");
    (Vec3::new(0.0, FLOOR_Y, 0.0), 0.0)
}

/// Radii tried for *respawns*: the whole 40 x 40 m test level, not just the middle.
const RESPAWN_RADII: [f32; 4] = [3.0, 8.0, 13.0, 17.0];

/// Where a dead player respawns: the free spot (16 angles x `RESPAWN_RADII`: 3, 8, 13 and 17 m) farthest
/// from the nearest living enemy, facing the center. Spawning next to the player who just
/// killed you (or in front of their crosshair) feels terrible, so "maximize the distance
/// to the closest enemy" is the classic rule. Ties keep the first candidate (deterministic).
/// Without enemies it falls back to the player's own slot on the ring.
#[must_use]
pub fn respawn_point(
    slot: usize,
    world: &AabbWorld,
    cfg: &MoveConfig,
    enemies: &[Vec3],
) -> (Vec3, f32) {
    if enemies.is_empty() {
        return spawn_point(slot, world, cfg);
    }
    let mut best: Option<(f32, Vec3)> = None;
    for radius in RESPAWN_RADII {
        for index in 0..RING_SLOTS {
            let angle = std::f32::consts::TAU * index as f32 / RING_SLOTS as f32;
            let (sin, cos) = sim_math::sin_cos(angle);
            let pos = Vec3::new(radius * sin, FLOOR_Y, radius * cos);
            if !is_free(pos, world, cfg) {
                continue;
            }
            let nearest = enemies
                .iter()
                .map(|e| e.distance(pos))
                .fold(f32::INFINITY, f32::min);
            if best.is_none_or(|(d, _)| nearest > d) {
                best = Some((nearest, pos));
            }
        }
    }
    match best {
        Some((_, pos)) => (pos, sim_math::atan2(pos.x, pos.z)),
        None => spawn_point(slot, world, cfg),
    }
}

/// Can a standing player be placed with its feet at `pos`?
fn is_free(pos: Vec3, world: &AabbWorld, cfg: &MoveConfig) -> bool {
    // The player's collision box, lifted 1 cm so merely *standing on* the floor box is not
    // counted as overlapping it.
    let lift = 0.01;
    let min = pos + Vec3::new(-cfg.half_width, lift, -cfg.half_width);
    let max = pos + Vec3::new(cfg.half_width, cfg.stand_height + lift, cfg.half_width);
    let blocked = world.boxes.iter().any(|b| {
        min.x < b.max.x
            && max.x > b.min.x
            && min.y < b.max.y
            && max.y > b.min.y
            && min.z < b.max.z
            && max.z > b.min.z
    });
    // Something to stand on: a box whose top is at the floor height and which spans the
    // spot (otherwise the player would spawn outside the level and fall forever).
    let floor = world.boxes.iter().any(|b| {
        (b.max.y - pos.y).abs() < 0.05
            && (b.min.x..=b.max.x).contains(&pos.x)
            && (b.min.z..=b.max.z).contains(&pos.z)
    }) || world.half_spaces.iter().any(|h| h.normal.y > 0.7);
    !blocked && floor
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_engine::Aabb;

    fn level() -> AabbWorld {
        AabbWorld::from_aabbs([
            // Floor top at y = 0.
            Aabb::new(Vec3::new(-20.0, -0.5, -20.0), Vec3::new(20.0, 0.0, 20.0)),
            // A crate exactly where slot 0 (angle 0, +Z) would spawn at radius 3.
            Aabb::new(Vec3::new(-0.5, 0.0, 2.5), Vec3::new(0.5, 1.0, 3.5)),
        ])
    }

    #[test]
    fn spawns_are_distinct_free_and_face_the_center() {
        let world = level();
        let cfg = MoveConfig::default();
        let spots: Vec<_> = (0..16).map(|s| spawn_point(s, &world, &cfg)).collect();
        for (i, &(p, yaw)) in spots.iter().enumerate() {
            assert!(is_free(p, &world, &cfg), "slot {i} at {p}");
            let facing = Vec3::new(-sim_math::sin(yaw), 0.0, -sim_math::cos(yaw));
            assert!(
                facing.dot(-p.normalize()) > 0.999,
                "slot {i} faces {facing}"
            );
            for (j, &(q, _)) in spots.iter().enumerate().skip(i + 1) {
                // Two player boxes (0.8 m wide) must not overlap.
                assert!(p.distance(q) > 2.0 * cfg.half_width, "slots {i} {j}");
            }
        }
        // Slot 0's ring spot is blocked by the crate, so it moved to another radius.
        assert!((spots[0].0.length() - 3.0).abs() > 0.1, "{}", spots[0].0);
    }

    #[test]
    fn respawn_is_far_from_enemies() {
        let world = AabbWorld::from_aabbs([Aabb::new(
            Vec3::new(-20.0, -0.5, -20.0),
            Vec3::new(20.0, 0.0, 20.0),
        )]);
        let cfg = MoveConfig::default();
        let enemy = Vec3::new(10.0, 0.0, 10.0);
        let (p, _) = respawn_point(0, &world, &cfg, &[enemy]);
        assert!(p.distance(enemy) > 25.0, "{p}");
        assert!(is_free(p, &world, &cfg));
        assert_eq!(
            respawn_point(3, &world, &cfg, &[]),
            spawn_point(3, &world, &cfg)
        );
    }

    #[test]
    fn no_floor_no_spawn_on_the_ring() {
        let world = AabbWorld::new();
        let (p, _) = spawn_point(3, &world, &MoveConfig::default());
        assert_eq!(p, Vec3::ZERO);
    }
}
