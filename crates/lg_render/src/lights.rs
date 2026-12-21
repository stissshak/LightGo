//! Lights and the environment on the GPU: what [`crate::Renderer::set_lighting`] accepts
//! and how it reaches `shaders/rt_scene.comp`.
//!
//! The renderer does not know about ECS entities: the app turns its light entities into
//! a list of [`Light`]s (world space, intensity already multiplied into the color) and
//! hands them over with an [`Environment`] whenever they may have changed (every frame is
//! fine: a few KB). See `docs/learn/12-lights.md` for the units and the shading.
//!
//! ## GPU layout (binding 5, one host-visible storage buffer per frame in flight)
//!
//! ```text
//! offset 0    LightingHeader (96 bytes, six vec4s)
//!               zenith.rgb   + exposure            (w)
//!               horizon.rgb  + ambient intensity   (w)
//!               ground.rgb
//!               ambient_sky.rgb
//!               ambient_ground.rgb
//!               info: uvec4(light count, frame counter, sun index or ~0, shadow samples)
//! offset 96   GpuLight[MAX_LIGHTS] (64 bytes each, four vec4s)
//!               position.xyz  + kind (w: 0 directional, 1 point, 2 spot)
//!               direction.xyz + range (w, meters)
//!               radiance.rgb  + radius (w: meters, or tan(angular radius) for the sun)
//!               x cos(outer), y 1 / (cos(inner) - cos(outer)), z cast shadows (0/1)
//! ```
//!
//! Only vec4s: std430 aligns a vec3 to 16 bytes anyway, and packing a scalar into each
//! `w` keeps the CPU struct (`#[repr(C)]` arrays of `f32`) trivially identical to the GLSL
//! one, with no hidden padding to get wrong.
//!
//! Why one buffer *per frame in flight*? The CPU rewrites it every frame while the GPU may
//! still be reading the previous frame's copy (same reason as the TLAS instance data, see
//! `dynamic.rs`). The buffer always has room for [`MAX_LIGHTS`], so it is never
//! reallocated: the light count lives in the header.

use anyhow::Result;
use ash::vk;
use lg_math::Vec3;

use crate::vulkan::device::Device;
use crate::vulkan::memory::{Buffer, GpuAllocator, MemoryLocation};

/// How many lights fit in the GPU buffer. More are dropped (with a one-time warning);
/// apps should choose which ones (`lg_engine::gather_lights` keeps the nearest).
pub const MAX_LIGHTS: usize = 256;

/// Which formula a light uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightType {
    /// Infinitely far away: parallel rays, no falloff (the sun).
    Directional,
    /// From a point (a small sphere) in all directions, inverse-square falloff.
    Point,
    /// A point light limited to a cone.
    Spot,
}

/// One light, in world space. Units: see `docs/learn/12-lights.md` ("lux-like" for
/// directional lights, "candela-like" for point and spot lights).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Light {
    pub kind: LightType,
    /// World position of point and spot lights (unused for directional lights).
    pub position: Vec3,
    /// Unit vector the light *travels along* (directional and spot lights).
    pub direction: Vec3,
    /// Linear RGB color times intensity (directional: illuminance).
    pub radiance: Vec3,
    /// Point/spot: meters at which the light has faded to zero (range culling).
    pub range: f32,
    /// Point/spot: emitter radius in meters. Directional: tangent of the disk's angular
    /// radius. 0 = hard shadows; larger = softer (noisier) shadow edges.
    pub radius: f32,
    /// Spot: cosines of the inner (full intensity) and outer (zero) half angles.
    pub cos_inner: f32,
    pub cos_outer: f32,
    pub cast_shadows: bool,
}

