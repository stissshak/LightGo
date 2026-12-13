//! LightGo game client.
//!
//! Milestone 3: walk around the ray-traced test level in first person.
//!
//! Controls: click to capture the mouse, WASD to move, Space to jump, Ctrl or C to crouch,
//! mouse to look. Escape releases the mouse; Escape again (or closing the window) quits.
//!
//! Environment variables:
//! - `LIGHTGO_SMOKE_TEST_SECS=4 cargo run -p client` resizes the window halfway through
//!   (exercising swapchain recreation) and then exits through the normal shutdown path, so
//!   validation output for the whole lifetime can be checked without a human.
//! - `LIGHTGO_SCREENSHOT=out.png` saves one frame as a PNG about one second after start.
//! - `LIGHTGO_LEVEL=path/to/level.glb` loads another glTF/GLB file.
//! - `LIGHTGO_SENSITIVITY=0.05` mouse sensitivity in degrees per pixel (default ≈ 0.044,
//!   like CS:GO's `sensitivity 2` × `m_yaw 0.022`).
//! - `LIGHTGO_PRESENT_MODE=mailbox` renders uncapped (MAILBOX) instead of vsync (FIFO, the
//!   default; `vsync` selects it explicitly). Handy for measuring raw render speed, which
//!   vsync hides.
//! - `LIGHTGO_DEMO_BOTS=4` spawns 4 render-only fake players walking in circles in front
//!   of the spawn point (see `bots.rs`): a renderer test for moving objects, no networking.
//!
//! The once-per-second FPS log line also says where the CPU waited (GPU fence, swapchain
//! acquire, present). On Wayland a window that nobody can see (hidden behind others,
//! minimized, or the screen is locked) is throttled by the compositor, about 20 FPS on
//! KWin: the line then flags it, because that number says nothing about engine speed.

mod bots;
mod game;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use lg_engine::FrameInput;
use lg_math::Vec2;
use lg_platform::{App, AppControl, InputState, KeyCode, MouseButton, Window, WindowConfig};
use lg_render::{FrameParams, PresentModePreference, Renderer, RendererOptions, WaitStats};

use crate::bots::Bots;
use crate::game::Game;

/// How long after start `LIGHTGO_SCREENSHOT` takes its picture.
const SCREENSHOT_DELAY: Duration = Duration::from_secs(1);
/// The level loaded at startup, relative to the workspace root.
const DEFAULT_LEVEL: &str = "assets/levels/test_level.glb";

struct Client {
    /// `None` until the platform layer gives us a window.
    renderer: Option<Renderer>,
    game: Option<Game>,
    /// `LIGHTGO_DEMO_BOTS` fake players (render-only), if requested.
    bots: Option<Bots>,
    start: Instant,
    last_frame: Instant,
    // FPS counter, reported once per second.
    stats_since: Instant,
    frames_since: u32,
    /// Whether the mouse was captured last frame (to notice when we lose it).
    was_captured: bool,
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
            game: None,
            bots: None,
            start: now,
            last_frame: now,
            stats_since: now,
            frames_since: 0,
            was_captured: false,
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
        let options = RendererOptions {
            present_mode: present_mode_from_env(),
        };
        let mut renderer = Renderer::with_options(window, options)?;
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
        if let Some(count) = bots::count_from_env() {
            // Size the model like the simulation's players, so bots look as big as the
            // collision box a real player has.
            let cfg = lg_engine::MoveConfig::default();
            let dims = lg_assets::primitives::PlayerDims {
                height: cfg.stand_height,
                half_width: cfg.half_width,
            };
            self.bots = Some(Bots::new(&mut renderer, count, dims)?);
        }
        let mut game = Game::new(&scene);
        if let Some(sensitivity) = std::env::var("LIGHTGO_SENSITIVITY")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
        {
            game.set_sensitivity(sensitivity.to_radians());
        }
        self.game = Some(game);
        self.renderer = Some(renderer);
        log::info!("Click the window to capture the mouse; Escape releases it");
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
        // Escape: first release the mouse, then (if already released) quit.
        let mut just_captured = false;
        if input.was_key_pressed(KeyCode::Escape) {
            if window.is_cursor_captured() {
                window.set_cursor_captured(false);
            } else {
                return Ok(AppControl::Exit);
            }
        } else if input.was_button_pressed(MouseButton::Left) && !window.is_cursor_captured() {
            // This click only captures the mouse; it must not also fire a weapon.
            just_captured = window.set_cursor_captured(true);
        }
        // The capturing click's frame is not gameplay yet (no shot, no mouse jump).
        let captured = window.is_cursor_captured() && !just_captured;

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

        let (Some(game), Some(renderer)) = (&mut self.game, &mut self.renderer) else {
            return Ok(AppControl::Continue);
        };

        // Losing the mouse (Escape, focus loss) drops anything buffered, so the view
        // doesn't jump and keys don't stay "held" while the player isn't playing.
        if self.was_captured && !captured {
            game.clear_input();
        }
        self.was_captured = captured;

