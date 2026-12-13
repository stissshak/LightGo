//! LightGo game client.
//!
//! Milestone 3: load the test level (`assets/levels/test_level.glb`) and ray trace it with
//! sun shadows, seen from a camera slowly orbiting the level. A 64 Hz fixed-step clock
//! ticks in the background (the future home of the simulation; player movement comes next).
//!
//! Environment variables:
//! - `LIGHTGO_SMOKE_TEST_SECS=4 cargo run -p client` resizes the window halfway through
//!   (exercising swapchain recreation) and then exits through the normal shutdown path, so
//!   validation output for the whole lifetime can be checked without a human.
//! - `LIGHTGO_SCREENSHOT=out.png` saves one frame as a PNG about one second after start.
//! - `LIGHTGO_ORBIT_START_DEG=120` starts the orbiting camera at another angle (degrees),
//!   e.g. to take screenshots from different sides.
//! - `LIGHTGO_LEVEL=path/to/level.glb` loads another glTF/GLB file.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use lg_core::FixedClock;
use lg_math::{Mat3, Quat, Transform, Vec3};
use lg_platform::{App, AppControl, InputState, KeyCode, Window, WindowConfig};
use lg_render::{FrameParams, Renderer};

const TICK_RATE_HZ: u32 = 64;
/// How long after start `LIGHTGO_SCREENSHOT` takes its picture.
const SCREENSHOT_DELAY: Duration = Duration::from_secs(1);
/// The level loaded at startup, relative to the workspace root.
const DEFAULT_LEVEL: &str = "assets/levels/test_level.glb";

/// The temporary showcase camera: circles the level, looking at its middle.
const ORBIT_CENTER: Vec3 = Vec3::new(0.0, 0.0, -2.0);
const ORBIT_RADIUS: f32 = 27.0;
const ORBIT_HEIGHT: f32 = 15.0;
const ORBIT_RADIANS_PER_SECOND: f32 = 0.08;
const CAMERA_FOV_Y_DEGREES: f32 = 60.0;

struct Client {
    /// `None` until the platform layer gives us a window.
    renderer: Option<Renderer>,
    clock: FixedClock,
    start: Instant,
    last_frame: Instant,
    // FPS counter, reported once per second.
    stats_since: Instant,
    frames_since: u32,
    /// Set from `LIGHTGO_SMOKE_TEST_SECS`: run this long, then exit.
    smoke_test: Option<SmokeTest>,
    /// Set from `LIGHTGO_SCREENSHOT`: where to save one screenshot; taken (`None`) once
    /// requested.
    screenshot: Option<PathBuf>,
    /// Orbit angle at time 0, radians (from `LIGHTGO_ORBIT_START_DEG`).
    orbit_start: f32,
}

struct SmokeTest {
    duration: Duration,
    resized: bool,
}

impl Client {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            renderer: None,
            clock: FixedClock::new(TICK_RATE_HZ),
            start: now,
            last_frame: now,
            stats_since: now,
            frames_since: 0,
            smoke_test: std::env::var("LIGHTGO_SMOKE_TEST_SECS")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .map(|secs| SmokeTest {
                    duration: Duration::from_secs_f32(secs),
                    resized: false,
                }),
            screenshot: std::env::var_os("LIGHTGO_SCREENSHOT").map(PathBuf::from),
            orbit_start: std::env::var("LIGHTGO_ORBIT_START_DEG")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or(35.0)
                .to_radians(),
        }
    }
}

impl App for Client {
    fn init(&mut self, window: &Window) -> Result<()> {
        let mut renderer = Renderer::new(window)?;
        log::info!("Rendering on {}", renderer.gpu_name());
        let level = level_path();
        let scene = lg_assets::load_gltf(&level)
            .with_context(|| format!("failed to load level {}", level.display()))?;
        log::info!(
            "Loaded {}: {} mesh(es), {} node(s)",
            level.display(),
            scene.meshes.len(),
            scene.nodes.len()
        );
        renderer.load_scene(&scene)?;
        self.renderer = Some(renderer);
        let now = Instant::now();
        self.last_frame = now;
        self.stats_since = now;
        Ok(())
    }

    fn resized(&mut self, width: u32, height: u32) {
        if let Some(renderer) = &mut self.renderer {
            renderer.resize(width, height);
        }
    }

