//! LightGo audio: sound effects, 2D (UI, your own gun) and 3D (positioned in the world).
//!
//! Built on [kira](https://docs.rs/kira), a game audio library: it owns the *audio thread*
//! (a callback the OS calls every few milliseconds asking for the next block of samples),
//! the mixer (tracks with volumes, summed into the output), WAV decoding and resampling,
//! and smooth parameter changes ("tweens"). On top we add the parts a shooter needs:
//!
//! - [`Audio`]: the front door. [`Audio::new`] never fails: without an output device (CI,
//!   a server, a broken driver) or with `LIGHTGO_MUTE=1` it becomes a silent no-op backend
//!   with the same API, so callers never write `if let Some(audio)`.
//! - [`spatial`]: our own distance attenuation and stereo panning math (unit tested),
//!   applied to each 3D sound when it starts and re-applied every frame while it plays,
//!   as the listener (camera) moves.
//! - [`footsteps`]: a state machine turning the local player's movement into step / jump
//!   / land sounds.
//! - [`synth`]: the deterministic generator of our placeholder `assets/sounds/*.wav`.
//! - [`Sfx`] / [`SoundBank`]: the game's named sounds, loaded from a folder.
//!
//! Audio is presentation only: nothing here is ever read back by the simulation (see
//! `docs/learn/17-audio.md` for why), so neither the server nor the simulation crates
//! depend on this crate.

pub mod footsteps;
pub mod spatial;
pub mod synth;

use std::path::{Path, PathBuf};
use std::time::Duration;

use kira::sound::PlaybackState;
use kira::sound::static_sound::{StaticSoundData, StaticSoundHandle};
use kira::track::{TrackBuilder, TrackHandle};
use kira::{AudioManager, AudioManagerSettings, Decibels, DefaultBackend, Panning, Tween};
use lg_math::{Transform, Vec3};

pub use footsteps::{FootstepConfig, FootstepTracker, MovementSound};
pub use spatial::{Listener, Rolloff, amplitude_to_db, attenuation};

/// Environment variable: `1` (or `true`) disables audio output entirely.
pub const MUTE_ENV: &str = "LIGHTGO_MUTE";

/// Most 3D sounds followed at once; more still play, but keep the pan/volume they
/// started with (and a gunfight rarely has more than a handful audible anyway).
const MAX_TRACKED: usize = 64;

/// Why a sound could not be loaded.
#[derive(Debug)]
pub struct LoadError {
    pub path: PathBuf,
    pub message: String,
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot load sound {}: {}",
            self.path.display(),
            self.message
        )
    }
}

impl std::error::Error for LoadError {}

/// A loaded sound (an index into [`Audio`]'s sounds). Cheap to copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sound(u32);

/// Volume settings, linear 0..=1 (1 = as recorded). The effective volume of an effect is
/// `master * sfx * the per-play volume * distance attenuation`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Volumes {
    pub master: f32,
    pub sfx: f32,
}

impl Default for Volumes {
    fn default() -> Self {
        Self {
            master: 0.8,
            sfx: 1.0,
        }
    }
}

impl Volumes {
    /// Both clamped into 0..=1 (NaN -> default).
    #[must_use]
    pub fn clamped(self) -> Self {
        let c = |v: f32, d: f32| if v.is_finite() { v.clamp(0.0, 1.0) } else { d };
        let d = Self::default();
        Self {
            master: c(self.master, d.master),
            sfx: c(self.sfx, d.sfx),
        }
    }
}

/// The real output (kira + cpal) or nothing. (The variants differ in size by ~1 KB;
/// there is exactly one per app, so that is irrelevant.)
#[allow(clippy::large_enum_variant)]
enum Backend {
    Kira {
        manager: Box<AudioManager<DefaultBackend>>,
        /// The sound-effects sub-track: every effect plays here, so its volume is the SFX
        /// slider. (Music would get its own track and slider.)
        sfx: TrackHandle,
    },
    Silent,
}

/// A 3D sound still playing: re-spatialized every time the listener moves.
struct Tracked {
    handle: StaticSoundHandle,
    position: Vec3,
    volume: f32,
}

/// The audio front door (see the crate docs). Create one per app, on the main thread.
pub struct Audio {
    backend: Backend,
    /// What we tell the logs and status lines, e.g. `kira/cpal (ALSA: default)`.
    description: String,
    sounds: Vec<StaticSoundData>,
    listener: Listener,
    rolloff: Rolloff,
    volumes: Volumes,
    tracked: Vec<Tracked>,
}

