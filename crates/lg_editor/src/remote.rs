//! The editor hosts the `lg_remote` endpoint (on by default), so an LLM working through
//! `lightgo-mcp` edits the *same* scene as the human at the keyboard, live, with one undo
//! stack. See `docs/learn/11-editor.md`.
//!
//! Differences to the client's hooks (`crates/lg_client/src/remote.rs`):
//!
//! - Commands run through the editor's own `History` (`pump_with_history`): Ctrl+Z undoes
//!   the LLM's last edit, the LLM's `undo` undoes the human's.
//! - `play` / `pause` / `step` map onto the editor's play mode: `play` enters play mode
//!   (or resumes a paused one), `pause` pauses a running play session, `step` advances a
//!   paused one. The hooks only *record* the request; `main.rs` applies it right after the
//!   pump (entering play mode swaps the world, which must not happen in the middle of a
//!   pump that borrows it).
//! - `stop` leaves play mode, exactly like the toolbar's Stop button: the play copy is
//!   dropped and the scene is back to how it was before Play. Stopping while already
//!   editing is not an error (the caller gets what it asked for: the editor is editing).
//! - `status` reports the editor's mode, selection, scene file and dirty flag.
//! - `editor` reads and changes editor state that is not in the world: the selection
//!   (`get_selection`, `select`) and the document (`open_prefab`, `close_prefab`). Like
//!   play requests, changes are checked now and applied right after the pump
//!   ([`UiRequest`]): opening a prefab swaps the world the pump is borrowing.

use lg_command::Command;
use lg_ecs::World;
use lg_game::MeshLibrary;
use lg_remote::{RemoteError, RemoteHost, Responder};
use serde_json::{Map, Value, json};

/// A play-mode request from a remote tool, applied after the pump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimRequest {
    StartPlay,
    Resume,
    Pause,
    Step(u32),
    /// Leave play mode (the toolbar's Stop).
    Stop,
}

/// An `editor` request from a remote tool, applied after the pump (`lib.rs`).
#[derive(Debug, Clone, PartialEq)]
pub enum UiRequest {
    Select(Vec<u64>),
    OpenPrefab(String),
    ClosePrefab { save: bool },
}

/// What the editor tells and lets the endpoint do. `main.rs` refreshes the read-only
/// fields before every pump.
#[derive(Default)]
pub struct EditorHooks {
    pub fps: f32,
    pub playing: bool,
    pub paused: bool,
    pub tick: Option<u32>,
    pub selected: Option<String>,
    /// Every selected entity id (the active one last).
    pub selection: Vec<u64>,
    pub scene: Option<String>,
    pub source: String,
    pub dirty: bool,
    pub library: MeshLibrary,
    /// Screenshot reply handles from this pump; handed to the renderer after it.
    pub screenshots: Vec<Responder>,
    /// Play-mode requests from this pump.
    pub sim_requests: Vec<SimRequest>,
    /// The prefab open in isolation, if any.
    pub prefab: Option<String>,
    /// Selection / document requests from this pump.
    pub ui_requests: Vec<UiRequest>,
}

