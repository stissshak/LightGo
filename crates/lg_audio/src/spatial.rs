//! Spatialization math: how loud and how far left/right a sound at a world position is
//! for a listener (the camera). Pure functions, no audio device, so they are unit tested.
//!
//! Two cues carry almost all of "where is that sound" in a game:
//!
//! - **Distance attenuation**: sound energy spreads over a sphere whose area grows with
//!   r^2, so the *amplitude* falls like 1/r (-6 dB every time the distance doubles). We use
//!   the "inverse distance, clamped" model that OpenAL and most engines use: full volume
//!   inside `min_distance` (otherwise a sound at your feet would be infinitely loud), 1/r
//!   beyond it, and a linear fade to exact silence at `max_distance` so far sounds stop
//!   costing a voice.
//! - **Panning**: which ear hears it more. We project the direction to the source onto
//!   the listener's right vector: +1 fully right, -1 fully left, 0 straight ahead *or
//!   behind* (stereo speakers cannot tell front from back; HRTF filtering could, later).
//!   The pan is then applied by kira with a *constant-power* law (left = sqrt(1-m),
//!   right = sqrt(m)), so a sound moving across does not dip in loudness in the middle.
//!
//! Not done (yet): doppler (pitch rises as a source approaches: needs the source's
//! velocity; kira's `playback_rate` could apply it), occlusion (walls muffling: a ray
//! cast + low-pass filter), reverb.

use lg_math::{Transform, Vec3};

/// Distances (meters) of the attenuation curve, see [`attenuation`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rolloff {
    /// Full volume up to here.
    pub min_distance: f32,
    /// Silent from here on.
    pub max_distance: f32,
}

impl Default for Rolloff {
    /// 2 m (about the player's own size) to 120 m (across our largest test level).
    fn default() -> Self {
        Self {
            min_distance: 2.0,
            max_distance: 120.0,
        }
    }
}

/// Gain (linear amplitude factor, 0..=1) of a sound `distance` meters away.
///
/// `min/d` past `min_distance` (1/r law), times a fade that goes linearly from 1 at
/// 75% of `max_distance` to 0 at `max_distance` (so the cut-off is not audible).
#[must_use]
pub fn attenuation(distance: f32, rolloff: Rolloff) -> f32 {
    let min = rolloff.min_distance.max(1e-3);
    let max = rolloff.max_distance.max(min);
    if !distance.is_finite() || distance >= max {
        return 0.0;
    }
    let inverse = min / distance.max(min);
    let fade_start = max * 0.75;
    let fade = if distance <= fade_start {
        1.0
    } else {
        (max - distance) / (max - fade_start)
    };
    (inverse * fade).clamp(0.0, 1.0)
}

/// Where the sound is heard from: the camera's position and facing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Listener {
    pub position: Vec3,
    /// Unit vector pointing to the listener's right ear.
    pub right: Vec3,
}

impl Default for Listener {
    /// At the origin looking down -Z (our camera convention), so +X is right.
    fn default() -> Self {
        Self {
            position: Vec3::ZERO,
            right: Vec3::X,
        }
    }
}

impl Listener {
    /// From a camera transform (cameras look down their local -Z, +X is right).
    #[must_use]
    pub fn from_transform(t: &Transform) -> Self {
        Self {
            position: t.translation,
            right: (t.rotation * Vec3::X).normalize_or(Vec3::X),
        }
    }

    /// Pan of a sound at `source`: -1 left .. +1 right (see the module docs). A source
    /// at the listener's own position is centered.
    #[must_use]
    pub fn pan(&self, source: Vec3) -> f32 {
        let to = source - self.position;
        let len = to.length();
        if len < 1e-4 || !len.is_finite() {
            return 0.0;
        }
        // Full pan only when exactly to the side; and never more than 80%: a fully
        // one-eared sound is unpleasant and unnatural (both ears hear everything a bit).
        (to.dot(self.right) / len).clamp(-1.0, 1.0) * 0.8
    }

    /// Gain and pan of a sound at `source`.
    #[must_use]
    pub fn spatialize(&self, source: Vec3, rolloff: Rolloff) -> (f32, f32) {
        let gain = attenuation(source.distance(self.position), rolloff);
        (gain, self.pan(source))
    }
}

/// Linear amplitude to decibels (what kira's volume takes): 1 -> 0 dB, 0.5 -> -6 dB.
/// Zero (or less) is -60 dB, which kira treats as silence.
#[must_use]
pub fn amplitude_to_db(gain: f32) -> f32 {
    if gain <= 0.001 || !gain.is_finite() {
        -60.0
    } else {
        (20.0 * gain.log10()).max(-60.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_math::Quat;

    #[test]
    fn attenuation_is_inverse_distance_clamped_and_fades_out() {
        let r = Rolloff {
            min_distance: 2.0,
            max_distance: 100.0,
        };
        assert_eq!(attenuation(0.0, r), 1.0, "inside min: full volume");
        assert_eq!(attenuation(2.0, r), 1.0);
        assert!(
            (attenuation(4.0, r) - 0.5).abs() < 1e-6,
            "double distance: half"
        );
        assert!((attenuation(8.0, r) - 0.25).abs() < 1e-6);
        assert_eq!(attenuation(100.0, r), 0.0, "max distance: silent");
        assert_eq!(attenuation(500.0, r), 0.0);
        assert_eq!(attenuation(f32::NAN, r), 0.0);
        // Monotonic: farther is never louder.
        let mut last = 1.0;
        for i in 0..200 {
            let g = attenuation(i as f32 * 0.5, r);
            assert!(g <= last + 1e-6, "{i}");
            last = g;
        }
    }

    #[test]
    fn panning_follows_the_listeners_right_ear() {
        let l = Listener::default();
        assert!(l.pan(Vec3::new(10.0, 0.0, 0.0)) > 0.79, "right");
        assert!(l.pan(Vec3::new(-10.0, 0.0, 0.0)) < -0.79, "left");
        assert!(l.pan(Vec3::new(0.0, 0.0, -10.0)).abs() < 1e-6, "ahead");
        assert!(l.pan(Vec3::new(0.0, 0.0, 10.0)).abs() < 1e-6, "behind");
        assert_eq!(l.pan(Vec3::ZERO), 0.0, "at the listener");

        // Turn the listener 90 degrees left (yaw +90): the old "left" (-X) is now ahead,
        // and the old "ahead" (-Z) is now on the right.
        let turned = Listener::from_transform(&Transform {
            translation: Vec3::ZERO,
            rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
            scale: Vec3::ONE,
        });
        assert!(turned.pan(Vec3::new(0.0, 0.0, -10.0)) > 0.79);
        assert!(turned.pan(Vec3::new(-10.0, 0.0, 0.0)).abs() < 1e-5);
    }

    #[test]
    fn decibels() {
        assert_eq!(amplitude_to_db(1.0), 0.0);
        assert!((amplitude_to_db(0.5) + 6.0206).abs() < 1e-3);
        assert_eq!(amplitude_to_db(0.0), -60.0);
        assert_eq!(amplitude_to_db(-1.0), -60.0);
    }
}
