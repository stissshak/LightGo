//! Anti-aliasing, upscaling and sharpening (milestone 7b, stage 1): everything between
//! the denoiser's composite (which tonemaps) and the copy to the swapchain. Read
//! `docs/learn/15-anti-aliasing-and-upscaling.md` first; this is the map.
//!
//! ```text
//! render resolution (render_scale x output)          output resolution (window/viewport)
//! trace -> denoise -> composite --+-- Off  ----------------+-- [upscale] --+
//!   (Halton jitter    (tonemapped |-- FXAA ----------------+   bicubic     |-- [CAS] -> blit
//!    with TAA only)    color)     |-- SMAA (3 passes) -----+               |   sharpen
//!                                 +-- TAA/TAAU (history at output res) ----+
//! ```
//!
//! - [`PostSettings`]: which AA, the render scale and the sharpening amount
//!   ([`crate::Renderer::set_post_settings`]). Apps map `lg_engine::RenderSettings` onto it.
//! - `math`: CPU copies of the per-pixel formulas (Halton, jitter, YCoCg, variance
//!   clipping, Catmull-Rom, CAS) and the render-size rule, with tests.
//! - `pass`: the Vulkan side (images, lookup textures, pipelines, the pass chain).
//! - `Upscaler` (crate-internal): the boundary a temporal upscaler plugs into (the built-in TAA today;
//!   DLSS or FSR 2/3 later, see the trait docs).
//!
//! **Where AA runs, and on what.** All AA here works on the *tonemapped* image (ACES,
//! linear in 0..1, before the sRGB encoding of the swapchain blit). FXAA and SMAA detect
//! edges by perceived contrast, which needs display-referred values; for TAA the
//! decisive reason is the neighborhood clamp: in HDR a single 50x-bright sun glint in a
//! 3x3 neighborhood makes the color box so large that nothing gets rejected (ghosting),
//! and averaging such outliers over time flickers. Tonemapped values are bounded, so the
//! box stays meaningful. The cost: blending after the tonemap is not physically linear
//! (an antialiased edge between a bright and a dark surface comes out slightly darker
//! than an HDR resolve would give). Engines that resolve in HDR fix that with a
//! *reversible* tonemap (`c / (1 + luma)` before, its inverse after; Karis 2014); DLSS
//! and FSR 2 want HDR input plus an exposure value for the same reason. See
//! [`UpscaleInputs`].

pub mod math;
pub(crate) mod pass;

use ash::vk;
use lg_math::Vec2;

/// Which anti-aliasing the renderer applies ([`PostSettings::aa`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AntiAliasing {
    /// None: every pixel is one ray through its center. Sharpest, no temporal artifacts,
    /// shimmering edges. With a render scale below 1, a bicubic upscale.
    Off,
    /// FXAA 3.11 (quality preset 29): finds edges by luma contrast in one pass and blends
    /// along them. Cheapest; softens textures a little; cannot fix sub-pixel shimmer.
    Fxaa,
    /// SMAA 1x: edge detection, then pattern-aware blending weights from precomputed
    /// area/search textures, then blending. Sharper than FXAA, still single-frame.
    Smaa,
    /// Temporal AA: jitters the camera by a sub-pixel offset every frame and accumulates
    /// history reprojected with motion vectors. Best edges and sub-pixel stability; a
    /// little softness and possible ghosting in motion. With a render scale below 1 it
    /// reconstructs the output resolution from the jittered samples (TAAU).
    #[default]
    Taa,
}

impl AntiAliasing {
    /// Every mode, in menu order.
    pub const ALL: [Self; 4] = [Self::Off, Self::Fxaa, Self::Smaa, Self::Taa];

    /// Short lower-case name (the client's `LIGHTGO_AA` values).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Fxaa => "fxaa",
            Self::Smaa => "smaa",
            Self::Taa => "taa",
        }
    }

    /// Inverse of [`AntiAliasing::name`] (case-insensitive).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.name().eq_ignore_ascii_case(name.trim()))
    }

    /// Is this a temporal mode (jittered camera, history)?
    #[must_use]
    pub fn is_temporal(self) -> bool {
        self == Self::Taa
    }
}