impl Audio {
    /// Open the default output device, or fall back to the silent backend (logged) if
    /// there is none, it fails to start, or `LIGHTGO_MUTE=1`.
    #[must_use]
    pub fn new() -> Self {
        if std::env::var(MUTE_ENV).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
            log::info!("Audio: muted by {MUTE_ENV} (silent backend)");
            return Self::silent_with("silent (muted)");
        }
        match open_device() {
            Ok((manager, sfx, description)) => {
                log::info!("Audio: {description}");
                Self::with_backend(Backend::Kira { manager, sfx }, description)
            }
            Err(e) => {
                log::warn!("Audio: no output ({e}); continuing silently");
                Self::silent_with("silent (no device)")
            }
        }
    }

    /// The silent no-op backend: every call works and does nothing audible. Sounds are
    /// still decoded by [`Audio::load`], so a broken file is reported anyway.
    #[must_use]
    pub fn silent() -> Self {
        Self::silent_with("silent")
    }

    fn silent_with(description: &str) -> Self {
        Self::with_backend(Backend::Silent, description.to_owned())
    }

    fn with_backend(backend: Backend, description: String) -> Self {
        let mut audio = Self {
            backend,
            description,
            sounds: Vec::new(),
            listener: Listener::default(),
            rolloff: Rolloff::default(),
            volumes: Volumes::default(),
            tracked: Vec::new(),
        };
        audio.apply_volumes();
        audio
    }

    /// Is this the silent backend?
    #[must_use]
    pub fn is_silent(&self) -> bool {
        matches!(self.backend, Backend::Silent)
    }

    /// Which backend/device is in use, for logs.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Decode a sound file (WAV) fully into memory. Loading is slow-ish (file I/O and
    /// decoding): do it at startup, never per shot.
    ///
    /// # Errors
    /// If the file cannot be read or decoded.
    pub fn load(&mut self, path: impl AsRef<Path>) -> Result<Sound, LoadError> {
        let path = path.as_ref();
        let data = StaticSoundData::from_file(path).map_err(|e| LoadError {
            path: path.to_owned(),
            message: e.to_string(),
        })?;
        self.sounds.push(data);
        Ok(Sound((self.sounds.len() - 1) as u32))
    }

    /// How long `sound` plays (zero for an unknown handle).
    #[must_use]
    pub fn duration(&self, sound: Sound) -> Duration {
        self.sounds
            .get(sound.0 as usize)
            .map_or(Duration::ZERO, StaticSoundData::duration)
    }

    /// Play `sound` without position (centered, no distance): your own gun, UI, hit
    /// markers. `volume` is linear 0..=1.
    pub fn play_2d(&mut self, sound: Sound, volume: f32) {
        let Some(data) = self.sounds.get(sound.0 as usize) else {
            return;
        };
        let Backend::Kira { sfx, .. } = &mut self.backend else {
            return;
        };
        let data = data.volume(amplitude_to_db(volume.clamp(0.0, 1.0)));
        if let Err(e) = sfx.play(data) {
            // Only "too many sounds at once": dropping one effect is fine.
            log::debug!("sound dropped: {e}");
        }
    }

    /// Play `sound` at world `position`: volume falls off with the distance to the
    /// listener and it pans toward the side it comes from (see [`spatial`]).
    pub fn play_3d(&mut self, sound: Sound, position: Vec3, volume: f32) {
        let Some(data) = self.sounds.get(sound.0 as usize) else {
            return;
        };
        let (gain, pan) = self.listener.spatialize(position, self.rolloff);
        if gain <= 0.0 {
            // Out of earshot: don't spend a voice on it.
            return;
        }
        let Backend::Kira { sfx, .. } = &mut self.backend else {
            return;
        };
        let volume = volume.clamp(0.0, 1.0);
        let data = data
            .volume(amplitude_to_db(volume * gain))
            .panning(Panning(pan));
        match sfx.play(data) {
            Ok(handle) => {
                if self.tracked.len() < MAX_TRACKED {
                    self.tracked.push(Tracked {
                        handle,
                        position,
                        volume,
                    });
                }
            }
            Err(e) => log::debug!("sound dropped: {e}"),
        }
    }

    /// Move the ears: call once per frame with the camera transform. Playing 3D sounds
    /// are re-spatialized (a short tween avoids clicks from sudden volume jumps).
    pub fn set_listener(&mut self, camera: &Transform) {
        self.listener = Listener::from_transform(camera);
        self.tracked
            .retain(|t| t.handle.state() != PlaybackState::Stopped);
        let tween = Tween {
            duration: Duration::from_millis(20),
            ..Tween::default()
        };
        for t in &mut self.tracked {
            let (gain, pan) = self.listener.spatialize(t.position, self.rolloff);
            t.handle.set_volume(amplitude_to_db(t.volume * gain), tween);
            t.handle.set_panning(Panning(pan), tween);
        }
    }

    /// The current listener.
    #[must_use]
    pub fn listener(&self) -> Listener {
        self.listener
    }

    /// Distance attenuation used for new and playing 3D sounds.
    pub fn set_rolloff(&mut self, rolloff: Rolloff) {
        self.rolloff = rolloff;
    }

    #[must_use]
    pub fn volumes(&self) -> Volumes {
        self.volumes
    }

    /// Set master and SFX volume (clamped to 0..=1).
    pub fn set_volumes(&mut self, volumes: Volumes) {
        self.volumes = volumes.clamped();
        self.apply_volumes();
    }

    fn apply_volumes(&mut self) {
        let v = self.volumes;
        if let Backend::Kira { manager, sfx } = &mut self.backend {
            let tween = Tween {
                duration: Duration::from_millis(50),
                ..Tween::default()
            };
            manager
                .main_track()
                .set_volume(Decibels(amplitude_to_db(v.master)), tween);
            sfx.set_volume(Decibels(amplitude_to_db(v.sfx)), tween);
        }
    }

    /// Number of 3D sounds currently followed (for tests and stats).
    #[must_use]
    pub fn tracked_sounds(&self) -> usize {
        self.tracked.len()
    }
}

