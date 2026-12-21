//! Automatic exposure ("eye adaptation"): the GPU meters every frame's HDR image and
//! adapts the exposure toward it. Read `docs/learn/30-exposure-and-sky-light.md`.
//!
//! ```text
//! denoise_composite.comp   tone maps with last frame's exposure_value (Auto) and adds
//!                          every pixel's luminance to a 64-bin log2 histogram
//!                          (center-weighted or flat; per-workgroup shared histogram)
//! exposure_adapt.comp      percentile mean -> metered EV -> clamp -> exponential
//!                          adaptation -> exposure_value; clears the histogram
//! (copy, 16 bytes)         the state into a per-frame-slot readback buffer: the CPU
//!                          reads it two frames later for the overlay (never waits)
//! ```
//!
//! The state lives in one small GPU buffer bound in the G-buffer set (binding 14,
//! `gbuffer.glsl`). The CPU only says *how* to adapt ([`AutoExposure`], via
//! [`crate::Renderer::set_auto_exposure`]); it never computes the exposure itself.
//!
//! - `math`: CPU copies of the shader math, with tests.
//! - `pass` (crate-internal): buffer, pipeline, readbacks.

pub mod math;
pub(crate) mod pass;

pub use math::Metering;

/// How the renderer adapts the exposure in Auto mode. `None` in
/// [`crate::Renderer::set_auto_exposure`] = Manual (`Environment::exposure` as is).
/// Same meaning as `lg_engine::ExposureParams` (the apps copy it field by field).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoExposure {
    /// Exposure compensation in EV (+1 = twice as bright).
    pub compensation: f32,
    /// The metered EV is clamped to `min_ev..=max_ev` (equal = locked).
    pub min_ev: f32,
    pub max_ev: f32,
    /// Adaptation speed (1/s) toward a brighter scene.
    pub speed_up: f32,
    /// Adaptation speed (1/s) toward a darker scene.
    pub speed_down: f32,
    /// Which pixels count.
    pub metering: Metering,
    /// The histogram window, percent of the weighted pixels (darkest first).
    pub low_percent: f32,
    pub high_percent: f32,
}

impl Default for AutoExposure {
    fn default() -> Self {
        Self {
            compensation: 0.0,
            min_ev: -2.0,
            max_ev: 1.0,
            speed_up: 3.0,
            speed_down: 1.0,
            metering: Metering::CenterWeighted,
            low_percent: 50.0,
            high_percent: 90.0,
        }
    }
}

/// What the GPU's auto exposure did, a couple of frames ago (for overlays and logs).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ExposureReadout {
    /// The multiplier the composite applied.
    pub exposure: f32,
    /// The adapted EV.
    pub ev: f32,
    /// Where the EV is heading: the meter's reading clamped to the range.
    pub target_ev: f32,
    /// The meter's reading before the clamp.
    pub metered_ev: f32,
    /// The EV is frozen (reference mode).
    pub frozen: bool,
}

/// The exposure in words for the perf overlay (at most ~45 characters): `exposure manual
/// x0.60`, `exposure auto EV -1.20 -> -2.00 (x2.40)`, `exposure auto EV -1.20 frozen
/// (x2.40)`. `readout`: the auto state (`None` = manual, or no readback yet).
#[must_use]
pub fn describe(auto: bool, manual_exposure: f32, readout: Option<&ExposureReadout>) -> String {
    match (auto, readout) {
        (false, _) => format!("exposure manual x{manual_exposure:.2}"),
        (true, None) => "exposure auto (metering...)".to_owned(),
        (true, Some(r)) if r.frozen => {
            format!("exposure auto EV {:.2} frozen (x{:.2})", r.ev, r.exposure)
        }
        (true, Some(r)) => format!(
            "exposure auto EV {:.2} -> {:.2} (x{:.2})",
            r.ev, r.target_ev, r.exposure
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_fit_the_overlay() {
        let r = ExposureReadout {
            exposure: 2.4,
            ev: -1.2,
            target_ev: -2.0,
            metered_ev: -3.1,
            frozen: false,
        };
        assert_eq!(describe(false, 0.6, None), "exposure manual x0.60");
        assert_eq!(
            describe(true, 0.6, Some(&r)),
            "exposure auto EV -1.20 -> -2.00 (x2.40)"
        );
        let frozen = ExposureReadout { frozen: true, ..r };
        assert_eq!(
            describe(true, 0.6, Some(&frozen)),
            "exposure auto EV -1.20 frozen (x2.40)"
        );
        for s in [describe(true, 0.6, None), describe(true, 0.6, Some(&r))] {
            assert!(s.len() <= 45, "{s}");
        }
    }
}
