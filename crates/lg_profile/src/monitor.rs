//! [`PerfMonitor`]: everything the perf overlay and the editor's Performance panel show,
//! collected by one object the app feeds once per frame.
//!
//! ```text
//! frame():  monitor.begin_frame(now)        // frame time = now - previous begin; frame mark
//!           monitor.phase("input")   ...    // CPU phases, back to back
//!           monitor.phase("sim")     ...
//!           monitor.phase("render")  renderer.render_frame(..)
//!           monitor.end_phases()
//!           monitor.gpu_frame(&renderer.last_gpu_frame())   // whenever one is available
//!           monitor.set_counts(..)                           // entities, instances, ...
//!           let snap = monitor.snapshot();                   // -> overlay / panel
//! ```
//!
//! **CPU phases** are measured by marks, like the renderer's GPU timer: [`PerfMonitor::phase`]
//! ends the running phase and starts the next one, so the phases tile the frame without
//! gaps and need no guard objects threaded through the app. What is left of the frame
//! time after the last phase (waiting for window events, the OS) is shown as `other`.
//! With the `profile` feature each phase is also a Tracy zone.
//!
//! Wall-clock time (`Instant`) is fine here: this is a diagnostic, never gameplay.

use std::time::Instant;

use crate::gpu::{GpuFrame, GpuZones};
use crate::stats::{FrameWindow, PeriodAverages, Summary};

/// A labeled time in milliseconds (a CPU phase or a GPU pass).
pub type Timing = (&'static str, f32);

/// Facts about the frame that are counts rather than times. The app fills what it knows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PerfCounts {
    /// ECS entities in the world.
    pub entities: usize,
    /// Level pieces drawn (one instance each).
    pub level_instances: usize,
    /// Moving objects drawn (players, projectiles, effects).
    pub dynamic_instances: usize,
    /// Instances in the frame's top-level acceleration structure (what rays can hit).
    pub tlas_instances: usize,
    /// Raster draw calls of the hybrid path (0 when primary visibility is ray traced).
    pub raster_draws: usize,
    /// Resolution traced and denoised (before upscaling).
    pub render_res: Option<(u32, u32)>,
    /// Resolution shown (the window, or the editor's viewport).
    pub output_res: Option<(u32, u32)>,
    /// Quality preset name, or a description of custom settings.
    pub preset: String,
    /// Network status (ping, loss), or the mode ("offline").
    pub net: String,
    /// Where the CPU *waited* per frame (ms): GPU fence, swapchain acquire, present.
    /// Updated about once per second.
    pub waits: Vec<Timing>,
    /// Exposure in words (`exposure manual x0.60`, `exposure auto EV -1.20 -> -2.00
    /// (x1.38)`), empty = not shown. docs/learn/30.
    pub exposure: String,
}

/// One frame's view of the stats: everything needed to draw the overlay.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PerfSnapshot {
    /// Statistics over the rolling window (refreshed twice a second).
    pub summary: Summary,
    /// The newest frame time (ms).
    pub last_ms: f32,
    /// The rolling window's frame times (ms), oldest first: the graph.
    pub graph: Vec<f32>,
    /// The graph's capacity (its width in samples).
    pub graph_capacity: usize,
    /// CPU ms per main-loop phase (averaged per period), in frame order, `other` last.
    pub cpu: Vec<Timing>,
    /// GPU ms per render pass (averaged per period), in execution order.
    pub gpu: Vec<Timing>,
    /// Sum of [`PerfSnapshot::gpu`]: the GPU time of a frame.
    pub gpu_total_ms: f32,
    pub counts: PerfCounts,
    /// Built with the `profile` feature (Tracy zones recorded).
    pub tracy: bool,
}

