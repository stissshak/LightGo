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
//! The game's rules run exactly as on the dedicated server: Play hosts the real
//! `GameServer` in-process (`lg_game::LocalHost`, see `docs/learn/16` "Local play") with
//! collision, jump pads/teleporters and pickups taken from the play world at Start. The
//! player is a real `NetSession` client of it, so pickups apply and respawn, weapons deal
//! damage, you die and respawn, and the session's HUD data, kill feed and sounds are the
//! online ones ([`PlaySession::hud_lines`], [`PlaySession::drain_sounds`]).
//!
//! The play world still is an `lg_engine` App (level systems, an ECS `Player` entity the
//! hierarchy and tools can see), but the player entity only *mirrors* the session's
//! predicted state every frame; its own `MovementPlugin` step is overwritten.

use std::time::Duration;

use anyhow::Result;
use lg_command::{EntityFilter, save_scene};
use lg_ecs::{Entity, World};
use lg_engine::{
    App, Camera, CameraSnapshot, FrameInput, InputMapper, MoveConfig, MovementPlugin,
    RenderSettings, RenderSnapshot, Stage, level_collision_system, reflect::register_world_types,
    spawn_player, sync_level_collision,
};
use lg_game::{LocalHost, NetSession, NetStatus};
use lg_math::{Quat, Transform, Vec3};
use lg_reflect::ReflectWorldExt;

/// Where the player starts (the test level keeps its origin clear, like the client).
pub const SPAWN_POINT: Vec3 = Vec3::new(0.0, 0.0, 0.0);
/// Network id of the local player (offline: any).
const LOCAL_PLAYER_ID: u32 = 0;