impl Default for Audio {
    fn default() -> Self {
        Self::new()
    }
}

/// Start kira on the default output device. Kira's backend (cpal) picks WASAPI on
/// Windows and ALSA on Linux; PipeWire and PulseAudio desktops serve ALSA clients through
/// their compatibility plugin, so one code path covers them all.
fn open_device() -> Result<(Box<AudioManager<DefaultBackend>>, TrackHandle, String), String> {
    use kira::backend::cpal::cpal::traits::{DeviceTrait, HostTrait};
    let host = kira::backend::cpal::cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "no default output device".to_owned())?;
    let device_name = device
        .description()
        .map_or_else(|_| "?".to_owned(), |d| d.name().to_owned());
    let description = format!("kira/cpal ({:?}: {device_name})", host.id());
    // A driver bug must not take the game down: catch a panic during startup too.
    let started = std::panic::catch_unwind(|| {
        AudioManager::<DefaultBackend>::new(AudioManagerSettings::default())
    })
    .map_err(|_| "audio backend panicked during startup".to_owned())?;
    let mut manager = started.map_err(|e| e.to_string())?;
    let sfx = manager
        .add_sub_track(TrackBuilder::new().sound_capacity(256))
        .map_err(|e| e.to_string())?;
    Ok((Box::new(manager), sfx, description))
}

/// The game's sound effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sfx {
    RifleShot,
    RocketLaunch,
    Explosion,
    HitMarker,
    Hurt,
    Footstep,
    Jump,
    Land,
    Respawn,
    /// An item was picked up (`lg_game::GameSound::Pickup`).
    Pickup,
}

impl Sfx {
    pub const ALL: [Sfx; 10] = [
        Sfx::RifleShot,
        Sfx::RocketLaunch,
        Sfx::Explosion,
        Sfx::HitMarker,
        Sfx::Hurt,
        Sfx::Footstep,
        Sfx::Jump,
        Sfx::Land,
        Sfx::Respawn,
        Sfx::Pickup,
    ];