/// Collects frame times, CPU phases and GPU passes; see the module docs.
pub struct PerfMonitor {
    window: FrameWindow,
    last_begin: Option<Instant>,
    last_frame_secs: f64,
    /// The running phase: label, start, its Tracy zone.
    phase: Option<(&'static str, Instant, crate::Zone)>,
    /// Phases of the frame in progress.
    frame_phases: Vec<Timing>,
    cpu: PeriodAverages,
    gpu: PeriodAverages,
    gpu_zones: GpuZones,
    last_gpu: Option<GpuFrame>,
    counts: PerfCounts,
    summary: Summary,
    summary_age: f64,
}

impl Default for PerfMonitor {
    fn default() -> Self {
        Self::new(FrameWindow::DEFAULT_CAPACITY)
    }
}

impl PerfMonitor {
    /// A monitor whose graph holds `frames` frame times.
    #[must_use]
    pub fn new(frames: usize) -> Self {
        Self {
            window: FrameWindow::new(frames),
            last_begin: None,
            last_frame_secs: 0.0,
            phase: None,
            frame_phases: Vec::new(),
            cpu: PeriodAverages::default(),
            gpu: PeriodAverages::default(),
            gpu_zones: GpuZones::new("Vulkan graphics queue"),
            last_gpu: None,
            counts: PerfCounts::default(),
            summary: Summary::default(),
            summary_age: f64::INFINITY,
        }
    }

    /// Start a frame at `now`: the previous frame's time is `now` minus the previous
    /// call's `now` (start to start, so it includes everything: waits, the OS, vsync).
    /// Also marks the frame for Tracy.
    pub fn begin_frame(&mut self, now: Instant) {
        self.end_phases();
        crate::frame_mark();
        if let Some(prev) = self.last_begin {
            let dt = now.saturating_duration_since(prev).as_secs_f64();
            self.record_frame(dt);
        }
        self.frame_phases.clear();
        self.last_begin = Some(now);
    }

    /// Account one finished frame of `dt` seconds (its phases are in `frame_phases`).
    fn record_frame(&mut self, dt: f64) {
        let ms = (dt * 1e3) as f32;
        self.last_frame_secs = dt;
        self.window.push(ms);
        crate::plot("frame ms", f64::from(ms));
        let measured: f32 = self.frame_phases.iter().map(|(_, t)| t).sum();
        if !self.frame_phases.is_empty() {
            self.frame_phases.push(("other", (ms - measured).max(0.0)));
        }
        self.cpu.add_frame(dt, &self.frame_phases);
        self.summary_age += dt;
        if self.summary_age >= PeriodAverages::PERIOD_SECS {
            self.summary = self.window.summary();
            self.summary_age = 0.0;
        }
    }

    /// End the running phase (if any) and start `label`. Phases follow each other with no
    /// gap; a label may repeat in a frame (its times add up).
    pub fn phase(&mut self, label: &'static str) {
        let now = Instant::now();
        self.close_phase(now);
        self.phase = Some((label, now, crate::zone_named(label)));
    }

    /// End the running phase (call after the frame's last phase, e.g. after present).
    pub fn end_phases(&mut self) {
        self.close_phase(Instant::now());
    }

    fn close_phase(&mut self, now: Instant) {
        // The phase's Tracy zone (`_zone`) ends at the end of this block.
        if let Some((label, start, _zone)) = self.phase.take() {
            let ms = (now.saturating_duration_since(start).as_secs_f64() * 1e3) as f32;
            match self.frame_phases.iter_mut().find(|(l, _)| *l == label) {
                Some(e) => e.1 += ms,
                None => self.frame_phases.push((label, ms)),
            }
        }
    }

    /// Hand over the renderer's newest GPU timings. The same frame (same `seq`) may be
    /// passed every frame: it is counted once.
    pub fn gpu_frame(&mut self, frame: &GpuFrame) {
        if !self.gpu_zones.submit(frame) {
            return;
        }
        let passes: Vec<Timing> = frame
            .passes
            .iter()
            .map(|&(label, d)| (label, (d.as_secs_f64() * 1e3) as f32))
            .collect();
        self.gpu.add_frame(self.last_frame_secs, &passes);
        self.last_gpu = Some(frame.clone());
    }

    /// Replace the counts (entities, instances, resolution, preset, net status...).
    pub fn set_counts(&mut self, counts: PerfCounts) {
        crate::plot("entities", counts.entities as f64);
        crate::plot("TLAS instances", counts.tlas_instances as f64);
        self.counts = counts;
    }

    /// The counts last set (to update a few fields and set them back).
    #[must_use]
    pub fn counts(&self) -> &PerfCounts {
        &self.counts
    }

    /// The newest frame time (ms), `None` before the second frame.
    #[must_use]
    pub fn last_frame_ms(&self) -> Option<f32> {
        self.window.last()
    }

    /// The newest GPU frame handed to [`PerfMonitor::gpu_frame`].
    #[must_use]
    pub fn last_gpu(&self) -> Option<&GpuFrame> {
        self.last_gpu.as_ref()
    }

