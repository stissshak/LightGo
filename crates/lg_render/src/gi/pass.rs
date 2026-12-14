//! The Vulkan side of DDGI: the probe atlases and buffers, the per-frame parameter
//! buffer, and the CPU state that decides what each frame does (reset? which probes?).
//!
//! **Where the passes live.** The GI compute pipelines share the trace pass's pipeline
//! layout and descriptor sets (`trace_pass.rs`): `gi_trace.comp` *is* scene shading (it
//! includes `scene_shading.glsl` to shade its hits), so it needs the TLAS, meshes,
//! materials, lights and textures exactly like the shading pass; giving all GI shaders
//! the same layout means one set per frame binds everything. The probe resources are
//! bindings 6-12 of set 0 (`gi_common.glsl`).
//!
//! **Sizes.** The atlases are allocated once for [`MAX_PROBES`] probes (about 10 MB for
//! both), so changing the volume never reallocates them or rewrites descriptor sets: a
//! new grid only clears them. The ray buffer holds one frame's [`math::RAY_BUDGET`] rays.
//!
//! **Layouts.** Like the denoiser's images, the atlases live in GENERAL forever: written
//! as storage images by the update passes, sampled (bilinear) by the lookups, cleared by
//! transfers on a reset. GENERAL allows all three.

use anyhow::{Context, Result};
use ash::vk;

use super::math::{self, AtlasLayout, RAY_BUDGET};
use super::{GiSettings, GiVolumeDesc, MAX_PROBES};
use crate::vulkan::device::Device;
use crate::vulkan::memory::{Buffer, GpuAllocator, Image, MemoryLocation, one_time_submit};
use crate::vulkan::swapchain::color_subresource_range;

/// Irradiance atlas texels: RGB irradiance (HDR, so float), A unused.
pub const IRRADIANCE_FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;
/// Distance atlas texels: mean distance, mean squared distance. Half floats: distances
/// are clamped to a few meters (2 x spacing), squared well inside f16 range.
pub const DISTANCE_FORMAT: vk::Format = vk::Format::R16G16_SFLOAT;

/// `GiParams` in `gi_common.glsl` (std140 uniform block, only 16-byte vectors).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct GpuGiParams {
    /// xyz: probe (0, 0, 0); w: 1 = GI on.
    pub origin: [f32; 4],
    /// xyz: spacing; w: max stored ray distance.
    pub spacing: [f32; 4],
    /// xyz: probe counts; w: total.
    pub counts: [u32; 4],
    /// x: rays per probe, y: first probe of the batch, z: batch size, w: frame.
    pub update: [u32; 4],
    /// x: hysteresis, y: normal bias, z: view bias, w: intensity.
    pub params: [f32; 4],
    /// x: debug view (1 = irradiance only), y: probe sphere radius, z: relocate (1/0),
    /// w: edge fade distance.
    pub params2: [f32; 4],
    /// Columns of this frame's random ray rotation (w unused).
    pub rotation: [[f32; 4]; 3],
    /// x: probes per atlas row, y: rows of probes (the atlas sizes follow).
    pub atlas: [u32; 4],
}

/// The probe atlases and buffers (one set, shared by all frames: every GI pass of frame
/// N runs before any of frame N+1, in queue order, behind the frame-start barrier).
pub(crate) struct GiResources {
    pub irradiance: Image,
    pub distance: Image,
    /// vec4 per probe: relocation offset xyz, state w.
    pub probes: Buffer,
    /// vec4 per traced ray: radiance rgb, hit distance a.
    pub rays: Buffer,
    /// One parameter buffer per frame in flight (written by the CPU every frame).
    pub params: Vec<Buffer>,
    pub layout: AtlasLayout,
}