        // Only a captured mouse controls the player: while the cursor is free the user is
        // clicking around the desktop, not aiming.
        let frame_input = if captured {
            frame_input(input)
        } else {
            FrameInput::default()
        };
        let snapshot = game.frame(&frame_input, frame_time);
        let camera = snapshot.camera;

        self.frames_since += 1;
        let elapsed = now - self.stats_since;
        if elapsed >= Duration::from_secs(1) {
            let eye = camera.transform.translation;
            let fps = f64::from(self.frames_since) / elapsed.as_secs_f64();
            let waits = renderer.take_wait_stats();
            log::info!(
                "tick {} | {fps:.1} FPS | {} | eye ({:.2}, {:.2}, {:.2}){}",
                game.current_tick(),
                format_waits(&waits),
                eye.x,
                eye.y,
                eye.z,
                throttle_note(fps, &waits, elapsed)
            );
            self.frames_since = 0;
            self.stats_since = now;
        }

        let running = now - self.start;
        if let Some(path) = self.screenshot.take_if(|_| running >= SCREENSHOT_DELAY) {
            renderer.request_screenshot(path);
        }
        // Rendering (not gameplay) may use wall-clock time: it only animates visuals.
        let time = running.as_secs_f32();
        let instances = match &mut self.bots {
            Some(bots) => bots.instances(time),
            None => &[],
        };
        renderer.render_frame(&FrameParams {
            camera_transform: camera.transform,
            fov_y: camera.fov_y,
            time,
            instances,
        })?;
        Ok(AppControl::Continue)
    }
}

/// Keyboard + mouse state of this frame as plain engine data.
///
/// A key counts if it is down now *or* was pressed at any moment this frame, so a tap
/// shorter than one frame still reaches the simulation.
fn frame_input(input: &InputState) -> FrameInput {
    let key = |k: KeyCode| input.is_key_down(k) || input.was_key_pressed(k);
    let button = |b: MouseButton| input.is_button_down(b) || input.was_button_pressed(b);
    let (dx, dy) = input.mouse_delta();
    FrameInput {
        // Raw mouse counts (f64) -> f32: a single frame's delta is small, so no precision
        // is lost here; the mapper accumulates in f64 internally.
        mouse_delta_px: Vec2::new(dx as f32, dy as f32),
        forward: key(KeyCode::KeyW),
        back: key(KeyCode::KeyS),
        left: key(KeyCode::KeyA),
        right: key(KeyCode::KeyD),
        jump: key(KeyCode::Space),
        crouch: key(KeyCode::ControlLeft) || key(KeyCode::KeyC),
        fire: button(MouseButton::Left),
        alt_fire: button(MouseButton::Right),
        reload: key(KeyCode::KeyR),
    }
}

/// Average blocking time per frame, e.g. `wait/frame: gpu 0.2 acquire 50.4 present 0.0 ms`.
fn format_waits(waits: &WaitStats) -> String {
    let per_frame_ms = |d: Duration| d.as_secs_f64() * 1e3 / f64::from(waits.frames.max(1));
    format!(
        "wait/frame: gpu {:.1} acquire {:.1} present {:.1} ms",
        per_frame_ms(waits.fence),
        per_frame_ms(waits.acquire),
        per_frame_ms(waits.present)
    )
}

/// A warning suffix for the FPS line when the frame rate is low *because the compositor is
/// holding our swapchain images*, not because rendering is slow.
///
/// With vsync (FIFO) on Wayland, `vkAcquireNextImageKHR` blocks until the compositor lets
/// the previous frame through. For a window that is not visible (behind other windows,
/// minimized, or under the lock screen) KWin only does that at a slow fallback rate
/// (measured: every ~50 ms, i.e. 19.7 FPS). That is the compositor saving power, not a
/// bug: a visible window runs at the display refresh rate.
fn throttle_note(fps: f64, waits: &WaitStats, period: Duration) -> &'static str {
    let blocked = (waits.acquire + waits.present).as_secs_f64();
    // Below 30 FPS and more than 3/4 of the time spent waiting on presentation.
    if fps < 30.0 && blocked > 0.75 * period.as_secs_f64() {
        " | throttled by the compositor (window hidden or screen locked?), not render speed"
    } else {
        ""
    }
}

/// `LIGHTGO_PRESENT_MODE`: `mailbox` for uncapped rendering, otherwise vsync.
fn present_mode_from_env() -> PresentModePreference {
    match std::env::var("LIGHTGO_PRESENT_MODE")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "vsync" | "fifo" => PresentModePreference::Vsync,
        "mailbox" => PresentModePreference::Mailbox,
        other => {
            log::warn!("Unknown LIGHTGO_PRESENT_MODE '{other}', using vsync");
            PresentModePreference::Vsync
        }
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

fn main() -> Result<()> {
    lg_core::log_init::init();
    let config = WindowConfig {
        title: "LightGo".to_owned(),
        ..WindowConfig::default()
    };
    lg_platform::run(config, Client::new())
}
