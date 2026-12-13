//! Play mode: try the level you are editing, then come back exactly to where you were.
//!
//! ## Snapshot = "don't touch the original"
//!
//! Unity-style play mode needs "restore the scene exactly on Stop". Two ways to get that:
//!
//! 1. Save the world (a scene export), let the game run *in* it, and on Stop wipe it and
//!    reload the save. Every value round-trips through reflection, and anything not
//!    reflected (or forgotten) is lost or leaks.
//! 2. Keep the edit world aside, untouched, and run the game in a **copy** built from its
//!    scene export. Stop just drops the copy.
//!
//! We do (2). The copy is made through the same scene export `save_scene` writes, so it is
//! also a continuous test that scene files capture everything the game needs. The edit
//! world is never borrowed mutably during play (except by `save_scene` itself, which only
//! assigns missing ids), so "restored exactly" is true by construction, and the tests
//! check it anyway.
//!
//! Edits during play (inspector, MCP) are allowed and go to the play world, through a
//! fresh undo history: the edit world's history is stashed by `doc.rs` and comes back on
//! Stop, so undo after Stop never tries to revert something that happened in the
//! discarded play world.
//!
//! ## The simulation
//!
//! The same as the offline client's `Game` (`apps/client/src/game.rs`): an `lg_engine` App
//! at the game's tick rate, level collision rebuilt from the entities, one local player
//! with `MovementPlugin`. The input plumbing (`LocalInput`, `local_input_system`) is a
//! small copy of the client's: the client must stay lean (no editor code in it), and the
//! editor must not depend on the client binary.

use std::time::Duration;

use anyhow::Result;
use lg_command::{EntityFilter, save_scene};
use lg_ecs::{Entity, World};
use lg_engine::{
    App, Camera, CameraSnapshot, CurrentInput, CurrentTick, FrameInput, FrameTicks, InputMapper,
    MoveConfig, MovementPlugin, RenderSettings, RenderSnapshot, Stage, level_collision_system,
    reflect::register_world_types, spawn_player, sync_level_collision,
};
use lg_math::Vec3;
use lg_reflect::ReflectWorldExt;

/// Where the player starts (the test level keeps its origin clear, like the client).
pub const SPAWN_POINT: Vec3 = Vec3::new(0.0, 0.0, 0.0);
/// Network id of the local player (offline: any).
const LOCAL_PLAYER_ID: u32 = 0;

/// Resource: the keyboard/mouse sampler, reachable from the FixedUpdate input system.
struct LocalInput(InputMapper);

/// Resource: the entity the keyboard and mouse control.
#[derive(Clone, Copy)]
struct LocalPlayer(Entity);

/// A running play session: its own App and World.
pub struct PlaySession {
    app: App,
    /// Simulation paused (from the toolbar or a remote `pause`); rendering continues.
    pub paused: bool,
    /// Ticks to run while paused (remote `step`).
    pub pending_steps: u32,
}

