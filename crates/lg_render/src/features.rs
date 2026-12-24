//! What the renderer can draw on this GPU, and what the settings become when they ask for
//! more (docs/learn/32-without-ray-tracing.md).
//!
//! Without hardware ray tracing some settings cannot be honored. We do not refuse them (a
//! settings file from another machine, or a preset, may well contain them): the renderer
//! uses the nearest thing it can draw. The limit is applied to the renderer's *own copy*,
//! inside `Renderer::set_*`. The app's settings (`lg_engine::RenderSettings`, the player's
//! settings file) are never touched, so the same file gives the full picture again on a GPU
//! with ray tracing.

use crate::denoise::DenoiseSettings;
use crate::gi::GiSettings;
use crate::post::{PostSettings, PrimaryVisibility};
use crate::reference::ReferenceSettings;

/// What the device allows. Fixed for the life of a renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Features {
    pub ray_tracing: bool,
}

impl Features {
    /// Primary visibility from the rasterizer, and no traced reflections.
    pub fn limit_post(self, s: PostSettings) -> PostSettings {
        if self.ray_tracing {
            return s;
        }
        PostSettings {
            primary: PrimaryVisibility::Raster,
            reflections: false,
            ..s
        }
    }

    /// The denoiser is off: it removes the noise of *random rays* (soft shadows,
    /// reflections). Without rays the lighting is computed exactly, there is nothing to
    /// remove, and its passes would cost milliseconds only to blur. (Once a noisy effect
    /// exists here, like screen-space ambient occlusion, this is the line to change.)
    pub fn limit_denoise(self, s: DenoiseSettings) -> DenoiseSettings {
        DenoiseSettings {
            enabled: s.enabled && self.ray_tracing,
            ..s
        }
    }

    /// No global illumination: the probes are lit by rays.
    pub fn limit_gi(self, s: GiSettings) -> GiSettings {
        GiSettings {
            enabled: s.enabled && self.ray_tracing,
            ..s
        }
    }

    /// No reference path tracer.
    pub fn limit_reference(self, s: ReferenceSettings) -> ReferenceSettings {
        ReferenceSettings {
            enabled: s.enabled && self.ray_tracing,
            ..s
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wants_everything() -> (PostSettings, DenoiseSettings, GiSettings, ReferenceSettings) {
        (
            PostSettings {
                primary: PrimaryVisibility::RayTraced,
                reflections: true,
                render_scale: 0.67,
                ..PostSettings::default()
            },
            DenoiseSettings {
                enabled: true,
                atrous_iterations: 3,
                ..DenoiseSettings::default()
            },
            GiSettings {
                enabled: true,
                rays_per_probe: 64,
                ..GiSettings::default()
            },
            ReferenceSettings {
                enabled: true,
                max_depth: 3,
                ..ReferenceSettings::default()
            },
        )
    }

    #[test]
    fn with_ray_tracing_nothing_changes() {
        let f = Features { ray_tracing: true };
        let (post, denoise, gi, reference) = wants_everything();
        assert_eq!(f.limit_post(post), post);
        assert_eq!(f.limit_denoise(denoise), denoise);
        assert_eq!(f.limit_gi(gi), gi);
        assert_eq!(f.limit_reference(reference), reference);
    }

    #[test]
    fn without_ray_tracing_only_what_needs_rays_is_off() {
        let f = Features { ray_tracing: false };
        let (post, denoise, gi, reference) = wants_everything();
        let limited = f.limit_post(post);
        assert_eq!(limited.primary, PrimaryVisibility::Raster);
        assert_eq!(limited.reflection_cutoff(), 0.0, "no reflection rays");
        // Everything else is the caller's choice still.
        let rest = PostSettings {
            primary: post.primary,
            reflections: post.reflections,
            ..limited
        };
        assert_eq!(rest, post);
        assert!(!f.limit_denoise(denoise).enabled);
        assert_eq!(f.limit_denoise(denoise).atrous_iterations, 3);
        assert!(!f.limit_gi(gi).enabled);
        assert!(!f.limit_reference(reference).enabled);
    }
}
