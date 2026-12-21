//! The client's glue to `lg_profile`: the perf overlay (F3), its saved mode, and the
//! benchmark mode (`LIGHTGO_BENCH`). The statistics live in `lg_profile` and the drawing in
//! `lg_render::perf_overlay`; this file only feeds them from the main loop.
//!
//! Main loop hooks (`main.rs`):
//! - [`ClientPerf::begin_frame`] at the top of `frame`, then [`ClientPerf::phase`] before
//!   each part (input, simulate, audio, tools, scene, hud, render). The phases tile the
//!   frame; the rest (window events, the OS) shows as `other`.
//! - [`ClientPerf::per_second`] in the once-per-second stats block (waits, status line).
//! - [`ClientPerf::draw`] into the HUD overlay, [`ClientPerf::after_render`] after
//!   `render_frame` (GPU timings, counts, benchmark progress).
//!
//! See `docs/learn/22-profiling.md`.

use std::time::Instant;

use lg_ecs::World;
use lg_math::{Quat, Vec2};
use lg_profile::bench::{BenchConfig, BenchMeta, BenchRecorder, BenchState};
use lg_profile::{OverlayMode, PerfCounts, PerfMonitor, Timing};
use lg_render::{Overlay, Renderer, WaitStats};

use crate::settings;

/// Perf overlay state, statistics and the optional benchmark run.
pub struct ClientPerf {
    monitor: PerfMonitor,
    mode: OverlayMode,
    /// `Some` in benchmark mode.
    bench: Option<BenchRecorder>,
    /// The session's status line (mode, network: ping, loss), refreshed once per second.
    status: String,
    /// CPU waits per frame (ms), refreshed once per second.
    waits: Vec<Timing>,
}

impl ClientPerf {
    /// The saved overlay mode (`LIGHTGO_PERF_OVERLAY=off|fps|detailed` overrides it for
    /// this run, e.g. for screenshots) and the benchmark configuration (`LIGHTGO_BENCH`,
    /// or `bench_secs` from `--bench`).
    #[must_use]
    pub fn new(bench_secs: Option<f32>) -> Self {
        let mut mode = settings::perf_overlay();
        if let Ok(v) = std::env::var("LIGHTGO_PERF_OVERLAY") {
            match OverlayMode::from_name(&v) {
                Some(m) => mode = m,
                None => log::warn!("LIGHTGO_PERF_OVERLAY={v:?}: use off, fps or detailed"),
            }
        }
        let bench = bench_secs
            .map(|secs| {
                let mut c = BenchConfig::new(secs);
                c.apply_vars(|k| std::env::var(k).ok());
                c
            })
            .or_else(BenchConfig::from_env)
            .map(|config| {
                // The overlay costs a little CPU and GPU: off during benchmarks (unless
                // asked for), so every report measures the same work.
                if std::env::var_os("LIGHTGO_PERF_OVERLAY").is_none() {
                    mode = OverlayMode::Off;
                }
                BenchRecorder::new(config, Instant::now())
            });
        Self {
            monitor: PerfMonitor::default(),
            mode,
            bench,
            status: String::new(),
            waits: Vec::new(),
        }
    }

    /// Benchmark mode is on (the client should present uncapped and not save settings).
    #[must_use]
    pub fn benchmarking(&self) -> bool {
        self.bench.is_some()
    }

    #[must_use]
    pub fn mode(&self) -> OverlayMode {
        self.mode
    }

    /// F3: the next mode, saved.
    pub fn cycle_mode(&mut self) {
        self.set_mode(self.mode.next());
    }

    /// Set (and save, if it changed) the overlay mode (pause menu, F3).
    pub fn set_mode(&mut self, mode: OverlayMode) {
        if mode != self.mode {
            self.mode = mode;
            if !self.benchmarking() {
                settings::save_perf_overlay(mode);
            }
        }
    }

    /// Top of the frame: the previous frame's time is measured, a Tracy frame is marked,
    /// and the `input` phase starts.
    pub fn begin_frame(&mut self, now: Instant) {
        self.monitor.begin_frame(now);
        self.monitor.phase("input");
    }

    /// End the running CPU phase and start `label`.
    pub fn phase(&mut self, label: &'static str) {
        self.monitor.phase(label);
    }

