//! Renderer quality settings as an ECS resource, so the editor (View menu), tools
//! (`get_resource` / `set_resource "RenderSettings"`) and the client can change them
//! like any other value. Rendering only: nothing here affects the simulation, and scene
//! files do not save it (it describes the viewer's machine, not the level).
//!
//! The engine does not depend on the renderer: the apps copy these fields into
//! `lg_render::DenoiseSettings` and `lg_render::PostSettings` every frame. See
//! `docs/learn/14-denoising.md` and `docs/learn/15-anti-aliasing-and-upscaling.md`.
//!
//! Anti-aliasing, render scale and sharpening are *player* options (the client saves
//! them in its settings file); [`QualityPreset`] bundles common choices.

/// Resource: how the ray traced lighting is denoised, how the image is anti-aliased and
/// upscaled, and which debug view is shown.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct RenderSettings {
    /// Denoise the ray traced lighting (soft shadows): a spatiotemporal filter (SVGF)
    /// that makes 1 shadow sample per light look smooth. Off = the raw noisy image.
    pub denoiser: bool,
    /// Spatial filter passes (à-trous wavelet), 0..5; each doubles the blur radius.
    /// 0 = temporal accumulation only.
    #[reflect(range(0, 5))]
    pub atrous_iterations: u32,
    /// Weight of the newest frame in the temporal average (0.02..1): smaller is smoother
    /// but lags more (moving shadows smear); 1 = no history.
    #[reflect(range(0.02, 1.0))]
    pub temporal_alpha: f32,
    /// What the viewport shows: the final image or an intermediate buffer.
    pub debug_view: DebugView,
    /// A-SVGF temporal gradients: find where the lighting changed (shadows moving over
    /// static surfaces, lights switched) and drop the denoiser's history there, so
    /// moving shadows do not lag behind their caster. Costs ~0.2 ms at 1080p.
    pub temporal_gradients: bool,
    /// Anti-aliasing: Off (sharpest, edges shimmer), Fxaa (cheap, soft), Smaa (sharp edges,
    /// single frame), Taa (smoothest and most stable, slight blur and ghosting in motion;
    /// also the upscaler when render_scale < 1).
    pub aa: AntiAliasing,
    /// Fraction of the window (per side) that is ray traced, 0.5..1. Below 1 the image is
    /// upscaled: by the TAA (TAAU) when aa is Taa, by a bicubic filter otherwise. 0.67 traces
    /// 45% of the pixels.
    #[reflect(range(0.5, 1.0))]
    pub render_scale: f32,
    /// Contrast Adaptive Sharpening after AA and upscaling, 0 (off)..1 (strong).
    #[reflect(range(0.0, 1.0))]
    pub sharpen: f32,
    /// How primary visibility (what each pixel sees) is found: RayTraced (a ray per pixel)
    /// or Raster (the hybrid renderer: a raster pass, then ray traced shadows). The
    /// image is the same; only the cost differs (docs/learn/18-hybrid-rendering.md).
    pub primary: PrimaryVisibility,
    /// Ray traced reflections on smooth surfaces (metals, glossy floors reflect the level
    /// instead of only the sky). Set by the quality preset: on for Balanced (the default),
    /// off for Competitive and Performance ([`QualityPreset::reflections`]). See
    /// docs/learn/19-rt-reflections.md.
    pub reflections: bool,
    /// Surfaces with a roughness below this trace a reflection ray (0.05..1; fades to the
    /// sky approximation over the last 0.1 below it). Lower = cheaper, fewer surfaces.
    #[reflect(range(0.05, 1.0))]
    pub reflection_cutoff: f32,
    /// Reflection ray reuse, 0..16: how many neighbors' reflection rays each pixel
    /// borrows (weighted by its own BRDF, a "ratio estimator"), so mid-rough reflections
    /// stay clean while the camera moves. 0 = off (one ray per pixel, grainier). Costs
    /// ~0.1-0.3 ms at 1080p. See docs/learn/19-rt-reflections.md, "Noise while moving".
    #[reflect(range(0, 16))]
    pub reflection_reuse: u32,
    /// Reflection sample bias, 0..0.95: how far each reflection ray is pulled toward the
    /// mirror direction. Higher = much less noise (grain and boiling) on mid-rough metals,
    /// and a slightly sharper reflection; 0 = the exact GGX lobe. See
    /// docs/learn/19-rt-reflections.md, "Round 2".
    #[reflect(range(0.0, 0.95))]
    pub reflection_bias: f32,
    /// Lamp highlights on surfaces seen *in* a reflection (a lamp's shine on another metal
    /// pillar, mirrored in this one). Off (the default): much less noise, because such a
    /// highlight is tiny and very bright and only few reflection rays find it; metal seen in
    /// a reflection then shows only ambient and bounce light. Highlights seen directly stay.
    /// See docs/learn/19-rt-reflections.md, "Highlights inside reflections".
    pub reflected_highlights: bool,
    /// Dynamic diffuse global illumination (bounce light, docs/learn/20): Off = the flat
    /// hemisphere ambient of `Environment`; Ddgi = a grid of ray traced light probes (the
    /// level's `GiVolume`, or one fitted around the level). Set by the quality preset.
    pub gi: GiMode,
    /// Rays each GI probe traces per frame, at most (16..256; a `GiVolume` can ask for
    /// fewer). More = less flicker in the bounce light, more GPU time.
    #[reflect(range(16, 256))]
    pub gi_rays_per_probe: u32,
    /// Draw the GI probes as small spheres showing the light each one stores (a debug
    /// view on top of the image; dark red = a probe disabled because it is inside a wall).
    pub gi_probes: bool,
    /// RealTime (the game's renderer) or Reference: a progressive path tracer at the same
    /// camera, the ground truth to compare the real-time image with (noise vanishes as
    /// samples accumulate; any change restarts it). With `debug_view` = GiIrradiance both
    /// show the diffuse indirect light alone. Client: F7 (F8 toggles that view), or
    /// `LIGHTGO_RENDER_MODE=reference`; editor: View menu. docs/learn/27.
    pub render_mode: RenderMode,
    /// Reference mode: most bounces of a path, 1..64 (1 = direct light only). Russian
    /// roulette ends most paths much earlier.
    #[reflect(range(1, 64))]
    pub reference_max_depth: u32,
    /// Reference mode: stop after this many samples per pixel (0 = never stop).
    #[reflect(range(0, 1_000_000))]
    pub reference_max_samples: u32,
}

