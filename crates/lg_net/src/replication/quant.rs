//! Quantization of *other* players' state for snapshots.
//!
//! A remote player is only drawn (and later hit-tested through lag compensation, which uses
//! the server's own full-precision history, not these numbers). So we can round its
//! position to a grid and its angles to 16 bits: nobody can see 4 mm or 0.005 degrees.
//! Rounding to integers also makes delta compression exact and cheap: "unchanged" means
//! "same integer", and a change is a small integer difference that fits in 1-2 bytes.
//!
//! The *local* player's own state is never quantized: see [`super::messages`].
//!
//! | value    | unit                       | type | range                         |
//! |----------|----------------------------|------|-------------------------------|
//! | position | 1/256 m (~3.9 mm)          | i32  | clamped to +-[`MAX_COORD`] m  |
//! | yaw      | 2*pi/65536 rad (~0.0055 deg) | u16  | full circle, wraps            |
//! | pitch    | (pi/2)/32767 rad (~0.0027 deg) | i16  | -pi/2..pi/2                 |
//!
//! 1/256 m is 4x finer than the brief's 1/64 m minimum and costs nothing extra on the wire
//! for deltas (a player running at 7 m/s moves ~28 units per 64 Hz tick: still 1 byte as a
//! zigzag varint). Positions are sent as varints too, so a level within +-250 m of the
//! origin needs at most 3 bytes per axis.

use std::f32::consts::{FRAC_PI_2, PI, TAU};

use lg_math::Vec3;

/// Position grid: units per meter.
pub const POS_UNITS_PER_M: f32 = 256.0;
/// Positions are clamped to +-this many meters per axis. 32 km is far beyond any level;
/// `32768 * 256 = 2^23` fits easily in i32 (and in f32 exactly, so the multiply is exact).
pub const MAX_COORD: f32 = 32_768.0;

/// Quantized position (grid units).
#[must_use]
pub fn quantize_pos(p: Vec3) -> [i32; 3] {
    let q = |v: f32| {
        // `as` saturates and maps NaN to 0: never UB, never panics.
        (v.clamp(-MAX_COORD, MAX_COORD) * POS_UNITS_PER_M).round() as i32
    };
    [q(p.x), q(p.y), q(p.z)]
}

#[must_use]
pub fn dequantize_pos(q: [i32; 3]) -> Vec3 {
    Vec3::new(q[0] as f32, q[1] as f32, q[2] as f32) / POS_UNITS_PER_M
}

/// Velocity grid (projectiles): units per m/s. 1/64 m/s steps, so an i16 covers
/// +-512 m/s: far beyond any rocket.
pub const VEL_UNITS_PER_MPS: f32 = 64.0;

/// Quantized velocity (grid units), saturating.
#[must_use]
pub fn quantize_vel(v: Vec3) -> [i16; 3] {
    let q = |x: f32| (x * VEL_UNITS_PER_MPS).round() as i16; // `as` saturates, NaN -> 0
    [q(v.x), q(v.y), q(v.z)]
}

#[must_use]
pub fn dequantize_vel(q: [i16; 3]) -> Vec3 {
    Vec3::new(f32::from(q[0]), f32::from(q[1]), f32::from(q[2])) / VEL_UNITS_PER_MPS
}

/// Yaw in `[-pi, pi)` -> 0..65535 (wrapping: 65536 is the same as 0).
#[must_use]
pub fn quantize_yaw(yaw: f32) -> u16 {
    let turns = (yaw + PI) / TAU; // 0..1 for in-range input
    let units = (turns * 65_536.0).round() as i64; // i64: no overflow for any f32
    units.rem_euclid(65_536) as u16
}

#[must_use]
pub fn dequantize_yaw(q: u16) -> f32 {
    f32::from(q) / 65_536.0 * TAU - PI
}

#[must_use]
pub fn quantize_pitch(pitch: f32) -> i16 {
    (pitch.clamp(-FRAC_PI_2, FRAC_PI_2) / FRAC_PI_2 * 32_767.0).round() as i16
}

#[must_use]
pub fn dequantize_pitch(q: i16) -> f32 {
    // i16::MIN (-32768) is never produced; clamp so it can't exceed -pi/2 either.
    (f32::from(q) / 32_767.0 * FRAC_PI_2).max(-FRAC_PI_2)
}

/// `a - b` wrapped to `[-pi, pi)`: the short way around the circle.
#[must_use]
pub fn angle_diff(a: f32, b: f32) -> f32 {
    (a - b + PI).rem_euclid(TAU) - PI
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_error_is_half_a_unit() {
        for i in -500..500 {
            let p = Vec3::new(i as f32 * 0.137, 1.0 + i as f32 * 0.01, -(i as f32) * 0.29);
            let back = dequantize_pos(quantize_pos(p));
            assert!((back - p).abs().max_element() <= 0.5 / POS_UNITS_PER_M + 1e-4);
        }
    }

    #[test]
    fn position_clamps_and_handles_nan() {
        let q = quantize_pos(Vec3::new(1e9, -1e9, f32::NAN));
        assert_eq!(q[0], (MAX_COORD * POS_UNITS_PER_M) as i32);
        assert_eq!(q[1], -(MAX_COORD * POS_UNITS_PER_M) as i32);
        assert_eq!(q[2], 0);
    }

    #[test]
    fn angles_round_trip() {
        for i in -100..100 {
            let a = i as f32 * 0.0314;
            assert!(angle_diff(dequantize_yaw(quantize_yaw(a)), a).abs() < 1e-4);
            let p = (i as f32 * 0.0157).clamp(-FRAC_PI_2, FRAC_PI_2);
            assert!((dequantize_pitch(quantize_pitch(p)) - p).abs() < 1e-4);
        }
        // Wrap-around: just below +pi and exactly -pi are neighbors.
        assert_eq!(quantize_yaw(PI), quantize_yaw(-PI));
    }

    #[test]
    fn angle_diff_takes_short_way() {
        assert!((angle_diff(3.1, -3.1) - (6.2 - TAU)).abs() < 1e-5);
        assert!((angle_diff(-3.1, 3.1) - (TAU - 6.2)).abs() < 1e-5);
        assert!((angle_diff(0.5, 0.2) - 0.3).abs() < 1e-6);
    }
}
