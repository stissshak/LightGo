//! GPU time of each render pass, measured with timestamp queries.
//!
//! Why not just FPS? With vsync, or when the compositor paces the swapchain, the frame
//! rate says how often the *display* takes frames, not how long the GPU worked on one. A
//! **timestamp query** asks the GPU itself to write its clock into a query pool when it
//! reaches a point in the command buffer; the difference of two timestamps (times
//! `timestampPeriod` nanoseconds per tick) is the GPU time between them.
//!
//! **Labeled scopes.** A frame writes one start timestamp, then one after each pass it
//! wants to measure ([`GpuTimer::mark`] with a label such as `"trace"` or `"atrous"`).
//! The time of a pass is the difference between its mark and the previous one. Each frame
//! in flight has its own block of [`MAX_SCOPES`] + 1 queries: a slot's results are read
//! right after its fence wait (so they are certainly available), then the block is reset
//! and rewritten by the slot's new command buffer.

use std::time::{Duration, Instant};

use anyhow::Result;
use ash::vk;

use crate::vulkan::device::Device;

/// Most passes one frame can measure.
pub const MAX_SCOPES: usize = 20;
const QUERIES_PER_SLOT: u32 = MAX_SCOPES as u32 + 1;

pub(crate) struct GpuTimer {
    device: ash::Device,
    pool: vk::QueryPool,
    /// Nanoseconds per timestamp tick.
    period_ns: f64,
    /// Per frame slot: labels of the marks recorded (in order), and whether a recording
    /// is waiting to be read.
    slots: Vec<Slot>,
}

#[derive(Default)]
struct Slot {
    labels: Vec<&'static str>,
    pending: bool,
    /// When the CPU recorded the measured commands (for the profiler's GPU timeline, see
    /// `lg_profile::gpu`).
    recorded_at: Option<Instant>,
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
            .query_count(QUERIES_PER_SLOT * u32::try_from(slots)?);
        // SAFETY: valid device and create info; destroyed in Drop.
        let pool = unsafe { device.device.create_query_pool(&info, None) }?;
        Ok(Some(Self {
            device: device.device.clone(),
            pool,
            period_ns: f64::from(device.limits.timestamp_period),
            slots: (0..slots).map(|_| Slot::default()).collect(),
        }))
    }

    /// The GPU time of every pass slot `slot` measured last time, in recording order, and
    /// when the CPU recorded those commands. Call after waiting on the slot's fence.
    pub fn take(&mut self, slot: usize) -> Option<(Instant, Vec<(&'static str, Duration)>)> {
        let s = &mut self.slots[slot];
        if !std::mem::take(&mut s.pending) || s.labels.is_empty() {
            return None;
        }
        let mut ticks = vec![0u64; s.labels.len() + 1];
        // SAFETY: these queries were written by a submission whose fence was waited on,
        // so they are available; the output holds exactly one 64-bit value per query.
        unsafe {
            self.device.get_query_pool_results(
                self.pool,
                QUERIES_PER_SLOT * slot as u32,
                &mut ticks,
                vk::QueryResultFlags::TYPE_64,
            )
        }
        .ok()?;
        let period = self.period_ns;
        let recorded_at = s.recorded_at.unwrap_or_else(Instant::now);
        Some((
            recorded_at,
            s.labels
                .iter()
                .zip(ticks.windows(2))
                .map(|(&label, w)| {
                    let ns = w[1].saturating_sub(w[0]) as f64 * period;
                    (label, Duration::from_nanos(ns as u64))
                })
                .collect(),
        ))
    }

    /// Record "reset the slot's queries, write the start timestamp" (before the first
    /// measured pass).
    pub fn record_start(&mut self, cmd: vk::CommandBuffer, slot: usize) {
        let first = QUERIES_PER_SLOT * slot as u32;
        self.slots[slot].labels.clear();
        // Wall clock: a profiling diagnostic, never gameplay.
        self.slots[slot].recorded_at = Some(Instant::now());
        // SAFETY: `cmd` is recording; the queries belong to this pool.
        unsafe {
            self.device
                .cmd_reset_query_pool(cmd, self.pool, first, QUERIES_PER_SLOT);
            // ALL_COMMANDS: the timestamp is written once every earlier command (the TLAS
            // build) has finished, so the first measured span is its pass alone.
            self.device.cmd_write_timestamp2(
                cmd,
                vk::PipelineStageFlags2::ALL_COMMANDS,
                self.pool,
                first,
            );
        }
    }

    /// Record the end of pass `label` (everything since the previous mark or the start).
    /// Marks beyond [`MAX_SCOPES`] are ignored.
    pub fn mark(&mut self, cmd: vk::CommandBuffer, slot: usize, label: &'static str) {
        let s = &mut self.slots[slot];
        if s.labels.len() >= MAX_SCOPES {
            return;
        }
        s.labels.push(label);
        s.pending = true;
        let query = QUERIES_PER_SLOT * slot as u32 + s.labels.len() as u32;
        // SAFETY: `cmd` is recording; the query was reset in `record_start`.
        unsafe {
            self.device.cmd_write_timestamp2(
                cmd,
                vk::PipelineStageFlags2::ALL_COMMANDS,
                self.pool,
                query,
            );
        }
    }
}

impl Drop for GpuTimer {
    fn drop(&mut self) {
        // SAFETY: the Renderer waits for the device to be idle before dropping.
        unsafe { self.device.destroy_query_pool(self.pool, None) };
    }
}

/// Average GPU time of one labeled pass over a measuring period (see
/// [`crate::Renderer::take_gpu_pass_times`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuPassTime {
    pub label: &'static str,
    /// Average per frame that ran the pass.
    pub average: Duration,
    /// Frames that ran (and measured) it.
    pub frames: u32,
}

/// Sums pass times per label across frames.
#[derive(Debug, Default)]
pub(crate) struct PassAccumulator {
    entries: Vec<(&'static str, Duration, u32)>,
}

impl PassAccumulator {
    pub fn add(&mut self, label: &'static str, time: Duration) {
        match self.entries.iter_mut().find(|(l, _, _)| *l == label) {
            Some(e) => {
                e.1 += time;
                e.2 += 1;
            }
            None => self.entries.push((label, time, 1)),
        }
    }

    pub fn take(&mut self) -> Vec<GpuPassTime> {
        std::mem::take(&mut self.entries)
            .into_iter()
            .map(|(label, total, frames)| GpuPassTime {
                label,
                average: total / frames.max(1),
                frames,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pass_times_average_per_label_in_first_seen_order() {
        let mut acc = PassAccumulator::default();
        let ms = Duration::from_millis;
        acc.add("trace", ms(2));
        acc.add("atrous", ms(1));
        acc.add("trace", ms(4));
        let times = acc.take();
        assert_eq!(times.len(), 2);
        assert_eq!(
            (times[0].label, times[0].average, times[0].frames),
            ("trace", ms(3), 2)
        );
        assert_eq!((times[1].label, times[1].average), ("atrous", ms(1)));
        assert!(acc.take().is_empty(), "take starts a new period");
    }
}
