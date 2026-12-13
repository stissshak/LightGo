//! Sound in play mode: footsteps, jumps and landings of the player (the editor's play
//! mode has no weapons, so that is all there is to hear).
//!
//! The audio output is opened on the first Play, not at editor start: editing is silent,
//! and an editor session that never plays never touches the sound device. Same glue as
//! the game client (`apps/client/src/audio.rs`), see `docs/learn/17-audio.md`.
//! `LIGHTGO_MUTE=1` keeps it silent; volumes come from the client's settings file
//! (`audio` section), so the editor sounds like the game.

use std::time::Duration;

use lg_audio::{Audio, FootstepTracker, MovementSound, Sfx, SoundBank, Volumes};
use lg_ecs::World;
use lg_engine::{CameraSnapshot, MoveState};

pub struct PlayAudio {
    audio: Audio,
    bank: SoundBank,
    footsteps: FootstepTracker,
}

impl PlayAudio {
    pub fn new() -> Self {
        let mut audio = Audio::new();
        audio.set_volumes(saved_volumes());
        let bank = SoundBank::load(&mut audio, &lg_audio::default_sounds_dir());
        Self {
            audio,
            bank,
            footsteps: FootstepTracker::default(),
        }
    }

    /// Play stopped: the next play starts without memory of this one.
    pub fn stop(&mut self) {
        self.footsteps.reset();
    }

    /// One play-mode frame, after the simulation ran.
    pub fn frame(&mut self, world: &World, camera: &CameraSnapshot, dt: Duration) {
        self.audio.set_listener(&camera.transform);
        let Some(m) = world.query_ref::<&MoveState>().next().copied() else {
            self.footsteps.reset();
            return;
        };
        let sound = self
            .footsteps
            .update(m.position, m.on_ground, m.velocity.y, dt.as_secs_f32());
        let (sfx, volume) = match sound {
            Some(MovementSound::Step) => (Sfx::Footstep, 0.35),
            Some(MovementSound::Jump) => (Sfx::Jump, 0.5),
            Some(MovementSound::Land) => (Sfx::Land, 0.6),
            None => return,
        };
        self.bank.play_2d(&mut self.audio, sfx, volume);
    }
}

/// The `audio` section of the game client's settings file (`client_settings.json`,
/// `LIGHTGO_CLIENT_SETTINGS` overrides the path), defaults if there is none.
fn saved_volumes() -> Volumes {
    let Some(text) =
        lg_core::config::user_config_file("client_settings.json", "LIGHTGO_CLIENT_SETTINGS")
            .and_then(|p| std::fs::read_to_string(p).ok())
    else {
        return Volumes::default();
    };
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    let d = Volumes::default();
    let get = |k: &str, d: f32| v["audio"][k].as_f64().map_or(d, |x| x as f32);
    Volumes {
        master: get("master", d.master),
        sfx: get("sfx", d.sfx),
    }
    .clamped()
}
