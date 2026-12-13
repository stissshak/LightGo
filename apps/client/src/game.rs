//! The local game simulation: an [`lg_engine::App`] with one locally controlled player
//! walking around the loaded level.
//!
//! Everything here is plain engine code (no window, no Vulkan): `main.rs` feeds it one
//! [`FrameInput`] per frame and reads back a [`RenderSnapshot`] to draw.
//!
//! Tick flow (FixedUpdate, in this order — lg_ecs has no system ordering, so order of
//! registration is the order of execution):
//! 1. [`local_input_system`] turns the buffered mouse/keyboard frames into exactly one
//!    [`PlayerInput`](lg_engine::PlayerInput) for this tick and stores it in the local
//!    player's [`CurrentInput`]. Later (milestone 5) this same input is also sent to the
//!    server: what we simulate locally is exactly what the server will simulate.
//! 2. [`MovementPlugin`]'s system runs the deterministic character controller.

use std::time::Duration;

use lg_assets::SceneAsset;
use lg_ecs::{Entity, World};
use lg_engine::{
    App, Camera, CurrentInput, CurrentTick, FrameInput, FrameTicks, InputMapper, MoveConfig,
    MovementPlugin, Player, RenderSnapshot, SharedCollision, Stage, spawn_player,
};
use lg_game::TICK_RATE_HZ;
use lg_math::Vec3;

use crate::session::{Session, View};

/// The test level keeps its origin clear for spawning (see `apps/levelgen`).
const SPAWN_POINT: Vec3 = Vec3::new(0.0, 0.0, 0.0);
/// Network id of the local player. A real id comes from the server in milestone 5.
const LOCAL_PLAYER_ID: u32 = 0;

/// Resource: the local keyboard/mouse sampler. Lives in the World so the FixedUpdate input
/// system can reach it.
struct LocalInput(InputMapper);

/// Resource: which entity the local keyboard and mouse control.
#[derive(Clone, Copy)]
struct LocalPlayer(Entity);

pub struct Game {
    app: App,
}

impl Game {
    /// Build the simulation for `level`: collision from the level's boxes, one player.
    pub fn new(level: &SceneAsset) -> Self {
        let mut app = App::new(TICK_RATE_HZ);

        // Collision comes from the same file that is rendered, so what you see is what you
        // bump into. Built by the same function the dedicated server uses (see lg_game).
        let collision = lg_game::collision_from_scene(level);
        log::info!("Collision: {} box(es) from the level", level.nodes.len());
        app.insert_resource(SharedCollision::new(collision));
        app.insert_resource(LocalInput(InputMapper::default()));

        // Input must be sampled before movement runs (registration order = run order).
        app.add_system(Stage::FixedUpdate, local_input_system);
        app.add_plugin(MovementPlugin);

        let cfg = *app
            .world()
            .resource::<MoveConfig>()
            .expect("MovementPlugin inserts MoveConfig");
        let world = app.world_mut();
        let player = spawn_player(world, LOCAL_PLAYER_ID, SPAWN_POINT, &cfg);
        world.insert(
            player,
            Camera {
                eye_height: cfg.stand_eye_height,
                ..Camera::default()
            },
        );
        world.insert_resource(LocalPlayer(player));

        Self { app }
    }

    /// Run one frame: buffer this frame's input, simulate 0..N ticks, extract the snapshot.
    pub fn frame(&mut self, input: &FrameInput, frame_time: Duration) -> &RenderSnapshot {
        self.app
            .world_mut()
            .resource_mut::<LocalInput>()
            .expect("LocalInput resource")
            .0
            .push_frame(input);
        self.app.update(frame_time);
        self.app
            .world()
            .resource::<RenderSnapshot>()
            .expect("App extracts a RenderSnapshot every frame")
    }

    /// Forget buffered input (e.g. when the window loses the mouse), so no stale mouse
    /// movement or key presses leak into the next ticks.
    pub fn clear_input(&mut self) {
        if let Some(local) = self.app.world_mut().resource_mut::<LocalInput>() {
            local.0.clear();
        }
    }

