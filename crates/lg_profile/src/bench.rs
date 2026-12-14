//! Benchmark mode: run a scene for a fixed time, then write a report.
//!
//! ```sh
//! LIGHTGO_BENCH=20 LIGHTGO_LEVEL=scenes/gi_demo.json LIGHTGO_QUALITY=balanced \
//!     LIGHTGO_WINDOW_SIZE=1920x1080 cargo run --release -p client
//! cargo run -p lg_profile --example bench_compare -- target/bench/a.json target/bench/b.json
//! ```
//!
//! A benchmark is only useful if two runs are comparable, so it fixes what it can:
//! - **Warm-up** first ([`BenchConfig::warmup`], default 3 s, not recorded): pipelines
//!   are compiled, the denoiser's and the GI probes' histories have converged, caches are
//!   warm. The first frames of any run are not representative.
//! - **The same camera**: a still camera at the player spawn, or a slow 360 degree turn
//!   on the spot ([`BenchCamera`]), as a function of time since recording started.
//! - **Uncapped presentation** (the client picks MAILBOX unless `LIGHTGO_PRESENT_MODE`
//!   says otherwise): with vsync every frame would take exactly 16.7 ms on a 60 Hz screen
//!   and the benchmark would measure the monitor.
//! - **Same resolution and settings**: pass `LIGHTGO_WINDOW_SIZE` and `LIGHTGO_QUALITY`.
//!
//! The report ([`BenchReport`]) holds frame-time statistics (avg, p50, p95, p99, min, max,
//! 1% low) and the average GPU time per pass, and is written as JSON (for tools,
//! [`BenchReport::from_json`]) and CSV (for spreadsheets) into `target/bench/`.
//! [`compare`] prints two reports side by side with the change in percent.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::gpu::GpuFrame;
use crate::monitor::Timing;
use crate::stats::{Summary, summarize};

/// Report format version (bump when a field changes meaning).
pub const FORMAT_VERSION: u32 = 1;

/// How the camera moves while recording.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BenchCamera {
    /// The spawn view, unchanged: the most repeatable.
    Still,
    /// Turn on the spot, one full turn every `period_secs`: sees the whole level, so a
    /// cost that only one direction has (a big reflective wall) is included.
    Spin { period_secs: f32 },
}

impl BenchCamera {
    /// `still`, or `spin` / `spin:<secs>`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase();
        match name.as_str() {
            "still" => Some(Self::Still),
            "spin" => Some(Self::Spin { period_secs: 20.0 }),
            other => other
                .strip_prefix("spin:")
                .and_then(|s| s.parse::<f32>().ok())
                .filter(|s| s.is_finite() && *s > 0.0)
                .map(|period_secs| Self::Spin { period_secs }),
        }
    }

    #[must_use]
    pub fn name(self) -> String {
        match self {
            Self::Still => "still".to_owned(),
            Self::Spin { period_secs } => format!("spin:{period_secs}"),
        }
    }

    /// Extra yaw (radians) to add to the spawn view `t` seconds into recording.
    #[must_use]
    pub fn yaw_at(self, t: f32) -> f32 {
        match self {
            Self::Still => 0.0,
            Self::Spin { period_secs } => (t / period_secs).fract() * std::f32::consts::TAU,
        }
    }
}

/// What to run: from `LIGHTGO_BENCH` and friends.
#[derive(Debug, Clone, PartialEq)]
pub struct BenchConfig {
    /// Recording time (after the warm-up).
    pub duration: Duration,
    /// Time before recording starts.
    pub warmup: Duration,
    pub camera: BenchCamera,
    /// Folder for the reports.
    pub out_dir: PathBuf,
    /// Report name (file name prefix), e.g. the scene's.
    pub name: Option<String>,
}

impl BenchConfig {
    pub const DEFAULT_WARMUP: Duration = Duration::from_secs(3);

