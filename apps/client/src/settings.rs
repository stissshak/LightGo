//! Player settings that outlive a session: the graphics options a player chooses
//! (anti-aliasing, render scale, sharpening; see `docs/learn/15-anti-aliasing-and-upscaling.md`)
//! and the sound volumes ([`audio_volumes`], `docs/learn/17-audio.md`).
//!
//! Stored like the editor's settings (`apps/editor/src/settings.rs`): a small JSON file
//! in the user's config folder, `client_settings.json` (`lg_core::config` has the
//! per-OS folders), or wherever `LIGHTGO_CLIENT_SETTINGS` points.
//!
//! ```json
//! {
//!   "graphics": { "aa": "taa", "render_scale": 0.67, "sharpen": 0.5 },
//!   "audio": { "master": 0.8, "sfx": 1.0 }
//! }
//! ```
//!
//! Each section is written without touching the others (saving the graphics keeps the
//! `audio` section the player typed in, and any section a newer version added).
//!
//! How values flow: file -> `RenderSettings` resource at startup -> environment variables
//! (`LIGHTGO_QUALITY`, `LIGHTGO_AA`, `LIGHTGO_RENDER_SCALE`, `LIGHTGO_SHARPEN`) override for
//! this run only -> the player changes them in game (F4/F5/F6) or a tool does
//! (`set_resource "RenderSettings"`) -> the client notices the change and saves. A value
//! set only by an environment variable is never written back, so a benchmark script does
//! not change the player's choice.
//!
//! Reading is forgiving: a missing file, bad JSON or a bad field means that field's
//! default (a settings file must never stop the game from starting).

use std::path::{Path, PathBuf};

use lg_engine::{AntiAliasing, QualityPreset, RenderSettings};
use serde_json::{Value, json};

/// The settings file's name inside the config folder.
pub const FILE_NAME: &str = "client_settings.json";
/// Environment variable overriding the settings file path.
pub const PATH_ENV: &str = "LIGHTGO_CLIENT_SETTINGS";

/// The player-facing graphics options (a subset of `RenderSettings`: the denoiser knobs
/// and debug views are developer settings and are not saved).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Graphics {
    pub aa: AntiAliasing,
    pub render_scale: f32,
    pub sharpen: f32,
}

impl Default for Graphics {
    fn default() -> Self {
        Self::of(&RenderSettings::from_preset(QualityPreset::DEFAULT))
    }
}

impl Graphics {
    /// The graphics options in `settings`.
    #[must_use]
    pub fn of(settings: &RenderSettings) -> Self {
        Self {
            aa: settings.aa,
            render_scale: settings.render_scale,
            sharpen: settings.sharpen,
        }
    }

    /// Write these options into `settings` (the rest stays).
    pub fn apply(self, settings: &mut RenderSettings) {
        settings.aa = self.aa;
        settings.render_scale = self.render_scale;
        settings.sharpen = self.sharpen;
    }

    /// From the JSON text of a settings file; anything missing or invalid is the default,
    /// numbers out of range are clamped into it.
    #[must_use]
    pub fn from_json(text: &str) -> Self {
        let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        let g = &v["graphics"];
        let d = Self::default();
        let number = |key: &str, lo: f32, hi: f32, default: f32| {
            g[key]
                .as_f64()
                .map(|x| x as f32)
                .filter(|x| x.is_finite())
                .map_or(default, |x| x.clamp(lo, hi))
        };
        Self {
            aa: g["aa"]
                .as_str()
                .and_then(AntiAliasing::from_name)
                .unwrap_or(d.aa),
            render_scale: number("render_scale", 0.5, 1.0, d.render_scale),
            sharpen: number("sharpen", 0.0, 1.0, d.sharpen),
        }
    }

    /// The settings file's JSON text.
    #[must_use]
    pub fn to_json(self) -> String {
        let v = json!({"graphics": {
            "aa": self.aa.name(),
            "render_scale": self.render_scale,
            "sharpen": self.sharpen,
        }});
        serde_json::to_string_pretty(&v).unwrap_or_default()
    }