impl EditorHooks {
    /// `editor` method: see [`RemoteHost::editor`] and `docs/llm/mcp-guide.md`.
    fn editor_request(&mut self, world: &World, params: &Value) -> Result<Value, RemoteError> {
        let bad = |m: &str| RemoteError::new("invalid_params", m.to_owned());
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("editor needs params.action: get_selection, select, open_prefab or close_prefab"))?;
        match action {
            "get_selection" => Ok(json!({
                "selection": self.selection,
                "active": self.selection.last(),
                "names": self.selection.iter().map(|id| {
                    lg_command::identity::find_by_id(world, *id)
                        .and_then(|e| lg_command::identity::name_of(world, e))
                }).collect::<Vec<_>>(),
                "document": self.prefab.as_ref().map_or("scene", |_| "prefab"),
                "prefab": self.prefab,
            })),
            "select" => {
                let ids = params.get("ids").and_then(Value::as_array).ok_or_else(|| {
                    bad("select needs params.ids: an array of entity ids ([] clears)")
                })?;
                let mut out = Vec::new();
                for v in ids {
                    let id = v.as_u64().ok_or_else(|| bad("ids must be integers"))?;
                    if lg_command::identity::find_by_id(world, id).is_none() {
                        return Err(RemoteError::new(
                            "not_found",
                            format!("no entity with id {id} (list_entities shows the ids)"),
                        ));
                    }
                    out.push(id);
                }
                self.ui_requests.push(UiRequest::Select(out.clone()));
                Ok(json!({"selection": out, "active": out.last()}))
            }
            "open_prefab" => {
                if self.playing {
                    return Err(RemoteError::new("playing", "stop play mode first"));
                }
                if let Some(p) = &self.prefab {
                    return Err(RemoteError::new(
                        "prefab_open",
                        format!("{p} is open: close_prefab first"),
                    ));
                }
                let path = params.get("path").and_then(Value::as_str).ok_or_else(|| {
                    bad("open_prefab needs params.path, e.g. prefabs/pillar.prefab.json")
                })?;
                let path = lg_command::prefab::normalize_prefab_path(path)
                    .map_err(|e| RemoteError::new(e.kind(), e.to_string()))?;
                let exists = world
                    .resource::<lg_command::PrefabLibrary>()
                    .is_some_and(|lib| lib.exists(&path));
                if !exists {
                    return Err(RemoteError::new(
                        "not_found",
                        format!("no prefab file {path} (list_prefabs)"),
                    ));
                }
                self.ui_requests.push(UiRequest::OpenPrefab(path.clone()));
                Ok(json!({
                    "prefab": path,
                    "note": "the prefab opens in isolation on the next frame: commands then edit \
                             the prefab's own entities (prefab space, own undo history); \
                             close_prefab with save=true writes the file and updates every \
                             instance"
                }))
            }
            "close_prefab" => {
                let Some(p) = self.prefab.clone() else {
                    return Err(RemoteError::new("no_prefab", "no prefab is open"));
                };
                let save = params.get("save").and_then(Value::as_bool).unwrap_or(false);
                self.ui_requests.push(UiRequest::ClosePrefab { save });
                Ok(json!({"closed": p, "saved": save}))
            }
            other => Err(bad(&format!(
                "unknown action {other:?}: get_selection, select, open_prefab or close_prefab"
            ))),
        }
    }
}

impl RemoteHost for EditorHooks {
    fn status(&mut self, _world: &World) -> Map<String, Value> {
        let mut m = Map::new();
        let mode = match (self.playing, self.paused) {
            (false, _) => "editing",
            (true, false) => "playing",
            (true, true) => "playing (paused)",
        };
        m.insert("mode".into(), json!(mode));
        m.insert("is_playing".into(), json!(self.playing));
        m.insert("paused".into(), json!(self.paused));
        m.insert(
            "fps".into(),
            json!((f64::from(self.fps) * 10.0).round() / 10.0),
        );
        if let Some(t) = self.tick {
            m.insert("tick".into(), json!(t));
        }
        m.insert("selected".into(), json!(self.selected));
        m.insert("selection".into(), json!(self.selection));
        m.insert("prefab_open".into(), json!(self.prefab));
        m.insert("scene_file".into(), json!(self.scene));
        m.insert("loaded_from".into(), json!(self.source));
        m.insert("unsaved_changes".into(), json!(self.dirty));
        m.insert("meshes".into(), json!(self.library.names()));
        m.insert(
            "mesh_libraries".into(),
            lg_game::level::libraries_json(&self.library),
        );
        m.insert(
            "note".into(),
            json!(
                "editor: a human edits this scene too, with the same undo stack; play mode \
                 edits are discarded on Stop"
            ),
        );
        m
    }

    fn editor(&mut self, world: &mut World, params: &Value) -> Result<Value, RemoteError> {
        self.editor_request(world, params)
    }

    fn screenshot(&mut self, _world: &mut World, reply: Responder) {
        self.screenshots.push(reply);
    }

    fn play(&mut self, _world: &mut World) -> Result<Value, RemoteError> {
        if self.playing {
            self.sim_requests.push(SimRequest::Resume);
            Ok(json!({"paused": false}))
        } else {
            self.sim_requests.push(SimRequest::StartPlay);
            Ok(
                json!({"playing": true, "note": "entering play mode: the scene is copied and \
                the game runs in the copy; Stop (the editor's button or the stop tool) discards it"}),
            )
        }
    }

    fn pause(&mut self, _world: &mut World) -> Result<Value, RemoteError> {
        if !self.playing {
            return Err(RemoteError::new(
                "not_playing",
                "the editor is not in play mode (nothing runs while editing); call play first",
            ));
        }
        self.sim_requests.push(SimRequest::Pause);
        Ok(json!({"paused": true}))
    }

