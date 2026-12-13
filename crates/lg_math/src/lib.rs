//! Math types for LightGo. Re-exports [`glam`] so every crate uses the same version.
//!
//! Conventions: meters, right-handed, +Y up; cameras and players look down their local -Z.
//!
//! ```
//! use lg_math::{Transform, Vec3};
//!
//! let t = Transform {
//!     translation: Vec3::new(0.0, 1.5, -4.0),
//!     scale: Vec3::new(2.0, 3.0, 0.5),
//!     ..Transform::IDENTITY
//! };
//! // The unit cube's corner (0.5, 0.5, 0.5) after scale, then translation.
//! let corner = t.to_matrix().transform_point3(Vec3::splat(0.5));
//! assert_eq!(corner, Vec3::new(1.0, 3.0, -3.75));
//! ```

pub use glam::*;

/// Position, rotation and scale of an object in 3D space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transform {
    pub translation: Vec3,
    pub rotation: Quat,
    pub scale: Vec3,
}

impl Default for Transform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Transform {
    pub const IDENTITY: Self = Self {
        translation: Vec3::ZERO,
        rotation: Quat::IDENTITY,
        scale: Vec3::ONE,
    };

    #[must_use]
    pub fn from_translation(translation: Vec3) -> Self {
        Self {
            translation,
            ..Self::IDENTITY
        }
    }

    /// The 4x4 matrix that transforms local space into world space.
    #[must_use]
    pub fn to_matrix(&self) -> Mat4 {
        Mat4::from_scale_rotation_translation(self.scale, self.rotation, self.translation)
    }

    /// Blend between two transforms. Used to render between two simulation ticks.
    #[must_use]
    pub fn lerp(&self, other: &Self, t: f32) -> Self {
        Self {
            translation: self.translation.lerp(other.translation, t),
            rotation: self.rotation.slerp(other.rotation, t),
            scale: self.scale.lerp(other.scale, t),
        }
    }
}