    /// Load from [`settings_path`] (defaults if there is none or it is unreadable).
    #[must_use]
    pub fn load() -> Self {
        settings_path().map_or_else(Self::default, |p| Self::load_from(&p))
    }

    #[must_use]
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                log::info!("Player settings from {}", path.display());
                Self::from_json(&text)
            }
            Err(_) => Self::default(),
        }
    }

    /// Write to [`settings_path`], creating the folder. Failures are logged, not fatal.
    pub fn save(self) {
        let Some(path) = settings_path() else {
            log::warn!("player settings not saved: no config folder (set {PATH_ENV})");
            return;
        };
        match self.save_to(&path) {
            Ok(()) => log::info!("Player settings saved to {}", path.display()),
            Err(e) => log::warn!("player settings not saved to {}: {e}", path.display()),
        }
    }

    /// # Errors
    /// If the folder cannot be created or the file written.
    pub fn save_to(self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Replace only our section of what is there (see the module docs).
        let mut file: Value = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let ours: Value = serde_json::from_str(&self.to_json()).unwrap_or(Value::Null);
        file["graphics"] = ours["graphics"].clone();
        std::fs::write(
            path,
            serde_json::to_string_pretty(&file).unwrap_or_default(),
        )
    }

    /// One line for logs and the HUD, e.g. `TAA 67% + CAS 0.5 (Performance)`.
    #[must_use]
    pub fn describe(self) -> String {
        let mut s = self.aa.label().to_owned();
        if self.render_scale < 1.0 {
            s.push_str(&format!(" {:.0}%", self.render_scale * 100.0));
        }
        if self.sharpen > 0.0 {
            s.push_str(&format!(" + CAS {:.1}", self.sharpen));
        }
        let mut rs = RenderSettings::default();
        self.apply(&mut rs);
        if let Some(p) = rs.preset() {
            s.push_str(&format!(" ({})", p.label()));
        }
        s
    }
}

/// Where the settings file lives (see the module docs), `None` without a config folder.
#[must_use]
pub fn settings_path() -> Option<PathBuf> {
    lg_core::config::user_config_file(FILE_NAME, PATH_ENV)
}

/// The sound volumes in the settings file's `audio` section (`master`, `sfx`: 0..1);
/// missing or invalid values are the defaults, out-of-range ones are clamped.
#[must_use]
pub fn audio_volumes_from_json(text: &str) -> lg_audio::Volumes {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let d = lg_audio::Volumes::default();
    let get = |key: &str, default: f32| v["audio"][key].as_f64().map_or(default, |x| x as f32);
    lg_audio::Volumes {
        master: get("master", d.master),
        sfx: get("sfx", d.sfx),
    }
    .clamped()
}

/// The saved sound volumes (defaults without a settings file). Read-only for now: the
/// player edits the file (there is no in-game volume menu yet).
#[must_use]
pub fn audio_volumes() -> lg_audio::Volumes {
    settings_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map_or_else(lg_audio::Volumes::default, |t| audio_volumes_from_json(&t))
}

/// Render scales F6 cycles through (native, then about 70%, 45% and 25% of the pixels).
pub const SCALE_STEPS: [f32; 4] = [1.0, 0.83, 0.67, 0.5];

/// The next entry of `all` after `current` (wrapping; the first if `current` is not in
/// it).
#[must_use]
pub fn next_of<T: Copy + PartialEq>(all: &[T], current: T) -> T {
    let i = all.iter().position(|&v| v == current);
    all[i.map_or(0, |i| (i + 1) % all.len())]
}

/// F4: the next preset (Competitive -> Balanced -> Performance -> ...).
pub fn cycle_preset(settings: &mut RenderSettings) {
    let next = match settings.preset() {
        Some(p) => next_of(&QualityPreset::ALL, p),
        None => QualityPreset::DEFAULT,
    };
    settings.apply_preset(next);
}

/// F5: the next anti-aliasing mode.
pub fn cycle_aa(settings: &mut RenderSettings) {
    settings.aa = next_of(&AntiAliasing::ALL, settings.aa);
}

