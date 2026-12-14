//! Dynamic Diffuse Global Illumination (DDGI, milestone 7d): a grid of light probes,
//! ray traced every frame, that gives every surface its bounce light. Read
//! `docs/learn/20-global-illumination.md` first; this is the map.
//!
//! ```text
//! per frame, before the scene is shaded (renderer.rs):
//!   [reset: clear atlases + probe data]          when the volume changed / level loaded
//!   gi_trace.comp           rays from this frame's batch of probes -> ray buffer
//!                           (hits shaded with direct light + last frame's probes)
//!   gi_update_irradiance    rays -> irradiance atlas (8x8 octahedral texels + border)
//!   gi_update_distance      rays -> distance atlas (16x16: mean, mean^2 + border)
//!   gi_probe_state.comp     backface counts -> relocation offset + active/inactive
//! then scene_shading.glsl   8 probes per pixel (gi_sample.glsl) instead of the flat
//!                           ambient; rough reflections and reflection hits too
//! ```
//!
//! - [`GiSettings`] / [`GiVolumeDesc`] (public): what the app hands to
//!   [`crate::Renderer::set_gi`] every frame (the app maps `lg_engine::GiVolume` and
//!   `RenderSettings` onto them; the grid itself is decided by `lg_engine::ProbeGrid`).
//! - `math`: CPU copies of the shader math, with tests.
//! - `pass` (crate-internal): the GPU resources (atlases, buffers, per-frame parameters)
//!   and the per-frame state (reset detection, rotating batches).

pub mod math;
pub(crate) mod pass;

use lg_math::Vec3;

/// The probe grid and its tuning, in world space. Probe `(x, y, z)` sits at `origin +
/// (x, y, z) * spacing`. Built by the app from `lg_engine::ProbeGrid` + `GiVolume`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GiVolumeDesc {
    /// Position of probe (0, 0, 0) (the volume's min corner).
    pub origin: Vec3,
    /// Meters between probes along x, y, z.
    pub spacing: Vec3,
    /// Probes along x, y, z (each at least 2; at most [`MAX_PROBES`] in all).
    pub counts: [u32; 3],
    /// Rays per probe per frame the volume asks for (the setting may lower it).
    pub rays_per_probe: u32,
    /// Share of last frame's probe value kept per update (0..0.995).
    pub hysteresis: f32,
    /// Lookup offset along the surface normal (meters).
    pub normal_bias: f32,
    /// Lookup offset toward the viewer (meters).
    pub view_bias: f32,
    /// Multiplier of the indirect light on screen.
    pub intensity: f32,
}

impl Default for GiVolumeDesc {
    fn default() -> Self {
        Self {
            origin: Vec3::splat(-10.0),
            spacing: Vec3::splat(2.0),
            counts: [11, 11, 11],
            rays_per_probe: 128,
            hysteresis: 0.97,
            normal_bias: 0.1,
            view_bias: 0.3,
            intensity: 1.0,
        }
    }
}

/// Most probes the renderer's atlases hold (same as `lg_engine::gi::MAX_PROBES`).
pub const MAX_PROBES: u32 = 8192;

impl GiVolumeDesc {
    /// Total probe count.
    #[must_use]
    pub fn probe_count(&self) -> u32 {
        self.counts.iter().product()
    }

    /// Is this a grid the renderer can use (finite numbers, 2..=[`MAX_PROBES`] probes)?
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.origin.is_finite()
            && self.spacing.is_finite()
            && self.spacing.min_element() > 1e-3
            && self.counts.iter().all(|&c| c >= 2)
            && self.counts.iter().map(|&c| u64::from(c)).product::<u64>() <= u64::from(MAX_PROBES)
    }

    /// Whether switching from `self` to `other` invalidates the stored probes (another
    /// lattice): tuning values (biases, hysteresis, intensity, rays) do not.
    #[must_use]
    pub fn same_grid(&self, other: &Self) -> bool {
        self.origin == other.origin && self.spacing == other.spacing && self.counts == other.counts
    }
}

/// What [`crate::Renderer::set_gi`] takes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GiSettings {
    /// GI on (with `volume`), or off: the flat hemisphere ambient, no GI passes at all.
    pub enabled: bool,
    pub volume: GiVolumeDesc,
    /// The quality setting's rays per probe (the smaller of this and the volume's wins).
    pub rays_per_probe: u32,
    /// Debug: draw the probes as small spheres showing their irradiance.
    pub show_probes: bool,
}

impl Default for GiSettings {
    /// Off (an app that never calls `set_gi` renders as before GI existed).
    fn default() -> Self {
        Self {
            enabled: false,
            volume: GiVolumeDesc::default(),
            rays_per_probe: 128,
            show_probes: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_validation() {
        let v = GiVolumeDesc::default();
        assert!(v.is_valid());
        assert_eq!(v.probe_count(), 1331);
        assert!(
            !GiVolumeDesc {
                counts: [1, 5, 5],
                ..v
            }
            .is_valid()
        );
        assert!(
            !GiVolumeDesc {
                counts: [100, 100, 100],
                ..v
            }
            .is_valid()
        );
        assert!(
            !GiVolumeDesc {
                spacing: Vec3::new(1.0, f32::NAN, 1.0),
                ..v
            }
            .is_valid()
        );
        // Tuning does not change the grid; moving does.
        let tuned = GiVolumeDesc {
            hysteresis: 0.5,
            intensity: 3.0,
            ..v
        };
        assert!(v.same_grid(&tuned));
        let moved = GiVolumeDesc {
            origin: Vec3::ZERO,
            ..v
        };
        assert!(!v.same_grid(&moved));
    }
}