/// What happens after the composite, set with [`crate::Renderer::set_post_settings`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PostSettings {
    /// The anti-aliasing mode.
    pub aa: AntiAliasing,
    /// Fraction of the output size (per side) that is ray traced and denoised,
    /// `math::MIN_RENDER_SCALE..=1`. Below 1 the image is upscaled: by the TAA itself
    /// (TAAU) in [`AntiAliasing::Taa`], by a bicubic (Catmull-Rom) filter otherwise.
    pub render_scale: f32,
    /// Contrast Adaptive Sharpening strength, 0..=1, after AA and upscaling. 0 = off.
    pub sharpen: f32,
    /// How primary visibility is found (docs/learn/18). Lives here with the other
    /// per-frame renderer knobs; it changes nothing after the composite.
    pub primary: PrimaryVisibility,
    /// Ray traced reflections (docs/learn/19) on smooth surfaces. Off = every surface
    /// reflects the sky approximation only (docs/learn/13).
    pub reflections: bool,
    /// Surfaces with a roughness below this trace a reflection ray (0.05..=1; blended
    /// to the sky approximation over the last 0.1 below it).
    pub reflection_cutoff: f32,
    /// How far each reflection ray is pulled toward the mirror direction, 0..=0.95
    /// (`pbr::biased_vndf_u`; docs/learn/19, "Round 2"): 0 = the true GGX lobe, higher =
    /// less noise and a slightly sharper reflection.
    pub reflection_bias: f32,
    /// Shade the lights' highlights on surfaces seen in a reflection (docs/learn/19,
    /// "Highlights inside reflections"). Off = calmer glossy metals, but metal seen in a
    /// reflection loses its shine.
    pub reflected_highlights: bool,
}

/// The default [`PostSettings::reflection_cutoff`].
pub const DEFAULT_REFLECTION_CUTOFF: f32 = 0.6;

/// The default [`PostSettings::reflection_bias`].
pub const DEFAULT_REFLECTION_BIAS: f32 = 0.5;

/// How the renderer finds the surface each pixel sees (docs/learn/18-hybrid-rendering.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrimaryVisibility {
    /// A primary ray per pixel (`rt_scene.comp`).
    RayTraced,
    /// The hybrid renderer (the default): a raster visibility pass (`raster_pass.rs`),
    /// then the same shading with ray traced shadows (`hybrid_shade.comp`).
    #[default]
    Raster,
}

impl PrimaryVisibility {
    /// Short name (`rt`, `raster`; same as `lg_engine::PrimaryVisibility::name`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::RayTraced => "rt",
            Self::Raster => "raster",
        }
    }

    /// Parse [`PrimaryVisibility::name`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "rt" => Some(Self::RayTraced),
            "raster" => Some(Self::Raster),
            _ => None,
        }
    }
}

impl Default for PostSettings {
    fn default() -> Self {
        Self {
            aa: AntiAliasing::Taa,
            render_scale: 1.0,
            sharpen: 0.0,
            primary: PrimaryVisibility::Raster,
            reflections: false,
            reflection_cutoff: DEFAULT_REFLECTION_CUTOFF,
            reflection_bias: DEFAULT_REFLECTION_BIAS,
            reflected_highlights: false,
        }
    }
}

impl PostSettings {
    /// The cutoff the shading pass gets (`TracePushConstants::reflection_cutoff`):
    /// 0 when reflections are off.
    #[must_use]
    pub fn reflection_cutoff(&self) -> f32 {
        if self.reflections {
            self.reflection_cutoff
        } else {
            0.0
        }
    }

    /// The settings with every number clamped into its valid range.
    #[must_use]
    pub fn sanitized(self) -> Self {
        Self {
            render_scale: math::sanitize_render_scale(self.render_scale),
            sharpen: if self.sharpen.is_finite() {
                self.sharpen.clamp(0.0, 1.0)
            } else {
                0.0
            },
            reflection_cutoff: if self.reflection_cutoff.is_finite() {
                self.reflection_cutoff.clamp(0.05, 1.0)
            } else {
                DEFAULT_REFLECTION_CUTOFF
            },
            reflection_bias: if self.reflection_bias.is_finite() {
                self.reflection_bias
                    .clamp(0.0, crate::pbr::MAX_REFLECTION_BIAS)
            } else {
                DEFAULT_REFLECTION_BIAS
            },
            ..self
        }
    }
}

/// One image an `Upscaler` reads or writes: the Vulkan handles plus where its content
/// is. All images live in the `GENERAL` layout, content in the top-left `size` pixels.
#[derive(Debug, Clone, Copy)]
pub struct UpscaleImage {
    pub image: vk::Image,
    pub view: vk::ImageView,
    pub format: vk::Format,
    /// The part of the image that holds this frame's data (top-left corner).
    pub size: vk::Extent2D,
}