    /// A run of `secs` seconds with the defaults: 3 s warm-up, spinning camera,
    /// `target/bench`.
    #[must_use]
    pub fn new(secs: f32) -> Self {
        Self {
            duration: Duration::from_secs_f32(secs.clamp(0.5, 3600.0)),
            warmup: Self::DEFAULT_WARMUP,
            camera: BenchCamera::Spin { period_secs: 20.0 },
            out_dir: default_out_dir(),
            name: None,
        }
    }

    /// `LIGHTGO_BENCH=<secs>` (`None` if unset, empty or `0`), then `LIGHTGO_BENCH_WARMUP`
    /// (secs), `LIGHTGO_BENCH_CAMERA` (`still`, `spin`, `spin:<secs per turn>`),
    /// `LIGHTGO_BENCH_OUT` (folder) and `LIGHTGO_BENCH_NAME`.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        Self::from_vars(|k| std::env::var(k).ok())
    }

    /// [`BenchConfig::from_env`] with a custom variable source (tests).
    #[must_use]
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let secs = var("LIGHTGO_BENCH")?.trim().parse::<f32>().ok()?;
        if !(secs.is_finite() && secs > 0.0) {
            return None;
        }
        let mut c = Self::new(secs);
        c.apply_vars(var);
        Some(c)
    }

    /// Apply the optional `LIGHTGO_BENCH_*` variables to this config.
    pub fn apply_vars(&mut self, var: impl Fn(&str) -> Option<String>) {
        if let Some(w) = var("LIGHTGO_BENCH_WARMUP")
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|w| w.is_finite() && *w >= 0.0)
        {
            self.warmup = Duration::from_secs_f32(w.min(600.0));
        }
        if let Some(cam) = var("LIGHTGO_BENCH_CAMERA") {
            match BenchCamera::from_name(&cam) {
                Some(c) => self.camera = c,
                None => log::warn!("LIGHTGO_BENCH_CAMERA={cam:?}: use still, spin or spin:<secs>"),
            }
        }
        if let Some(dir) = var("LIGHTGO_BENCH_OUT").filter(|d| !d.is_empty()) {
            self.out_dir = PathBuf::from(dir);
        }
        self.name = var("LIGHTGO_BENCH_NAME").filter(|n| !n.is_empty());
    }
}

/// `$CARGO_TARGET_DIR/bench` if set, else `target/bench` (relative to the working
/// directory: run from the workspace root).
#[must_use]
pub fn default_out_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| PathBuf::from("target"), PathBuf::from)
        .join("bench")
}

/// Where a run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchState {
    /// Warming up: nothing recorded yet.
    Warmup,
    /// Recording frames.
    Recording,
    /// Recording time is over: call [`BenchRecorder::finish`] and exit.
    Done,
}

