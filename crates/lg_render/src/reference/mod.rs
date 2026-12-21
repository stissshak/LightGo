//! The reference path tracer (docs/learn/27-reference-path-tracer.md): a ground-truth
//! render mode to compare the real-time image against, at the same camera, with the same
//! scene, materials, lights, sky, exposure and tone mapping.
//!
//! ```text
//! reference_pt.comp   one path per pixel per frame (multi-bounce, NEE + MIS, Russian
//!                     roulette), averaged into an RGBA32F accumulation image while
//!                     nothing changes; the running mean goes into lit_base
//! denoise_composite   (denoiser off) tonemap(lit_base * exposure): the real-time path's
//!                     own tone mapping and exposure
//! post                anti-aliasing off, native scale (the accumulated sub-pixel
//!                     samples already anti-alias)
//! ```
//!
//! - [`ReferenceSettings`] (public): on/off, maximum bounces, sample cap, "diffuse
//!   indirect only". Apps map `lg_engine::RenderSettings` onto it.
//! - [`Accumulator`]: when the accumulated mean must start over (camera, scene or
//!   settings changed) and when to stop (sample cap).
//! - `math`: CPU copies of the sampling math, with tests.
//! - `pass`: the Vulkan side (pipeline, accumulation image, push constants).

pub mod math;
pub(crate) mod pass;

use std::hash::{Hash, Hasher};

use lg_math::Mat4;

/// The reference path tracer's settings, set with
/// [`crate::Renderer::set_reference_settings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReferenceSettings {
    /// Show the reference path tracer instead of the real-time image.
    pub enabled: bool,
    /// Maximum bounces of a path, 1..=[`MAX_DEPTH`]: 1 = direct light only (camera ->
    /// surface -> light), 2 = one bounce of indirect light, and so on. Russian roulette
    /// ends most paths long before a high limit; the limit is the only bias left.
    pub max_depth: u32,
    /// Stop after this many samples (paths) per pixel; 0 = never stop.
    pub max_samples: u32,
    /// Show only the diffuse indirect light at the first surface, as a white Lambertian
    /// surface would receive it: what the real-time "GI irradiance" debug view shows of
    /// the DDGI probes, so global illumination can be compared alone.
    pub diffuse_indirect_only: bool,
}

/// Default [`ReferenceSettings::max_depth`].
pub const DEFAULT_MAX_DEPTH: u32 = 8;
/// Largest [`ReferenceSettings::max_depth`].
pub const MAX_DEPTH: u32 = 64;

impl Default for ReferenceSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            max_depth: DEFAULT_MAX_DEPTH,
            max_samples: 0,
            diffuse_indirect_only: false,
        }
    }
}

impl ReferenceSettings {
    /// The same settings with out-of-range numbers clamped.
    #[must_use]
    pub fn sanitized(self) -> Self {
        Self {
            max_depth: self.max_depth.clamp(1, MAX_DEPTH),
            ..self
        }
    }
}

/// The on-screen label saying which renderer is shown (the client's top-right corner, the
/// editor's viewport): `REFERENCE 128 spp` (`/ cap` with a sample cap) in reference mode,
/// plus `| DIFFUSE INDIRECT` in the GI-only view; `REAL-TIME | DIFFUSE INDIRECT (DDGI)` for
/// the real-time GI view; `None` (no label) for the normal real-time image. `samples`:
/// [`crate::Renderer::reference_samples`] (`None` = reference mode off).
#[must_use]
pub fn render_mode_label(samples: Option<u32>, max_samples: u32, gi_view: bool) -> Option<String> {
    match (samples, gi_view) {
        (Some(spp), _) => {
            let cap = if max_samples > 0 {
                format!(" / {max_samples}")
            } else {
                String::new()
            };
            let gi = if gi_view { " | DIFFUSE INDIRECT" } else { "" };
            Some(format!("REFERENCE {spp}{cap} spp{gi}"))
        }
        (None, true) => Some("REAL-TIME | DIFFUSE INDIRECT (DDGI)".to_owned()),
        (None, false) => None,
    }
}

/// Everything the accumulated image depends on. A frame whose key differs from the
/// previous one starts the average over (sample 0).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AccumulationKey {
    /// Camera -> world (the camera's transform).
    pub inv_view: Mat4,
    /// The (unjittered) projection.
    pub proj: Mat4,
    /// Traced pixels.
    pub size: [u32; 2],
    pub max_depth: u32,
    pub diffuse_indirect_only: bool,
    /// [`SceneHasher`] digest of the geometry, instance overrides and lights.
    pub scene: u64,
}

/// Camera matrices closer than this (largest element difference) count as unchanged:
/// a still camera recomputed from the same pose every frame may differ in the last bit,
/// and that must not throw away minutes of samples. 1e-5 of a meter or of a rotation
/// matrix element is far below a pixel.
pub const CAMERA_EPSILON: f32 = 1e-5;