/// The default [`RenderSettings::reference_max_depth`] (same as
/// `lg_render::reference::DEFAULT_MAX_DEPTH`).
pub const DEFAULT_REFERENCE_MAX_DEPTH: u32 = 8;

/// Which renderer draws the image (same meaning as `lg_render::ReferenceSettings::enabled`).
/// See `docs/learn/27-reference-path-tracer.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, lg_reflect::Reflect)]
pub enum RenderMode {
    /// The real-time renderer (what the game uses).
    #[default]
    RealTime,
    /// The reference path tracer: progressive, converges to the ground truth.
    Reference,
}

impl RenderMode {
    /// Every mode, in menu order.
    pub const ALL: [Self; 2] = [Self::RealTime, Self::Reference];

    /// Menu label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::RealTime => "Real-time",
            Self::Reference => "Reference (path traced)",
        }
    }

    /// Short lower-case name (the client's `LIGHTGO_RENDER_MODE` values).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::RealTime => "realtime",
            Self::Reference => "reference",
        }
    }

    /// Inverse of [`RenderMode::name`] (case-insensitive; also `rt`, `real-time`, `ref`,
    /// `pt`, `pathtracer`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "realtime" | "real-time" | "real_time" | "rt" => Some(Self::RealTime),
            "reference" | "ref" | "pt" | "pathtracer" | "path_tracer" => Some(Self::Reference),
            _ => None,
        }
    }

    /// The other mode (the client's F7).
    #[must_use]
    pub fn toggled(self) -> Self {
        match self {
            Self::RealTime => Self::Reference,
            Self::Reference => Self::RealTime,
        }
    }
}

/// The default [`RenderSettings::gi_rays_per_probe`].
pub const DEFAULT_GI_RAYS_PER_PROBE: u32 = 128;

/// How diffuse indirect light (light bouncing off surfaces) is computed. See
/// `docs/learn/20-global-illumination.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, lg_reflect::Reflect)]
pub enum GiMode {
    /// No bounce light: the flat sky/ground hemisphere ambient of `Environment`.
    Off,
    /// Dynamic Diffuse Global Illumination: ray traced irradiance probes, updated every
    /// frame, with infinite bounces and leak prevention.
    #[default]
    Ddgi,
}