/// Collects a benchmark's frames. Feed it every frame with [`BenchRecorder::frame`].
#[derive(Debug)]
pub struct BenchRecorder {
    config: BenchConfig,
    started: Instant,
    recording_since: Option<Instant>,
    done: bool,
    frames: Vec<f32>,
    /// GPU: label, total ms, frames.
    gpu: Vec<(&'static str, f64, u32)>,
    gpu_frames: u32,
    last_gpu_seq: Option<u64>,
    /// CPU phases: label, total ms.
    cpu: Vec<(&'static str, f64)>,
}

impl BenchRecorder {
    /// Start the clock (the warm-up begins `now`).
    #[must_use]
    pub fn new(config: BenchConfig, now: Instant) -> Self {
        log::info!(
            "Benchmark: {:.1} s warm-up, then {:.1} s recording, camera {}",
            config.warmup.as_secs_f32(),
            config.duration.as_secs_f32(),
            config.camera.name()
        );
        Self {
            config,
            started: now,
            recording_since: None,
            done: false,
            frames: Vec::new(),
            gpu: Vec::new(),
            gpu_frames: 0,
            last_gpu_seq: None,
            cpu: Vec::new(),
        }
    }

    #[must_use]
    pub fn config(&self) -> &BenchConfig {
        &self.config
    }

    /// Seconds since recording started (0 during the warm-up): drives the camera path.
    #[must_use]
    pub fn recording_time(&self, now: Instant) -> f32 {
        self.recording_since
            .map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f32())
    }

    /// One frame at `now`: its time (`frame_ms`, the frame that just ended), the newest
    /// GPU timings and the CPU phases of the last frame. Returns where the run is.
    pub fn frame(
        &mut self,
        now: Instant,
        frame_ms: Option<f32>,
        gpu: Option<&GpuFrame>,
        cpu: &[Timing],
    ) -> BenchState {
        if self.done {
            return BenchState::Done;
        }
        let Some(since) = self.recording_since else {
            if now.saturating_duration_since(self.started) >= self.config.warmup {
                log::info!("Benchmark: warm-up over, recording");
                crate::message("benchmark: recording");
                self.recording_since = Some(now);
                // GPU frames measured before this point belong to the warm-up.
                self.last_gpu_seq = gpu.map(|g| g.seq);
                return BenchState::Recording;
            }
            return BenchState::Warmup;
        };
        if let Some(ms) = frame_ms {
            self.frames.push(ms);
        }
        for &(label, ms) in cpu {
            match self.cpu.iter_mut().find(|(l, _)| *l == label) {
                Some(e) => e.1 += f64::from(ms),
                None => self.cpu.push((label, f64::from(ms))),
            }
        }
        if let Some(g) = gpu.filter(|g| Some(g.seq) != self.last_gpu_seq) {
            self.last_gpu_seq = Some(g.seq);
            self.gpu_frames += 1;
            for &(label, d) in &g.passes {
                let ms = d.as_secs_f64() * 1e3;
                match self.gpu.iter_mut().find(|(l, _, _)| *l == label) {
                    Some(e) => {
                        e.1 += ms;
                        e.2 += 1;
                    }
                    None => self.gpu.push((label, ms, 1)),
                }
            }
        }
        if now.saturating_duration_since(since) >= self.config.duration {
            self.done = true;
            return BenchState::Done;
        }
        BenchState::Recording
    }

    /// The report of the recorded frames, described by `meta`.
    #[must_use]
    pub fn finish(&self, meta: BenchMeta) -> BenchReport {
        let mut sorted = self.frames.clone();
        let frame = summarize(&mut sorted);
        let gpu_frames = self.gpu_frames.max(1);
        // Average per measured frame (a pass that only ran in some frames, like the GI
        // probe update, is averaged over all of them: its cost *per frame*).
        let gpu: Vec<PassAverage> = self
            .gpu
            .iter()
            .map(|&(label, total, frames)| PassAverage {
                label: label.to_owned(),
                avg_ms: total / f64::from(gpu_frames),
                frames,
            })
            .collect();
        let n = self.frames.len().max(1) as f64;
        let cpu = self
            .cpu
            .iter()
            .map(|&(label, total)| PassAverage {
                label: label.to_owned(),
                avg_ms: total / n,
                frames: self.frames.len() as u32,
            })
            .collect();
        BenchReport {
            version: FORMAT_VERSION,
            name: self
                .config
                .name
                .clone()
                .unwrap_or_else(|| meta.scene.clone()),
            meta,
            camera: self.config.camera.name(),
            warmup_secs: self.config.warmup.as_secs_f64(),
            duration_secs: self.config.duration.as_secs_f64(),
            frame,
            gpu_total_ms: gpu.iter().map(|p| p.avg_ms).sum(),
            gpu,
            cpu,
            created_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        }
    }
}

/// What was benchmarked (filled by the app).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BenchMeta {
    /// Level or scene file, e.g. `scenes/gi_demo.json`.
    pub scene: String,
    /// Quality preset, e.g. `Balanced` (`Custom` if the settings match none).
    pub preset: String,
    /// The graphics settings in words, e.g. `TAA + CAS 0.5 (Balanced)`.
    pub settings: String,
    pub render_res: (u32, u32),
    pub output_res: (u32, u32),
    /// GPU name (`Renderer::gpu_name`).
    pub gpu_name: String,
    /// `vsync` or `mailbox`.
    pub present_mode: String,
    /// `debug` or `release` build.
    pub build: String,
}