impl GiResources {
    pub fn new(
        instance: &ash::Instance,
        device: &Device,
        allocator: &GpuAllocator,
        frames_in_flight: usize,
    ) -> Result<Self> {
        check_formats(instance, device)?;
        let layout = math::atlas_layout(MAX_PROBES);
        let usage = vk::ImageUsageFlags::STORAGE
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_DST;
        let extent = |(width, height)| vk::Extent2D { width, height };
        let irradiance = Image::new_2d(
            device,
            allocator,
            "GI irradiance atlas",
            extent(layout.irradiance),
            IRRADIANCE_FORMAT,
            usage,
        )?;
        let distance = Image::new_2d(
            device,
            allocator,
            "GI distance atlas",
            extent(layout.distance),
            DISTANCE_FORMAT,
            usage,
        )?;
        let probes = Buffer::new(
            device,
            allocator,
            "GI probe data",
            u64::from(MAX_PROBES) * 16,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
            MemoryLocation::GpuOnly,
        )?;
        let rays = Buffer::new(
            device,
            allocator,
            "GI ray results",
            u64::from(RAY_BUDGET) * 16,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            MemoryLocation::GpuOnly,
        )?;
        let params = (0..frames_in_flight)
            .map(|i| {
                Buffer::new(
                    device,
                    allocator,
                    &format!("GI params frame {i}"),
                    size_of::<GpuGiParams>() as u64,
                    vk::BufferUsageFlags::UNIFORM_BUFFER,
                    // Written by the CPU every frame, read once: host-visible, no staging
                    // (like the lights buffer).
                    MemoryLocation::CpuToGpu,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let this = Self {
            irradiance,
            distance,
            probes,
            rays,
            params,
            layout,
        };
        // UNDEFINED -> GENERAL once, and everything zeroed (= "fresh" probes, no light).
        one_time_submit(device, |cmd| {
            let d = &device.device;
            let to_general: Vec<_> = [this.irradiance.image, this.distance.image]
                .iter()
                .map(|&image| {
                    vk::ImageMemoryBarrier2::default()
                        .src_stage_mask(vk::PipelineStageFlags2::NONE)
                        .src_access_mask(vk::AccessFlags2::NONE)
                        .dst_stage_mask(vk::PipelineStageFlags2::CLEAR)
                        .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .image(image)
                        .subresource_range(color_subresource_range())
                })
                .collect();
            // SAFETY: `cmd` is recording; the image barriers match the images' state.
            unsafe {
                d.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default().image_memory_barriers(&to_general),
                );
            }
            this.record_clear(d, cmd);
        })
        .context("failed to initialize the GI atlases")?;
        Ok(this)
    }

    /// Record "forget every probe": wait for earlier compute work on the atlases (last
    /// frame's lookups read them), zero both atlases and the probe data (offsets 0, state
    /// FRESH), then make the zeros visible to this frame's compute passes.
    pub fn record_clear(&self, d: &ash::Device, cmd: vk::CommandBuffer) {
        let before = [vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::ALL_TRANSFER)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)];
        let after = [vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::ALL_TRANSFER)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(
                vk::AccessFlags2::SHADER_SAMPLED_READ
                    | vk::AccessFlags2::SHADER_STORAGE_READ
                    | vk::AccessFlags2::SHADER_STORAGE_WRITE,
            )];
        let zero = vk::ClearColorValue { uint32: [0; 4] };
        // SAFETY: `cmd` is recording; the images are in GENERAL with TRANSFER_DST usage,
        // the buffer has TRANSFER_DST usage; all outlive the submission.
        unsafe {
            d.cmd_pipeline_barrier2(cmd, &vk::DependencyInfo::default().memory_barriers(&before));
            for image in [self.irradiance.image, self.distance.image] {
                d.cmd_clear_color_image(
                    cmd,
                    image,
                    vk::ImageLayout::GENERAL,
                    &zero,
                    &[color_subresource_range()],
                );
            }
            d.cmd_fill_buffer(cmd, self.probes.buffer, 0, vk::WHOLE_SIZE, 0);
            d.cmd_pipeline_barrier2(cmd, &vk::DependencyInfo::default().memory_barriers(&after));
        }
    }
}