    fn frame(&mut self, window: &Window, input: &InputState) -> Result<AppControl> {
        if input.was_key_pressed(KeyCode::Escape) {
            return Ok(AppControl::Exit);
        }
        if let Some(smoke) = &mut self.smoke_test {
            let running = self.start.elapsed();
            if running >= smoke.duration {
                log::info!("Smoke test finished, exiting");
                return Ok(AppControl::Exit);
            }
            if !smoke.resized && running >= smoke.duration / 2 {
                smoke.resized = true;
                log::info!("Smoke test: requesting a window resize to 960x540");
                window.request_inner_size(960, 540);
            }
        }

        let now = Instant::now();
        let frame_time = now - self.last_frame;
        self.last_frame = now;

        // Fixed-step simulation: run as many 1/64 s ticks as real time allows.
        for _ in 0..self.clock.accumulate(frame_time) {
            self.clock.advance();
            // Simulation goes here (later milestones).
        }

        self.frames_since += 1;
        let elapsed = now - self.stats_since;
        if elapsed >= Duration::from_secs(1) {
            log::info!(
                "tick {} | {:.1} FPS",
                self.clock.current_tick().0,
                f64::from(self.frames_since) / elapsed.as_secs_f64()
            );
            self.frames_since = 0;
            self.stats_since = now;
        }

        if let Some(renderer) = &mut self.renderer {
            let running = now - self.start;
            if let Some(path) = self.screenshot.take_if(|_| running >= SCREENSHOT_DELAY) {
                renderer.request_screenshot(path);
            }
            // Rendering (not gameplay) may use wall-clock time: it only animates visuals.
            let time = running.as_secs_f32();
            renderer.render_frame(&FrameParams {
                camera_transform: orbit_camera(self.orbit_start + time * ORBIT_RADIANS_PER_SECOND),
                fov_y: CAMERA_FOV_Y_DEGREES.to_radians(),
                time,
            })?;
        }
        Ok(AppControl::Continue)
    }
}

/// `LIGHTGO_LEVEL`, or the default test level. Relative paths are tried from the current
/// directory first, then from the workspace root (so `cargo run` works from anywhere in
/// the repository).
fn level_path() -> PathBuf {
    let path = std::env::var_os("LIGHTGO_LEVEL")
        .map_or_else(|| PathBuf::from(DEFAULT_LEVEL), PathBuf::from);
    if path.is_relative() && !path.exists() {
        let from_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(&path);
        if from_root.exists() {
            return from_root;
        }
    }
    path
}

/// The camera on its orbit at `angle` radians, looking at [`ORBIT_CENTER`].
///
/// Built from a look-at basis: the camera looks down its local -Z (engine convention), so
/// the rotation's columns are (right, up, -forward).
fn orbit_camera(angle: f32) -> Transform {
    let eye = ORBIT_CENTER
        + Vec3::new(
            angle.sin() * ORBIT_RADIUS,
            ORBIT_HEIGHT,
            angle.cos() * ORBIT_RADIUS,
        );
    let forward = (ORBIT_CENTER - eye).normalize();
    let right = forward.cross(Vec3::Y).normalize();
    let up = right.cross(forward);
    Transform {
        translation: eye,
        rotation: Quat::from_mat3(&Mat3::from_cols(right, up, -forward)),
        scale: Vec3::ONE,
    }
}

fn main() -> Result<()> {
    lg_core::log_init::init();
    let config = WindowConfig {
        title: "LightGo".to_owned(),
        ..WindowConfig::default()
    };
    lg_platform::run(config, Client::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The orbit camera must look at the orbit center along its local -Z, with +Y roughly
    /// up (the convention `lg_render::FrameParams` expects).
    #[test]
    fn orbit_camera_looks_at_center() {
        for degrees in [0.0f32, 35.0, 215.0, 300.0] {
            let cam = orbit_camera(degrees.to_radians());
            let looking = cam.rotation * Vec3::NEG_Z;
            let wanted = (ORBIT_CENTER - cam.translation).normalize();
            assert!(
                looking.dot(wanted) > 0.9999,
                "{degrees} deg: {looking} vs {wanted}"
            );
            assert!((cam.rotation * Vec3::Y).y > 0.0, "camera is upside down");
            assert!(cam.rotation.is_normalized());
        }
    }
}