impl AccumulationKey {
    /// Same image? (scene and settings exactly, the camera within [`CAMERA_EPSILON`]).
    #[must_use]
    pub fn same_image(&self, other: &Self) -> bool {
        let close = |a: &Mat4, b: &Mat4| {
            a.to_cols_array()
                .iter()
                .zip(b.to_cols_array())
                .all(|(x, y)| (x - y).abs() <= CAMERA_EPSILON)
        };
        self.size == other.size
            && self.max_depth == other.max_depth
            && self.diffuse_indirect_only == other.diffuse_indirect_only
            && self.scene == other.scene
            && close(&self.inv_view, &other.inv_view)
            && close(&self.proj, &other.proj)
    }
}

/// What one reference frame does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReferenceFrame {
    /// Samples already in the accumulation image (0 = start over: the shader ignores
    /// the old contents). Also the index of this frame's sample in the QMC sequence.
    pub sample_index: u32,
    /// Trace a new sample (false once the sample cap is reached: the shader then only
    /// copies the mean out, `pass::FLAG_RESOLVE_ONLY`).
    pub trace: bool,
    /// The average restarted this frame.
    pub reset: bool,
}

/// The progressive accumulation's state: the key of the image in the accumulation
/// buffer and how many samples it holds.
#[derive(Debug, Default)]
pub struct Accumulator {
    key: Option<AccumulationKey>,
    samples: u32,
}

impl Accumulator {
    /// Decide this frame: restart if `key` differs from the accumulated image's, trace
    /// unless `max_samples` (0 = no cap) are already there. Call [`Accumulator::commit`]
    /// once the frame is submitted.
    pub fn begin(&mut self, key: AccumulationKey, max_samples: u32) -> ReferenceFrame {
        let reset = !self.key.is_some_and(|k| k.same_image(&key));
        if reset {
            self.key = Some(key);
            self.samples = 0;
        }
        ReferenceFrame {
            sample_index: self.samples,
            trace: max_samples == 0 || self.samples < max_samples,
            reset,
        }
    }

    /// `frame` was submitted: its sample is in the image now.
    pub fn commit(&mut self, frame: &ReferenceFrame) {
        if frame.trace {
            self.samples = self.samples.saturating_add(1);
        }
    }

    /// Forget the image (the accumulation buffer was recreated).
    pub fn invalidate(&mut self) {
        self.key = None;
        self.samples = 0;
    }

    /// Samples per pixel accumulated so far.
    #[must_use]
    pub fn samples(&self) -> u32 {
        self.samples
    }
}

/// Digest of what the reference image shows besides the camera: the TLAS instances
/// (mesh + transform), each instance's material overrides, and the lights and sky.
/// Values that do not change the accumulated *radiance* are left out on purpose:
/// exposure (applied after accumulation, in the composite: changing it keeps the
/// samples), the frame counter (noise seed of the real-time path), the real-time shadow
/// sample count, motion matrices (the transforms already say where things are).
#[derive(Default)]
pub(crate) struct SceneHasher(std::collections::hash_map::DefaultHasher);

impl SceneHasher {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Floats by their bits (so -0.0 != 0.0 and NaN == NaN: only "did it change" matters).
    pub fn floats(&mut self, values: &[f32]) {
        for v in values {
            v.to_bits().hash(&mut self.0);
        }
    }

    pub fn u32s(&mut self, values: &[u32]) {
        values.hash(&mut self.0);
    }

    /// One TLAS instance: its mesh (custom index) and 3x4 transform.
    pub fn instance(&mut self, mesh: u32, transform: &[f32; 12]) {
        self.u32s(&[mesh]);
        self.floats(transform);
    }

    /// One instance's material overrides (`GpuInstanceData` without its motion rows).
    pub fn instance_data(&mut self, data: &crate::dynamic::GpuInstanceData) {
        for v in [
            data.tint,
            data.color_override,
            data.surface_override,
            data.emissive_override,
        ] {
            self.floats(&v);
        }
    }

    /// The lighting buffer's header (without exposure, frame counter and shadow sample
    /// count) and its lights.
    pub fn lighting(
        &mut self,
        header: &crate::lights::GpuLightingHeader,
        lights: &[crate::lights::GpuLight],
    ) {
        self.floats(&header.zenith[..3]);
        for v in [
            header.horizon,
            header.ground,
            header.ambient_sky,
            header.ambient_ground,
        ] {
            self.floats(&v);
        }
        self.u32s(&[header.info[0], header.info[2]]);
        for l in lights {
            for v in [l.position, l.direction, l.radiance, l.params] {
                self.floats(&v);
            }
        }
    }

    /// The digest.
    #[must_use]
    pub fn finish(&self) -> u64 {
        self.0.finish()
    }
}

#[cfg(test)]
mod tests {
    use lg_math::Vec3;

