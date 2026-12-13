//! The small collision interface the character controller needs, plus a simple
//! implementation for tests and demos.
//!
//! The controller only ever asks one question: "if I slide this box along this vector, where
//! does it first touch something, and what is the surface normal there?" That's a *sweep*
//! (also called a shape cast). Keeping the trait this small means a physics engine like
//! Rapier (`QueryPipeline::cast_shape`) can implement it later without touching movement.

use lg_math::Vec3;

/// Result of a sweep.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SweepHit {
    /// Fraction of the sweep vector travelled before touching, `0..=1`.
    /// 0 means "already touching and moving into the surface".
    pub toi: f32,
    /// Unit surface normal at the contact, pointing out of the obstacle (toward the mover).
    pub normal: Vec3,
}

/// Anything the player can collide with.
///
/// Implementations must be deterministic: the same query must give bit-identical answers
/// on client and server (no randomness, no dependence on insertion order of equal hits).
pub trait CollisionWorld {
    /// Sweep an axis-aligned box (`center`, `half_extents`) along `delta`. Return the
    /// earliest hit with `toi` in `0..=1`, or `None` if the path is free.
    ///
    /// Contract: surfaces the box already *touches or very slightly penetrates* (by up to
    /// [`CONTACT_TOLERANCE`]) count as a hit at `toi = 0` only when moving into them.
    /// Moving along or away from a touching surface is not a hit. A box that starts deeply
    /// inside an obstacle ignores that obstacle (so it can get out).
    fn sweep_aabb(&self, center: Vec3, half_extents: Vec3, delta: Vec3) -> Option<SweepHit>;
}

/// How much penetration still counts as "touching" (meters). Floating-point rounding can
/// leave the mover a hair inside a surface; this keeps such cases treated as contact.
pub const CONTACT_TOLERANCE: f32 = 0.005;

/// An axis-aligned solid box.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Aabb {
    pub min: Vec3,
    pub max: Vec3,
}

impl Aabb {
    #[must_use]
    pub fn new(min: Vec3, max: Vec3) -> Self {
        Self {
            min: min.min(max),
            max: min.max(max),
        }
    }

    #[must_use]
    pub fn from_center_half(center: Vec3, half: Vec3) -> Self {
        Self::new(center - half, center + half)
    }
}

/// An infinite solid half-space: everything with `normal . p < distance` is solid. A flat
/// ground at height `h` is `HalfSpace { normal: Vec3::Y, distance: h }`; tilt the normal to
/// get an endless slope.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HalfSpace {
    /// Unit normal, pointing out of the solid.
    pub normal: Vec3,
    pub distance: f32,
}

impl HalfSpace {
    #[must_use]
    pub fn ground(height: f32) -> Self {
        Self {
            normal: Vec3::Y,
            distance: height,
        }
    }
}

/// Simple collision world: axis-aligned boxes plus infinite half-spaces. Good enough for
/// tests, the headless demo and greybox maps.
#[derive(Debug, Clone, Default)]
pub struct AabbWorld {
    pub boxes: Vec<Aabb>,
    pub half_spaces: Vec<HalfSpace>,
}

impl AabbWorld {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A world with flat ground at height `y`.
    #[must_use]
    pub fn with_ground(y: f32) -> Self {
        Self {
            boxes: Vec::new(),
            half_spaces: vec![HalfSpace::ground(y)],
        }
    }

    pub fn add_box(&mut self, aabb: Aabb) -> &mut Self {
        self.boxes.push(aabb);
        self
    }
}

/// Sweep a box against a box using the Minkowski trick: grow the obstacle by the mover's
/// half extents, then the moving box becomes a moving *point* (its center) and we can
/// ray-cast against the grown box with the "slab" method: the ray is inside the box exactly
/// when it is inside all three axis slabs at once.
fn sweep_box(center: Vec3, half: Vec3, delta: Vec3, obstacle: &Aabb) -> Option<SweepHit> {
    let min = obstacle.min - half;
    let max = obstacle.max + half;
    let len = delta.length();

    let mut t_enter = f32::NEG_INFINITY;
    let mut t_exit = f32::INFINITY;
    let mut normal = Vec3::ZERO;

    for axis in 0..3 {
        let p = center[axis];
        let d = delta[axis];
        let (lo, hi) = (min[axis], max[axis]);
        if d == 0.0 {
            // Moving parallel to this slab: we must already be strictly inside it, else we
            // never touch. Strict `<` means "exactly touching while sliding along" is free.
            if p <= lo || p >= hi {
                return None;
            }
            continue;
        }
        // Times at which the center crosses the two slab planes.
        let (t_lo, t_hi) = ((lo - p) / d, (hi - p) / d);
        let (t_near, t_far) = if t_lo < t_hi {
            (t_lo, t_hi)
        } else {
            (t_hi, t_lo)
        };
        if t_near > t_enter {
            t_enter = t_near;
            // We enter through the face opposite to our motion.
            let mut n = Vec3::ZERO;
            n[axis] = -d.signum();
            normal = n;
        }
        t_exit = t_exit.min(t_far);
    }

    if t_enter >= t_exit || t_exit <= 0.0 || t_enter > 1.0 {
        return None; // misses, entirely behind us, or too far away
    }
    // Already inside: only accept if it's a shallow (rounding-sized) penetration.
    if t_enter < 0.0 && t_enter * len < -CONTACT_TOLERANCE {
        return None;
    }
    Some(SweepHit {
        toi: t_enter.max(0.0),
        normal,
    })
}

