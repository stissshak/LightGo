//! The local game simulation: an [`lg_engine::App`] with one locally controlled player
//! walking around the loaded level.
//!
//! Everything here is plain engine code (no window, no Vulkan): `main.rs` feeds it one
//! [`FrameInput`] per frame and reads back a [`RenderSnapshot`] to draw.
//!
//! The level is ECS entities (`lg_game::spawn_level`): one per placed mesh, with a
//! `BoxCollider`. Tools may move, add or delete them at any time (`remote.rs`), so
//! collision is derived from the entities, not from the file.
//!
//! Tick flow (FixedUpdate, in this order — lg_ecs has no system ordering, so order of
//! registration is the order of execution):
//! 0. [`lg_engine::level_collision_system`] rebuilds the collision world if any level box
//!    changed since the last tick (cheap compare; see `lg_engine::level`).
//!    Then `lg_game::gameplay_volumes_system` rebuilds the jump pads / teleporters the
//!    same way.
//! 1. [`local_input_system`] turns the buffered mouse/keyboard frames into exactly one
//!    [`PlayerInput`](lg_engine::PlayerInput) for this tick and stores it in the local
//!    player's [`CurrentInput`]. Later (milestone 5) this same input is also sent to the
//!    server: what we simulate locally is exactly what the server will simulate.
//! 2. [`MovementPlugin`]'s system runs the deterministic character controller, then the
//!    gameplay volumes (`lg_engine::step_with_volumes`).

use std::time::Duration;

use anyhow::Result;
use lg_ecs::{Entity, World};
use lg_engine::{
    App, Camera, CurrentInput, CurrentTick, FrameInput, FrameTicks, InputMapper, LevelCollision,
    MoveConfig, MovementPlugin, Player, RenderSnapshot, Stage, level_collision_system,
    reflect::register_world_types, spawn_player, sync_level_collision,
};
use lg_game::{LoadedLevel, TICK_RATE_HZ};
use lg_math::Vec3;

