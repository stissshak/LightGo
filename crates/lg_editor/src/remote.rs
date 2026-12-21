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
}
