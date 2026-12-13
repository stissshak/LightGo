//! Remote control of the running client (`--remote` or `LIGHTGO_REMOTE=1`): the
//! `lg_remote` endpoint plus this client's [`RemoteHost`] hooks, so `lightgo-mcp` (and
//! through it an LLM) can inspect and edit the live level, pause it and take screenshots.
//!
//! Off by default: a normal player has no reason to open a control port, even a
//! loopback-only one. See `docs/learn/10-mcp-and-remote-control.md`, "Live editing the
//! client".
//!
//! Frame order (in `main.rs`), and why:
//!
//! ```text
//! session.frame()      simulate 0..N ticks (or none while paused)
//! remote.pump(world)   run queued tool requests: the only place they touch the World
//! screenshots          hand stored reply handles to the renderer (answered next frame)
//! level instances      read the level entities -> renderer (edits show this frame)
//! render_frame
//! ```
//!
//! Pumping after the simulation and before drawing means an edit is visible in the very
//! frame it was made, and the next tick already collides with it.
//!
//! **Offline** everything works: commands with undo, pause/play/step, screenshots.
//! **Online** the server is the authority over the world and over time. The client's
//! world is a local copy of the level, so tools may *look* (queries, screenshots,
//! status, logs) but every command that would change the world is refused before it runs
//! (`check_command`), as are pause/play/step. Remote control of the *server* is a
//! follow-up.

use anyhow::{Context, Result};
use lg_command::Command;
use lg_ecs::World;
use lg_game::MeshLibrary;
use lg_remote::{RemoteConfig, RemoteEndpoint, RemoteError, RemoteHost, Responder};
use serde_json::{Map, Value, json};

use crate::session::SimControl;

/// The error every refused command gets online.
pub const READ_ONLY_MESSAGE: &str = "world is server-authoritative in online mode";