    /// Mouse sensitivity in radians per pixel.
    pub fn set_sensitivity(&mut self, radians_per_px: f32) {
        if let Some(local) = self.app.world_mut().resource_mut::<LocalInput>() {
            local.0.set_sensitivity(radians_per_px);
        }
    }

    pub fn current_tick(&self) -> u32 {
        self.app.current_tick().0
    }
}

/// Offline play: the local simulation is the whole game, there are no other players.
impl Session for Game {
    fn frame(&mut self, input: &FrameInput, frame_time: Duration) -> View {
        let camera = Game::frame(self, input, frame_time).camera;
        View {
            camera: camera.transform,
            fov_y: camera.fov_y,
            players: Vec::new(),
            effects: Vec::new(),
        }
    }

    fn clear_input(&mut self) {
        Game::clear_input(self);
    }

    fn set_sensitivity(&mut self, radians_per_px: f32) {
        Game::set_sensitivity(self, radians_per_px);
    }

    fn status_line(&mut self) -> String {
        format!("tick {}", self.current_tick())
    }

    fn title(&self) -> String {
        "LightGo".to_owned()
    }
}

/// FixedUpdate: produce this tick's input for the local player.
fn local_input_system(world: &mut World) {
    let tick = world.resource::<CurrentTick>().expect("CurrentTick").0;
    let ticks_left = world
        .resource::<FrameTicks>()
        .map_or(1, FrameTicks::remaining);
    let Some(&LocalPlayer(player)) = world.resource::<LocalPlayer>() else {
        return;
    };
    let input = world
        .resource_mut::<LocalInput>()
        .expect("LocalInput")
        .0
        .next_tick(tick, ticks_left);
    if let Some(current) = world.get_mut::<CurrentInput>(player) {
        current.0 = input;
    }
    debug_assert!(world.get::<Player>(player).is_some());
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_assets::{Aabb, MaterialAsset, MeshAsset, SceneNode};
    use lg_math::{Mat4, Vec4};

    /// A level that is just a big floor slab with its top at y = 0.
    fn floor_level() -> SceneAsset {
        let aabb = Aabb {
            min: Vec3::new(-20.0, -0.5, -20.0),
            max: Vec3::new(20.0, 0.0, 20.0),
        };
        SceneAsset {
            meshes: vec![MeshAsset {
                name: "floor".into(),
                positions: vec![],
                normals: vec![],
                indices: vec![],
                material: None,
                local_aabb: aabb,
            }],
            materials: vec![MaterialAsset {
                name: "m".into(),
                base_color: Vec4::ONE,
            }],
            nodes: vec![SceneNode {
                name: "floor".into(),
                mesh: 0,
                transform: Mat4::IDENTITY,
                aabb,
            }],
        }
    }

    const TICK: Duration = Duration::from_nanos(1_000_000_000 / TICK_RATE_HZ as u64);

    #[test]
    fn walking_forward_moves_the_camera_forward() {
        let mut game = Game::new(&floor_level());
        let start = game.frame(&FrameInput::default(), TICK).camera.transform;
        let forward = FrameInput {
            forward: true,
            ..FrameInput::default()
        };
        let mut end = start;
        for _ in 0..64 {
            end = game.frame(&forward, TICK).camera.transform;
        }
        // Engine convention: yaw 0 looks down -Z, so walking forward decreases z.
        assert!(
            end.translation.z < start.translation.z - 3.0,
            "{start:?} -> {end:?}"
        );
        // Standing on the floor: eye at standing eye height above y = 0.
        let eye_y = MoveConfig::default().stand_eye_height;
        assert!((end.translation.y - eye_y).abs() < 0.05, "eye at {end:?}");
    }

    #[test]
    fn mouse_right_turns_right() {
        let mut game = Game::new(&floor_level());
        let turn = FrameInput {
            mouse_delta_px: lg_math::Vec2::new(500.0, 0.0),
            ..FrameInput::default()
        };
        game.frame(&turn, TICK);
        // Rendering lags up to one tick behind (interpolation), so look one frame later.
        let cam = game.frame(&FrameInput::default(), TICK).camera.transform;
        let look = cam.rotation * Vec3::NEG_Z;
        assert!(
            look.x > 0.1,
            "mouse right should look toward +X, got {look}"
        );
    }
}