impl GiMode {
    /// Every mode, in menu order.
    pub const ALL: [Self; 2] = [Self::Off, Self::Ddgi];

    /// Menu label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off (flat ambient)",
            Self::Ddgi => "DDGI probes",
        }
    }

    /// Short lower-case name (the client's `LIGHTGO_GI` values).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Ddgi => "ddgi",
        }
    }

    /// Inverse of [`GiMode::name`] (case-insensitive; also accepts `on`, `1`, `0`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "none" => Some(Self::Off),
            "ddgi" | "on" | "1" | "true" => Some(Self::Ddgi),
            _ => None,
        }
    }
}

/// The default [`RenderSettings::reflection_cutoff`] (same as
/// `lg_render::DEFAULT_REFLECTION_CUTOFF`).
pub const DEFAULT_REFLECTION_CUTOFF: f32 = 0.6;

/// The default [`RenderSettings::reflection_reuse`] (same as
/// `lg_render::DEFAULT_REFLECTION_REUSE`).
pub const DEFAULT_REFLECTION_REUSE: u32 = 4;

/// The default [`RenderSettings::reflection_bias`] (same as
/// `lg_render::DEFAULT_REFLECTION_BIAS`).
pub const DEFAULT_REFLECTION_BIAS: f32 = 0.5;

/// How the renderer finds the surface each pixel sees (same variants as
/// `lg_render::PrimaryVisibility`). See `docs/learn/18-hybrid-rendering.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, lg_reflect::Reflect)]
pub enum PrimaryVisibility {
    /// A primary ray per pixel (ray query into the TLAS).
    RayTraced,
    /// The rasterizer draws a visibility buffer; shading still traces shadow rays. The
    /// default: the same image as RayTraced (RMSE < 1/255), slightly cheaper.
    #[default]
    Raster,
}

impl PrimaryVisibility {
    /// Every mode, in menu order.
    pub const ALL: [Self; 2] = [Self::RayTraced, Self::Raster];

    /// Menu label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::RayTraced => "Ray traced",
            Self::Raster => "Raster (hybrid)",
        }
    }

    /// Short name (the client's `LIGHTGO_PRIMARY` values: `rt`, `raster`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::RayTraced => "rt",
            Self::Raster => "raster",
        }
    }

    /// Parse [`PrimaryVisibility::name`] (also accepts `raytraced`, `ray`, `hybrid`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "rt" | "ray" | "raytraced" | "ray_traced" => Some(Self::RayTraced),
            "raster" | "hybrid" => Some(Self::Raster),
            _ => None,
        }
    }
}

impl Default for RenderSettings {
    fn default() -> Self {
        Self {
            denoiser: true,
            atrous_iterations: 5,
            temporal_alpha: 0.1,
            debug_view: DebugView::Final,
            temporal_gradients: true,
            ..Self::from_preset(QualityPreset::DEFAULT)
        }
    }
}

impl RenderSettings {
    /// The default settings with `preset`'s anti-aliasing, render scale, sharpening and
    /// reflections.
    #[must_use]
    pub fn from_preset(preset: QualityPreset) -> Self {
        let (aa, render_scale, sharpen) = preset.values();
        Self {
            denoiser: true,
            atrous_iterations: 5,
            temporal_alpha: 0.1,
            debug_view: DebugView::Final,
            temporal_gradients: true,
            aa,
            render_scale,
            sharpen,
            primary: PrimaryVisibility::Raster,
            reflections: preset.reflections(),
            reflection_cutoff: DEFAULT_REFLECTION_CUTOFF,
            reflection_reuse: DEFAULT_REFLECTION_REUSE,
            reflection_bias: DEFAULT_REFLECTION_BIAS,
            reflected_highlights: false,
            gi: preset.gi(),
            gi_rays_per_probe: preset.gi_rays_per_probe(),
            gi_probes: false,
            render_mode: RenderMode::RealTime,
            reference_max_depth: DEFAULT_REFERENCE_MAX_DEPTH,
            reference_max_samples: 0,
        }
    }