/// Average time of one labeled GPU pass or CPU phase.
#[derive(Debug, Clone, PartialEq)]
pub struct PassAverage {
    pub label: String,
    /// Milliseconds per frame.
    pub avg_ms: f64,
    /// Frames the pass ran in.
    pub frames: u32,
}

/// The result of one benchmark run.
#[derive(Debug, Clone, PartialEq)]
pub struct BenchReport {
    pub version: u32,
    pub name: String,
    pub meta: BenchMeta,
    pub camera: String,
    pub warmup_secs: f64,
    pub duration_secs: f64,
    /// Frame-time statistics of the recorded frames.
    pub frame: Summary,
    /// Average GPU ms per pass, in execution order.
    pub gpu: Vec<PassAverage>,
    /// Sum of `gpu`.
    pub gpu_total_ms: f64,
    /// Average CPU ms per main-loop phase.
    pub cpu: Vec<PassAverage>,
    pub created_unix: u64,
}

impl BenchReport {
    /// The report as a JSON value (see `docs/learn/22-profiling.md` for the fields).
    #[must_use]
    pub fn to_json(&self) -> Value {
        let s = &self.frame;
        let passes = |list: &[PassAverage]| -> Value {
            list.iter()
                .map(|p| json!({"label": p.label, "avg_ms": round3(p.avg_ms), "frames": p.frames}))
                .collect()
        };
        let m = &self.meta;
        json!({
            "version": self.version,
            "name": self.name,
            "scene": m.scene,
            "preset": m.preset,
            "settings": m.settings,
            "render_res": [m.render_res.0, m.render_res.1],
            "output_res": [m.output_res.0, m.output_res.1],
            "gpu_name": m.gpu_name,
            "present_mode": m.present_mode,
            "build": m.build,
            "camera": self.camera,
            "warmup_secs": self.warmup_secs,
            "duration_secs": self.duration_secs,
            "created_unix": self.created_unix,
            "frames": s.frames,
            "frame_ms": {
                "avg": round3(f64::from(s.avg_ms)),
                "p50": round3(f64::from(s.p50_ms)),
                "p95": round3(f64::from(s.p95_ms)),
                "p99": round3(f64::from(s.p99_ms)),
                "min": round3(f64::from(s.min_ms)),
                "max": round3(f64::from(s.max_ms)),
            },
            "fps_avg": round3(f64::from(s.fps)),
            "fps_1_low": round3(f64::from(s.low_1_fps)),
            "gpu_total_ms": round3(self.gpu_total_ms),
            "gpu_ms": passes(&self.gpu),
            "cpu_ms": passes(&self.cpu),
        })
    }