impl PlaySession {
    /// Build a play world from `edit_world`'s scene export (minus any saved players) and
    /// its reflected resources (e.g. a tuned `MoveConfig`), plus a fresh player.
    ///
    /// # Errors
    /// If the export cannot be imported (a component that does not round-trip: a bug).
    pub fn start(edit_world: &mut World) -> Result<Self> {
        let mut scene = save_scene(edit_world, &EntityFilter::default())
            .map_err(|e| anyhow::anyhow!("cannot snapshot the scene: {e}"))?;
        scene
            .entities
            .retain(|e| !e.components.contains_key("Player"));

        let mut app = App::new(lg_game::TICK_RATE_HZ);
        register_world_types(app.world_mut());
        lg_command::load_scene(app.world_mut(), &scene)
            .map_err(|e| anyhow::anyhow!("cannot start play mode: {e}"))?;
        // Registration order = run order (lg_ecs has no system ordering): collision first,
        // then input, then movement. As in the client.
        app.add_system(Stage::FixedUpdate, level_collision_system);
        // Jump pads / teleporters: rebuild the `GameplayVolumes` resource the movement
        // system reads (only when the level's volumes changed). Before movement, so a
        // pad edited live (remote MCP) takes effect in the same tick.
        app.add_system(Stage::FixedUpdate, lg_game::gameplay_volumes_system);
        app.add_system(Stage::FixedUpdate, local_input_system);
        app.add_plugin(MovementPlugin);
        // Viewer settings (denoiser, debug view) exist in the play world too, so the copy
        // below carries the edit world's choice over (`patch` needs a resource to patch).
        app.world_mut().insert_resource(RenderSettings::default());
        // After the plugin, which inserts the default MoveConfig: the edit world's tuned
        // resources win.
        copy_resources(edit_world, app.world_mut());
        sync_level_collision(app.world_mut());

        let cfg = *app
            .world()
            .resource::<MoveConfig>()
            .expect("MovementPlugin inserts MoveConfig");
        let world = app.world_mut();
        world.insert_resource(LocalInput(InputMapper::default()));
        let player = spawn_player(world, LOCAL_PLAYER_ID, SPAWN_POINT, &cfg);
        world.insert(
            player,
            Camera {
                eye_height: cfg.stand_eye_height,
                ..Camera::default()
            },
        );
        world.insert_resource(LocalPlayer(player));
        // Name it, so the hierarchy shows what it is (unless a level entity already has
        // that name: names must stay unique for the Command API).
        if lg_command::identity::find_by_name(world, "Player").is_empty() {
            world.insert(player, lg_command::Name("Player".into()));
        }
        log::info!(
            "Play mode: {} entit(y/ies) copied from the editor",
            scene.entities.len()
        );
        Ok(Self {
            app,
            paused: false,
            pending_steps: 0,
        })
    }

    /// One frame: buffer `input`, run 0..N ticks (none while paused, except queued
    /// steps), and return the player's camera.
    pub fn frame(&mut self, input: &FrameInput, frame_time: Duration) -> CameraSnapshot {
        let local = &mut self
            .app
            .world_mut()
            .resource_mut::<LocalInput>()
            .expect("LocalInput resource")
            .0;
        if self.paused {
            local.clear();
            let steps = self.pending_steps.min(8);
            let tick = self.app.clock().tick_duration();
            for _ in 0..steps {
                self.app.update(tick);
            }
            self.pending_steps -= steps;
            if steps == 0 {
                self.app.update(Duration::ZERO);
            }
        } else {
            local.push_frame(input);
            self.app.update(frame_time);
        }
        self.app
            .world()
            .resource::<RenderSnapshot>()
            .map(|s| s.camera)
            .unwrap_or_default()
    }

    /// Drop buffered input (the mouse was released).
    pub fn clear_input(&mut self) {
        if let Some(local) = self.app.world_mut().resource_mut::<LocalInput>() {
            local.0.clear();
        }
    }

    #[must_use]
    pub fn world(&self) -> &World {
        self.app.world()
    }

    pub fn world_mut(&mut self) -> &mut World {
        self.app.world_mut()
    }

    #[must_use]
    pub fn tick(&self) -> u32 {
        self.app.current_tick().0
    }
}

/// Copy every reflected resource `from` has into `to` (by value, through reflection).
fn copy_resources(from: &World, to: &mut World) {
    let Some(registry) = from.registry().cloned() else {
        return;
    };
    for r in registry.resources() {
        if let Some(value) = r.get(from)
            && let Err(e) = r.patch(to, &value)
        {
            log::warn!("play mode: resource {} not copied: {e}", r.name());
        }
    }
}

