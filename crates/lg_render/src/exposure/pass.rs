//! The Vulkan side of auto exposure: the state buffer (G-buffer set binding 14), the
//! `exposure_adapt.comp` pipeline, and small per-frame-slot readback buffers.
//!
//! **One state buffer, not one per frame in flight.** Like the denoiser's images, every
//! frame's passes run in submission order on one queue, and each frame starts with a
//! barrier on the previous frame's compute and transfer work
//! (`record_frame_start_barrier`). So frame N+1's composite sees the exposure frame N's
//! adapt pass wrote, and frame N+1's adapt pass cannot overwrite it before frame N's copy
//! read it.
//!
//! **Readback without stalls.** After adapting, 16 bytes (exposure, EV, target, metered)
//! are copied into this frame slot's host-visible buffer. The CPU reads that buffer only
//! after waiting for the slot's fence, which it does anyway before reusing the slot: the
//! numbers are two frames old and nobody ever waits for them.

use anyhow::Result;
use ash::vk;

use super::ExposureReadout;
use super::math::HISTOGRAM_BINS;
use crate::trace_pass::create_compute;
use crate::vulkan::device::Device;
use crate::vulkan::memory::{Buffer, GpuAllocator, MemoryLocation};
use crate::vulkan::shader;

/// Bytes of the state before the histogram: four floats.
const STATE_HEADER_BYTES: u64 = 16;
/// Whole buffer: header + 64 uint bins (`ExposureState` in `gbuffer.glsl`).
pub const STATE_BYTES: u64 = STATE_HEADER_BYTES + 4 * HISTOGRAM_BINS as u64;

/// `flags` bit: jump to the target (first Auto frame, new level).
pub const FLAG_RESET: u32 = 1;
/// `flags` bit: keep the EV (reference mode).
pub const FLAG_FROZEN: u32 = 2;

/// Push constants of `exposure_adapt.comp` (std430, 48 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ExposurePush {
    pub dt: f32,
    pub exposure: f32,
    pub compensation: f32,
    pub min_ev: f32,
    pub max_ev: f32,
    pub speed_up: f32,
    pub speed_down: f32,
    pub low_percent: f32,
    pub high_percent: f32,
    pub flags: u32,
}

impl ExposurePush {
    pub const SIZE: u32 = 48;

    /// Serialize in the shader's layout (no `unsafe` casting).
    #[must_use]
    pub fn to_bytes(self) -> Vec<u8> {
        [
            self.dt,
            self.exposure,
            self.compensation,
            self.min_ev,
            self.max_ev,
            self.speed_up,
            self.speed_down,
            self.low_percent,
            self.high_percent,
        ]
        .iter()
        .flat_map(|f| f.to_ne_bytes())
        .chain(self.flags.to_ne_bytes())
        .chain([0u8; 8])
        .collect()
    }
}

pub struct ExposurePass {
    device: ash::Device,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    /// The GPU state (`ExposureState`).
    pub state: Buffer,
    /// One per frame in flight: a copy of the state header, read by the CPU after the
    /// slot's fence.
    readbacks: Vec<Buffer>,
    /// The slot's readback holds a value (its last frame ran the adapt pass), and whether
    /// that frame was frozen.
    written: Vec<Option<bool>>,
}