/// A running play session: its own App and World.
pub struct PlaySession {
    app: App,
    /// The in-process server (see the module docs).
    host: LocalHost,
    /// The local player's client session of `host`.
    session: NetSession,
    /// Keyboard/mouse -> per-tick input for `session`.
    mapper: InputMapper,
    /// The player entity in the play world (mirrors the session's state).
    player: Entity,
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
        // The snapshot keeps prefab instances collapsed (prefab path + overrides): the
        // play world expands them from the same prefab files (a copy of the cache).
        if let Some(lib) = edit_world.resource::<lg_command::PrefabLibrary>() {
            app.world_mut().insert_resource(lib.clone());
        }
        lg_command::load_scene(app.world_mut(), &scene)
            .map_err(|e| anyhow::anyhow!("cannot start play mode: {e}"))?;
        // Registration order = run order (lg_ecs has no system ordering): collision first,
        // then input, then movement. As in the client.
        app.add_system(Stage::FixedUpdate, level_collision_system);
        // Jump pads / teleporters: rebuild the `GameplayVolumes` resource the movement
        // system reads (only when the level's volumes changed). Before movement, so a
        // pad edited live (remote MCP) takes effect in the same tick.
        app.add_system(Stage::FixedUpdate, lg_game::gameplay_volumes_system);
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
        let player = spawn_player(world, LOCAL_PLAYER_ID, SPAWN_POINT, &cfg);
        world.insert(
            player,
            Camera {
                eye_height: cfg.stand_eye_height,
                ..Camera::default()
            },
        );
        // Name it, so the hierarchy shows what it is (unless a level entity already has
        // that name: names must stay unique for the Command API).
        if lg_command::identity::find_by_name(world, "Player").is_empty() {
            world.insert(player, lg_command::Name("Player".into()));
        }
        log::info!(
            "Play mode: {} entit(y/ies) copied from the editor",
            scene.entities.len()
        );
        // The server's level: collision from the play world's boxes, volumes and pickups
        // from its entities. Built once at Start, like a real server loads its file.
        let world = app.world();
        let collision = lg_engine::AabbWorld::from_aabbs(lg_engine::collision_boxes(world));
        let volumes = lg_game::volumes_from_world(world);
        let items = lg_engine::PickupItems::from_world(world, lg_game::TICK_RATE_HZ);
        log::info!(
            "Play mode: server rules in-process ({} collision box(es), {} pickup(s))",
            collision.boxes.len(),
            items.len()
        );
        let (host, session) = LocalHost::new(collision, volumes, items, 0);
        Ok(Self {
            app,
            host,
            session,
            mapper: InputMapper::default(),
            player,
            paused: false,
            pending_steps: 0,
        })
    }

    /// One frame: buffer `input`, let the in-process server and the local session run
    /// 0..N ticks (none while paused, except queued steps), mirror the player into the
    /// play world, and return the player's camera.
    pub fn frame(&mut self, input: &FrameInput, frame_time: Duration) -> CameraSnapshot {
        let dt = if self.paused {
            // Paused: drop input; run only the requested steps (at most 8 per frame).
            self.mapper.clear();
            let steps = self.pending_steps.min(8);
            self.pending_steps -= steps;
            self.host.tick_duration() * steps
        } else {
            self.mapper.push_frame(input);
            frame_time
        };
        if !matches!(self.session.status(), NetStatus::Playing(_)) {
            self.mapper.clear();
        }
        // The App keeps the play world's own systems (level collision, volumes) running
        // on the same time; the player's real movement comes from the session below.
        self.app.update(dt);
        // The game's presentation code (`GamePlugin::update`) on the play world, frozen
        // while paused like everything else.
        lg_game::project::update_plugins(self.app.world_mut(), dt.as_secs_f32());
        let now = self.host.advance(dt);
        let mapper = &mut self.mapper;
        self.session
            .frame(now, dt.as_secs_f32(), &mut |tick, left| {
                mapper.next_tick(tick, left)
            });
        // Mirror the predicted player into the ECS (hierarchy, tools, footsteps).
        if let Some(state) = self.session.replication().own_state() {
            let world = self.app.world_mut();
            if let Some(m) = world.get_mut::<lg_engine::MoveState>(self.player) {
                *m = state;
            }
            if let Some(t) = world.get_mut::<Transform>(self.player) {
                t.translation = state.position;
                t.rotation = Quat::from_rotation_y(state.yaw);
            }
        }
        self.camera()
    }

    /// The player's eyes: the session's predicted view plus the mouse movement not yet
    /// consumed by a tick (as in the client's `net_game.rs`).
    fn camera(&self) -> CameraSnapshot {
        let fov_y = Camera::default().fov_y;
        let Some(own) = self.session.own_view() else {
            return self
                .app
                .world()
                .resource::<RenderSnapshot>()
                .map(|s| s.camera)
                .unwrap_or_default();
        };
        let pending = self.mapper.pending_look();
        let max_pitch = lg_game::move_config().max_pitch;
        let pitch = (own.pitch + pending.y).clamp(-max_pitch, max_pitch);
        CameraSnapshot {
            transform: Transform {
                translation: own.eye,
                rotation: Quat::from_rotation_y(own.yaw + pending.x) * Quat::from_rotation_x(pitch),
                scale: Vec3::ONE,
            },
            fov_y,
        }
    }

    /// Gameplay HUD as text lines (the editor has no game HUD renderer): health, armor,
    /// weapon and ammo, the death timer, then the kill feed, filled from the same
    /// `CombatHud` the game client draws.
    #[must_use]
    pub fn hud_lines(&self) -> Vec<String> {
        if !matches!(self.session.status(), NetStatus::Playing(_)) {
            return vec!["Joining...".to_owned()];
        }
        let c = self.session.hud();
        let mut lines = vec![format!(
            "HP {}  Armor {}  {} {} / {}{}",
            c.health,
            c.armor,
            c.weapon_name,
            c.ammo,
            c.reserve,
            if c.reloading { " (reloading)" } else { "" }
        )];
        if !c.alive {
            lines.push(format!(
                "You died: respawn in {:.1} s",
                c.respawn_in_secs.unwrap_or(0.0)
            ));
        }
        let me = c.player_id;
        let name = |id: u32| {
            if Some(id) == me {
                "You".to_owned()
            } else {
                format!("Player {id}")
            }
        };
        for k in &c.kill_feed {
            lines.push(format!(
                "{} [{}] {}{}",
                name(k.killer),
                k.weapon,
                name(k.victim),
                if k.headshot { " (headshot)" } else { "" }
            ));
        }
        lines
    }

    /// The level's pickup items and whether each is on the floor right now (the server's
    /// availability bitset, as the session last received it).
    #[must_use]
    pub fn pickups(&self) -> Vec<(lg_engine::PickupItem, bool)> {
        self.session.pickups()
    }

    /// Game sounds since the last call (shots, hits, pickups), for `play_audio.rs`.
    pub fn drain_sounds(&mut self) -> Vec<lg_game::GameSound> {
        self.session.drain_sounds()
    }

    /// The in-process server (tests).
    #[cfg(test)]
    #[must_use]
    pub fn host(&self) -> &LocalHost {
        &self.host
    }

    /// Mutable in-process server (tests: hurt the player).
    #[cfg(test)]
    pub fn host_mut(&mut self) -> &mut LocalHost {
        &mut self.host
    }

    /// Drop buffered input (the mouse was released).
    pub fn clear_input(&mut self) {
        self.mapper.clear();
    }

    #[must_use]
    pub fn world(&self) -> &World {
        self.app.world()
    }

    pub fn world_mut(&mut self) -> &mut World {
        self.app.world_mut()
    }

    /// The local session's newest predicted tick (0 until joined).
    #[must_use]
    pub fn tick(&self) -> u32 {
        self.session.replication().current_tick().map_or(0, |t| t.0)
    }
}

