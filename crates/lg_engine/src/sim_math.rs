//! Deterministic float helpers for simulation code.
//!
//! # Why this module exists
//!
//! Client-side prediction only works if the client and the server compute *bit-identical*
//! results for the same input (see [`movement`](crate::movement)). The server runs Linux,
//! clients run Linux or Windows. So every float operation in the simulation must give the
//! same bits on every platform:
//!
//! - **Basic IEEE-754 ops are safe**: `+ - * /` and `sqrt` are *correctly rounded* by the
//!   standard (the result is the exact answer rounded to the nearest `f32`), so every
//!   conforming CPU gives the same bits. So are operations whose exact result is always
//!   representable: `abs`, `min`, `max`, `clamp`, `floor`, `ceil`, `round`, `trunc`,
//!   `%`/`rem_euclid`, comparisons, `to_bits`. glam's `length`, `normalize`, `dot`, `cross`
//!   and `lerp` are built only from those, so they are fine too.
//! - **Transcendental functions are NOT safe from `std`**: `f32::sin`, `cos`, `tan`,
//!   `atan2`, `powf`, `exp`, `ln`, ... call the *platform's* C math library (glibc on Linux,
//!   the MSVC CRT on Windows). IEEE does not require them to be correctly rounded, and
//!   different libraries return different last bits. One differing bit in `sin(yaw)` and the
//!   prediction slowly drifts away from the server. So simulation code uses the [`libm`]
//!   crate instead (a pure-Rust port of musl's libm): same Rust code, same bits everywhere.
//! - **No fused multiply-add**: `a.mul_add(b, c)` computes `a * b + c` with *one* rounding
//!   instead of two. It's a different answer, and without hardware FMA it falls back to a
//!   slow software routine. Rust never fuses `a * b + c` on its own (no `-ffast-math`), so we
//!   just never call `mul_add`.
//! - **glam helpers that hide trig**: `Quat::from_rotation_y`, `Quat::slerp`,
//!   `Vec2::from_angle`, `Vec3::angle_between`, ... call `std`'s `sin`/`cos`/`acos`
//!   internally. Use the helpers below instead.
//!
//! The guard: `crates/lg_engine/clippy.toml` lists the forbidden functions under
//! `disallowed-methods`, so `cargo clippy -- -D warnings` fails if one sneaks back into
//! this crate. This module is the single place allowed to call trig, and it only calls
//! `libm`.

use lg_math::{Quat, Vec2};

/// `(sin(a), cos(a))`, bit-identical on every platform.
#[must_use]
#[inline]
pub fn sin_cos(a: f32) -> (f32, f32) {
    (libm::sinf(a), libm::cosf(a))
}

/// `sin(a)`, deterministic.
#[must_use]
#[inline]
pub fn sin(a: f32) -> f32 {
    libm::sinf(a)
}

/// `cos(a)`, deterministic.
#[must_use]
#[inline]
pub fn cos(a: f32) -> f32 {
    libm::cosf(a)
}

/// `atan2(y, x)`, deterministic.
#[must_use]
#[inline]
pub fn atan2(y: f32, x: f32) -> f32 {
    libm::atan2f(y, x)
}

/// `sqrt(x)`. `f32::sqrt` is already correctly rounded (IEEE-754 requires it), so this is
/// only here so simulation code can use one consistent set of helpers.
#[must_use]
#[inline]
pub fn sqrt(x: f32) -> f32 {
    x.sqrt()
}

/// Rotation about +Y by `angle` radians (like `Quat::from_rotation_y`, but deterministic).
/// A quaternion for angle `a` about unit axis `u` is `(u * sin(a/2), cos(a/2))`.
#[must_use]
#[inline]
pub fn quat_from_rotation_y(angle: f32) -> Quat {
    let (s, c) = sin_cos(angle * 0.5);
    Quat::from_xyzw(0.0, s, 0.0, c)
}

/// Rotation about +X by `angle` radians (like `Quat::from_rotation_x`, but deterministic).
#[must_use]
#[inline]
pub fn quat_from_rotation_x(angle: f32) -> Quat {
    let (s, c) = sin_cos(angle * 0.5);
    Quat::from_xyzw(s, 0.0, 0.0, c)
}

/// Unit vector `(cos(a), sin(a))` (like `Vec2::from_angle`, but deterministic).
#[must_use]
#[inline]
pub fn vec2_from_angle(angle: f32) -> Vec2 {
    let (s, c) = sin_cos(angle);
    Vec2::new(c, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_std_closely() {
        // Not bit-equality (that's the point: std may differ), just "same function".
        for i in -100..100 {
            let a = i as f32 * 0.073;
            let (s, c) = sin_cos(a);
            #[allow(clippy::disallowed_methods)] // comparing against std on purpose
            let (rs, rc) = a.sin_cos();
            assert!((s - rs).abs() < 1e-6 && (c - rc).abs() < 1e-6);
            #[allow(clippy::disallowed_methods)]
            let q = Quat::from_rotation_y(a);
            assert!(quat_from_rotation_y(a).abs_diff_eq(q, 1e-6));
            #[allow(clippy::disallowed_methods)]
            let q = Quat::from_rotation_x(a);
            assert!(quat_from_rotation_x(a).abs_diff_eq(q, 1e-6));
            #[allow(clippy::disallowed_methods)]
            let v = Vec2::from_angle(a);
            assert!(vec2_from_angle(a).abs_diff_eq(v, 1e-6));
            #[allow(clippy::disallowed_methods)]
            let at = c.atan2(s);
            assert!((atan2(c, s) - at).abs() < 1e-6);
        }
    }

    #[test]
    fn known_bits() {
        // libm is pure Rust, so these bits are the same on every platform. If this ever
        // fails, the libm version changed its results: the golden movement test will too.
        assert_eq!(sin(1.0).to_bits(), 0x3f57_6aa4);
        assert_eq!(cos(1.0).to_bits(), 0x3f0a_5140);
    }
}
