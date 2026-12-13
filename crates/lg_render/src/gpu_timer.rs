//! GPU time of the ray tracing dispatch, measured with timestamp queries.
//!
//! Why not just FPS? With vsync, or when the compositor paces the swapchain, the frame
//! rate says how often the *display* takes frames, not how long the GPU worked on one. A
//! **timestamp query** asks the GPU itself to write its clock into a query pool when it
//! reaches a point in the command buffer; the difference of two timestamps (times
//! `timestampPeriod` nanoseconds per tick) is the GPU time between them.
//!
//! One pair of queries per frame in flight: a slot's results are read right after its
//! fence wait (so they are certainly available), then the pair is reset and rewritten by
//! the slot's new command buffer.

use std::time::Duration;

use anyhow::Result;
use ash::vk;

use crate::vulkan::device::Device;

pub(crate) struct GpuTimer {
    device: ash::Device,
    pool: vk::QueryPool,
    /// Nanoseconds per timestamp tick.
    period_ns: f64,
    /// Which slots have recorded a pair whose result has not been read yet.
    pending: Vec<bool>,
}

impl GpuTimer {
    /// `None` if the graphics queue cannot write timestamps (then nothing is measured).
    pub fn new(device: &Device, instance: &ash::Instance, slots: usize) -> Result<Option<Self>> {
        // SAFETY: plain query on a valid physical device.
        let families =
            unsafe { instance.get_physical_device_queue_family_properties(device.physical) };
        let valid_bits = families
            .get(device.families.graphics as usize)
            .map_or(0, |f| f.timestamp_valid_bits);
        if valid_bits == 0 || device.limits.timestamp_period <= 0.0 {
            return Ok(None);
        }
        let info = vk::QueryPoolCreateInfo::default()
            .query_type(vk::QueryType::TIMESTAMP)
            .query_count(u32::try_from(2 * slots)?);
        // SAFETY: valid device and create info; destroyed in Drop.
        let pool = unsafe { device.device.create_query_pool(&info, None) }?;
        Ok(Some(Self {
            device: device.device.clone(),
            pool,
            period_ns: f64::from(device.limits.timestamp_period),
            pending: vec![false; slots],
        }))
    }

    /// The GPU time slot `slot` measured last time, if any. Call after waiting on the
    /// slot's fence.
    pub fn take(&mut self, slot: usize) -> Option<Duration> {
        if !std::mem::take(&mut self.pending[slot]) {
            return None;
        }
        let mut ticks = [0u64; 2];
        // SAFETY: the two queries were written by a submission whose fence was waited
        // on, so they are available; the output array holds exactly two 64-bit values.
        unsafe {
            self.device.get_query_pool_results(
                self.pool,
                2 * slot as u32,
                &mut ticks,
                vk::QueryResultFlags::TYPE_64,
            )
        }
        .ok()?;
        let ns = ticks[1].saturating_sub(ticks[0]) as f64 * self.period_ns;
        Some(Duration::from_nanos(ns as u64))
    }

    /// Record "reset the pair, write the start timestamp" (before the measured work).
    pub fn record_start(&mut self, cmd: vk::CommandBuffer, slot: usize) {
        let first = 2 * slot as u32;
        // SAFETY: `cmd` is recording; the queries belong to this pool.
        unsafe {
            self.device.cmd_reset_query_pool(cmd, self.pool, first, 2);
            // ALL_COMMANDS: the timestamp is written once every earlier command (the TLAS
            // build) has finished, so the measured span is the dispatch alone.
            self.device.cmd_write_timestamp2(
                cmd,
                vk::PipelineStageFlags2::ALL_COMMANDS,
                self.pool,
                first,
            );
        }
    }

    /// Record the end timestamp (after the measured work).
    pub fn record_end(&mut self, cmd: vk::CommandBuffer, slot: usize) {
        // SAFETY: `cmd` is recording; the query was reset in `record_start`.
        unsafe {
            self.device.cmd_write_timestamp2(
                cmd,
                vk::PipelineStageFlags2::COMPUTE_SHADER,
                self.pool,
                2 * slot as u32 + 1,
            );
        }
        self.pending[slot] = true;
    }
}

impl Drop for GpuTimer {
    fn drop(&mut self) {
        // SAFETY: the Renderer waits for the device to be idle before dropping.
        unsafe { self.device.destroy_query_pool(self.pool, None) };
    }
}