impl Light {
    /// The sun the renderer used before lights existed, used until the app calls
    /// `set_lighting` (it equals `lg_engine`'s default "Sun" entity).
    #[must_use]
    pub fn default_sun() -> Self {
        Self {
            kind: LightType::Directional,
            position: Vec3::ZERO,
            direction: -Vec3::new(0.55, 0.70, 0.45).normalize(),
            // The old constant (2.6, 2.45, 2.2) included Lambert's 1/pi; the shader now
            // divides by pi itself.
            radiance: Vec3::new(2.6, 2.45, 2.2) * std::f32::consts::PI,
            range: f32::INFINITY,
            radius: 0.27f32.to_radians().tan(),
            cos_inner: -1.0,
            cos_outer: -1.0,
            cast_shadows: true,
        }
    }
}

/// Sky, ambient light and exposure (linear RGB). Same fields and defaults as
/// `lg_engine::Environment`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Environment {
    pub zenith_color: Vec3,
    pub horizon_color: Vec3,
    pub ground_color: Vec3,
    pub ambient_sky_color: Vec3,
    pub ambient_ground_color: Vec3,
    pub ambient_intensity: f32,
    pub exposure: f32,
    /// Shadow rays per light per pixel (1..=8) for soft shadows. Lights without a size,
    /// and lights that barely reach a pixel, always use one.
    pub shadow_samples: u32,
    /// The sky lights the scene (docs/learn/30). Off: no hemisphere ambient, and every
    /// secondary ray that leaves the level (GI probe rays, reflection rays, the reference
    /// path tracer's bounces) sees black instead of the sky. Camera rays still show it.
    pub sky_light: bool,
}

/// Default of [`Environment::shadow_samples`] (2 since the denoiser: see
/// `docs/learn/14-denoising.md` for the measurements).
pub const DEFAULT_SHADOW_SAMPLES: u32 = 2;
/// Largest [`Environment::shadow_samples`].
pub const MAX_SHADOW_SAMPLES: u32 = 8;

impl Default for Environment {
    fn default() -> Self {
        Self {
            zenith_color: Vec3::new(0.10, 0.25, 0.65),
            horizon_color: Vec3::new(0.65, 0.72, 0.80),
            ground_color: Vec3::new(0.25, 0.23, 0.20),
            ambient_sky_color: Vec3::new(0.30, 0.36, 0.48),
            ambient_ground_color: Vec3::new(0.14, 0.13, 0.11),
            ambient_intensity: 1.0,
            exposure: 0.6,
            shadow_samples: DEFAULT_SHADOW_SAMPLES,
            sky_light: true,
        }
    }
}

/// `struct Light` in `rt_scene.comp` (std430, 64 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GpuLight {
    pub position: [f32; 4],
    pub direction: [f32; 4],
    pub radiance: [f32; 4],
    pub params: [f32; 4],
}

/// The fixed part at the start of the lighting buffer (std430, 96 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GpuLightingHeader {
    pub zenith: [f32; 4],
    pub horizon: [f32; 4],
    pub ground: [f32; 4],
    pub ambient_sky: [f32; 4],
    pub ambient_ground: [f32; 4],
    /// x: light count, y: frame counter (noise seed), z: index of the light drawn as the
    /// sun disk (`u32::MAX`: none), w: shadow samples per light (1..=8).
    pub info: [u32; 4],
}

/// Byte size of the whole per-frame buffer.
pub const LIGHTING_BUFFER_SIZE: usize =
    size_of::<GpuLightingHeader>() + MAX_LIGHTS * size_of::<GpuLight>();

impl GpuLight {
    #[must_use]
    pub fn from_light(l: &Light) -> Self {
        let kind = match l.kind {
            LightType::Directional => 0.0,
            LightType::Point => 1.0,
            LightType::Spot => 2.0,
        };
        // A huge-but-finite range: the shader squares it (inf * 0 would make NaNs).
        let range = if l.range.is_finite() { l.range } else { 1.0e9 };
        let (cos_outer, inv_cone) = match l.kind {
            LightType::Spot => (l.cos_outer, 1.0 / (l.cos_inner - l.cos_outer).max(1.0e-4)),
            _ => (-1.0, 1.0),
        };
        Self {
            position: l.position.extend(kind).to_array(),
            direction: l
                .direction
                .normalize_or(Vec3::NEG_Y)
                .extend(range)
                .to_array(),
            radiance: l
                .radiance
                .max(Vec3::ZERO)
                .extend(l.radius.max(0.0))
                .to_array(),
            params: [
                cos_outer,
                inv_cone,
                f32::from(u8::from(l.cast_shadows)),
                0.0,
            ],
        }
    }
}