    /// Set the anti-aliasing, render scale, sharpening and reflections of `preset` (the
    /// rest stays).
    pub fn apply_preset(&mut self, preset: QualityPreset) {
        (self.aa, self.render_scale, self.sharpen) = preset.values();
        self.reflections = preset.reflections();
        self.gi = preset.gi();
        self.gi_rays_per_probe = preset.gi_rays_per_probe();
    }

    /// The preset these settings match, if any (menus show it as selected). Only the
    /// anti-aliasing, render scale and sharpening are compared: reflections and GI are
    /// separate toggles on top of a preset (turning them off keeps "Balanced" selected).
    #[must_use]
    pub fn preset(&self) -> Option<QualityPreset> {
        QualityPreset::ALL
            .into_iter()
            .find(|p| p.values() == (self.aa, self.render_scale, self.sharpen))
    }
}

/// Anti-aliasing mode (same variants as `lg_render::AntiAliasing`). See
/// `docs/learn/15-anti-aliasing-and-upscaling.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, lg_reflect::Reflect)]
pub enum AntiAliasing {
    /// No anti-aliasing: sharpest, no smearing, edges shimmer.
    Off,
    /// FXAA: one cheap pass that blurs along detected edges.
    Fxaa,
    /// SMAA 1x: pattern-aware edge blending, sharper than FXAA.
    Smaa,
    /// Temporal AA (and the upscaler at render scales below 1).
    #[default]
    Taa,
}

impl AntiAliasing {
    /// Every mode, in menu order.
    pub const ALL: [Self; 4] = [Self::Off, Self::Fxaa, Self::Smaa, Self::Taa];

    /// Menu label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Fxaa => "FXAA",
            Self::Smaa => "SMAA 1x",
            Self::Taa => "TAA",
        }
    }

    /// Short lower-case name (the client's `LIGHTGO_AA` values; same as
    /// `lg_render::AntiAliasing::name`).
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
}

/// A named bundle of anti-aliasing, render scale and sharpening (the player-facing
/// "graphics quality" choice).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityPreset {
    /// SMAA at native resolution, no sharpening: crisp, nothing temporal (no ghosting, no
    /// motion blur-like softness), the lowest latency to a readable image. What many
    /// competitive players pick.
    Competitive,
    /// TAA at native resolution with light sharpening: the smoothest, most stable image.
    Balanced,
    /// TAA upscaling from 67% (45% of the pixels traced) with CAS sharpening: frame rate
    /// first.
    Performance,
}

impl QualityPreset {
    /// Every preset, in menu order.
    pub const ALL: [Self; 3] = [Self::Competitive, Self::Balanced, Self::Performance];
    /// What a fresh install uses.
    pub const DEFAULT: Self = Self::Balanced;

    /// `(aa, render_scale, sharpen)`.
    #[must_use]
    pub fn values(self) -> (AntiAliasing, f32, f32) {
        match self {
            Self::Competitive => (AntiAliasing::Smaa, 1.0, 0.0),
            // TAA's history resampling softens a little; a light CAS gives it back.
            Self::Balanced => (AntiAliasing::Taa, 1.0, 0.5),
            Self::Performance => (AntiAliasing::Taa, 0.67, 0.5),
        }
    }

    /// Whether the preset turns on ray traced reflections (docs/learn/19). Balanced
    /// only: they cost about 1.4 ms at 1080p in the worst case (pbr_demo), which
    /// Performance cannot afford, and Competitive avoids anything temporal (a reflection
    /// is denoised over several frames, so it lags a fast camera a little), besides the
    /// cost.
    #[must_use]
    pub fn reflections(self) -> bool {
        matches!(self, Self::Balanced)
    }

    /// Whether the preset turns on DDGI global illumination (docs/learn/20): all of them.
    /// Measured at 1080p on an RTX 4060 Laptop (same-process A/B, docs/learn/20 "Cost"):
    /// about 1.35 ms at Balanced on the test level (0.35 ms probe update, ~1 ms for the
    /// per-pixel lookup, which grows with the pixel count), 1.6 ms in the worst scene
    /// (pbr_demo), about 0.6 ms at Competitive (no reflection rays shading GI) and at
    /// Performance (67% scale, 64 rays). Unlike reflections, GI does not lag a fast
    /// camera (the probes are world-space; only light *changes* take ~0.3 s to settle),
    /// and it is what makes indoor shadows readable instead of flat, so Competitive keeps
    /// it too.
    #[must_use]
    pub fn gi(self) -> GiMode {
        GiMode::Ddgi
    }