    /// The finished frame's CPU phases (ms), in order: the frame *before* the current one.
    #[must_use]
    pub fn cpu_averages(&self) -> &[Timing] {
        self.cpu.shown()
    }

    /// Statistics over the rolling window (refreshed twice a second).
    #[must_use]
    pub fn summary(&self) -> Summary {
        self.summary
    }

    /// Everything the overlay draws, as one value.
    #[must_use]
    pub fn snapshot(&self) -> PerfSnapshot {
        let gpu = self.gpu.shown().to_vec();
        PerfSnapshot {
            summary: self.summary,
            last_ms: self.window.last().unwrap_or(0.0),
            graph: self.window.iter().collect(),
            graph_capacity: self.window.capacity(),
            cpu: self.cpu.shown().to_vec(),
            gpu_total_ms: gpu.iter().map(|(_, t)| t).sum(),
            gpu,
            counts: self.counts.clone(),
            tracy: crate::ENABLED,
        }
    }
}

impl PerfSnapshot {
    /// The compact one-line form (overlay mode FPS), e.g.
    /// `144 FPS  6.9 ms  1% low 98`.
    #[must_use]
    pub fn fps_line(&self) -> String {
        let s = &self.summary;
        if s.frames == 0 {
            return "-- FPS".to_owned();
        }
        format!(
            "{:.0} FPS  {:.1} ms  1% low {:.0}",
            s.fps, s.avg_ms, s.low_1_fps
        )
    }

    /// The detailed panel's two headline lines (drawn above the graph):
    /// `6.91 ms  144 FPS  1% low 98` and `p50 6.80  p95 7.90  p99 9.10  max 12.3`.
    #[must_use]
    pub fn stat_lines(&self) -> [String; 2] {
        let s = &self.summary;
        [
            format!(
                "{:.2} ms  {:.0} FPS  1% low {:.0}",
                s.avg_ms, s.fps, s.low_1_fps
            ),
            format!(
                "p50 {:.2}  p95 {:.2}  p99 {:.2}  max {:.1}",
                s.p50_ms, s.p95_ms, s.p99_ms, s.max_ms
            ),
        ]
    }

