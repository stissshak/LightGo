//! A tiny headless app hosting the endpoint: the reference host for tests, the
//! `headless_host` example and the MCP server's live-mode tests.
//!
//! It is also the template for real hosts (client, editor): see how [`DemoHost`]
//! implements the hooks and how [`run_frame`] calls `pump` once per frame.
//!
//! The world: a few named entities (Ground, Crate, Lamp, Orbiter) and one player. The
//! Orbiter circles the origin (one lap every 4 s) so ticking is visible in its
//! `Transform`. Screenshots are a 64x64 top-down plot of entity positions, generated in
//! code, so the whole image path (host -> base64 -> MCP image content) is exercised
//! without a GPU.

use std::io::Cursor;
use std::time::{Duration, Instant};

use lg_command::{Command, Name, execute};
use lg_ecs::World;
use lg_engine::{
    App, CurrentTick, FixedDt, MoveConfig, MovementPlugin, Stage, reflect::register_world_types,
    sim_math, spawn_player,
};
use lg_math::{Transform, Vec3};
use serde_json::{Map, Value, json};

use crate::endpoint::{RemoteEndpoint, RemoteHost, Responder};
use crate::protocol::RemoteError;

/// Marks the entity moved by `orbit_system` (the demo host's only system).
#[derive(Debug, Clone, Copy)]
pub struct Orbiter;

/// FixedUpdate: move every [`Orbiter`] on a 4 m circle, one lap per 4 s. Uses the tick
/// number and `sim_math` (deterministic), like real gameplay code must.
fn orbit_system(world: &mut World) {
    let tick = world.resource::<CurrentTick>().map_or(0, |t| t.0.0);
    let dt = world.resource::<FixedDt>().map_or(1.0 / 64.0, |d| d.0);
    let angle = tick as f32 * dt * std::f32::consts::TAU / 4.0;
    let (s, c) = sim_math::sin_cos(angle);
    for (_, t) in world.query::<(&Orbiter, &mut Transform)>() {
        t.translation = Vec3::new(4.0 * c, 1.0, 4.0 * s);
        t.rotation = sim_math::quat_from_rotation_y(-angle);
    }
}

/// The demo app at `tick_hz`, with its entities.
///
/// # Panics
/// Never in practice (the seed commands are fixed and valid).
#[must_use]
pub fn demo_app(tick_hz: u32) -> App {
    let mut app = App::new(tick_hz);
    register_world_types(app.world_mut());
    app.insert_resource(MoveConfig::default());
    app.add_plugin(MovementPlugin);
    app.add_system(Stage::FixedUpdate, orbit_system);
    let world = app.world_mut();
    // Built with commands, like a tool would (and so they get ids and names).
    for json in [
        r#"{"op": "spawn", "name": "Ground", "components": {"Transform": {"scale": [20, 1, 20]}}}"#,
        r#"{"op": "spawn", "name": "Crate", "components": {"Transform": {"translation": [2, 0.5, -3]}}}"#,
        r#"{"op": "spawn", "name": "Lamp", "components": {"Transform": {"translation": [-3, 4, 2]}}}"#,
        r#"{"op": "spawn", "name": "Orbiter", "components": {"Transform": {"translation": [4, 1, 0]}}}"#,
    ] {
        let cmd = Command::from_json(json).expect("valid seed command");
        execute(world, &cmd).expect("seed command succeeds");
    }
    let orbiter = lg_command::identity::find_by_name(world, "Orbiter")[0];
    world.insert(orbiter, Orbiter);
    // A player spawned by game code: gets its EntityId lazily on the first command.
    let player = spawn_player(world, 1, Vec3::new(0.0, 0.0, 6.0), &MoveConfig::default());
    world.insert(player, Name("Player1".into()));
    app
}

/// The demo's hooks: pause/play/step/stop, status with fps, deferred screenshots.
#[derive(Debug)]
pub struct DemoHost {
    pub paused: bool,
    /// Ticks still to run while paused (from `step`).
    pub pending_steps: u32,
    /// Measured frames per second (smoothed).
    pub fps: f32,
    /// Screenshots requested this frame, answered next frame: on a real renderer the
    /// image only exists after the GPU finished the frame, so hosts must be able to reply
    /// later. The demo does the same to exercise that path.
    pending_screenshots: Vec<Responder>,
}

impl Default for DemoHost {
    fn default() -> Self {
        Self {
            paused: false,
            pending_steps: 0,
            fps: 0.0,
            pending_screenshots: Vec::new(),
        }
    }
}

impl RemoteHost for DemoHost {
    fn status(&mut self, _world: &World) -> Map<String, Value> {
        let v = json!({
            "mode": "headless demo",
            "paused": self.paused,
            "fps": (self.fps * 10.0).round() / 10.0,
        });
        v.as_object().cloned().unwrap_or_default()
    }

