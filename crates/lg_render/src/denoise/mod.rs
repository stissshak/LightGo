//! Real-time denoising of the ray traced lighting (milestone 7a): an SVGF-style filter
//! (Schied et al. 2017, "Spatiotemporal Variance-Guided Filtering") in four compute
//! passes. Read `docs/learn/14-denoising.md` first; this is the map.
//!
//! ```text
//! rt_scene.comp       G-buffer (depth+normal, object id, motion, albedo+roughness)
//!                     + lighting split: diffuse (demodulated), specular, base (rest)
//! denoise_temporal    reproject last frame's history (validated by depth/normal/id),
//!                     blend; luminance moments; specular history (clamped)
//! denoise_variance    variance from the moments (7x7 spatial estimate if history < 4)
//! denoise_atrous x N  edge-avoiding a-trous wavelet, step 1, 2, 4, 8, 16;
//!                     iteration 0's output is next frame's diffuse history
//! denoise_composite   diffuse * albedo + specular + base, tonemap, debug views
//! ```
//!
//! - [`DenoiseSettings`] (public): on/off, iterations, temporal alpha, debug view. Apps
//!   map their own settings resource onto it (`lg_engine::RenderSettings`).
//! - `math`: CPU copies of the per-pixel formulas, with tests.
//! - `history`: when to reset the history, previous camera, previous instance transforms.
//! - `pass`: the Vulkan side (images, pipelines, descriptor set, dispatches).

pub mod history;
pub mod math;
pub(crate) mod pass;

/// What the denoiser does, set with [`crate::Renderer::set_denoise_settings`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DenoiseSettings {
    /// Filter the ray traced lighting. Off: the raw (noisy) lighting is shown, as before
    /// milestone 7 (and the denoiser costs nothing).
    pub enabled: bool,
    /// Spatial (à-trous) iterations, 0..=5. Each one doubles the blur radius; 0 =
    /// temporal accumulation only.
    pub atrous_iterations: u32,
    /// Weight of the newest frame in the temporal average (0.02..=1). Small: smoother
    /// but slower to react (lighting changes lag, moving shadows smear); 1: no history.
    pub temporal_alpha: f32,
    /// What to show instead of (or on the way to) the final image.
    pub debug_view: DebugView,
    /// A-SVGF temporal gradients: detect where the *lighting* changed (a shadow moving
    /// over a static wall) and drop the history there, so moving shadows do not lag.
    /// Costs a re-shade of 1 pixel in 9 plus three tiny filter passes.
    pub temporal_gradients: bool,
    /// Reflection ray reuse (docs/learn/19, "Noise while moving"): how many neighbors'
    /// reflection rays each pixel borrows, weighted by its own BRDF (ratio estimator).
    /// 0 = off (one ray per pixel). Only does work where reflection rays are traced.
    pub reflection_reuse: u32,
}

/// Default [`DenoiseSettings::reflection_reuse`].
pub const DEFAULT_REFLECTION_REUSE: u32 = 8;
/// Largest [`DenoiseSettings::reflection_reuse`].
pub const MAX_REFLECTION_REUSE: u32 = 16;

/// Default [`DenoiseSettings::atrous_iterations`].
pub const DEFAULT_ATROUS_ITERATIONS: u32 = 5;
/// Largest [`DenoiseSettings::atrous_iterations`].
pub const MAX_ATROUS_ITERATIONS: u32 = 5;
/// Default [`DenoiseSettings::temporal_alpha`] (SVGF uses 0.2; 0.1 is smoother for the
/// 1-sample soft shadows we feed it, at the cost of a little more lag).
pub const DEFAULT_TEMPORAL_ALPHA: f32 = 0.1;
/// Weight of the newest frame in the luminance moments (variance estimate). Larger than
/// the color's so the variance reacts quickly.
pub const MOMENTS_ALPHA: f32 = 0.2;
/// History length cap in frames (the "history length" debug view's full green).
pub const MAX_HISTORY: f32 = 32.0;

impl Default for DenoiseSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            atrous_iterations: DEFAULT_ATROUS_ITERATIONS,
            temporal_alpha: DEFAULT_TEMPORAL_ALPHA,
            debug_view: DebugView::Final,
            temporal_gradients: true,
            reflection_reuse: DEFAULT_REFLECTION_REUSE,
        }
    }
}

impl DenoiseSettings {
    /// The settings with every number clamped into its valid range.
    #[must_use]
    pub fn sanitized(self) -> Self {
        Self {
            atrous_iterations: self.atrous_iterations.min(MAX_ATROUS_ITERATIONS),
            reflection_reuse: self.reflection_reuse.min(MAX_REFLECTION_REUSE),
            temporal_alpha: if self.temporal_alpha.is_finite() {
                self.temporal_alpha.clamp(0.02, 1.0)
            } else {
                DEFAULT_TEMPORAL_ALPHA
            },
            ..self
        }
    }
}