/// F6: the next render scale step (a custom scale goes to native first).
pub fn cycle_scale(settings: &mut RenderSettings) {
    settings.render_scale = next_of(&SCALE_STEPS, settings.render_scale);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trip_and_forgiving_reads() {
        let g = Graphics {
            aa: AntiAliasing::Smaa,
            render_scale: 0.67,
            sharpen: 0.25,
        };
        assert_eq!(Graphics::from_json(&g.to_json()), g);
        assert!(g.to_json().contains(r#""aa": "smaa""#));
        let d = Graphics::default();
        assert_eq!(Graphics::from_json("not json"), d);
        assert_eq!(Graphics::from_json("{}"), d);
        // Unknown mode: default; numbers out of range: clamped; wrong types: default.
        let odd = Graphics::from_json(
            r#"{"graphics": {"aa": "msaa8x", "render_scale": 0.1, "sharpen": "lots"}}"#,
        );
        assert_eq!(odd.aa, d.aa);
        assert_eq!(odd.render_scale, 0.5);
        assert_eq!(odd.sharpen, d.sharpen);
        // A partial file keeps what it has.
        let partial = Graphics::from_json(r#"{"graphics": {"aa": "off"}}"#);
        assert_eq!(partial.aa, AntiAliasing::Off);
        assert_eq!(partial.render_scale, d.render_scale);
    }

    #[test]
    fn save_and_load_a_file() {
        let dir = std::env::temp_dir().join(format!("lg_client_settings_{}", std::process::id()));
        let path = dir.join("sub").join(FILE_NAME);
        let g = Graphics {
            aa: AntiAliasing::Fxaa,
            render_scale: 0.83,
            sharpen: 0.0,
        };
        g.save_to(&path).unwrap();
        assert_eq!(Graphics::load_from(&path), g);
        assert_eq!(
            Graphics::load_from(&dir.join("missing.json")),
            Graphics::default()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn audio_section_reads_and_survives_graphics_saves() {
        let v = audio_volumes_from_json(r#"{"audio": {"master": 0.3, "sfx": 7}}"#);
        assert_eq!(v.master, 0.3);
        assert_eq!(v.sfx, 1.0, "clamped");
        assert_eq!(
            audio_volumes_from_json("nope"),
            lg_audio::Volumes::default()
        );

        let dir = std::env::temp_dir().join(format!("lg_client_audio_{}", std::process::id()));
        let path = dir.join(FILE_NAME);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, r#"{"audio": {"master": 0.25, "sfx": 0.5}}"#).unwrap();
        Graphics::default().save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(audio_volumes_from_json(&text).master, 0.25, "{text}");
        assert_eq!(Graphics::from_json(&text), Graphics::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn applies_to_render_settings_and_cycles() {
        let mut rs = RenderSettings {
            denoiser: false,
            ..RenderSettings::default()
        };
        let g = Graphics {
            aa: AntiAliasing::Off,
            render_scale: 0.5,
            sharpen: 1.0,
        };
        g.apply(&mut rs);
        assert_eq!(Graphics::of(&rs), g);
        assert!(!rs.denoiser, "only the graphics options change");

        // F4 walks the presets; from a custom mix it starts at the default.
        cycle_preset(&mut rs);
        assert_eq!(rs.preset(), Some(QualityPreset::DEFAULT));
        cycle_preset(&mut rs);
        assert_eq!(rs.preset(), Some(QualityPreset::Performance));
        cycle_preset(&mut rs);
        assert_eq!(rs.preset(), Some(QualityPreset::Competitive));
        // F5 / F6 wrap around.
        rs.aa = AntiAliasing::Taa;
        cycle_aa(&mut rs);
        assert_eq!(rs.aa, AntiAliasing::Off);
        rs.render_scale = 0.5;
        cycle_scale(&mut rs);
        assert_eq!(rs.render_scale, 1.0);
        rs.render_scale = 0.7;
        cycle_scale(&mut rs);
        assert_eq!(rs.render_scale, 1.0, "custom scale -> first step");
        assert_eq!(
            Graphics::of(&RenderSettings::from_preset(QualityPreset::Performance)).describe(),
            "TAA 67% + CAS 0.5 (Performance)"
        );
    }
}
