//! Hitboxes: the boxes a shot must touch to hurt a player.
//!
//! Two axis-aligned boxes per player, derived from the movement config so they always fit
//! the collision box (and the stand-in model, which is built to the same size):
//!
//! ```text
//!        +-----+   <- top (stand_height, or crouch_height when crouched)
//!        |head |      head: the top 16%, 0.37 x half_width wide each way (x and z)
//!   +----+-----+----+ <- HEAD_FRACTION * height
//!   |      body     |  body: feet to the neck, the full collision width
//!   +---------------+ <- feet
//! ```
//!
//! Axis-aligned (not rotated with the player's yaw) for simplicity: the head is almost
//! square seen from above, so rotation barely matters, and the body box is the collision
//! box itself. Crouching shrinks both, exactly like the drawn model is squashed.

use lg_math::Vec3;

use crate::movement::{Aabb, MoveConfig};

/// The head starts at this fraction of the player's height (the model's `head_bottom`,
/// see `lg_assets::primitives::player_model_sized`).
pub const HEAD_FRACTION: f32 = 0.84;
/// Head half width as a fraction of the collision half width (the model's head is
/// 0.36-0.38 of it).
const HEAD_HALF_WIDTH: f32 = 0.37;

/// Which box a shot hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HitZone {
    Head,
    Body,
}

/// A player's hitboxes at one moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hitboxes {
    pub head: Aabb,
    pub body: Aabb,
}

impl Hitboxes {
    /// The box around both (for coarse tests and splash distance).
    #[must_use]
    pub fn bounds(&self) -> Aabb {
        Aabb::new(
            self.head.min.min(self.body.min),
            self.head.max.max(self.body.max),
        )
    }

    /// Center of the body box (where splash knockback pushes from).
    #[must_use]
    pub fn center(&self) -> Vec3 {
        (self.body.min + self.body.max) * 0.5
    }

    /// The first hitbox a ray touches within `max_dist`: (distance, zone). The head is
    /// tested first and wins a tie, so a shot grazing the neck line counts as a headshot.
    #[must_use]
    pub fn ray_hit(&self, origin: Vec3, dir: Vec3, max_dist: f32) -> Option<(f32, HitZone)> {
        let head = super::ray_aabb(origin, dir, max_dist, &self.head).map(|t| (t, HitZone::Head));
        let body = super::ray_aabb(origin, dir, max_dist, &self.body).map(|t| (t, HitZone::Body));
        match (head, body) {
            (Some(h), Some(b)) => Some(if b.0 < h.0 { b } else { h }),
            (h, b) => h.or(b),
        }
    }
}

/// Hitboxes of a player standing (or crouching) with feet at `feet`.
#[must_use]
pub fn hitboxes(feet: Vec3, crouched: bool, cfg: &MoveConfig) -> Hitboxes {
    let height = if crouched {
        cfg.crouch_height
    } else {
        cfg.stand_height
    };
    let neck = feet.y + HEAD_FRACTION * height;
    let w = cfg.half_width;
    let hw = HEAD_HALF_WIDTH * w;
    Hitboxes {
        head: Aabb::new(
            Vec3::new(feet.x - hw, neck, feet.z - hw),
            Vec3::new(feet.x + hw, feet.y + height, feet.z + hw),
        ),
        body: Aabb::new(
            Vec3::new(feet.x - w, feet.y, feet.z - w),
            Vec3::new(feet.x + w, neck, feet.z + w),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_on_top_and_crouch_aware() {
        let cfg = MoveConfig::default();
        let stand = hitboxes(Vec3::ZERO, false, &cfg);
        assert!((stand.head.max.y - cfg.stand_height).abs() < 1e-6);
        assert!(stand.head.min.y == stand.body.max.y);
        let crouch = hitboxes(Vec3::ZERO, true, &cfg);
        assert!((crouch.head.max.y - cfg.crouch_height).abs() < 1e-6);

        // A shot at standing head height misses a crouched player entirely.
        let eye = Vec3::new(0.0, 1.7, 10.0);
        assert_eq!(
            stand.ray_hit(eye, Vec3::NEG_Z, 100.0).map(|h| h.1),
            Some(HitZone::Head)
        );
        assert_eq!(crouch.ray_hit(eye, Vec3::NEG_Z, 100.0), None);
        // Chest height hits the body.
        let chest = Vec3::new(0.0, 1.0, 10.0);
        let (d, zone) = stand.ray_hit(chest, Vec3::NEG_Z, 100.0).unwrap();
        assert_eq!(zone, HitZone::Body);
        assert!((d - (10.0 - cfg.half_width)).abs() < 1e-5);
    }
}
