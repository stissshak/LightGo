//! Ray casts against boxes and the level: the core of every hitscan shot.
//!
//! A ray is `origin + t * dir` with `dir` of unit length, so `t` is a distance in meters.
//! Against an axis-aligned box we use the **slab method**: the box is the intersection of
//! three "slabs" (x between min.x and max.x, same for y and z). The ray is inside the box
//! exactly when it is inside all three slabs at once, so we compute for each axis the
//! interval of `t` during which it is inside that slab and intersect the intervals.
//! Only `+ - * /` and comparisons: deterministic.

use lg_math::Vec3;

use crate::movement::{Aabb, AabbWorld};

/// Distance along the ray (`dir` unit length) at which it enters `aabb`, if within
/// `0..=max_dist`. A ray starting inside the box hits at distance 0.
#[must_use]
pub fn ray_aabb(origin: Vec3, dir: Vec3, max_dist: f32, aabb: &Aabb) -> Option<f32> {
    let mut t_enter = 0.0f32;
    let mut t_exit = max_dist;
    for axis in 0..3 {
        let o = origin[axis];
        let d = dir[axis];
        let (lo, hi) = (aabb.min[axis], aabb.max[axis]);
        if d == 0.0 {
            // Parallel to this slab: either always inside it or never.
            if o < lo || o > hi {
                return None;
            }
            continue;
        }
        let inv = 1.0 / d;
        let (mut t0, mut t1) = ((lo - o) * inv, (hi - o) * inv);
        if t0 > t1 {
            std::mem::swap(&mut t0, &mut t1);
        }
        t_enter = t_enter.max(t0);
        t_exit = t_exit.min(t1);
        if t_enter > t_exit {
            return None;
        }
    }
    Some(t_enter)
}

/// The nearest level surface along the ray within `max_dist` (distance), or `None` if the
/// path is clear. Boxes and half-spaces both block. A ray starting inside solid geometry
/// is blocked at 0 (a shot from inside a wall must not hit anything).
#[must_use]
pub fn raycast_world(world: &AabbWorld, origin: Vec3, dir: Vec3, max_dist: f32) -> Option<f32> {
    let mut best: Option<f32> = None;
    let mut consider = |t: f32| {
        if best.is_none_or(|b| t < b) {
            best = Some(t);
        }
    };
    for b in &world.boxes {
        if let Some(t) = ray_aabb(origin, dir, max_dist, b) {
            consider(t);
        }
    }
    for hs in &world.half_spaces {
        // Solid where n . p < distance.
        let outside = hs.normal.dot(origin) - hs.distance;
        if outside < 0.0 {
            consider(0.0);
            continue;
        }
        let approach = hs.normal.dot(dir);
        if approach < 0.0 {
            let t = outside / -approach;
            if t <= max_dist {
                consider(t);
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::movement::HalfSpace;

    fn unit_box() -> Aabb {
        Aabb::new(Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0))
    }

    #[test]
    fn hits_misses_and_inside() {
        let b = unit_box();
        let o = Vec3::new(-5.0, 0.0, 0.0);
        assert_eq!(ray_aabb(o, Vec3::X, 100.0, &b), Some(4.0));
        assert_eq!(ray_aabb(o, Vec3::X, 3.0, &b), None, "out of range");
        assert_eq!(ray_aabb(o, Vec3::NEG_X, 100.0, &b), None, "behind");
        assert_eq!(ray_aabb(o, Vec3::Y, 100.0, &b), None, "parallel, outside");
        assert_eq!(
            ray_aabb(Vec3::ZERO, Vec3::X, 100.0, &b),
            Some(0.0),
            "inside"
        );
        let diag = Vec3::new(1.0, 1.0, 0.0).normalize();
        let t = ray_aabb(Vec3::new(-3.0, -3.0, 0.0), diag, 100.0, &b).unwrap();
        assert!((t - 2.0 * 2f32.sqrt()).abs() < 1e-5);
    }

    #[test]
    fn world_nearest_surface() {
        let world = AabbWorld::from_aabbs([
            Aabb::new(Vec3::new(4.0, -1.0, -1.0), Vec3::new(5.0, 1.0, 1.0)),
            Aabb::new(Vec3::new(2.0, -1.0, -1.0), Vec3::new(3.0, 1.0, 1.0)),
        ])
        .with_half_space(HalfSpace::ground(-2.0));
        assert_eq!(raycast_world(&world, Vec3::ZERO, Vec3::X, 100.0), Some(2.0));
        assert_eq!(
            raycast_world(&world, Vec3::ZERO, Vec3::NEG_Y, 100.0),
            Some(2.0),
            "ground plane"
        );
        assert_eq!(raycast_world(&world, Vec3::ZERO, Vec3::NEG_X, 100.0), None);
        assert_eq!(
            raycast_world(&world, Vec3::new(0.0, -3.0, 0.0), Vec3::X, 100.0),
            Some(0.0),
            "starting under ground"
        );
    }
}