/// What the final image shows (`denoise_composite.comp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DebugView {
    /// The normal, denoised (if enabled) image.
    #[default]
    Final,
    /// The raw lighting, as if the denoiser were off (compare!).
    Noisy,
    /// Lighting only (diffuse + specular, no textures, no ambient): what is filtered.
    Lighting,
    /// Screen-space motion vectors: grey = still, red/green = right/down.
    MotionVectors,
    /// History length: red = fresh (just disoccluded), green = long history.
    HistoryLength,
    /// Relative standard deviation of the remaining noise: bright = noisy.
    Variance,
    /// World-space shading normals.
    Normals,
    /// Linear view depth: near = white.
    Depth,
    /// A-SVGF temporal gradient: black = lighting unchanged, red/yellow = changed.
    Gradient,
    /// The specular signal alone (temporally accumulated when denoising): direct
    /// highlights plus the ray traced reflections (docs/learn/19).
    Reflections,
    /// The diffuse global illumination alone (docs/learn/20): the probes' irradiance as
    /// a white surface would show it. Not a composite view: the shading pass writes it
    /// (`gi_params2.x`), the composite shows it as `Final` (index 10 falls through).
    GiIrradiance,
    /// How many frames the specular (reflection) history averages: red = 1 (fresh, or
    /// cut short because the reflection slides over its surface), green = the full
    /// history. Grey where no reflection ray is traced (docs/learn/19).
    ReflectionHistory,
}

impl DebugView {
    /// Every view, in menu order.
    pub const ALL: [Self; 12] = [
        Self::Final,
        Self::Noisy,
        Self::Lighting,
        Self::MotionVectors,
        Self::HistoryLength,
        Self::Variance,
        Self::Normals,
        Self::Depth,
        Self::Gradient,
        Self::Reflections,
        Self::GiIrradiance,
        Self::ReflectionHistory,
    ];

    /// The number the composite shader switches on (`VIEW_*` there).
    #[must_use]
    pub fn index(self) -> u32 {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0) as u32
    }

    /// Short snake_case name (`LIGHTGO_DEBUG_VIEW` values).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Final => "final",
            Self::Noisy => "noisy",
            Self::Lighting => "lighting",
            Self::MotionVectors => "motion",
            Self::HistoryLength => "history",
            Self::Variance => "variance",
            Self::Normals => "normals",
            Self::Depth => "depth",
            Self::Gradient => "gradient",
            Self::Reflections => "reflections",
            Self::GiIrradiance => "gi",
            Self::ReflectionHistory => "reflection_history",
        }
    }

    /// Inverse of [`DebugView::name`] (case-insensitive).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.name().eq_ignore_ascii_case(name.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_view_names_and_indices() {
        for (i, v) in DebugView::ALL.into_iter().enumerate() {
            assert_eq!(v.index(), i as u32);
            assert_eq!(DebugView::from_name(v.name()), Some(v));
        }
        assert_eq!(
            DebugView::from_name(" Motion "),
            Some(DebugView::MotionVectors)
        );
        assert_eq!(DebugView::from_name("nope"), None);
        // The composite shader's constants.
        assert_eq!(DebugView::Final.index(), 0);
        assert_eq!(DebugView::Depth.index(), 7);
        assert_eq!(DebugView::Gradient.index(), 8);
        assert_eq!(DebugView::Reflections.index(), 9); // VIEW_REFLECTIONS
        // Written by the shading pass; the composite's `default:` (= Final) shows it.
        assert_eq!(DebugView::GiIrradiance.index(), 10);
        assert_eq!(DebugView::ReflectionHistory.index(), 11); // VIEW_REFLECTION_HISTORY
    }

    #[test]
    fn settings_are_sanitized() {
        let s = DenoiseSettings {
            atrous_iterations: 99,
            temporal_alpha: 0.0,
            ..DenoiseSettings::default()
        }
        .sanitized();
        assert_eq!(s.atrous_iterations, MAX_ATROUS_ITERATIONS);
        assert_eq!(s.temporal_alpha, 0.02);
        let r = DenoiseSettings {
            reflection_reuse: 99,
            ..DenoiseSettings::default()
        }
        .sanitized();
        assert_eq!(r.reflection_reuse, MAX_REFLECTION_REUSE);
        let nan = DenoiseSettings {
            temporal_alpha: f32::NAN,
            ..DenoiseSettings::default()
        };
        assert_eq!(nan.sanitized().temporal_alpha, DEFAULT_TEMPORAL_ALPHA);
        assert_eq!(
            DenoiseSettings::default().sanitized(),
            DenoiseSettings::default()
        );
    }
}
