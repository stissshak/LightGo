//! LightGo game client.
//!
//! Milestone 2: open a window and ray trace a slowly rotating triangle every frame, while a
//! 64 Hz fixed-step clock ticks in the background (the future home of the simulation).
//!
//! Environment variables for automated checks:
//! - `LIGHTGO_SMOKE_TEST_SECS=4 cargo run -p client` resizes the window halfway through
//!   (exercising swapchain recreation) and then exits through the normal shutdown path, so
//!   validation output for the whole lifetime can be checked without a human.
//! - `LIGHTGO_SCREENSHOT=out.png` saves one frame as a PNG about one second after start.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use lg_core::FixedClock;
use lg_platform::{App, AppControl, InputState, KeyCode, Window, WindowConfig};
use lg_render::Renderer;

const TICK_RATE_HZ: u32 = 64;
/// How long after start `LIGHTGO_SCREENSHOT` takes its picture (lets the triangle turn a bit).
const SCREENSHOT_DELAY: Duration = Duration::from_secs(1);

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
        }
    }
}

impl App for Client {
    fn init(&mut self, window: &Window) -> Result<()> {
        let renderer = Renderer::new(window)?;
        log::info!("Rendering on {}", renderer.gpu_name());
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
            renderer.render_frame(running.as_secs_f32())?;
        }
        Ok(AppControl::Continue)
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