    fn step(&mut self, _world: &mut World, ticks: u32) -> Result<Value, RemoteError> {
        if !(self.playing && self.paused) {
            return Err(RemoteError::new(
                "not_paused",
                "step only works in play mode while paused; call play, then pause",
            ));
        }
        self.sim_requests.push(SimRequest::Step(ticks));
        Ok(json!({"queued_ticks": ticks, "from_tick": self.tick}))
    }

    fn stop(&mut self, _world: &mut World) -> Result<Value, RemoteError> {
        if !self.playing {
            return Ok(json!({"playing": false, "note": "already editing (not in play mode)"}));
        }
        self.sim_requests.push(SimRequest::Stop);
        Ok(
            json!({"playing": false, "note": "left play mode: the scene is back to how it \
            was before play; edits made while playing are discarded"}),
        )
    }

    fn check_command(&mut self, _command: &Command) -> Result<(), RemoteError> {
        Ok(())
    }

    fn validate_world(&mut self, world: &World) -> Result<(), String> {
        self.library.validate_world(world)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_pause_step_requests() {
        let mut h = EditorHooks::default();
        let mut w = World::new();
        assert_eq!(h.pause(&mut w).unwrap_err().kind, "not_playing");
        assert_eq!(h.step(&mut w, 1).unwrap_err().kind, "not_paused");
        h.play(&mut w).unwrap();
        assert_eq!(h.sim_requests, [SimRequest::StartPlay]);
        h.playing = true;
        h.pause(&mut w).unwrap();
        h.paused = true;
        h.step(&mut w, 4).unwrap();
        h.play(&mut w).unwrap();
        assert_eq!(
            h.sim_requests,
            [
                SimRequest::StartPlay,
                SimRequest::Pause,
                SimRequest::Step(4),
                SimRequest::Resume
            ]
        );
        assert_eq!(h.status(&w)["mode"], "playing (paused)");
        assert_eq!(h.status(&w)["is_playing"], true);
    }

    #[test]
    fn stop_request_only_while_playing() {
        let mut h = EditorHooks::default();
        let mut w = World::new();
        assert_eq!(h.status(&w)["is_playing"], false);
        let r = h.stop(&mut w).unwrap();
        assert_eq!(r["playing"], false);
        assert!(h.sim_requests.is_empty(), "nothing to stop while editing");
        h.playing = true;
        h.stop(&mut w).unwrap();
        assert_eq!(h.sim_requests, [SimRequest::Stop]);
    }

    /// `editor` method: selection reads/writes are checked against the world and
    /// queued; prefab requests check the mode and the file first.
    #[test]
    fn editor_requests_are_checked_then_queued() {
        let mut h = EditorHooks::default();
        let mut w = World::new();
        lg_engine::reflect::register_world_types(&mut w);
        let cmd = Command::from_json(r#"{"op": "spawn", "name": "a"}"#).unwrap();
        let id = match lg_command::execute(&mut w, &cmd).unwrap() {
            lg_command::Response::Spawned { id, .. } => id,
            r => panic!("{r:?}"),
        };
        let r = h
            .editor(&mut w, &json!({"action": "select", "ids": [id]}))
            .unwrap();
        assert_eq!(r["active"], id);
        assert_eq!(h.ui_requests, [UiRequest::Select(vec![id])]);
        let e = h
            .editor(&mut w, &json!({"action": "select", "ids": [999]}))
            .unwrap_err();
        assert_eq!(e.kind, "not_found");
        h.selection = vec![id];
        let r = h
            .editor(&mut w, &json!({"action": "get_selection"}))
            .unwrap();
        assert_eq!(r["names"][0], "a");
        assert_eq!(r["document"], "scene");
        let e = h
            .editor(
                &mut w,
                &json!({"action": "open_prefab", "path": "prefabs/none.prefab.json"}),
            )
            .unwrap_err();
        assert_eq!(e.kind, "not_found");
        assert_eq!(
            h.editor(&mut w, &json!({"action": "close_prefab"}))
                .unwrap_err()
                .kind,
            "no_prefab"
        );
        assert_eq!(
            h.editor(&mut w, &json!({"action": "fly"}))
                .unwrap_err()
                .kind,
            "invalid_params"
        );
    }
}