    /// The preset's [`RenderSettings::gi_rays_per_probe`].
    #[must_use]
    pub fn gi_rays_per_probe(self) -> u32 {
        match self {
            Self::Performance => 64,
            _ => DEFAULT_GI_RAYS_PER_PROBE,
        }
    }

    /// Menu label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Competitive => "Competitive",
            Self::Balanced => "Balanced",
            Self::Performance => "Performance",
        }
    }

    /// Short lower-case name (the client's `LIGHTGO_QUALITY` values).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Competitive => "competitive",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
        }
    }

    /// Inverse of [`QualityPreset::name`] (case-insensitive).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.name().eq_ignore_ascii_case(name.trim()))
    }
}

/// A debug view of the renderer (same variants as `lg_render::DebugView`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, lg_reflect::Reflect)]
pub enum DebugView {
    /// The normal image.
    #[default]
    Final,
    /// The raw (noisy) lighting, as if the denoiser were off.
    Noisy,
    /// Lighting only, no textures: what the denoiser filters.
    Lighting,
    /// Screen-space motion vectors (grey = still).
    MotionVectors,
    /// Denoiser history length (red = fresh, green = long).
    HistoryLength,
    /// Remaining noise estimate (bright = noisy).
    Variance,
    /// World-space normals.
    Normals,
    /// Linear depth (near = white).
    Depth,
    /// A-SVGF temporal gradient (black = lighting unchanged, red/yellow = changed).
    Gradient,
    /// The (temporally accumulated) specular signal alone: direct highlights plus the ray
    /// traced reflections.
    Reflections,
    /// The diffuse global illumination alone: the irradiance the probes give each pixel,
    /// without textures (white surfaces). Black where GI is off.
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

