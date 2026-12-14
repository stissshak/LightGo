//! GPU pass timings: the data the renderer hands over ([`GpuFrame`]) and their trip into
//! Tracy as GPU zones ([`GpuZones`]).
//!
//! The renderer measures each pass with **timestamp queries** (`lg_render::gpu_timer`):
//! the GPU writes its own clock into a query pool when it reaches a point in the command
//! buffer. Those values only exist once the GPU has *executed* the frame, and the CPU only
//! reads them when it reuses that frame's slot, i.e. after waiting on its fence. With two
//! frames in flight that is two frames later: GPU numbers always describe a frame the
//! player saw ~2 frames ago. That is fine for profiling (passes cost about the same from
//! one frame to the next), but it means a GPU spike shows up in the overlay a little after
//! the CPU spike that caused it.
//!
//! **GPU zones in Tracy.** Tracy draws GPU work on its own timeline row and wants GPU
//! timestamps plus a way to map them onto the CPU clock. Real calibration needs
//! `VK_EXT_calibrated_timestamps` (sample both clocks at the same instant); we do not use
//! it (yet). Instead [`GpuZones`] builds a *synthetic* GPU clock in nanoseconds since its
//! creation: a frame's passes start when the CPU recorded the frame (or when the previous
//! frame's GPU work ended, whichever is later, since the GPU runs frames in order) and
//! follow each other with their measured durations. **Durations are exact; the position on
//! the timeline is approximate** (the GPU really starts a bit after the submit). Good
//! enough to see which pass is long and whether the GPU is busy all frame.

use std::time::{Duration, Instant};

/// One frame's GPU pass times, as measured by the renderer's timestamp queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuFrame {
    /// Increases by one for every measured frame: lets consumers skip a frame they have
    /// already seen (the renderer keeps returning the newest one until another arrives).
    pub seq: u64,
    /// When the CPU recorded (and then submitted) this frame's commands.
    pub recorded_at: Instant,
    /// Pass label and GPU duration, in execution order. The spans are back to back: each
    /// covers everything since the previous mark.
    pub passes: Vec<(&'static str, Duration)>,
}

impl GpuFrame {
    /// Sum of all passes: the GPU time of the whole frame (from the first mark to the
    /// last).
    #[must_use]
    pub fn total(&self) -> Duration {
        self.passes.iter().map(|(_, d)| *d).sum()
    }
}

/// Feeds measured [`GpuFrame`]s into a Tracy GPU context (feature `profile`; without it
/// every method does nothing). Also plots the GPU frame total, so the Tracy frame graph
/// can be compared with the CPU one.
pub struct GpuZones {
    #[cfg(feature = "profile")]
    ctx: Option<tracy_client::GpuContext>,
    /// Time zero of the synthetic GPU clock (the context's creation).
    #[cfg(feature = "profile")]
    epoch: Instant,
    /// Synthetic GPU time where the last uploaded frame ended (ns).
    #[cfg(feature = "profile")]
    last_end_ns: i64,
    last_seq: Option<u64>,
}

impl GpuZones {
    /// A GPU context named `name` ("Vulkan graphics queue"). Without `profile`, or if Tracy
    /// refuses (more than 255 contexts), zones are dropped silently.
    #[must_use]
    pub fn new(name: &str) -> Self {
        #[cfg(feature = "profile")]
        {
            let epoch = Instant::now();
            // GPU timestamp 0 "is" this CPU instant; period 1.0 = our clock counts in ns.
            let ctx = tracy_client::Client::running().and_then(|c| {
                c.new_gpu_context(Some(name), tracy_client::GpuContextType::Vulkan, 0, 1.0)
                    .ok()
            });
            Self {
                ctx,
                epoch,
                last_end_ns: 0,
                last_seq: None,
            }
        }
        #[cfg(not(feature = "profile"))]
        {
            let _ = name;
            Self { last_seq: None }
        }
    }

    /// Send `frame`'s passes as GPU zones (once per [`GpuFrame::seq`]). Returns whether the
    /// frame was new.
    pub fn submit(&mut self, frame: &GpuFrame) -> bool {
        if self.last_seq == Some(frame.seq) {
            return false;
        }
        self.last_seq = Some(frame.seq);
        crate::plot("GPU frame ms", frame.total().as_secs_f64() * 1e3);
        #[cfg(feature = "profile")]
        self.upload(frame);
        true
    }

    #[cfg(feature = "profile")]
    fn upload(&mut self, frame: &GpuFrame) {
        let Some(ctx) = &self.ctx else {
            return;
        };
        let ns = |d: Duration| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
        let recorded = ns(frame.recorded_at.saturating_duration_since(self.epoch));
        let start = recorded.max(self.last_end_ns);
        // Tracy needs, per zone: "begin" and "end" events (in nesting order), then the GPU
        // timestamps for both, uploaded in increasing time order: outer start, inner start,
        // inner end, ..., outer end.
        let Ok(mut outer) = ctx.span_alloc("GPU frame", "", file!(), line!()) else {
            return;
        };
        let mut spans = Vec::with_capacity(frame.passes.len());
        for &(label, _) in &frame.passes {
            if let Ok(mut span) = ctx.span_alloc(label, "", file!(), line!()) {
                span.end_zone();
                spans.push(Some(span));
            } else {
                spans.push(None);
            }
        }
        outer.end_zone();
        outer.upload_timestamp_start(start);
        let mut t = start;
        for (span, &(_, duration)) in spans.iter().zip(&frame.passes) {
            let end = t.saturating_add(ns(duration));
            if let Some(span) = span {
                span.upload_timestamp_start(t);
                span.upload_timestamp_end(end);
            }
            t = end;
        }
        outer.upload_timestamp_end(t);
        self.last_end_ns = t;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(seq: u64) -> GpuFrame {
        GpuFrame {
            seq,
            recorded_at: Instant::now(),
            passes: vec![
                ("trace", Duration::from_micros(2500)),
                ("atrous", Duration::from_micros(500)),
            ],
        }
    }

    #[test]
    fn total_is_the_sum_of_passes() {
        assert_eq!(frame(0).total(), Duration::from_millis(3));
    }

    #[test]
    fn each_frame_is_submitted_once() {
        let mut zones = GpuZones::new("test");
        assert!(zones.submit(&frame(1)));
        assert!(!zones.submit(&frame(1)), "same seq again: skipped");
        assert!(zones.submit(&frame(2)));
    }
}