    use super::*;
    use crate::lights::{GpuLight, GpuLightingHeader};

    fn key() -> AccumulationKey {
        AccumulationKey {
            inv_view: Mat4::from_translation(Vec3::new(1.0, 2.0, 3.0)),
            proj: crate::denoise::math::projection(1.2, 16.0 / 9.0),
            size: [1280, 720],
            max_depth: 8,
            diffuse_indirect_only: false,
            scene: 42,
        }
    }

    #[test]
    fn samples_accumulate_while_nothing_changes() {
        let mut acc = Accumulator::default();
        for i in 0..5 {
            let f = acc.begin(key(), 0);
            assert_eq!(f.sample_index, i);
            assert_eq!(f.reset, i == 0);
            assert!(f.trace);
            acc.commit(&f);
        }
        assert_eq!(acc.samples(), 5);
    }

    #[test]
    fn any_change_restarts_the_average() {
        let changes: [fn(&mut AccumulationKey); 6] = [
            |k| k.inv_view = Mat4::from_translation(Vec3::new(1.0, 2.0, 3.01)),
            |k| k.proj = crate::denoise::math::projection(1.3, 16.0 / 9.0),
            |k| k.size = [1280, 721],
            |k| k.max_depth = 3,
            |k| k.diffuse_indirect_only = true,
            |k| k.scene = 43,
        ];
        for change in changes {
            let mut acc = Accumulator::default();
            for _ in 0..3 {
                let f = acc.begin(key(), 0);
                acc.commit(&f);
            }
            let mut k = key();
            change(&mut k);
            let f = acc.begin(k, 0);
            assert!(f.reset && f.sample_index == 0, "{k:?}");
        }
    }

    #[test]
    fn last_bit_camera_noise_keeps_the_samples() {
        let mut acc = Accumulator::default();
        let f = acc.begin(key(), 0);
        acc.commit(&f);
        let mut k = key();
        k.inv_view.w_axis.x += 1e-7;
        let f = acc.begin(k, 0);
        assert!(!f.reset && f.sample_index == 1);
    }

    #[test]
    fn the_sample_cap_stops_tracing_without_losing_the_image() {
        let mut acc = Accumulator::default();
        for _ in 0..10 {
            let f = acc.begin(key(), 4);
            acc.commit(&f);
        }
        assert_eq!(acc.samples(), 4);
        let f = acc.begin(key(), 4);
        assert!(!f.trace && !f.reset && f.sample_index == 4);
        // Raising the cap continues where it stopped; 0 = no cap.
        assert!(acc.begin(key(), 8).trace);
        assert!(acc.begin(key(), 0).trace);
        // Invalidating (image recreated) starts over.
        acc.invalidate();
        assert!(acc.begin(key(), 4).reset);
    }

    #[test]
    fn exposure_and_frame_counter_do_not_change_the_scene_digest() {
        let header = GpuLightingHeader {
            zenith: [0.1, 0.2, 0.6, 0.6],
            info: [1, 7, 0, 2],
            ..GpuLightingHeader::default()
        };
        let light = GpuLight {
            position: [0.0, 3.0, 0.0, 1.0],
            radiance: [5.0, 5.0, 5.0, 0.1],
            ..GpuLight::default()
        };
        let digest = |h: &GpuLightingHeader, l: &GpuLight| {
            let mut s = SceneHasher::new();
            s.lighting(h, std::slice::from_ref(l));
            s.finish()
        };
        let base = digest(&header, &light);
        let mut other = header;
        other.zenith[3] = 2.0; // exposure
        other.info[1] = 8; // frame counter
        other.info[3] = 8; // real-time shadow samples
        assert_eq!(digest(&other, &light), base);
        let mut moved = light;
        moved.position[1] = 3.5;
        assert_ne!(digest(&header, &moved), base);
        let mut sky = header;
        sky.horizon[0] = 0.9;
        assert_ne!(digest(&sky, &light), base);
    }

    #[test]
    fn render_mode_labels() {
        assert_eq!(render_mode_label(None, 0, false), None);
        assert_eq!(
            render_mode_label(Some(37), 0, false).as_deref(),
            Some("REFERENCE 37 spp")
        );
        assert_eq!(
            render_mode_label(Some(64), 1024, true).as_deref(),
            Some("REFERENCE 64 / 1024 spp | DIFFUSE INDIRECT")
        );
        assert!(render_mode_label(None, 0, true).unwrap().contains("DDGI"));
    }

    #[test]
    fn settings_are_sanitized() {
        let s = ReferenceSettings {
            max_depth: 0,
            ..ReferenceSettings::default()
        }
        .sanitized();
        assert_eq!(s.max_depth, 1);
        let s = ReferenceSettings {
            max_depth: 1000,
            ..ReferenceSettings::default()
        }
        .sanitized();
        assert_eq!(s.max_depth, MAX_DEPTH);
    }
}