/// Everything a temporal upscaler gets for one frame. This is the set of inputs DLSS
/// (`NVSDK_NGX_VK_DLSS_Eval_Params`), FSR 2/3 (`FfxFsr2DispatchDescription`) and XeSS
/// all take, so a plugin can be wired up from it without touching the rest of the
/// renderer.
#[derive(Debug, Clone, Copy)]
pub struct UpscaleInputs {
    /// The jittered frame at render resolution. Today: *tonemapped* linear color in 0..1
    /// (see the module docs); a vendor upscaler wants HDR, so a plugin would read the
    /// composite *before* its tonemap (a flag on the composite pass) and tonemap after.
    pub color: UpscaleImage,
    /// Linear view depth in meters (float bits in the R channel of an RG32UI image, 0 =
    /// sky). Vendor SDKs want a hardware depth buffer: a plugin converts with the
    /// projection (`denoise::math::projection`), or the trace pass writes one.
    pub depth: UpscaleImage,
    /// Motion vectors in render pixels (`gb_motion.xy`): where this pixel's surface was
    /// last frame minus where it is now, both *unjittered* (the scene's motion alone,
    /// zero for a still camera; DLSS / FSR 2 take the same, with "current minus previous"
    /// sign and their own scale factors).
    pub motion: UpscaleImage,
    /// This frame's sub-pixel jitter, render pixels, each axis in `[-0.5, 0.5)`: the
    /// primary ray of pixel `p` went through `p + 0.5 + jitter`.
    pub jitter: Vec2,
    /// Exposure multiplier applied before the tonemap (`Environment::exposure`).
    pub exposure: f32,
    /// Throw away all history (camera cut, resize, mode switch; same triggers as the
    /// denoiser, `denoise::history::ResetReason`).
    pub reset: bool,
    /// Where the result goes if the upscaler does not keep its own output image.
    pub output: UpscaleImage,
}

/// A temporal upscaler: takes the jittered render-resolution frame plus depth and motion,
/// and produces the antialiased output-resolution frame. The built-in TAA/TAAU
/// (`pass::TemporalAa`) is one; DLSS / FSR 2 would be others (plugins, not integrated:
/// they need their SDKs, a Vulkan device created with their extensions, and HDR input).
///
/// The renderer owns *when* (after the composite, before sharpening) and the jitter
/// sequence (Halton 2,3, `math::jitter_phase_count` long; vendor SDKs publish their own
/// recommended phase counts, which is where a plugin would hook in); the upscaler owns
/// its history and its passes.
pub(crate) trait Upscaler {
    /// For logs and GPU timer labels.
    fn name(&self) -> &'static str;
    /// Record the upscale into `cmd`. Returns the image holding the result (output
    /// size, `GENERAL` layout, written by compute shaders: the caller adds the barrier).
    fn record(&mut self, cmd: vk::CommandBuffer, inputs: &UpscaleInputs) -> UpscaleImage;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aa_names_round_trip() {
        for aa in AntiAliasing::ALL {
            assert_eq!(AntiAliasing::from_name(aa.name()), Some(aa));
        }
        assert_eq!(AntiAliasing::from_name(" TAA "), Some(AntiAliasing::Taa));
        assert_eq!(AntiAliasing::from_name("msaa"), None);
        assert!(AntiAliasing::Taa.is_temporal() && !AntiAliasing::Smaa.is_temporal());
    }

    #[test]
    fn post_settings_are_sanitized() {
        let s = PostSettings {
            aa: AntiAliasing::Fxaa,
            render_scale: 0.1,
            sharpen: 7.0,
            primary: PrimaryVisibility::Raster,
            reflections: true,
            reflection_cutoff: 3.0,
            reflection_bias: 2.0,
            reflected_highlights: true,
        }
        .sanitized();
        assert_eq!(
            s,
            PostSettings {
                aa: AntiAliasing::Fxaa,
                render_scale: 0.5,
                sharpen: 1.0,
                primary: PrimaryVisibility::Raster,
                reflections: true,
                reflection_cutoff: 1.0,
                reflection_bias: crate::pbr::MAX_REFLECTION_BIAS,
                reflected_highlights: true,
            }
        );
        let nan = PostSettings {
            render_scale: f32::NAN,
            sharpen: f32::NAN,
            ..PostSettings::default()
        }
        .sanitized();
        assert_eq!((nan.render_scale, nan.sharpen), (1.0, 0.0));
        assert_eq!(PostSettings::default().sanitized(), PostSettings::default());
    }
}