    /// Parse [`BenchReport::to_json`]'s output.
    ///
    /// # Errors
    /// If `text` is not JSON or a required field is missing.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let v: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
        let num = |v: &Value, key: &str| -> Result<f64, String> {
            v[key]
                .as_f64()
                .ok_or_else(|| format!("missing number `{key}`"))
        };
        let text = |key: &str| v[key].as_str().unwrap_or_default().to_owned();
        let res = |key: &str| -> (u32, u32) {
            let a = &v[key];
            let n = |i: usize| {
                a[i].as_u64()
                    .and_then(|x| u32::try_from(x).ok())
                    .unwrap_or(0)
            };
            (n(0), n(1))
        };
        let passes = |key: &str| -> Vec<PassAverage> {
            v[key]
                .as_array()
                .map(|list| {
                    list.iter()
                        .map(|p| PassAverage {
                            label: p["label"].as_str().unwrap_or_default().to_owned(),
                            avg_ms: p["avg_ms"].as_f64().unwrap_or(0.0),
                            frames: p["frames"]
                                .as_u64()
                                .and_then(|x| u32::try_from(x).ok())
                                .unwrap_or(0),
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let f = &v["frame_ms"];
        let frame = Summary {
            frames: v["frames"].as_u64().unwrap_or(0) as usize,
            avg_ms: num(f, "avg")? as f32,
            min_ms: num(f, "min")? as f32,
            max_ms: num(f, "max")? as f32,
            p50_ms: num(f, "p50")? as f32,
            p95_ms: num(f, "p95")? as f32,
            p99_ms: num(f, "p99")? as f32,
            fps: num(&v, "fps_avg")? as f32,
            low_1_fps: num(&v, "fps_1_low")? as f32,
        };
        Ok(Self {
            version: v["version"].as_u64().unwrap_or(0) as u32,
            name: text("name"),
            meta: BenchMeta {
                scene: text("scene"),
                preset: text("preset"),
                settings: text("settings"),
                render_res: res("render_res"),
                output_res: res("output_res"),
                gpu_name: text("gpu_name"),
                present_mode: text("present_mode"),
                build: text("build"),
            },
            camera: text("camera"),
            warmup_secs: v["warmup_secs"].as_f64().unwrap_or(0.0),
            duration_secs: v["duration_secs"].as_f64().unwrap_or(0.0),
            frame,
            gpu: passes("gpu_ms"),
            gpu_total_ms: v["gpu_total_ms"].as_f64().unwrap_or(0.0),
            cpu: passes("cpu_ms"),
            created_unix: v["created_unix"].as_u64().unwrap_or(0),
        })
    }

    /// The report as CSV: one `metric,value` row per number, easy to paste into a
    /// spreadsheet or diff.
    #[must_use]
    pub fn to_csv(&self) -> String {
        let s = &self.frame;
        let mut out = String::from("metric,value\n");
        let mut row = |k: &str, v: String| {
            out.push_str(&csv_field(k));
            out.push(',');
            out.push_str(&csv_field(&v));
            out.push('\n');
        };
        row("name", self.name.clone());
        row("scene", self.meta.scene.clone());
        row("preset", self.meta.preset.clone());
        let (rw, rh) = self.meta.render_res;
        let (ow, oh) = self.meta.output_res;
        row("render_res", format!("{rw}x{rh}"));
        row("output_res", format!("{ow}x{oh}"));
        row("gpu_name", self.meta.gpu_name.clone());
        row("frames", s.frames.to_string());
        for (k, v) in [
            ("frame_ms_avg", s.avg_ms),
            ("frame_ms_p50", s.p50_ms),
            ("frame_ms_p95", s.p95_ms),
            ("frame_ms_p99", s.p99_ms),
            ("frame_ms_min", s.min_ms),
            ("frame_ms_max", s.max_ms),
            ("fps_avg", s.fps),
            ("fps_1_low", s.low_1_fps),
        ] {
            row(k, format!("{v:.3}"));
        }
        row("gpu_ms_total", format!("{:.3}", self.gpu_total_ms));
        for p in &self.gpu {
            row(&format!("gpu_ms_{}", p.label), format!("{:.3}", p.avg_ms));
        }
        for p in &self.cpu {
            row(&format!("cpu_ms_{}", p.label), format!("{:.3}", p.avg_ms));
        }
        out
    }

    /// File name stem: `<name>-<preset>-<w>x<h>-<unix time>`, filesystem-safe.
    #[must_use]
    pub fn file_stem(&self) -> String {
        let (w, h) = self.meta.output_res;
        let raw = format!(
            "{}-{}-{w}x{h}-{}",
            self.name, self.meta.preset, self.created_unix
        );
        raw.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }

    /// Write `<stem>.json` and `<stem>.csv` into `dir` (created if needed). Returns the
    /// JSON path.
    ///
    /// # Errors
    /// If the folder cannot be created or a file written.
    pub fn write(&self, dir: &Path) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(dir)?;
        let stem = self.file_stem();
        let json_path = dir.join(format!("{stem}.json"));
        let text = serde_json::to_string_pretty(&self.to_json()).unwrap_or_default();
        std::fs::write(&json_path, text + "\n")?;
        std::fs::write(dir.join(format!("{stem}.csv")), self.to_csv())?;
        Ok(json_path)
    }

    /// One line for the log: `gi_demo Balanced 1920x1080: avg 6.10 ms ...`.
    #[must_use]
    pub fn one_line(&self) -> String {
        let s = &self.frame;
        let (w, h) = self.meta.output_res;
        format!(
            "{} {} {w}x{h}: {} frames, avg {:.2} ms ({:.0} FPS), p50 {:.2}, p95 {:.2}, p99 {:.2} ms, 1% low {:.0} FPS, GPU {:.2} ms",
            self.name,
            self.meta.preset,
            s.frames,
            s.avg_ms,
            s.fps,
            s.p50_ms,
            s.p95_ms,
            s.p99_ms,
            s.low_1_fps,
            self.gpu_total_ms
        )
    }
}

/// Round to 3 decimals (microseconds when the unit is ms): reports stay readable.
fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Quote a CSV field if it needs it (comma, quote or newline inside).
fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

/// A side-by-side table of two reports: every frame statistic and GPU pass, with the
/// change from `a` to `b` in percent. Changes beyond `threshold_pct` are flagged
/// (`slower` / `faster`); noise between runs is typically 1-3%.
#[must_use]
pub fn compare(a: &BenchReport, b: &BenchReport, threshold_pct: f64) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "A: {} ({} {}x{}, {})\nB: {} ({} {}x{}, {})\n\n",
        a.name,
        a.meta.preset,
        a.meta.output_res.0,
        a.meta.output_res.1,
        a.meta.gpu_name,
        b.name,
        b.meta.preset,
        b.meta.output_res.0,
        b.meta.output_res.1,
        b.meta.gpu_name,
    ));
    out.push_str(&format!(
        "{:<22} {:>10} {:>10} {:>9}\n",
        "metric (ms)", "A", "B", "change"
    ));
    // For times, bigger is worse; for FPS, bigger is better.
    let mut row = |name: &str, x: f64, y: f64, higher_is_better: bool| {
        let pct = if x.abs() > 1e-9 {
            (y - x) / x * 100.0
        } else {
            0.0
        };
        let worse = if higher_is_better {
            pct < -threshold_pct
        } else {
            pct > threshold_pct
        };
        let better = if higher_is_better {
            pct > threshold_pct
        } else {
            pct < -threshold_pct
        };
        let flag = if worse {
            "  slower"
        } else if better {
            "  faster"
        } else {
            ""
        };
        out.push_str(&format!(
            "{name:<22} {x:>10.3} {y:>10.3} {pct:>+8.1}%{flag}\n"
        ));
    };
    let (fa, fb) = (&a.frame, &b.frame);
    for (name, x, y) in [
        ("frame avg", fa.avg_ms, fb.avg_ms),
        ("frame p50", fa.p50_ms, fb.p50_ms),
        ("frame p95", fa.p95_ms, fb.p95_ms),
        ("frame p99", fa.p99_ms, fb.p99_ms),
        ("frame max", fa.max_ms, fb.max_ms),
    ] {
        row(name, f64::from(x), f64::from(y), false);
    }
    row("FPS avg", f64::from(fa.fps), f64::from(fb.fps), true);
    row(
        "FPS 1% low",
        f64::from(fa.low_1_fps),
        f64::from(fb.low_1_fps),
        true,
    );
    row("GPU total", a.gpu_total_ms, b.gpu_total_ms, false);
    // Every pass of either report, in A's order then B's new ones.
    let mut labels: Vec<&str> = a.gpu.iter().map(|p| p.label.as_str()).collect();
    for p in &b.gpu {
        if !labels.contains(&p.label.as_str()) {
            labels.push(&p.label);
        }
    }
    let find = |r: &BenchReport, l: &str| {
        r.gpu
            .iter()
            .find(|p| p.label == l)
            .map_or(0.0, |p| p.avg_ms)
    };
    for label in labels {
        row(
            &format!("  gpu {label}"),
            find(a, label),
            find(b, label),
            false,
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(list: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let list: Vec<(String, String)> = list
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| list.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
    }

    #[test]
    fn config_from_variables() {
        assert_eq!(BenchConfig::from_vars(vars(&[])), None);
        assert_eq!(
            BenchConfig::from_vars(vars(&[("LIGHTGO_BENCH", "0")])),
            None
        );
        assert_eq!(
            BenchConfig::from_vars(vars(&[("LIGHTGO_BENCH", "x")])),
            None
        );
        let c = BenchConfig::from_vars(vars(&[
            ("LIGHTGO_BENCH", "12"),
            ("LIGHTGO_BENCH_WARMUP", "1.5"),
            ("LIGHTGO_BENCH_CAMERA", "still"),
            ("LIGHTGO_BENCH_OUT", "/tmp/b"),
            ("LIGHTGO_BENCH_NAME", "gi"),
        ]))
        .unwrap();
        assert_eq!(c.duration, Duration::from_secs(12));
        assert_eq!(c.warmup, Duration::from_millis(1500));
        assert_eq!(c.camera, BenchCamera::Still);
        assert_eq!(c.out_dir, PathBuf::from("/tmp/b"));
        assert_eq!(c.name.as_deref(), Some("gi"));
        let d = BenchConfig::from_vars(vars(&[("LIGHTGO_BENCH", "5")])).unwrap();
        assert_eq!(d.warmup, BenchConfig::DEFAULT_WARMUP);
        assert!(matches!(d.camera, BenchCamera::Spin { .. }));
    }

    #[test]
    fn camera_paths() {
        assert_eq!(BenchCamera::from_name("STILL"), Some(BenchCamera::Still));
        assert_eq!(
            BenchCamera::from_name("spin:8"),
            Some(BenchCamera::Spin { period_secs: 8.0 })
        );
        assert_eq!(BenchCamera::from_name("spin:-1"), None);
        let spin = BenchCamera::Spin { period_secs: 4.0 };
        assert_eq!(BenchCamera::from_name(&spin.name()), Some(spin));
        assert!((spin.yaw_at(1.0) - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
        assert_eq!(spin.yaw_at(4.0), 0.0);
        assert_eq!(BenchCamera::Still.yaw_at(3.0), 0.0);
    }

    fn sample_run() -> BenchReport {
        let config = BenchConfig {
            warmup: Duration::from_secs(1),
            duration: Duration::from_secs(2),
            name: Some("test".to_owned()),
            ..BenchConfig::new(2.0)
        };
        let t0 = Instant::now();
        let mut r = BenchRecorder::new(config, t0);
        let gpu = |seq| GpuFrame {
            seq,
            recorded_at: t0,
            passes: vec![
                ("trace", Duration::from_millis(4)),
                ("post", Duration::from_millis(1)),
            ],
        };
        assert_eq!(
            r.frame(t0, Some(9.0), Some(&gpu(0)), &[]),
            BenchState::Warmup
        );
        let start = t0 + Duration::from_secs(1);
        assert_eq!(
            r.frame(start, Some(9.0), Some(&gpu(1)), &[]),
            BenchState::Recording
        );
        // 10 frames of 10 ms then one of 20 ms; GPU frame 1 belongs to the warm-up.
        for i in 0..11u64 {
            let ms = if i == 10 { 20.0 } else { 10.0 };
            let now = start + Duration::from_millis(10 * (i + 1));
            let state = r.frame(now, Some(ms), Some(&gpu(1 + i / 2)), &[("sim", 1.0)]);
            assert_eq!(state, BenchState::Recording);
        }
        assert!((r.recording_time(start + Duration::from_secs(1)) - 1.0).abs() < 1e-3);
        assert_eq!(
            r.frame(start + Duration::from_secs(2), None, None, &[]),
            BenchState::Done
        );
        assert_eq!(
            r.frame(start + Duration::from_secs(3), Some(1.0), None, &[]),
            BenchState::Done
        );
        r.finish(BenchMeta {
            scene: "scenes/gi_demo.json".to_owned(),
            preset: "Balanced".to_owned(),
            settings: "TAA + CAS 0.5 (Balanced)".to_owned(),
            render_res: (1280, 720),
            output_res: (1920, 1080),
            gpu_name: "Test GPU, \"fast\"".to_owned(),
            present_mode: "mailbox".to_owned(),
            build: "release".to_owned(),
        })
    }

    #[test]
    fn recorder_skips_warmup_and_averages_passes() {
        let report = sample_run();
        assert_eq!(report.name, "test");
        assert_eq!(report.frame.frames, 11);
        assert!((report.frame.avg_ms - 120.0 / 11.0).abs() < 1e-4);
        assert_eq!(report.frame.max_ms, 20.0);
        // GPU seqs 1..=6 seen while recording; 1 was the warm-up's: 5 new frames.
        assert_eq!(report.gpu.len(), 2);
        assert_eq!(report.gpu[0].label, "trace");
        assert!((report.gpu[0].avg_ms - 4.0).abs() < 1e-9);
        assert_eq!(report.gpu[0].frames, 5);
        assert!((report.gpu_total_ms - 5.0).abs() < 1e-9);
        assert_eq!(report.cpu[0].label, "sim");
        assert!((report.cpu[0].avg_ms - 1.0).abs() < 1e-9);
    }

    #[test]
    fn report_json_round_trips() {
        let report = sample_run();
        let text = serde_json::to_string_pretty(&report.to_json()).unwrap();
        // The documented field names.
        for key in [
            "\"frame_ms\"",
            "\"p50\"",
            "\"p95\"",
            "\"p99\"",
            "\"fps_1_low\"",
            "\"gpu_ms\"",
            "\"gpu_total_ms\"",
            "\"render_res\"",
            "\"preset\"",
            "\"version\": 1",
        ] {
            assert!(text.contains(key), "{key} missing:\n{text}");
        }
        let back = BenchReport::from_json(&text).unwrap();
        assert_eq!(back.name, report.name);
        assert_eq!(back.meta, report.meta);
        assert_eq!(back.frame.frames, report.frame.frames);
        assert!((back.frame.p99_ms - report.frame.p99_ms).abs() < 1e-3);
        assert_eq!(back.gpu.len(), 2);
        assert!((back.gpu_total_ms - 5.0).abs() < 1e-9);
        assert!(BenchReport::from_json("{}").is_err());
        assert!(BenchReport::from_json("nope").is_err());
    }

    #[test]
    fn report_csv_has_one_row_per_metric() {
        let csv = sample_run().to_csv();
        let mut lines = csv.lines();
        assert_eq!(lines.next(), Some("metric,value"));
        assert!(csv.contains("\nframe_ms_p99,"));
        assert!(csv.contains("\ngpu_ms_trace,4.000\n"));
        assert!(csv.contains("\nrender_res,1280x720\n"));
        // The comma and quotes in the GPU name are quoted.
        assert!(
            csv.contains("\ngpu_name,\"Test GPU, \"\"fast\"\"\"\n"),
            "{csv}"
        );
        assert!(csv.lines().skip(1).all(|l| l.contains(',')));
    }

    #[test]
    fn report_written_to_disk() {
        let dir = std::env::temp_dir().join(format!("lg_bench_test_{}", std::process::id()));
        let report = sample_run();
        let path = report.write(&dir).unwrap();
        assert!(path.extension().is_some_and(|e| e == "json"));
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        assert!(stem.starts_with("test-Balanced-1920x1080-"), "{stem}");
        let back = BenchReport::from_json(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back.frame.frames, 11);
        assert!(path.with_extension("csv").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn compare_flags_regressions() {
        let a = sample_run();
        let mut b = a.clone();
        b.frame.avg_ms *= 1.2;
        b.frame.fps /= 1.2;
        b.gpu[0].avg_ms = 2.0;
        b.gpu_total_ms = 3.0;
        let table = compare(&a, &b, 3.0);
        let line = |name: &str| {
            table
                .lines()
                .find(|l| l.starts_with(name))
                .unwrap_or_else(|| panic!("{name} missing:\n{table}"))
                .to_owned()
        };
        assert!(line("frame avg").contains("+20.0%  slower"), "{table}");
        assert!(line("FPS avg").ends_with("slower"), "{table}");
        assert!(line("  gpu trace").contains("-50.0%  faster"), "{table}");
        assert!(!line("frame p50").contains("slower"), "{table}");
    }
}