/// `--remote` on the command line, or `LIGHTGO_REMOTE=1` (also `true`/`yes`).
pub fn enabled_by_env() -> bool {
    std::env::var("LIGHTGO_REMOTE")
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

/// The endpoint and the hooks it calls. Owned by the client; pumped once per frame.
pub struct ClientRemote {
    endpoint: RemoteEndpoint,
    pub hooks: ClientHooks,
}

impl ClientRemote {
    /// Open the endpoint (port from `LIGHTGO_REMOTE_PORT`, token from
    /// `LIGHTGO_REMOTE_TOKEN`; see `lg_remote`).
    ///
    /// # Errors
    /// If the port cannot be bound (another LightGo app already hosts an endpoint).
    pub fn start(hooks: ClientHooks) -> Result<Self> {
        let endpoint = RemoteEndpoint::start(RemoteConfig::from_env("client")).context(
            "cannot open the remote control port (another LightGo app running? set \
             LIGHTGO_REMOTE_PORT to use another port)",
        )?;
        Ok(Self { endpoint, hooks })
    }

    /// Run the queued requests against `world`. Call once per frame on the main thread,
    /// after simulating and before drawing.
    pub fn pump(&mut self, world: &mut World) -> usize {
        self.endpoint.pump(world, &mut self.hooks)
    }

    /// Screenshot requests received this frame; the caller hands them to the renderer.
    pub fn take_screenshot_requests(&mut self) -> Vec<Responder> {
        std::mem::take(&mut self.hooks.screenshots)
    }
}

/// What the client tells and lets the endpoint do.
pub struct ClientHooks {
    /// Pause / step state; `main.rs` passes it to `Session::frame`.
    pub sim: SimControl,
    /// Frames per second, updated once per second by `main.rs`.
    pub fps: f32,
    /// Current simulation tick, updated every frame by `main.rs`.
    pub tick: Option<u32>,
    online: bool,
    level: String,
    /// The meshes the renderer uploaded: `StaticMesh` must name one of them.
    library: MeshLibrary,
    /// Screenshot reply handles received in this frame's pump (see `screenshot`).
    screenshots: Vec<Responder>,
}

impl ClientHooks {
    #[must_use]
    pub fn new(online: bool, level: String, library: MeshLibrary) -> Self {
        Self {
            sim: SimControl::default(),
            fps: 0.0,
            tick: None,
            online,
            level,
            library,
            screenshots: Vec::new(),
        }
    }

    fn refuse_online(&self, what: &str) -> Result<(), RemoteError> {
        if self.online {
            Err(RemoteError::new(
                "read_only",
                format!(
                    "{what} refused: {READ_ONLY_MESSAGE}. Queries, screenshot, status and logs \
                     work; to edit the level, run the client offline (without --connect)"
                ),
            ))
        } else {
            Ok(())
        }
    }
}

impl RemoteHost for ClientHooks {
    fn status(&mut self, _world: &World) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert(
            "mode".into(),
            json!(if self.online { "online" } else { "offline" }),
        );
        map.insert("read_only".into(), json!(self.online));
        map.insert("paused".into(), json!(self.sim.paused));
        map.insert(
            "fps".into(),
            json!((f64::from(self.fps) * 10.0).round() / 10.0),
        );
        if let Some(tick) = self.tick {
            map.insert("tick".into(), json!(tick));
        }
        map.insert("level".into(), json!(self.level));
        map.insert("meshes".into(), json!(self.library.names()));
        map.insert(
            "mesh_libraries".into(),
            lg_game::level::libraries_json(&self.library),
        );
        map
    }

    /// Stored and handed to the renderer after the pump: the picture is taken by the next
    /// rendered frame, which already includes this frame's edits.
    fn screenshot(&mut self, _world: &mut World, reply: Responder) {
        self.screenshots.push(reply);
    }

    fn play(&mut self, _world: &mut World) -> Result<Value, RemoteError> {
        self.refuse_online("play")?;
        self.sim = SimControl::default();
        log::info!("Remote: simulation resumed");
        Ok(json!({"paused": false}))
    }

    fn pause(&mut self, _world: &mut World) -> Result<Value, RemoteError> {
        self.refuse_online("pause")?;
        self.sim.paused = true;
        log::info!("Remote: simulation paused (rendering continues; camera frozen)");
        Ok(
            json!({"paused": true, "note": "simulation and camera frozen; rendering and tools keep running"}),
        )
    }

    fn step(&mut self, _world: &mut World, ticks: u32) -> Result<Value, RemoteError> {
        self.refuse_online("step")?;
        if !self.sim.paused {
            return Err(RemoteError::new(
                "not_paused",
                "step only works while paused; call pause first",
            ));
        }
        self.sim.pending_steps = self.sim.pending_steps.saturating_add(ticks);
        Ok(json!({"queued_ticks": self.sim.pending_steps, "from_tick": self.tick}))
    }

    fn check_command(&mut self, command: &Command) -> Result<(), RemoteError> {
        if command.changes_world() {
            self.refuse_online(command.op())?;
        }
        Ok(())
    }

    /// Commands only check types; whether a mesh name exists is the renderer's business.
    /// A rejected edit is rolled back by the endpoint and the caller gets this message.
    fn validate_world(&mut self, world: &World) -> Result<(), String> {
        self.library.validate_world(world)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_command::History;
    use lg_engine::reflect::register_world_types;

    fn level_world() -> (World, MeshLibrary) {
        let scene = lg_assets::load_gltf(lg_game::level_path()).expect("test level");
        let mut world = World::new();
        register_world_types(&mut world);
        lg_game::spawn_gltf_nodes(&mut world, &scene);
        (world, MeshLibrary::from_scene(&scene))
    }

    fn cmd(json: &str) -> Command {
        Command::from_json(json).unwrap()
    }

    #[test]
    fn online_refuses_mutations_pause_and_step_but_allows_queries() {
        let (mut world, library) = level_world();
        let mut hooks = ClientHooks::new(true, "test_level.glb".into(), library);
        for json in [
            r#"{"op": "set_field", "entity": "crate_a", "component": "Transform", "path": "translation.y", "value": 3}"#,
            r#"{"op": "despawn", "entity": "crate_a"}"#,
            r#"{"op": "set_resource", "resource": "MoveConfig", "path": "gravity", "value": 1}"#,
            r#"{"op": "undo"}"#,
        ] {
            let err = hooks.check_command(&cmd(json)).unwrap_err();
            assert_eq!(err.kind, "read_only");
            assert!(err.message.contains(READ_ONLY_MESSAGE), "{}", err.message);
        }
        for json in [
            r#"{"op": "list_entities"}"#,
            r#"{"op": "get_entity", "entity": "crate_a"}"#,
            r#"{"op": "export_scene"}"#,
        ] {
            hooks.check_command(&cmd(json)).unwrap();
        }
        assert_eq!(hooks.pause(&mut world).unwrap_err().kind, "read_only");
        assert_eq!(hooks.step(&mut world, 1).unwrap_err().kind, "read_only");
        assert_eq!(hooks.play(&mut world).unwrap_err().kind, "read_only");
        assert_eq!(hooks.status(&world)["mode"], "online");
    }

    #[test]
    fn offline_pause_step_play() {
        let (mut world, library) = level_world();
        let mut hooks = ClientHooks::new(false, "test_level.glb".into(), library);
        assert_eq!(hooks.step(&mut world, 2).unwrap_err().kind, "not_paused");
        hooks.pause(&mut world).unwrap();
        hooks.step(&mut world, 2).unwrap();
        hooks.step(&mut world, 3).unwrap();
        assert_eq!(
            hooks.sim,
            SimControl {
                paused: true,
                pending_steps: 5
            }
        );
        hooks.play(&mut world).unwrap();
        assert_eq!(hooks.sim, SimControl::default());
        hooks
            .check_command(&cmd(r#"{"op": "despawn", "entity": "crate_a"}"#))
            .unwrap();
    }

    /// The endpoint runs commands through `History::execute_value_checked` with our
    /// `validate_world`: an unknown mesh is rolled back with an explanation.
    #[test]
    fn unknown_static_mesh_is_rejected_with_the_valid_names() {
        let (mut world, library) = level_world();
        let mut hooks = ClientHooks::new(false, "test_level.glb".into(), library);
        let mut history = History::new();
        let bad = serde_json::json!({"op": "spawn", "name": "Teapot", "components": {
            "Transform": {}, "StaticMesh": {"mesh": "teapot"}}});
        let err = history
            .execute_value_checked(&mut world, &bad, &mut |w| hooks.validate_world(w))
            .unwrap_err();
        assert_eq!(err.kind(), "rejected");
        let msg = err.to_string();
        assert!(
            msg.contains(r#"entity "Teapot": StaticMesh mesh "teapot" is not a loaded mesh"#),
            "{msg}"
        );
        assert!(msg.contains("crate_cube/0"), "{msg}");
        assert!(lg_command::identity::find_by_name(&world, "Teapot").is_empty());

        let good = serde_json::json!({"op": "spawn", "name": "Crate2", "components": {
            "Transform": {"translation": [0, 0.5, 0]}, "StaticMesh": {"mesh": "crate_cube/0"},
            "BoxCollider": {}}});
        history
            .execute_value_checked(&mut world, &good, &mut |w| hooks.validate_world(w))
            .unwrap();
    }
}