    /// The detailed panel's lines below the graph: CPU phases, waits, GPU passes, counts,
    /// resolution, preset, network. Plain text at most ~45 characters wide (lists wrap),
    /// so the client's bitmap-font overlay and the editor's egui panel show the same thing.
    #[must_use]
    pub fn detail_lines(&self) -> Vec<String> {
        let c = &self.counts;
        let mut lines = Vec::new();
        if !self.cpu.is_empty() {
            push_timings(&mut lines, "CPU ms:", &self.cpu);
        }
        if !c.waits.is_empty() {
            push_timings(&mut lines, " waits:", &c.waits);
        }
        if self.gpu.is_empty() {
            lines.push("GPU ms: (no timestamps yet)".to_owned());
        } else {
            lines.push(format!("GPU ms: total {:.2}", self.gpu_total_ms));
            push_timings(&mut lines, "       ", &self.gpu);
        }
        lines.push(format!(
            "entities {}  TLAS {}  draws {}",
            c.entities, c.tlas_instances, c.raster_draws
        ));
        lines.push(format!(
            "instances {} level + {} dynamic",
            c.level_instances, c.dynamic_instances
        ));
        let res = |r: Option<(u32, u32)>| r.map_or("?".to_owned(), |(w, h)| format!("{w}x{h}"));
        lines.push(format!(
            "render {} -> output {}",
            res(c.render_res),
            res(c.output_res)
        ));
        if !c.preset.is_empty() {
            lines.push(c.preset.clone());
        }
        if !c.exposure.is_empty() {
            lines.push(c.exposure.clone());
        }
        // The network status is an `a | b | c` list: wrap it into lines of ~44 chars.
        let mut line = String::new();
        for part in c.net.split(" | ").filter(|p| !p.trim().is_empty()) {
            if !line.is_empty() && line.len() + 3 + part.len() > 44 {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push_str(" | ");
            }
            line.push_str(part);
        }
        if !line.is_empty() {
            lines.push(line);
        }
        if self.tracy {
            lines.push("Tracy: on (feature profile)".to_owned());
        }
        lines
    }
}

/// `prefix label 1.23 label 0.45 label 2.00`, three timings per line, later lines indented
/// like the first.
fn push_timings(lines: &mut Vec<String>, prefix: &str, list: &[Timing]) {
    for (i, chunk) in list.chunks(3).enumerate() {
        let lead = if i == 0 {
            prefix.to_owned()
        } else {
            " ".repeat(prefix.len())
        };
        lines.push(format!("{lead}{}", timings(chunk)));
    }
}

/// ` label 1.23 label 0.45 ...`
fn timings(list: &[Timing]) -> String {
    let mut s = String::new();
    for (label, ms) in list {
        s.push_str(&format!(" {label} {ms:.2}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn frame_times_phases_and_other() {
        let mut m = PerfMonitor::new(8);
        let t0 = Instant::now();
        // Frame 1: two phases, then the next begin 10 ms after the first.
        m.begin_frame(t0);
        m.phase("input");
        m.phase("render");
        m.end_phases();
        for i in 1..=3 {
            m.begin_frame(t0 + Duration::from_millis(10 * i));
            m.phase("input");
            m.end_phases();
        }
        // Force the period to publish.
        m.begin_frame(t0 + Duration::from_millis(600));
        let snap = m.snapshot();
        assert_eq!(snap.graph.len(), 4);
        assert!((snap.graph[0] - 10.0).abs() < 0.01);
        assert!((snap.last_ms - 570.0).abs() < 0.01);
        let labels: Vec<_> = snap.cpu.iter().map(|(l, _)| *l).collect();
        assert_eq!(labels, ["input", "render", "other"]);
        // Phases tile the frame: everything not measured is "other".
        assert!(snap.cpu.iter().all(|(_, ms)| *ms >= 0.0));
        assert_eq!(snap.summary.frames, 4);
        assert!(!snap.fps_line().is_empty());
    }

    #[test]
    fn gpu_frames_count_once_and_sum() {
        let mut m = PerfMonitor::new(8);
        let frame = GpuFrame {
            seq: 7,
            recorded_at: Instant::now(),
            passes: vec![
                ("trace", Duration::from_millis(3)),
                ("post", Duration::from_millis(1)),
            ],
        };
        m.begin_frame(Instant::now());
        m.begin_frame(Instant::now() + Duration::from_secs(1));
        m.gpu_frame(&frame); // dt of 1 s ends the period at once
        m.gpu_frame(&frame); // same seq: ignored
        let snap = m.snapshot();
        assert_eq!(snap.gpu, [("trace", 3.0), ("post", 1.0)]);
        assert!((snap.gpu_total_ms - 4.0).abs() < 1e-5);
        assert_eq!(m.last_gpu().map(|g| g.seq), Some(7));
    }

    #[test]
    fn detail_lines_mention_everything() {
        let snap = PerfSnapshot {
            summary: crate::summarize(&mut [10.0, 12.0]),
            cpu: vec![("sim", 1.0)],
            gpu: vec![("trace", 2.0), ("atrous", 0.5)],
            gpu_total_ms: 2.5,
            counts: PerfCounts {
                entities: 42,
                tlas_instances: 50,
                render_res: Some((1280, 720)),
                output_res: Some((1920, 1080)),
                preset: "Balanced".to_owned(),
                net: "offline | tick 133 | server ~131 | rtt 22.9 ms | loss 0.0%".to_owned(),
                waits: vec![("fence", 3.0)],
                exposure: "exposure auto EV -1.20 -> -2.00 (x2.40)".to_owned(),
                ..PerfCounts::default()
            },
            ..PerfSnapshot::default()
        };
        let mut text = snap.stat_lines().join("\n");
        text.push('\n');
        text.push_str(&snap.detail_lines().join("\n"));
        for needle in [
            "p99",
            "1% low",
            "CPU ms: sim 1.00",
            "waits: fence 3.00",
            "GPU ms: total 2.50",
            "trace 2.00",
            "entities 42",
            "TLAS 50",
            "render 1280x720 -> output 1920x1080\nBalanced\nexposure auto EV -1.20 -> -2.00",
            "offline | tick 133 | server ~131\nrtt 22.9 ms | loss 0.0%",
        ] {
            assert!(text.contains(needle), "{needle:?} missing in:\n{text}");
        }
        assert!(text.lines().all(|l| l.len() <= 50), "{text}");
    }
}