    /// Menu label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Final => "Final",
            Self::Noisy => "Raw (noisy)",
            Self::Lighting => "Lighting only",
            Self::MotionVectors => "Motion vectors",
            Self::HistoryLength => "History length",
            Self::Variance => "Variance",
            Self::Normals => "Normals",
            Self::Depth => "Depth",
            Self::Gradient => "Temporal gradient",
            Self::Reflections => "Reflections",
            Self::GiIrradiance => "GI irradiance",
            Self::ReflectionHistory => "Reflection history",
        }
    }

    /// Short lower-case name (the client's `LIGHTGO_DEBUG_VIEW` values; same as
    /// `lg_render::DebugView::name`).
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
    use lg_ecs::World;
    use lg_reflect::{ReflectWorldExt, Value};

    use super::*;

    #[test]
    fn render_settings_are_reflected_and_validated() {
        let mut world = World::new();
        crate::reflect::register_world_types(&mut world);
        world.insert_resource(RenderSettings::default());
        let registry = world.registry().unwrap().clone();
        let r = registry.resource("RenderSettings").expect("registered");
        assert!(
            !r.saved_in_scenes(),
            "a viewer setting, not part of the level"
        );

        // Tools toggle it by path, enums by variant name.
        r.set_path(&mut world, "denoiser", Value::Bool(false))
            .unwrap();
        r.set_path(&mut world, "debug_view", Value::from("MotionVectors"))
            .unwrap();
        r.set_path(&mut world, "atrous_iterations", Value::Int(2))
            .unwrap();
        let s = *world.resource::<RenderSettings>().unwrap();
        assert!(!s.denoiser);
        assert_eq!(s.debug_view, DebugView::MotionVectors);
        assert_eq!(s.atrous_iterations, 2);
        // Out of range or unknown: rejected with a message.
        assert!(
            r.set_path(&mut world, "atrous_iterations", Value::Int(9))
                .is_err()
        );
        assert!(
            r.set_path(&mut world, "temporal_alpha", Value::Float(0.0))
                .is_err()
        );
        assert!(
            r.set_path(&mut world, "debug_view", Value::from("Sparkles"))
                .is_err()
        );
        // Anti-aliasing: enum by variant name, ranges enforced.
        r.set_path(&mut world, "aa", Value::from("Smaa")).unwrap();
        r.set_path(&mut world, "render_scale", Value::Float(0.67))
            .unwrap();
        r.set_path(&mut world, "sharpen", Value::Float(0.5))
            .unwrap();
        let s = *world.resource::<RenderSettings>().unwrap();
        assert_eq!(
            (s.aa, s.render_scale, s.sharpen),
            (AntiAliasing::Smaa, 0.67, 0.5)
        );
        assert!(r.set_path(&mut world, "aa", Value::from("Msaa")).is_err());
        assert!(
            r.set_path(&mut world, "render_scale", Value::Float(0.25))
                .is_err()
        );
        assert!(
            r.set_path(&mut world, "render_scale", Value::Float(1.5))
                .is_err()
        );
        assert!(
            r.set_path(&mut world, "sharpen", Value::Float(-0.1))
                .is_err()
        );
        // Primary visibility (docs/learn/18): enum by variant name, Raster by default.
        assert_eq!(RenderSettings::default().primary, PrimaryVisibility::Raster);
        r.set_path(&mut world, "primary", Value::from("RayTraced"))
            .unwrap();
        assert_eq!(
            world.resource::<RenderSettings>().unwrap().primary,
            PrimaryVisibility::RayTraced
        );
        assert!(
            r.set_path(&mut world, "primary", Value::from("PathTraced"))
                .is_err()
        );
        // Ray traced reflections (docs/learn/19): on by default (Balanced), cutoff range
        // enforced, and the Reflections debug view is reachable by name.
        assert!(RenderSettings::default().reflections);
        assert_eq!(
            RenderSettings::default().reflection_cutoff,
            DEFAULT_REFLECTION_CUTOFF
        );
        r.set_path(&mut world, "reflections", Value::Bool(true))
            .unwrap();
        r.set_path(&mut world, "reflection_cutoff", Value::Float(0.4))
            .unwrap();
        r.set_path(&mut world, "debug_view", Value::from("Reflections"))
            .unwrap();
        let s = *world.resource::<RenderSettings>().unwrap();
        assert!(s.reflections && s.reflection_cutoff == 0.4);
        assert_eq!(s.debug_view, DebugView::Reflections);
        assert_eq!(
            DebugView::from_name("reflections"),
            Some(DebugView::Reflections)
        );
        assert!(
            r.set_path(&mut world, "reflection_cutoff", Value::Float(1.5))
                .is_err()
        );
        assert!(
            r.set_path(&mut world, "reflection_cutoff", Value::Float(0.0))
                .is_err()
        );
        // Reflection ray reuse: 8 by default, 0..16.
        assert_eq!(
            RenderSettings::default().reflection_reuse,
            DEFAULT_REFLECTION_REUSE
        );
        r.set_path(&mut world, "reflection_reuse", Value::Int(0))
            .unwrap();
        assert_eq!(
            world.resource::<RenderSettings>().unwrap().reflection_reuse,
            0
        );
        assert!(
            r.set_path(&mut world, "reflection_reuse", Value::Int(17))
                .is_err()
        );
        // Reflection sample bias: 0.5 by default, 0..0.95.
        assert_eq!(
            RenderSettings::default().reflection_bias,
            DEFAULT_REFLECTION_BIAS
        );
        r.set_path(&mut world, "reflection_bias", Value::Float(0.0))
            .unwrap();
        assert_eq!(
            world.resource::<RenderSettings>().unwrap().reflection_bias,
            0.0
        );
        assert!(
            r.set_path(&mut world, "reflection_bias", Value::Float(1.0))
                .is_err()
        );
        // Highlights inside reflections: off by default (also in JSON from before the
        // field existed), a plain switch, and no preset changes it.
        assert!(!RenderSettings::default().reflected_highlights);
        let old: RenderSettings =
            lg_reflect::from_json(r#"{"reflections": true, "reflection_bias": 0.5}"#).unwrap();
        assert!(!old.reflected_highlights);
        r.set_path(&mut world, "reflected_highlights", Value::Bool(true))
            .unwrap();
        let mut s = *world.resource::<RenderSettings>().unwrap();
        assert!(s.reflected_highlights);
        s.apply_preset(QualityPreset::Performance);
        assert!(s.reflected_highlights);
        let json = lg_reflect::to_json(&s);
        assert_eq!(lg_reflect::from_json::<RenderSettings>(&json).unwrap(), s);
        assert!(
            r.set_path(&mut world, "reflected_highlights", Value::Int(2))
                .is_err()
        );
        let built: RenderSettings = lg_reflect::from_json(r#"{"primary": "RayTraced"}"#).unwrap();
        assert_eq!(built.primary, PrimaryVisibility::RayTraced);
        // Partial JSON fills the rest from Default.
        let built: RenderSettings = lg_reflect::from_json(r#"{"denoiser": false}"#).unwrap();
        assert_eq!(
            built,
            RenderSettings {
                denoiser: false,
                ..RenderSettings::default()
            }
        );
    }

    #[test]
    fn presets() {
        // The default is Balanced; every preset is recognized after being applied.
        assert_eq!(
            RenderSettings::default().preset(),
            Some(QualityPreset::Balanced)
        );
        for p in QualityPreset::ALL {
            let mut s = RenderSettings {
                denoiser: false,
                debug_view: DebugView::Depth,
                ..RenderSettings::default()
            };
            s.apply_preset(p);
            assert_eq!(s.preset(), Some(p));
            assert_eq!(s.reflections, p.reflections());
            assert_eq!(RenderSettings::from_preset(p).reflections, p.reflections());
            // Only the AA fields and reflections change.
            assert!(!s.denoiser && s.debug_view == DebugView::Depth);
            assert_eq!(QualityPreset::from_name(p.name()), Some(p));
            assert!(!p.label().is_empty());
            // Every preset is inside the reflected ranges.
            let (_, scale, sharpen) = p.values();
            assert!((0.5..=1.0).contains(&scale) && (0.0..=1.0).contains(&sharpen));
        }
        // The owner's spec: Competitive = no temporal AA, native, no sharpening;
        // Balanced = TAA native; Performance = TAA at 0.67 with CAS.
        let (aa, scale, sharpen) = QualityPreset::Competitive.values();
        assert!(aa != AntiAliasing::Taa && scale == 1.0 && sharpen == 0.0);
        assert_eq!(QualityPreset::Balanced.values().0, AntiAliasing::Taa);
        assert_eq!(QualityPreset::Balanced.values().1, 1.0);
        let (aa, scale, sharpen) = QualityPreset::Performance.values();
        assert!(aa == AntiAliasing::Taa && scale == 0.67 && sharpen > 0.0);
        // Reflections: Balanced only.
        assert!(QualityPreset::Balanced.reflections());
        assert!(!QualityPreset::Competitive.reflections());
        assert!(!QualityPreset::Performance.reflections());
        // A custom mix matches no preset.
        let custom = RenderSettings {
            aa: AntiAliasing::Fxaa,
            ..RenderSettings::default()
        };
        assert_eq!(custom.preset(), None);
        for aa in AntiAliasing::ALL {
            assert_eq!(AntiAliasing::from_name(aa.name()), Some(aa));
        }
    }

    #[test]
    fn gi_settings_are_reflected_and_set_by_presets() {
        let mut world = World::new();
        crate::reflect::register_world_types(&mut world);
        world.insert_resource(RenderSettings::default());
        let registry = world.registry().unwrap().clone();
        let r = registry.resource("RenderSettings").unwrap();
        // DDGI on by default (Balanced), 128 rays, probes hidden.
        let d = RenderSettings::default();
        assert_eq!(
            (d.gi, d.gi_rays_per_probe, d.gi_probes),
            (GiMode::Ddgi, 128, false)
        );
        r.set_path(&mut world, "gi", Value::from("Off")).unwrap();
        r.set_path(&mut world, "gi_rays_per_probe", Value::Int(64))
            .unwrap();
        r.set_path(&mut world, "gi_probes", Value::Bool(true))
            .unwrap();
        r.set_path(&mut world, "debug_view", Value::from("GiIrradiance"))
            .unwrap();
        let s = *world.resource::<RenderSettings>().unwrap();
        assert_eq!(
            (s.gi, s.gi_rays_per_probe, s.gi_probes, s.debug_view),
            (GiMode::Off, 64, true, DebugView::GiIrradiance)
        );
        assert!(r.set_path(&mut world, "gi", Value::from("Lumen")).is_err());
        assert!(
            r.set_path(&mut world, "gi_rays_per_probe", Value::Int(8))
                .is_err()
        );
        assert!(
            r.set_path(&mut world, "gi_rays_per_probe", Value::Int(512))
                .is_err()
        );
        // Presets set the mode and the ray count; the preset is still recognized after
        // GI is toggled by hand.
        for p in QualityPreset::ALL {
            let mut s = RenderSettings::from_preset(p);
            assert_eq!((s.gi, s.gi_rays_per_probe), (p.gi(), p.gi_rays_per_probe()));
            assert!((16..=256).contains(&s.gi_rays_per_probe));
            s.gi = GiMode::Off;
            assert_eq!(s.preset(), Some(p));
            s.apply_preset(p);
            assert_eq!(s.gi, p.gi());
        }
        assert!(
            QualityPreset::Performance.gi_rays_per_probe()
                < QualityPreset::Balanced.gi_rays_per_probe()
        );
        for m in GiMode::ALL {
            assert_eq!(GiMode::from_name(m.name()), Some(m));
            assert!(!m.label().is_empty());
        }
        assert_eq!(GiMode::from_name(" ON "), Some(GiMode::Ddgi));
        assert_eq!(GiMode::from_name("ssgi"), None);
        assert_eq!(DebugView::from_name("gi"), Some(DebugView::GiIrradiance));
    }

    #[test]
    fn reference_settings_are_reflected_and_validated() {
        let mut world = World::new();
        crate::reflect::register_world_types(&mut world);
        world.insert_resource(RenderSettings::default());
        let registry = world.registry().unwrap().clone();
        let r = registry.resource("RenderSettings").unwrap();
        let d = RenderSettings::default();
        assert_eq!(
            (
                d.render_mode,
                d.reference_max_depth,
                d.reference_max_samples
            ),
            (RenderMode::RealTime, DEFAULT_REFERENCE_MAX_DEPTH, 0)
        );
        r.set_path(&mut world, "render_mode", Value::from("Reference"))
            .unwrap();
        r.set_path(&mut world, "reference_max_depth", Value::Int(3))
            .unwrap();
        r.set_path(&mut world, "reference_max_samples", Value::Int(1024))
            .unwrap();
        let s = *world.resource::<RenderSettings>().unwrap();
        assert_eq!(
            (
                s.render_mode,
                s.reference_max_depth,
                s.reference_max_samples
            ),
            (RenderMode::Reference, 3, 1024)
        );
        assert!(
            r.set_path(&mut world, "render_mode", Value::from("Lumen"))
                .is_err()
        );
        for bad in [0, 65] {
            assert!(
                r.set_path(&mut world, "reference_max_depth", Value::Int(bad))
                    .is_err()
            );
        }
        // JSON (tools, `set_resource`): missing fields keep their defaults.
        let built: RenderSettings =
            lg_reflect::from_json(r#"{"render_mode": "Reference"}"#).unwrap();
        assert_eq!(built.render_mode, RenderMode::Reference);
        assert_eq!(built.reference_max_depth, DEFAULT_REFERENCE_MAX_DEPTH);
        // Presets never touch the render mode.
        let mut s = RenderSettings {
            render_mode: RenderMode::Reference,
            ..RenderSettings::default()
        };
        s.apply_preset(QualityPreset::Performance);
        assert_eq!(s.render_mode, RenderMode::Reference);
        for m in RenderMode::ALL {
            assert_eq!(RenderMode::from_name(m.name()), Some(m));
            assert_eq!(m.toggled().toggled(), m);
            assert!(!m.label().is_empty());
        }
        assert_eq!(RenderMode::from_name(" PT "), Some(RenderMode::Reference));
        assert_eq!(RenderMode::from_name("raster"), None);
    }

    #[test]
    fn primary_visibility_names_round_trip() {
        for p in PrimaryVisibility::ALL {
            assert_eq!(PrimaryVisibility::from_name(p.name()), Some(p));
        }
        assert_eq!(
            PrimaryVisibility::from_name(" Hybrid "),
            Some(PrimaryVisibility::Raster)
        );
        assert_eq!(PrimaryVisibility::from_name("pathtraced"), None);
    }

    #[test]
    fn debug_view_names_round_trip() {
        for v in DebugView::ALL {
            assert_eq!(DebugView::from_name(v.name()), Some(v));
            assert!(!v.label().is_empty());
        }
        assert_eq!(
            DebugView::from_name("HISTORY"),
            Some(DebugView::HistoryLength)
        );
    }
}