use crate::session::{Session, SimControl, View};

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
    /// Build the simulation for `level`: its entities, collision from their boxes, one
    /// player.
    ///
    /// # Errors
    /// If a scene-file level does not fit the registered types or names unknown meshes.
    pub fn new(level: &LoadedLevel) -> Result<Self> {
        let mut app = App::new(TICK_RATE_HZ);
        // The type registry makes the world's components visible to the Command API
        // (remote tools) and is needed to load scene-file levels.
        register_world_types(app.world_mut());

        // The level as entities. Collision comes from the same entities that are rendered,
        // so what you see is what you bump into, also after a tool moved something.
        let spawned = lg_game::spawn_level(app.world_mut(), level)?;
        sync_level_collision(app.world_mut());
        let boxes = app
            .world()
            .resource::<LevelCollision>()
            .map_or(0, |c| c.boxes.len());
        log::info!("Level: {spawned} entit(y/ies), {boxes} collision box(es)");
        app.insert_resource(LocalInput(InputMapper::default()));

        // Registration order = run order: collision first (so this tick already sees a
        // box moved since the last one), then input, then movement.
        app.add_system(Stage::FixedUpdate, level_collision_system);
        // Jump pads / teleporters follow the level entities too (a tool may move a pad
        // while you play). Before movement, which applies them right after each step.
        app.add_system(Stage::FixedUpdate, lg_game::gameplay_volumes_system);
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

        Ok(Self { app })
    }

    /// Run one frame: buffer this frame's input, simulate 0..N ticks, extract the snapshot.
    ///
    /// While `sim.paused`, time stands still: no ticks run (except `pending_steps`, at
    /// most 8 per frame so a big step cannot freeze the window), and input is dropped,
    /// not buffered, so it does not all apply at once on `play`. The frame is still
    /// rendered and tools keep working. The camera stays put too: it *is* the player's
    /// eyes, and turning it would change simulation state (the player's facing) while the
    /// simulation is supposed to be frozen. (A free "inspection" camera is a follow-up.)
    pub fn frame(
        &mut self,
        input: &FrameInput,
        frame_time: Duration,
        sim: &mut SimControl,
    ) -> &RenderSnapshot {
        let local = &mut self
            .app
            .world_mut()
            .resource_mut::<LocalInput>()
            .expect("LocalInput resource")
            .0;
        if sim.paused {
            local.clear();
            // Exactly one tick's worth of time = exactly one tick: the accumulator is not
            // fed while paused, so nothing is left over.
            let steps = sim.pending_steps.min(8);
            let tick = self.app.clock().tick_duration();
            for _ in 0..steps {
                self.app.update(tick);
            }
            sim.pending_steps -= steps;
            if steps == 0 {
                // No time passes, but Update and Extract still run (camera snapshot).
                self.app.update(Duration::ZERO);
            }
        } else {
            local.push_frame(input);
            self.app.update(frame_time);
        }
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
    fn frame(&mut self, input: &FrameInput, frame_time: Duration, sim: &mut SimControl) -> View {
        let camera = Game::frame(self, input, frame_time, sim).camera;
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
        lg_game::project::name().to_owned()
    }

    fn world(&self) -> &World {
        self.app.world()
    }

    fn world_mut(&mut self) -> &mut World {
        self.app.world_mut()
    }

    fn reload_level(&mut self, level: &lg_game::LoadedLevel) -> anyhow::Result<()> {
        let Some(scene) = level.scene.clone() else {
            anyhow::bail!("glTF levels reload their meshes only (node placement is fixed)");
        };
        // Collision follows the level entities here (see `sync_level_collision`).
        lg_game::reload_scene(self.app.world_mut(), scene, None)?;
        Ok(())
    }

    fn is_online(&self) -> bool {
        false
    }

    fn own_movement(&self) -> Option<lg_engine::MoveState> {
        let world = self.app.world();
        let player = world.resource::<LocalPlayer>()?.0;
        world.get::<lg_engine::MoveState>(player).copied()
    }

    fn current_tick(&self) -> Option<u32> {
        Some(Game::current_tick(self))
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
    use lg_assets::{Aabb, MaterialAsset, MeshAsset, SceneAsset, SceneNode};
    use lg_command::{Command, History};
    use lg_math::{Mat4, Vec4};

    /// A level that is just a big floor slab with its top at y = 0.
    fn floor_level() -> LoadedLevel {
        let aabb = Aabb {
            min: Vec3::new(-20.0, -0.5, -20.0),
            max: Vec3::new(20.0, 0.0, 20.0),
        };
        let scene = SceneAsset {
            meshes: vec![MeshAsset {
                name: "floor".into(),
                local_aabb: aabb,
                ..MeshAsset::default()
            }],
            materials: vec![MaterialAsset::from_color("m", Vec4::ONE)],
            images: Vec::new(),
            nodes: vec![SceneNode {
                name: "floor".into(),
                mesh: 0,
                transform: Mat4::IDENTITY,
                aabb,
            }],
        };
        LoadedLevel::from_gltf("floor.glb".into(), scene)
    }

    const TICK: Duration = Duration::from_nanos(1_000_000_000 / TICK_RATE_HZ as u64);

    fn frame(game: &mut Game, input: &FrameInput) -> lg_math::Transform {
        game.frame(input, TICK, &mut SimControl::default())
            .camera
            .transform
    }

    fn forward() -> FrameInput {
        FrameInput {
            forward: true,
            ..FrameInput::default()
        }
    }

    #[test]
    fn walking_forward_moves_the_camera_forward() {
        let mut game = Game::new(&floor_level()).unwrap();
        let start = frame(&mut game, &FrameInput::default());
        let mut end = start;
        for _ in 0..64 {
            end = frame(&mut game, &forward());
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
        let mut game = Game::new(&floor_level()).unwrap();
        let turn = FrameInput {
            mouse_delta_px: lg_math::Vec2::new(500.0, 0.0),
            ..FrameInput::default()
        };
        frame(&mut game, &turn);
        // Rendering lags up to one tick behind (interpolation), so look one frame later.
        let cam = frame(&mut game, &FrameInput::default());
        let look = cam.rotation * Vec3::NEG_Z;
        assert!(
            look.x > 0.1,
            "mouse right should look toward +X, got {look}"
        );
    }

    fn run(game: &mut Game, json: &str) {
        History::new()
            .execute(game.world_mut(), &Command::from_json(json).unwrap())
            .unwrap_or_else(|e| panic!("{e}: {json}"));
    }

    /// A wall spawned by a tool blocks the player on the next tick; moved away, it no
    /// longer does. Collision follows the entities.
    #[test]
    fn collision_follows_level_entities() {
        let mut game = Game::new(&floor_level()).unwrap();
        run(
            &mut game,
            r#"{"op": "spawn", "name": "Wall", "components": {
                "Transform": {"translation": [0, 1, -3], "scale": [10, 2, 1]},
                "StaticMesh": {"mesh": "floor"}, "BoxCollider": {}}}"#,
        );
        for _ in 0..128 {
            frame(&mut game, &forward());
        }
        let z = frame(&mut game, &forward()).translation.z;
        // The wall's near face is at z = -2.5; the player stops just in front of it.
        assert!(z > -2.5 && z < -2.0, "stopped at z = {z}");

        run(
            &mut game,
            r#"{"op": "set_field", "entity": "Wall", "component": "Transform",
                "path": "translation.z", "value": -15}"#,
        );
        for _ in 0..32 {
            frame(&mut game, &forward());
        }
        let z = frame(&mut game, &forward()).translation.z;
        assert!(z < -4.0, "walked on after the wall moved, z = {z}");
    }

    #[test]
    fn paused_game_does_not_tick_but_steps() {
        let mut game = Game::new(&floor_level()).unwrap();
        frame(&mut game, &FrameInput::default());
        let t0 = game.current_tick();
        let mut sim = SimControl {
            paused: true,
            pending_steps: 0,
        };
        for _ in 0..10 {
            game.frame(&forward(), TICK * 4, &mut sim);
        }
        assert_eq!(game.current_tick(), t0, "paused");
        sim.pending_steps = 3;
        game.frame(&FrameInput::default(), TICK, &mut sim);
        assert_eq!(game.current_tick(), t0 + 3);
        assert_eq!(sim.pending_steps, 0);
        // 20 steps take 3 frames (8 + 8 + 4).
        sim.pending_steps = 20;
        game.frame(&FrameInput::default(), TICK, &mut sim);
        assert_eq!(sim.pending_steps, 12);
    }

    #[test]
    fn level_entities_are_named_and_reflected() {
        let mut game = Game::new(&floor_level()).unwrap();
        let reply = History::new()
            .execute_value(
                game.world_mut(),
                &serde_json::json!({"op": "get_entity", "entity": "floor"}),
            )
            .unwrap();
        let comps: Vec<&String> = reply["entity"]["values"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(comps, ["BoxCollider", "StaticMesh", "Transform"], "{reply}");
        assert_eq!(reply["entity"]["values"]["StaticMesh"]["mesh"], "floor");
    }
}