    /// File stem in the sounds folder (`<stem>.wav`), as in [`synth::SOUNDS`].
    #[must_use]
    pub fn stem(self) -> &'static str {
        match self {
            Sfx::RifleShot => "rifle_shot",
            Sfx::RocketLaunch => "rocket_launch",
            Sfx::Explosion => "explosion",
            Sfx::HitMarker => "hit_marker",
            Sfx::Hurt => "hurt",
            Sfx::Footstep => "footstep",
            Sfx::Jump => "jump",
            Sfx::Land => "land",
            Sfx::Respawn => "respawn",
            Sfx::Pickup => "pickup",
        }
    }

    /// The effect whose [`Sfx::stem`] is `stem` (games name their weapons' sounds this
    /// way in their weapon files: `"sound": "rocket_launch"`).
    #[must_use]
    pub fn from_stem(stem: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.stem() == stem)
    }
}

/// [`Sfx`] -> loaded [`Sound`]. A missing file is logged and that effect stays silent.
#[derive(Debug, Clone, Default)]
pub struct SoundBank {
    sounds: Vec<(Sfx, Sound)>,
}

impl SoundBank {
    /// Load `<dir>/<stem>.wav` for every [`Sfx`].
    pub fn load(audio: &mut Audio, dir: &Path) -> Self {
        let mut sounds = Vec::new();
        for sfx in Sfx::ALL {
            match audio.load(dir.join(format!("{}.wav", sfx.stem()))) {
                Ok(s) => sounds.push((sfx, s)),
                Err(e) => log::warn!("{e}"),
            }
        }
        log::info!(
            "Audio: {}/{} sounds loaded from {}",
            sounds.len(),
            Sfx::ALL.len(),
            dir.display()
        );
        Self { sounds }
    }

    #[must_use]
    pub fn get(&self, sfx: Sfx) -> Option<Sound> {
        self.sounds.iter().find(|(s, _)| *s == sfx).map(|&(_, h)| h)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.sounds.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sounds.is_empty()
    }

    pub fn play_2d(&self, audio: &mut Audio, sfx: Sfx, volume: f32) {
        if let Some(s) = self.get(sfx) {
            audio.play_2d(s, volume);
        }
    }

    pub fn play_3d(&self, audio: &mut Audio, sfx: Sfx, position: Vec3, volume: f32) {
        if let Some(s) = self.get(sfx) {
            audio.play_3d(s, position, volume);
        }
    }
}

/// The `assets/sounds` folder to load: the first asset root that has one (the game
/// project's own sounds, else the engine's; see `lg_core::paths`). A game that ships an
/// `assets/sounds/` folder replaces the whole set (every file the bank expects should be
/// there; missing ones are skipped with a warning).
#[must_use]
pub fn default_sounds_dir() -> PathBuf {
    lg_core::paths::asset_roots()
        .into_iter()
        .map(|root| root.join("assets/sounds"))
        .find(|dir| dir.is_dir())
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/sounds"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_backend_accepts_everything() {
        let mut a = Audio::silent();
        assert!(a.is_silent());
        a.load(default_sounds_dir().join("footstep.wav")).unwrap();
        let bank = SoundBank::load(&mut a, &default_sounds_dir());
        assert_eq!(bank.len(), Sfx::ALL.len(), "files decode without a device");
        let shot = bank.get(Sfx::RifleShot).unwrap();
        assert!(a.duration(shot) > Duration::from_millis(100));
        a.play_2d(shot, 1.0);
        a.play_3d(shot, Vec3::new(5.0, 0.0, 0.0), 1.0);
        a.set_listener(&Transform::from_translation(Vec3::ONE));
        a.set_volumes(Volumes {
            master: 2.0,
            sfx: f32::NAN,
        });
        assert_eq!(a.volumes().master, 1.0);
        assert_eq!(a.volumes().sfx, Volumes::default().sfx);
        assert_eq!(a.tracked_sounds(), 0, "nothing plays silently");
        // An unknown handle or a missing file is not a panic.
        a.play_2d(Sound(999), 1.0);
        assert!(a.load("does/not/exist.wav").is_err());
    }

    #[test]
    fn new_never_fails() {
        // On CI there is no device (silent); on a dev machine a real one. Either way we
        // get a working `Audio`. Muting via the environment is covered by `is_silent`
        // in the client's run, not here (tests share one process environment).
        let mut a = Audio::new();
        assert!(!a.description().is_empty());
        let bank = SoundBank::load(&mut a, &default_sounds_dir());
        bank.play_3d(&mut a, Sfx::Footstep, Vec3::new(1000.0, 0.0, 0.0), 1.0);
        assert_eq!(a.tracked_sounds(), 0, "out of earshot: not played");
    }
}