impl ExposurePass {
    /// `gbuffer_layout`: the denoiser's set layout (the state is its binding 14).
    pub fn new(
        device: &Device,
        allocator: &GpuAllocator,
        gbuffer_layout: vk::DescriptorSetLayout,
        frames_in_flight: usize,
    ) -> Result<Self> {
        let d = &device.device;
        // Initial state: exposure 1, EV 0, an empty histogram. Never shown: the first
        // Auto frame applies the manual exposure and resets (see `Renderer`).
        let mut words = vec![0u32; STATE_BYTES as usize / 4];
        words[0] = 1.0f32.to_bits();
        let state = Buffer::new_with_data(
            device,
            allocator,
            "exposure state",
            &words,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC,
        )?;
        let readbacks = (0..frames_in_flight)
            .map(|i| {
                Buffer::new(
                    device,
                    allocator,
                    &format!("exposure readback {i}"),
                    STATE_HEADER_BYTES,
                    vk::BufferUsageFlags::TRANSFER_DST,
                    MemoryLocation::GpuToCpu,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let mut this = Self {
            device: d.clone(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            state,
            readbacks,
            written: vec![None; frames_in_flight],
        };
        let push = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .offset(0)
            .size(ExposurePush::SIZE)];
        let layouts = [gbuffer_layout];
        // SAFETY: valid device and create info; stored in `this` at once so `Drop` cleans
        // up if the pipeline fails.
        this.pipeline_layout = unsafe {
            d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&push),
                None,
            )
        }?;
        this.pipeline = create_compute(
            d,
            this.pipeline_layout,
            shader::EXPOSURE_ADAPT_COMP,
            "exposure_adapt.comp",
        )?;
        Ok(this)
    }

    /// Record the adapt pass and the readback copy into `slot`'s buffer. Call after the
    /// composite and a compute barrier (the histogram must be complete).
    pub fn record(
        &mut self,
        cmd: vk::CommandBuffer,
        gbuffer_set: vk::DescriptorSet,
        push: &ExposurePush,
        slot: usize,
    ) {
        let bytes = push.to_bytes();
        let d = &self.device;
        // The copy waits for the shader's write; the host read waits for the copy (made
        // available to the host before the fence signals, which the CPU waits on).
        let to_copy = [vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COPY)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)];
        let to_host = [vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COPY)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::HOST)
            .dst_access_mask(vk::AccessFlags2::HOST_READ)];
        let region = [vk::BufferCopy::default().size(STATE_HEADER_BYTES)];
        // SAFETY: `cmd` is recording; pipeline, layout and set are valid and compatible
        // (the set has the layout this pipeline layout was made with, and its binding 14
        // points at `self.state`); both buffers outlive the submission (owned by `self`,
        // dropped only after the device is idle) and the region fits in both.
        unsafe {
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            d.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline_layout,
                0,
                &[gbuffer_set],
                &[],
            );
            d.cmd_push_constants(
                cmd,
                self.pipeline_layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &bytes,
            );
            d.cmd_dispatch(cmd, 1, 1, 1);
            d.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().memory_barriers(&to_copy),
            );
            d.cmd_copy_buffer(cmd, self.state.buffer, self.readbacks[slot].buffer, &region);
            d.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().memory_barriers(&to_host),
            );
        }
        self.written[slot] = Some(push.flags & FLAG_FROZEN != 0);
    }

    /// The state `slot`'s last adapt pass copied out. Only after waiting for the slot's
    /// fence (the copy is finished and visible to the host then).
    pub fn read(&mut self, slot: usize) -> Option<ExposureReadout> {
        let frozen = self.written[slot].take()?;
        let bytes = self.readbacks[slot].mapped()?;
        let f = |i: usize| f32::from_ne_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap_or([0; 4]));
        Some(ExposureReadout {
            exposure: f(0),
            ev: f(1),
            target_ev: f(2),
            metered_ev: f(3),
            frozen,
        })
    }
}

impl Drop for ExposurePass {
    fn drop(&mut self) {
        // SAFETY: the Renderer waits for the device to be idle before dropping. Null
        // handles (failed construction) are ignored. The buffers drop themselves.
        unsafe {
            self.device.destroy_pipeline(self.pipeline, None);
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_constants_match_glsl_layout() {
        let push = ExposurePush {
            dt: 0.016,
            exposure: 0.6,
            compensation: 0.5,
            min_ev: -2.0,
            max_ev: 1.0,
            speed_up: 3.0,
            speed_down: 1.0,
            low_percent: 50.0,
            high_percent: 90.0,
            flags: FLAG_RESET | FLAG_FROZEN,
        };
        let bytes = push.to_bytes();
        assert_eq!(bytes.len(), ExposurePush::SIZE as usize);
        let u = |o: usize| u32::from_ne_bytes(bytes[o..o + 4].try_into().unwrap());
        let f = |o: usize| f32::from_bits(u(o));
        assert_eq!((f(0), f(4), f(8)), (0.016, 0.6, 0.5));
        assert_eq!((f(12), f(16), f(20), f(24)), (-2.0, 1.0, 3.0, 1.0));
        assert_eq!((f(28), f(32)), (50.0, 90.0));
        assert_eq!(u(36), 3);
        // The GLSL block lists the same fields in this order.
        let glsl = include_str!("../../../../shaders/exposure_adapt.comp");
        let block = &glsl[glsl.find("uniform ExposurePush").unwrap()..];
        let block = &block[..block.find("} pc;").unwrap()];
        let names: Vec<&str> = block
            .lines()
            .filter(|l| l.contains(';'))
            .filter_map(|l| l.split(';').next()?.split_whitespace().nth(1))
            .collect();
        assert_eq!(
            names,
            [
                "dt",
                "exposure",
                "compensation",
                "min_ev",
                "max_ev",
                "speed_up",
                "speed_down",
                "low_percent",
                "high_percent",
                "flags",
                "pad0",
                "pad1"
            ]
        );
        assert!(glsl.contains(&format!("EXPOSURE_FLAG_RESET = {FLAG_RESET}u;")));
        assert!(glsl.contains(&format!("EXPOSURE_FLAG_FROZEN = {FLAG_FROZEN}u;")));
    }

    #[test]
    fn state_buffer_matches_gbuffer_glsl() {
        let glsl = include_str!("../../../../shaders/gbuffer.glsl");
        let line = glsl
            .lines()
            .find(|l| l.contains("binding = 14,"))
            .expect("exposure binding 14");
        assert!(line.contains("buffer ExposureState"), "{line}");
        assert!(glsl.contains(&format!("uint exposure_histogram[{HISTOGRAM_BINS}];")));
        assert_eq!(STATE_BYTES, 16 + 256);
    }
}