/// The formats must work as storage images (written) and be filterable (bilinear
/// lookups). Every desktop GPU we target supports both; check for a clear error.
fn check_formats(instance: &ash::Instance, device: &Device) -> Result<()> {
    for format in [IRRADIANCE_FORMAT, DISTANCE_FORMAT] {
        // SAFETY: plain query on a valid physical device.
        let props =
            unsafe { instance.get_physical_device_format_properties(device.physical, format) };
        let needed = vk::FormatFeatureFlags::STORAGE_IMAGE
            | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR
            | vk::FormatFeatureFlags::TRANSFER_DST;
        anyhow::ensure!(
            props.optimal_tiling_features.contains(needed),
            "GPU does not support {format:?} as a filterable storage image (DDGI atlases)"
        );
    }
    Ok(())
}

/// What one frame does for GI (see [`GiState::frame`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GiFrame {
    /// The shader parameters (written even with GI off: `origin.w = 0` turns lookups off).
    pub params: GpuGiParams,
    /// Probes to update `(first, count)` and rays per probe; `None` = no GI passes.
    pub batch: Option<(u32, u32, u32)>,
    /// Clear the atlases and probe data first.
    pub reset: bool,
}

/// CPU-side GI state: the settings, the grid the atlases currently hold, the rotating
/// batch cursor, and how long ago the last reset was.
#[derive(Debug, Default)]
pub(crate) struct GiState {
    settings: GiSettings,
    /// The grid the atlases hold (`None`: nothing valid, reset before the next update).
    applied: Option<GiVolumeDesc>,
    /// First probe of the next batch.
    cursor: u32,
    /// Probe updates since the last reset (all probes together), for relocation.
    updates: u64,
    /// Frames rendered with GI (seeds the random ray rotation).
    frame: u32,
    warned_invalid: bool,
}

impl GiState {
    pub fn set(&mut self, settings: &GiSettings) {
        self.settings = *settings;
    }

    pub fn settings(&self) -> GiSettings {
        self.settings
    }

    /// Throw the probes away (a new level: the old light means nothing there).
    pub fn invalidate(&mut self) {
        self.applied = None;
    }

