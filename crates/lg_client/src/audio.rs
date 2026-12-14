//! The client's sound: turns gameplay events into `lg_audio` calls, once per frame.
//!
//! Where sounds come from:
//!
//! | sound                       | source                                           | how      |
//! |-----------------------------|--------------------------------------------------|----------|
//! | own shot (rifle / rocket)   | the *predicted* shot (`GameSound::OwnShot`)      | 2D       |
//! | other players' shots        | their fire counter, at the interpolated time     | 3D       |
//! | explosions                  | server events                                    | 3D       |
//! | hit marker, damage taken    | server events                                    | 2D       |
//! | respawn                     | our own combat state                             | 2D       |
//! | item pickup (own / others') | server pickup events (not predicted)             | 2D / 3D  |
//! | footsteps, jump, land       | our predicted movement, [`lg_audio::footsteps`]  | 2D       |
//!
//! Why the predicted shot? The server's confirmation is a round trip away (50-150 ms):
//! a gun that goes "bang" a tenth of a second after the click feels broken. Firing is
//! predicted anyway (ammo, tracer), so the sound joins it. Damage is never predicted, so
//! the hit marker sound waits for the server, exactly like the visual marker.
//!
//! Volumes come from the `"audio"` section of the client settings file (see
//! `settings.rs`): `{"audio": {"master": 0.8, "sfx": 1.0}}`. `LIGHTGO_MUTE=1` disables
//! output entirely (no device is opened).

use std::time::Duration;

use lg_audio::{Audio, FootstepTracker, MovementSound, Sfx, SoundBank, Volumes};
use lg_engine::combat::{FireMode, WEAPONS};
use lg_game::GameSound;

use crate::session::{Session, View};

pub struct GameAudio {
    audio: Audio,
    bank: SoundBank,
    footsteps: FootstepTracker,
}

impl GameAudio {
    /// Open the output (or the silent fallback), load the sounds, apply the saved volumes.
    pub fn new(volumes: Volumes) -> Self {
        let mut audio = Audio::new();
        audio.set_volumes(volumes);
        let bank = SoundBank::load(&mut audio, &lg_audio::default_sounds_dir());
        log::info!(
            "Audio volumes: master {:.2}, sfx {:.2}",
            audio.volumes().master,
            audio.volumes().sfx
        );
        Self {
            audio,
            bank,
            footsteps: FootstepTracker::default(),
        }
    }

    /// The volumes in effect.
    pub fn volumes(&self) -> Volumes {
        self.audio.volumes()
    }

    /// Change the volumes live (pause menu); already-playing sounds follow.
    pub fn set_volumes(&mut self, volumes: Volumes) {
        self.audio.set_volumes(volumes);
    }

    /// One frame, after `session.frame` produced `view`.
    pub fn frame(&mut self, session: &mut dyn Session, view: &View, frame_time: Duration) {
        // The ears are where the eyes are.
        self.audio.set_listener(&view.camera);

        for s in session.drain_sounds() {
            self.play_event(s);
        }

        match session.own_movement() {
            Some(m) => {
                let dt = frame_time.as_secs_f32();
                let sound = self
                    .footsteps
                    .update(m.position, m.on_ground, m.velocity.y, dt);
                let (sfx, volume) = match sound {
                    Some(MovementSound::Step) => (Sfx::Footstep, 0.35),
                    Some(MovementSound::Jump) => (Sfx::Jump, 0.5),
                    Some(MovementSound::Land) => (Sfx::Land, 0.6),
                    None => return,
                };
                log::debug!("sound: {sfx:?}");
                self.bank.play_2d(&mut self.audio, sfx, volume);
            }
            // Dead, connecting, ...: start fresh when we move again.
            None => self.footsteps.reset(),
        }
    }

    fn play_event(&mut self, s: GameSound) {
        // `RUST_LOG=client::audio=debug` lists every sound event.
        log::debug!("sound: {s:?}");
        let (a, b) = (&mut self.audio, &self.bank);
        match s {
            GameSound::OwnShot { weapon } => b.play_2d(a, shot_sfx(weapon), 0.55),
            GameSound::RemoteShot { weapon, position } => {
                b.play_3d(a, shot_sfx(weapon), position, 1.0);
            }
            GameSound::Explosion { position } => b.play_3d(a, Sfx::Explosion, position, 1.0),
            GameSound::HitConfirmed { headshot, killed } => {
                let volume = if killed || headshot { 1.0 } else { 0.7 };
                b.play_2d(a, Sfx::HitMarker, volume);
            }
            GameSound::Hurt { .. } => b.play_2d(a, Sfx::Hurt, 0.8),
            GameSound::Respawned => b.play_2d(a, Sfx::Respawn, 0.5),
            // Ours: loud and centered (it's feedback). Someone else's: positional and
            // quieter, it tells you where an item just went (Quake players listen for
            // that to time item respawns).
            GameSound::Pickup { own: true, .. } => b.play_2d(a, Sfx::Pickup, 0.7),
            GameSound::Pickup {
                position,
                own: false,
            } => b.play_3d(a, Sfx::Pickup, position, 0.5),
        }
    }
}

/// Which sound a weapon's shot makes.
fn shot_sfx(weapon: u8) -> Sfx {
    match WEAPONS.get(usize::from(weapon)).map(|w| w.fire) {
        Some(FireMode::Projectile(_)) => Sfx::RocketLaunch,
        _ => Sfx::RifleShot,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weapons_map_to_sounds() {
        // Every weapon has a sound; the hitscan rifle and the rocket launcher differ.
        let sounds: Vec<Sfx> = (0..WEAPONS.len() as u8).map(shot_sfx).collect();
        assert!(sounds.contains(&Sfx::RifleShot));
        assert!(sounds.contains(&Sfx::RocketLaunch));
        assert_eq!(
            shot_sfx(255),
            Sfx::RifleShot,
            "unknown weapon: a generic shot"
        );
    }
}