/// FixedUpdate: this tick's input for the local player (as in the client's game.rs).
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_command::{Command, History, Scene};

    /// A level-like edit world: two boxes and a tuned MoveConfig.
    fn edit_world() -> World {
        let mut w = World::new();
        register_world_types(&mut w);
        w.insert_resource(MoveConfig::default());
        let mut h = History::new();
        for json in [
            r#"{"op": "spawn", "name": "floor", "components": {
                "Transform": {"translation": [0, -0.5, 0], "scale": [40, 1, 40]},
                "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {}}}"#,
            r#"{"op": "spawn", "name": "crate_a", "components": {
                "Transform": {"translation": [3, 0.5, -2], "rotation": {"yaw_pitch_roll_deg": [33, 0, 0]}},
                "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {},
                "MaterialOverride": {"base_color": [0.9, 0.2, 0.1, 1]}}}"#,
            r#"{"op": "set_resource", "resource": "MoveConfig", "path": "gravity", "value": 12.5}"#,
        ] {
            h.execute(&mut w, &Command::from_json(json).unwrap())
                .unwrap();
        }
        w
    }

    fn export(w: &mut World) -> Scene {
        save_scene(w, &EntityFilter::default()).unwrap()
    }

    fn run(world: &mut World, json: &str) {
        History::new()
            .execute(world, &Command::from_json(json).unwrap())
            .unwrap_or_else(|e| panic!("{e}: {json}"));
    }

    /// The play world starts as an exact copy (plus the player), and Stop leaves the edit
    /// world exactly as it was, whatever happened during play.
    #[test]
    fn play_then_stop_restores_the_world_exactly() {
        let mut edit = edit_world();
        let before = export(&mut edit);
        let gravity_before = edit.resource::<MoveConfig>().unwrap().gravity;

        let mut play = PlaySession::start(&mut edit).unwrap();
        // Same entities, same values (ids included), plus the player.
        let mut in_play = export(play.world_mut());
        let players: Vec<_> = in_play
            .entities
            .iter()
            .filter(|e| e.components.contains_key("Player"))
            .map(|e| e.id)
            .collect();
        assert_eq!(players.len(), 1);
        in_play.entities.retain(|e| !players.contains(&e.id));
        assert_eq!(in_play, before, "play starts from an exact copy");
        assert_eq!(
            play.world().resource::<MoveConfig>().unwrap().gravity,
            12.5,
            "tuned resources are copied"
        );

        // Play: walk, and edit the play world (like the inspector or MCP would).
        let walk = FrameInput {
            forward: true,
            ..FrameInput::default()
        };
        for _ in 0..30 {
            play.frame(&walk, Duration::from_millis(16));
        }
        run(
            play.world_mut(),
            r#"{"op": "set_field", "entity": "crate_a", "component": "Transform", "path": "translation.y", "value": 9}"#,
        );
        run(play.world_mut(), r#"{"op": "despawn", "entity": "floor"}"#);
        run(
            play.world_mut(),
            r#"{"op": "set_resource", "resource": "MoveConfig", "path": "gravity", "value": 1}"#,
        );
        assert!(play.tick() > 0);

        // Stop.
        drop(play);
        assert_eq!(
            export(&mut edit),
            before,
            "edit world untouched, bit for bit"
        );
        assert_eq!(
            edit.resource::<MoveConfig>().unwrap().gravity,
            gravity_before
        );
        assert!(lg_command::identity::find_by_name(&edit, "Player").is_empty());
    }

    #[test]
    fn the_player_falls_onto_the_floor_and_walks() {
        let mut edit = edit_world();
        let mut play = PlaySession::start(&mut edit).unwrap();
        let mut cam = play.frame(&FrameInput::default(), Duration::ZERO);
        for _ in 0..64 {
            cam = play.frame(
                &FrameInput {
                    forward: true,
                    ..FrameInput::default()
                },
                Duration::from_nanos(1_000_000_000 / u64::from(lg_game::TICK_RATE_HZ)),
            );
        }
        let eye = MoveConfig::default().stand_eye_height;
        assert!((cam.transform.translation.y - eye).abs() < 0.05, "{cam:?}");
        assert!(
            cam.transform.translation.z < -1.0,
            "walked forward: {cam:?}"
        );

        // Paused: no ticks, except explicit steps.
        play.paused = true;
        let t0 = play.tick();
        play.frame(&FrameInput::default(), Duration::from_secs(1));
        assert_eq!(play.tick(), t0);
        play.pending_steps = 3;
        play.frame(&FrameInput::default(), Duration::ZERO);
        assert_eq!(play.tick(), t0 + 3);
    }
}