    /// Once per second: where the CPU waited (per frame) and the session's status line.
    pub fn per_second(&mut self, waits: &WaitStats, status: &str) {
        let per_frame = |d: std::time::Duration| {
            (d.as_secs_f64() * 1e3 / f64::from(waits.frames.max(1))) as f32
        };
        self.waits = vec![
            ("fence", per_frame(waits.fence)),
            ("acquire", per_frame(waits.acquire)),
            ("present", per_frame(waits.present)),
        ];
        status.clone_into(&mut self.status);
    }

    /// In benchmark mode, the camera turn to apply on top of the player's view.
    #[must_use]
    pub fn bench_rotation(&self, now: Instant) -> Option<Quat> {
        let bench = self.bench.as_ref()?;
        let yaw = bench.config().camera.yaw_at(bench.recording_time(now));
        Some(Quat::from_rotation_y(yaw))
    }

    /// Draw the overlay (if on) into `overlay`, top-left, at the HUD's UI scale.
    pub fn draw(&self, overlay: &mut Overlay) {
        if self.mode == OverlayMode::Off {
            return;
        }
        let height = overlay.size().y as u32;
        // Same integer UI scale as the HUD (`hud.rs`): 1 below 1080p, 2 at 1080p...
        let scale = (height / 540).max(1);
        let margin = Vec2::splat(8.0 * scale as f32);
        let snap = self.monitor.snapshot();
        // The FPS line ends with the network status and the graphics settings (what the
        // old "Show FPS" line showed); the detailed panel has them on lines of their own.
        let extra = if snap.counts.preset.is_empty() {
            self.status.clone()
        } else {
            format!("{} | {}", self.status, snap.counts.preset)
        };
        lg_render::draw_perf_overlay(overlay, &snap, self.mode, margin, scale, &extra);
    }

    /// After `render_frame`: end the CPU phases, take the GPU timings and counts, and
    /// advance the benchmark. Returns `true` when the benchmark is over (its report has
    /// been written): the client should exit.
    pub fn after_render(&mut self, renderer: &Renderer, world: &World, frame: FrameFacts) -> bool {
        self.monitor.end_phases();
        if let Some(gpu) = renderer.last_gpu_frame() {
            self.monitor.gpu_frame(gpu);
        }
        let (tlas_instances, raster_draws) = renderer.frame_counts();
        let resolution = renderer.resolution();
        self.monitor.set_counts(PerfCounts {
            entities: world.len(),
            level_instances: frame.level_instances,
            dynamic_instances: frame.dynamic_instances,
            tlas_instances,
            raster_draws,
            render_res: resolution.map(|(r, _)| r),
            output_res: resolution.map(|(_, o)| o),
            preset: frame.preset.clone(),
            net: self.status.clone(),
            waits: self.waits.clone(),
            exposure: renderer.exposure_description(),
        });
        let Some(bench) = &mut self.bench else {
            return false;
        };
        let state = bench.frame(
            Instant::now(),
            self.monitor.last_frame_ms(),
            renderer.last_gpu_frame(),
            self.monitor.cpu_averages(),
        );
        if state != BenchState::Done {
            return false;
        }
        let (render_res, output_res) = resolution.unwrap_or_default();
        let report = bench.finish(BenchMeta {
            scene: frame.scene,
            preset: frame.preset_name,
            settings: frame.preset,
            render_res,
            output_res,
            gpu_name: renderer.gpu_name().to_owned(),
            present_mode: frame.present_mode.to_owned(),
            build: if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
            .to_owned(),
        });
        log::info!("Benchmark: {}", report.one_line());
        match report.write(&bench.config().out_dir) {
            Ok(path) => log::info!("Benchmark report written to {}", path.display()),
            Err(e) => log::error!(
                "Benchmark report not written to {}: {e}",
                bench.config().out_dir.display()
            ),
        }
        true
    }
}

/// What `main.rs` knows about the frame that the renderer does not.
pub struct FrameFacts {
    pub level_instances: usize,
    pub dynamic_instances: usize,
    /// Graphics settings in words (overlay; the benchmark's `settings`).
    pub preset: String,
    /// Quality preset name (benchmark report): `Balanced`, or `Custom`.
    pub preset_name: String,
    /// Level path (benchmark report).
    pub scene: String,
    /// `vsync` or `mailbox` (benchmark report).
    pub present_mode: &'static str,
}