/// The lighting the renderer draws with, CPU side.
pub(crate) struct LightingState {
    lights: Vec<Light>,
    environment: Environment,
    warned_cap: bool,
}

impl LightingState {
    pub fn new() -> Self {
        Self {
            lights: vec![Light::default_sun()],
            environment: Environment::default(),
            warned_cap: false,
        }
    }

    /// Replace the lights (the first [`MAX_LIGHTS`], warning once if there are more).
    pub fn set(&mut self, lights: &[Light], environment: &Environment) {
        if lights.len() > MAX_LIGHTS && !self.warned_cap {
            self.warned_cap = true;
            log::warn!(
                "{} lights given, the renderer draws at most {MAX_LIGHTS}: the rest are \
                 ignored (warned once)",
                lights.len()
            );
        }
        self.lights.clear();
        self.lights
            .extend_from_slice(&lights[..lights.len().min(MAX_LIGHTS)]);
        self.environment = *environment;
    }

    /// The exposure (a multiplier before tonemapping, which the denoiser's composite
    /// pass applies).
    pub fn exposure(&self) -> f32 {
        self.environment.exposure.max(0.0)
    }

    /// The header and light array for one frame. `frame` seeds the soft-shadow noise.
    pub fn encode(&self, frame: u32, out: &mut Vec<GpuLight>) -> GpuLightingHeader {
        out.clear();
        out.extend(self.lights.iter().map(GpuLight::from_light));
        let env = &self.environment;
        let sun = self
            .lights
            .iter()
            .position(|l| l.kind == LightType::Directional)
            .map_or(u32::MAX, |i| i as u32);
        GpuLightingHeader {
            zenith: env.zenith_color.extend(env.exposure.max(0.0)).to_array(),
            // w: the sky light's strength. Every shader term in which the sky *lights*
            // something reads it (hemisphere ambient, the sky seen by probe, reflection
            // and reference rays, rough reflections of the sky); camera rays drawing the
            // sky do not. So `sky_light: false` is one zero here.
            horizon: env
                .horizon_color
                .extend(sky_light_strength(env))
                .to_array(),
            ground: env.ground_color.extend(0.0).to_array(),
            ambient_sky: env.ambient_sky_color.extend(0.0).to_array(),
            ambient_ground: env.ambient_ground_color.extend(0.0).to_array(),
            info: [
                out.len() as u32,
                frame,
                sun,
                env.shadow_samples.clamp(1, MAX_SHADOW_SAMPLES),
            ],
        }
    }
}

/// The `env_horizon.w` the shaders get: the ambient intensity, or 0 without sky light.
#[must_use]
pub fn sky_light_strength(env: &Environment) -> f32 {
    if env.sky_light {
        env.ambient_intensity.max(0.0)
    } else {
        0.0
    }
}

/// One frame slot's lighting buffer (binding 5).
pub(crate) struct FrameLights {
    pub buffer: Buffer,
}

impl FrameLights {
    pub fn new(device: &Device, allocator: &GpuAllocator, slot: usize) -> Result<Self> {
        let buffer = Buffer::new(
            device,
            allocator,
            &format!("lights frame {slot}"),
            LIGHTING_BUFFER_SIZE as u64,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            // Written by the CPU every frame, read once by the GPU: host-visible, no
            // staging copy (like the per-instance data).
            MemoryLocation::CpuToGpu,
        )?;
        Ok(Self { buffer })
    }