    fn screenshot(&mut self, _world: &mut World, reply: Responder) {
        self.pending_screenshots.push(reply);
    }

    fn play(&mut self, _world: &mut World) -> Result<Value, RemoteError> {
        self.paused = false;
        self.pending_steps = 0;
        Ok(json!({"paused": false}))
    }

    fn pause(&mut self, _world: &mut World) -> Result<Value, RemoteError> {
        self.paused = true;
        Ok(json!({"paused": true}))
    }

    /// The demo has no edit world to go back to, so `stop` just pauses (and drops queued
    /// steps): the closest thing, and it lets tools test the call.
    fn stop(&mut self, _world: &mut World) -> Result<Value, RemoteError> {
        self.paused = true;
        self.pending_steps = 0;
        Ok(json!({"stopped": true, "paused": true,
                  "note": "headless demo: no play mode, so stop pauses the simulation"}))
    }

    fn step(&mut self, world: &mut World, ticks: u32) -> Result<Value, RemoteError> {
        if !self.paused {
            return Err(RemoteError::new(
                "not_paused",
                "step only works while paused; call pause first",
            ));
        }
        self.pending_steps = self.pending_steps.saturating_add(ticks);
        let tick = world.resource::<CurrentTick>().map_or(0, |t| t.0.0);
        Ok(json!({"queued_ticks": self.pending_steps, "from_tick": tick}))
    }
}

/// One frame of the host loop: simulate (unless paused), answer last frame's
/// screenshots, then handle remote requests. Returns the ticks simulated.
pub fn run_frame(
    app: &mut App,
    endpoint: &mut RemoteEndpoint,
    host: &mut DemoHost,
    frame_dt: Duration,
) -> u32 {
    let ticks = if !host.paused {
        app.update(frame_dt)
    } else if host.pending_steps > 0 {
        // Exactly one tick's worth of time = exactly one tick (the accumulator is
        // not fed while paused, so nothing is left over).
        let n = host.pending_steps.min(8);
        let tick = app.clock().tick_duration();
        for _ in 0..n {
            app.update(tick);
        }
        host.pending_steps -= n;
        n
    } else {
        0
    };
    for reply in host.pending_screenshots.drain(..) {
        match top_down_png(app.world()) {
            Ok(png) => reply.png(&png, PLOT_SIZE, PLOT_SIZE),
            Err(e) => reply.err(RemoteError::new("screenshot_failed", e)),
        }
    }
    endpoint.pump(app.world_mut(), host);
    ticks
}

/// Run [`run_frame`] at about `fps` until `stop()` is true.
pub fn run_loop(
    app: &mut App,
    endpoint: &mut RemoteEndpoint,
    host: &mut DemoHost,
    fps: u32,
    stop: impl Fn() -> bool,
) {
    let frame = Duration::from_secs(1) / fps.max(1);
    let mut last = Instant::now();
    while !stop() {
        let now = Instant::now();
        let dt = now - last;
        last = now;
        if dt > Duration::ZERO {
            let instant = 1.0 / dt.as_secs_f32();
            host.fps = if host.fps == 0.0 {
                instant
            } else {
                host.fps * 0.9 + instant * 0.1
            };
        }
        run_frame(app, endpoint, host, dt);
        if let Some(rest) = frame.checked_sub(now.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

/// Side of the top-down plot in pixels.
pub const PLOT_SIZE: u32 = 64;

/// A 64x64 PNG: the XZ plane from -10 to +10 m seen from above (+X right, -Z up), one
/// colored dot per entity with a `Transform`.
///
/// # Errors
/// If PNG encoding fails (it does not, for an in-memory buffer).
pub fn top_down_png(world: &World) -> Result<Vec<u8>, String> {
    let size = PLOT_SIZE;
    let mut img = image::RgbImage::from_pixel(size, size, image::Rgb([24, 26, 32]));
    // Axes through the origin.
    for i in 0..size {
        img.put_pixel(i, size / 2, image::Rgb([50, 54, 64]));
        img.put_pixel(size / 2, i, image::Rgb([50, 54, 64]));
    }
    let to_px = |v: f32| ((v + 10.0) / 20.0 * size as f32) as i64;
    for (i, t) in world.query_ref::<&Transform>().enumerate() {
        let (px, py) = (to_px(t.translation.x), to_px(t.translation.z));
        let palette = [
            [255, 196, 64],
            [96, 200, 255],
            [140, 255, 120],
            [255, 110, 140],
            [210, 150, 255],
        ];
        let color = image::Rgb(palette[i % palette.len()]);
        for dy in -1..=1 {
            for dx in -1..=1 {
                let (x, y) = (px + dx, py + dy);
                if (0..i64::from(size)).contains(&x) && (0..i64::from(size)).contains(&y) {
                    img.put_pixel(x as u32, y as u32, color);
                }
            }
        }
    }
    let mut png = Vec::new();
    img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(png)
}