/// Sweep a box against a half-space. The box's lowest point along `-normal` is
/// `center - (|n.x| hx + |n.y| hy + |n.z| hz) * normal`; we track its signed distance to
/// the plane over time.
fn sweep_half_space(center: Vec3, half: Vec3, delta: Vec3, hs: &HalfSpace) -> Option<SweepHit> {
    let radius = hs.normal.abs().dot(half);
    let dist = hs.normal.dot(center) - hs.distance - radius;
    let approach = hs.normal.dot(delta);
    if approach >= 0.0 || dist < -CONTACT_TOLERANCE {
        return None; // moving away/parallel, or starting deep inside
    }
    let t = dist / -approach;
    if t > 1.0 {
        return None;
    }
    Some(SweepHit {
        toi: t.max(0.0),
        normal: hs.normal,
    })
}

impl CollisionWorld for AabbWorld {
    fn sweep_aabb(&self, center: Vec3, half_extents: Vec3, delta: Vec3) -> Option<SweepHit> {
        let boxes = self
            .boxes
            .iter()
            .filter_map(|b| sweep_box(center, half_extents, delta, b));
        let planes = self
            .half_spaces
            .iter()
            .filter_map(|h| sweep_half_space(center, half_extents, delta, h));
        // Earliest hit wins; on exact ties the first one in list order wins (`min_by` keeps
        // the first minimum), which keeps results deterministic.
        boxes.chain(planes).min_by(|a, b| a.toi.total_cmp(&b.toi))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HALF: Vec3 = Vec3::new(0.5, 0.5, 0.5);

    #[test]
    fn box_hit_and_miss() {
        let wall = Aabb::new(Vec3::new(2.0, -1.0, -1.0), Vec3::new(3.0, 1.0, 1.0));
        let hit = sweep_box(Vec3::ZERO, HALF, Vec3::new(3.0, 0.0, 0.0), &wall).unwrap();
        assert!((hit.toi - 0.5).abs() < 1e-6); // center reaches x=1.5 after 1.5 of 3.0
        assert_eq!(hit.normal, Vec3::NEG_X);
        // Moving away or too short:
        assert!(sweep_box(Vec3::ZERO, HALF, Vec3::new(-3.0, 0.0, 0.0), &wall).is_none());
        assert!(sweep_box(Vec3::ZERO, HALF, Vec3::new(1.0, 0.0, 0.0), &wall).is_none());
    }

    #[test]
    fn touching_and_sliding_is_free() {
        // Box resting exactly on top of a floor box, moving sideways: no hit.
        let floor = Aabb::new(Vec3::new(-5.0, -1.0, -5.0), Vec3::new(5.0, 0.0, 5.0));
        let c = Vec3::new(0.0, 0.5, 0.0);
        assert!(sweep_box(c, HALF, Vec3::new(1.0, 0.0, 0.0), &floor).is_none());
        // ...but pushing down into it is a hit at t=0.
        let hit = sweep_box(c, HALF, Vec3::new(0.0, -1.0, 0.0), &floor).unwrap();
        assert_eq!(hit.toi, 0.0);
        assert_eq!(hit.normal, Vec3::Y);
    }

    #[test]
    fn ground_plane() {
        let w = AabbWorld::with_ground(0.0);
        let hit = w
            .sweep_aabb(Vec3::new(0.0, 1.5, 0.0), HALF, Vec3::new(0.0, -2.0, 0.0))
            .unwrap();
        assert!((hit.toi - 0.5).abs() < 1e-6);
        assert_eq!(hit.normal, Vec3::Y);
        assert!(
            w.sweep_aabb(Vec3::new(0.0, 0.5, 0.0), HALF, Vec3::new(3.0, 0.0, 0.0))
                .is_none()
        );
    }
}