    /// Write this frame's lighting. Only call after waiting on this slot's fence.
    pub fn write(&mut self, header: &GpuLightingHeader, lights: &[GpuLight]) -> Result<()> {
        self.buffer.write(0, std::slice::from_ref(header))?;
        self.buffer.write(size_of::<GpuLightingHeader>(), lights)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_structs_match_the_std430_layout() {
        assert_eq!(size_of::<GpuLight>(), 64);
        assert_eq!(size_of::<GpuLightingHeader>(), 96);
        assert_eq!(LIGHTING_BUFFER_SIZE, 96 + 256 * 64);
    }

    #[test]
    fn spot_light_encoding() {
        let l = Light {
            kind: LightType::Spot,
            position: Vec3::new(1.0, 2.0, 3.0),
            direction: Vec3::new(0.0, -2.0, 0.0), // normalized on the way
            radiance: Vec3::new(5.0, -1.0, 0.0),  // negative clamped
            range: 7.0,
            radius: 0.1,
            cos_inner: 0.9,
            cos_outer: 0.8,
            cast_shadows: true,
        };
        let g = GpuLight::from_light(&l);
        assert_eq!(g.position, [1.0, 2.0, 3.0, 2.0]);
        assert_eq!(g.direction, [0.0, -1.0, 0.0, 7.0]);
        assert_eq!(g.radiance, [5.0, 0.0, 0.0, 0.1]);
        assert_eq!(g.params[0], 0.8);
        assert!((g.params[1] - 10.0).abs() < 1e-3);
        assert_eq!(g.params[2], 1.0);
        // Directional: finite range, no cone.
        let sun = GpuLight::from_light(&Light::default_sun());
        assert_eq!(sun.position[3], 0.0);
        assert!(sun.direction[3].is_finite());
        assert_eq!(&sun.params[..2], &[-1.0, 1.0]);
    }

    #[test]
    fn sky_light_off_zeroes_the_sky_light_strength_only() {
        let mut state = LightingState::new();
        let mut out = Vec::new();
        let env = Environment {
            ambient_intensity: 0.35,
            ..Environment::default()
        };
        state.set(&[], &env);
        let lit = state.encode(0, &mut out);
        assert_eq!(lit.horizon[3], 0.35, "ambient intensity in horizon.w");
        state.set(
            &[],
            &Environment {
                sky_light: false,
                ..env
            },
        );
        let dark = state.encode(0, &mut out);
        assert_eq!(dark.horizon[3], 0.0, "no sky light at all");
        // The sky's colors (what camera rays show) and the exposure are untouched.
        assert_eq!(dark.horizon[..3], lit.horizon[..3]);
        assert_eq!(dark.zenith, lit.zenith);
        assert_eq!(dark.ground, lit.ground);
    }

    #[test]
    fn state_caps_lights_and_finds_the_sun() {
        let mut state = LightingState::new();
        let mut out = Vec::new();
        // Before any set_lighting: the default sun, drawn as the sky's sun disk.
        let header = state.encode(3, &mut out);
        assert_eq!(header.info, [1, 3, 0, DEFAULT_SHADOW_SAMPLES]);
        assert_eq!(header.zenith[3], 0.6, "exposure in zenith.w");

        let point = Light {
            kind: LightType::Point,
            ..Light::default_sun()
        };
        let mut many = vec![point; MAX_LIGHTS + 10];
        many[5] = Light::default_sun();
        state.set(&many, &Environment::default());
        let header = state.encode(0, &mut out);
        assert_eq!(out.len(), MAX_LIGHTS);
        assert_eq!(header.info[0], MAX_LIGHTS as u32);
        assert_eq!(header.info[2], 5, "first directional light");
        state.set(&[point], &Environment::default());
        assert_eq!(state.encode(0, &mut out).info[2], u32::MAX, "no sun disk");
        // Shadow samples are clamped to 1..=8.
        for (asked, used) in [(0, 1), (3, 3), (50, 8)] {
            let env = Environment {
                shadow_samples: asked,
                ..Environment::default()
            };
            state.set(&[point], &env);
            assert_eq!(state.encode(0, &mut out).info[3], used);
        }
    }
}