impl Drop for PlaySession {
    /// Stop: disconnect cleanly (nothing outlives the play session anyway).
    fn drop(&mut self) {
        self.host.shutdown(&mut self.session);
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

    const TICK: Duration = Duration::from_nanos(1_000_000_000 / lg_game::TICK_RATE_HZ as u64);

    fn walk(forward: bool) -> FrameInput {
        FrameInput {
            forward,
            ..FrameInput::default()
        }
    }

    #[test]
    fn the_player_falls_onto_the_floor_and_walks() {
        let mut edit = edit_world();
        let mut play = PlaySession::start(&mut edit).unwrap();
        // Join the in-process server and settle on the floor.
        let mut cam = play.frame(&FrameInput::default(), Duration::ZERO);
        for _ in 0..64 {
            cam = play.frame(&FrameInput::default(), TICK);
        }
        let start = cam.transform.translation;
        for _ in 0..64 {
            cam = play.frame(&walk(true), TICK);
        }
        let eye = MoveConfig::default().stand_eye_height;
        assert!((cam.transform.translation.y - eye).abs() < 0.05, "{cam:?}");
        assert!(
            cam.transform.translation.z < start.z - 1.0,
            "walked forward: {start} -> {cam:?}"
        );
        // The ECS player mirrors the session (hierarchy, tools, footsteps).
        let m = play
            .world()
            .query_ref::<&lg_engine::MoveState>()
            .next()
            .copied()
            .unwrap();
        assert!((m.position.z - (cam.transform.translation.z)).abs() < 0.5);

        // Paused: no ticks, except explicit steps.
        play.paused = true;
        let t0 = play.tick();
        play.frame(&FrameInput::default(), Duration::from_secs(1));
        assert_eq!(play.tick(), t0);
        play.pending_steps = 3;
        play.frame(&FrameInput::default(), Duration::ZERO);
        assert_eq!(play.tick(), t0 + 3);
    }

    /// Play runs the server's rules: hurt, then walking over a health pack heals, the
    /// HUD lines show it, and the pack respawns. Stop still restores the edit world.
    #[test]
    fn play_mode_applies_pickups_and_damage() {
        let mut edit = edit_world();
        edit.spawn((
            lg_math::Transform::from_translation(Vec3::new(0.0, 0.5, 0.0)),
            lg_engine::Pickup {
                kind: lg_engine::PickupKind::Health {
                    amount: 25,
                    overheal: false,
                },
                respawn_secs: 2.0,
                radius: 0.5,
            },
        ));
        let before = export(&mut edit);
        let mut play = PlaySession::start(&mut edit).unwrap();
        let mut hurt = false;
        for i in 0..(5 * 64) {
            // Idle 1 s (get hurt), walk 1 s over the pack at the origin, idle.
            play.frame(&walk((64..128).contains(&i)), TICK);
            if !hurt && let Some(f) = play.host_mut().server_mut().combat_mut().fighter_mut(0) {
                f.health = 40;
                hurt = true;
            }
        }
        assert!(hurt);
        let health = play.host().server().combat().fighter(0).unwrap().health;
        assert_eq!(health, 65, "40 + 25");
        let hud = play.hud_lines();
        assert!(hud[0].starts_with("HP 65"), "{hud:?}");
        drop(play);
        assert_eq!(export(&mut edit), before, "Stop restores the edit world");
    }
}