    /// Decide this frame: parameters, batch, reset. `debug_irradiance`: the "GI
    /// irradiance" debug view is on.
    pub fn frame(&mut self, debug_irradiance: bool, layout: AtlasLayout) -> GiFrame {
        let s = self.settings;
        let mut params = GpuGiParams {
            params2: [f32::from(u8::from(debug_irradiance)), 0.0, 0.0, 1.0],
            atlas: [layout.per_row, layout.rows, 0, 0],
            ..GpuGiParams::default()
        };
        let v = s.volume;
        if !s.enabled || !v.is_valid() {
            if s.enabled && !self.warned_invalid {
                self.warned_invalid = true;
                log::warn!("GI volume {v:?} is not usable (too many probes?): GI is off");
            }
            // Off: nothing stored stays valid (the scene may change meanwhile).
            self.applied = None;
            return GiFrame {
                params,
                batch: None,
                reset: false,
            };
        }
        let reset = !self.applied.is_some_and(|a| a.same_grid(&v));
        if reset {
            log::info!(
                "GI probe volume: {}x{}x{} = {} probes, spacing {:.2} m, origin {:.2}",
                v.counts[0],
                v.counts[1],
                v.counts[2],
                v.probe_count(),
                v.spacing.max_element(),
                v.origin
            );
            self.applied = Some(v);
            self.cursor = 0;
            self.updates = 0;
        }
        let total = v.probe_count();
        let rays = math::effective_rays(v.rays_per_probe, s.rays_per_probe);
        let (first, count) = math::batch(total, rays, self.cursor);
        self.cursor = (first + count) % total;
        let relocate = self.updates < u64::from(math::RELOCATION_UPDATES) * u64::from(total);
        self.updates += u64::from(count);
        self.frame = self.frame.wrapping_add(1);
        let rotation = math::random_rotation(self.frame);
        let col = |c: lg_math::Vec3| [c.x, c.y, c.z, 0.0];
        let max_spacing = v.spacing.max_element();
        let min_spacing = v.spacing.min_element();
        params.origin = [v.origin.x, v.origin.y, v.origin.z, 1.0];
        // Distances beyond two cells never decide a visibility test.
        params.spacing = [v.spacing.x, v.spacing.y, v.spacing.z, 2.0 * max_spacing];
        params.counts = [v.counts[0], v.counts[1], v.counts[2], total];
        params.update = [rays, first, count, self.frame];
        params.params = [
            v.hysteresis.clamp(0.0, 0.995),
            v.normal_bias.max(0.0),
            v.view_bias.max(0.0),
            v.intensity.max(0.0),
        ];
        params.params2 = [
            params.params2[0],
            if s.show_probes {
                (0.12 * min_spacing).clamp(0.05, 0.3)
            } else {
                0.0
            },
            f32::from(u8::from(relocate)),
            0.5 * max_spacing,
        ];
        params.rotation = [
            col(rotation.x_axis),
            col(rotation.y_axis),
            col(rotation.z_axis),
        ];
        GiFrame {
            params,
            batch: Some((first, count, rays)),
            reset,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_match_the_std140_block() {
        // 10 vec4s: origin, spacing, counts, update, params, params2, rotation[3], atlas.
        assert_eq!(size_of::<GpuGiParams>(), 10 * 16);
        assert_eq!(std::mem::offset_of!(GpuGiParams, update), 48);
        assert_eq!(std::mem::offset_of!(GpuGiParams, params2), 80);
        assert_eq!(std::mem::offset_of!(GpuGiParams, rotation), 96);
        assert_eq!(std::mem::offset_of!(GpuGiParams, atlas), 144);
    }

    const LAYOUT: AtlasLayout = AtlasLayout {
        per_row: 91,
        rows: 91,
        irradiance: (910, 910),
        distance: (910, 910),
    };

    #[test]
    fn layout_constant_matches() {
        assert_eq!(LAYOUT, math::atlas_layout(MAX_PROBES));
    }

    #[test]
    fn state_resets_on_new_grids_and_rotates_batches() {
        let mut state = GiState::default();
        // Off: lookups off, no passes.
        let f = state.frame(false, LAYOUT);
        assert_eq!((f.params.origin[3], f.batch, f.reset), (0.0, None, false));
        let volume = GiVolumeDesc {
            counts: [40, 8, 30], // 9600 > MAX_PROBES: unusable
            ..GiVolumeDesc::default()
        };
        state.set(&GiSettings {
            enabled: true,
            volume,
            ..GiSettings::default()
        });
        assert_eq!(state.frame(false, LAYOUT).batch, None);
        // 4096 probes x 128 rays = 2 frames for a full update.
        let volume = GiVolumeDesc {
            counts: [32, 4, 32],
            ..GiVolumeDesc::default()
        };
        state.set(&GiSettings {
            enabled: true,
            volume,
            rays_per_probe: 256,
            show_probes: true,
        });
        let f = state.frame(true, LAYOUT);
        assert!(f.reset);
        assert_eq!(f.batch, Some((0, 2048, 128)));
        assert_eq!(f.params.origin[3], 1.0);
        assert_eq!(f.params.counts, [32, 4, 32, 4096]);
        assert_eq!(f.params.params2[0], 1.0, "debug view");
        assert!(f.params.params2[1] > 0.0, "probe spheres");
        assert_eq!(f.params.params2[2], 1.0, "relocating after a reset");
        let f2 = state.frame(false, LAYOUT);
        assert!(!f2.reset);
        assert_eq!(f2.batch, Some((2048, 2048, 128)));
        assert_ne!(f.params.rotation, f2.params.rotation);
        assert_eq!(state.frame(false, LAYOUT).batch, Some((0, 2048, 128)));
        // Tuning keeps the probes; moving the grid resets them.
        state.set(&GiSettings {
            enabled: true,
            volume: GiVolumeDesc {
                intensity: 2.0,
                ..volume
            },
            ..GiSettings::default()
        });
        assert!(!state.frame(false, LAYOUT).reset);
        state.invalidate();
        assert!(state.frame(false, LAYOUT).reset);
        // Relocation stops after enough updates per probe.
        for _ in 0..(2 * math::RELOCATION_UPDATES) {
            state.frame(false, LAYOUT);
        }
        assert_eq!(state.frame(false, LAYOUT).params.params2[2], 0.0);
    }
}
