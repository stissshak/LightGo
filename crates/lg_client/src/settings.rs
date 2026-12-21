//! Player settings that outlive a session: the graphics options a player chooses
//! (anti-aliasing, render scale, sharpening; see `docs/learn/15-anti-aliasing-and-upscaling.md`)
//! the sound volumes ([`audio_volumes`], `docs/learn/17-audio.md`) and the mouse/view
//! options ([`Input`]) and the perf overlay mode ([`perf_overlay`], F3). The pause menu
//! (`menu.rs`) edits all of them.
//!
//! Stored like the editor's settings (`crates/lg_editor/src/settings.rs`): a small JSON file
//! in the user's config folder, `client_settings.json` (`lg_core::config` has the
//! per-OS folders), or wherever `LIGHTGO_CLIENT_SETTINGS` points.
//!
//! ```json
//! {
//!   "graphics": { "aa": "taa", "render_scale": 0.67, "sharpen": 0.5 },
//!   "audio": { "master": 0.8, "sfx": 1.0 },
//!   "input": { "sensitivity": 0.044, "fov": 70 },
//!   "hud": { "perf_overlay": "fps" }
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
//!
//! A packaged game (`lightgo package`, `docs/learn/26-packaging.md`) ships a
//! `settings.json` of the same shape next to the executable: the game maker's defaults.
//! Each section the player's file has wins; the others come from the package
//! ([`settings_text`], [`merge_settings`]). Saving only ever writes the player's file.

use std::path::{Path, PathBuf};

use lg_engine::{AntiAliasing, DebugView, QualityPreset, RenderSettings};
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

    /// Write these options into `settings` (the rest stays). Reflections and global
    /// illumination are not saved: they follow the preset the options match (reflections
    /// on for Balanced; GI on everywhere, 64 rays per probe for Performance), so a player
    /// who picked Competitive or Performance does not get Balanced's costs back at the
    /// next start.
    pub fn apply(self, settings: &mut RenderSettings) {
        settings.aa = self.aa;
        settings.render_scale = self.render_scale;
        settings.sharpen = self.sharpen;
        if let Some(preset) = settings.preset() {
            settings.reflections = preset.reflections();
            settings.gi = preset.gi();
            settings.gi_rays_per_probe = preset.gi_rays_per_probe();
        }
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

    /// Load from [`settings_text`] (defaults if there is none or it is unreadable).
    #[must_use]
    pub fn load() -> Self {
        settings_text().map_or_else(Self::default, |t| Self::from_json(&t))
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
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
        let ours: Value = serde_json::from_str(&self.to_json()).unwrap_or(Value::Null);
        save_section(path, "graphics", ours["graphics"].clone())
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

/// The packaged game's default settings file (`<package>/settings.json`), if this is a
/// packaged game and it has one.
pub const PACKAGE_DEFAULTS_FILE: &str = "settings.json";

/// The settings to read: the player's file merged over the package defaults (see the
/// module docs). `None` if neither exists.
#[must_use]
pub fn settings_text() -> Option<String> {
    let user = settings_path().and_then(|p| std::fs::read_to_string(p).ok());
    let defaults = lg_core::package::root()
        .and_then(|r| std::fs::read_to_string(r.join(PACKAGE_DEFAULTS_FILE)).ok());
    merge_settings(defaults.as_deref(), user.as_deref())
}

/// `user`'s top-level sections over `defaults`' (both settings-file JSON texts; a broken
/// one counts as missing).
#[must_use]
pub fn merge_settings(defaults: Option<&str>, user: Option<&str>) -> Option<String> {
    let parse = |t: Option<&str>| {
        t.and_then(|t| serde_json::from_str::<Value>(t).ok())
            .filter(Value::is_object)
    };
    match (parse(defaults), parse(user)) {
        (None, None) => user.or(defaults).map(str::to_owned),
        (Some(d), None) => Some(d.to_string()),
        (None, Some(u)) => Some(u.to_string()),
        (Some(mut d), Some(u)) => {
            if let (Some(d), Some(u)) = (d.as_object_mut(), u.as_object()) {
                for (k, v) in u {
                    d.insert(k.clone(), v.clone());
                }
            }
            Some(d.to_string())
        }
    }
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

/// The saved sound volumes (defaults without a settings file); the pause menu changes
/// them ([`save_audio_volumes`]).
#[must_use]
pub fn audio_volumes() -> lg_audio::Volumes {
    settings_text().map_or_else(lg_audio::Volumes::default, |t| audio_volumes_from_json(&t))
}

/// Replace one top-level `section` of the settings file at `path` with `value`, keeping
/// every other section (graphics, audio and input are saved at different moments; a
/// section a newer version added must survive an older client, too). Creates the folder.
///
/// # Errors
/// If the folder cannot be created or the file written.
pub fn save_section(path: &Path, section: &str, value: Value) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A missing or broken file starts empty: better to lose junk than never save.
    let mut file: Value = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    file[section] = value;
    std::fs::write(
        path,
        serde_json::to_string_pretty(&file).unwrap_or_default(),
    )
}

/// [`save_section`] into [`settings_path`], logging instead of failing (a settings file
/// must never stop the game).
fn save_section_logged(section: &str, value: Value) {
    let Some(path) = settings_path() else {
        log::warn!("{section} settings not saved: no config folder (set {PATH_ENV})");
        return;
    };
    match save_section(&path, section, value) {
        Ok(()) => log::info!("{section} settings saved to {}", path.display()),
        Err(e) => log::warn!("{section} settings not saved to {}: {e}", path.display()),
    }
}

/// Save the sound volumes into the `audio` section (pause menu).
pub fn save_audio_volumes(v: lg_audio::Volumes) {
    save_section_logged("audio", audio_json(v));
}

/// The `audio` section's JSON value.
#[must_use]
pub fn audio_json(v: lg_audio::Volumes) -> Value {
    json!({"master": v.master, "sfx": v.sfx})
}

/// Mouse and view options: the `input` section, e.g.
/// `{"input": {"sensitivity": 0.044, "fov": 70}}`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Input {
    /// Mouse sensitivity in degrees of turn per mouse count (CS:GO's `sensitivity` ×
    /// `m_yaw`). Degrees, not radians: that's the unit players compare between games.
    pub sensitivity_deg: f32,
    /// Vertical field of view in degrees.
    pub fov_deg: f32,
}

impl Input {
    pub const SENSITIVITY_MIN: f32 = 0.005;
    pub const SENSITIVITY_MAX: f32 = 0.2;
    pub const FOV_MIN: f32 = 50.0;
    pub const FOV_MAX: f32 = 100.0;

    /// Both values forced into their ranges (NaN -> default).
    #[must_use]
    pub fn clamped(self) -> Self {
        let d = Self::default();
        let c = |v: f32, lo: f32, hi: f32, d: f32| if v.is_finite() { v.clamp(lo, hi) } else { d };
        Self {
            sensitivity_deg: c(
                self.sensitivity_deg,
                Self::SENSITIVITY_MIN,
                Self::SENSITIVITY_MAX,
                d.sensitivity_deg,
            ),
            fov_deg: c(self.fov_deg, Self::FOV_MIN, Self::FOV_MAX, d.fov_deg),
        }
    }

    /// From a settings file's text (forgiving, like [`Graphics::from_json`]).
    #[must_use]
    pub fn from_json(text: &str) -> Self {
        let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        let d = Self::default();
        let get = |key: &str, default: f32| v["input"][key].as_f64().map_or(default, |x| x as f32);
        Self {
            sensitivity_deg: get("sensitivity", d.sensitivity_deg),
            fov_deg: get("fov", d.fov_deg),
        }
        .clamped()
    }

    /// The `input` section's JSON value.
    #[must_use]
    pub fn to_section(self) -> Value {
        json!({"sensitivity": self.sensitivity_deg, "fov": self.fov_deg})
    }

    /// The saved input options (defaults without a settings file).
    #[must_use]
    pub fn load() -> Self {
        settings_text().map_or_else(Self::default, |t| Self::from_json(&t))
    }

    /// # Errors
    /// If the file cannot be written.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn save_to(self, path: &Path) -> std::io::Result<()> {
        save_section(path, "input", self.to_section())
    }

    /// Save into the settings file (logged, not fatal).
    pub fn save(self) {
        save_section_logged("input", self.to_section());
    }
}

impl Default for Input {
    fn default() -> Self {
        Self {
            sensitivity_deg: lg_engine::InputMapper::DEFAULT_SENSITIVITY.to_degrees(),
            fov_deg: lg_engine::Camera::default().fov_y.to_degrees(),
        }
    }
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

/// The entry of `all` before `current` (wrapping; the last if `current` is not in it).
#[must_use]
pub fn prev_of<T: Copy + PartialEq>(all: &[T], current: T) -> T {
    let i = all.iter().position(|&v| v == current);
    all[i.map_or(all.len() - 1, |i| (i + all.len() - 1) % all.len())]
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

/// F7: real-time <-> reference path tracer (docs/learn/27), same camera. Not saved: a
/// comparison tool, not a graphics option.
pub fn toggle_render_mode(settings: &mut RenderSettings) {
    settings.render_mode = settings.render_mode.toggled();
}

/// F8: the "diffuse indirect only" view on and off (the `GiIrradiance` debug view: the
/// DDGI probes' light in real-time mode, the path traced diffuse indirect light in
/// reference mode), to compare global illumination alone. Not saved.
pub fn toggle_gi_view(settings: &mut RenderSettings) {
    settings.debug_view = if settings.debug_view == DebugView::GiIrradiance {
        DebugView::Final
    } else {
        DebugView::GiIrradiance
    };
}

/// The perf overlay mode in the settings file's `hud` section,
/// `{"hud": {"perf_overlay": "fps"}}` (`off`, `fps`, `detailed`). Missing or invalid: the
/// default (FPS line), like the old always-on "Show FPS".
#[must_use]
pub fn perf_overlay_from_json(text: &str) -> lg_profile::OverlayMode {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    v["hud"]["perf_overlay"]
        .as_str()
        .and_then(lg_profile::OverlayMode::from_name)
        .unwrap_or_default()
}

/// The saved perf overlay mode (default without a settings file).
#[must_use]
pub fn perf_overlay() -> lg_profile::OverlayMode {
    settings_text().map_or_else(lg_profile::OverlayMode::default, |t| {
        perf_overlay_from_json(&t)
    })
}

/// The `hud` section's JSON value.
#[must_use]
pub fn hud_section(mode: lg_profile::OverlayMode) -> Value {
    json!({"perf_overlay": mode.name()})
}

/// Save the perf overlay mode into the `hud` section (F3, pause menu). Logged, not fatal.
pub fn save_perf_overlay(mode: lg_profile::OverlayMode) {
    save_section_logged("hud", hud_section(mode));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `lightgo package` writes `lg_package::DEFAULT_SETTINGS` as a game's default
    /// `settings.json`: it must equal the client's own defaults, except the perf overlay,
    /// which a shipped game hides by default.
    #[test]
    fn packaged_default_settings_are_the_client_defaults() {
        let text = lg_package::DEFAULT_SETTINGS;
        assert_eq!(Graphics::from_json(text), Graphics::default());
        assert_eq!(audio_volumes_from_json(text), lg_audio::Volumes::default());
        let input = Input::from_json(text);
        let d = Input::default();
        assert!((input.sensitivity_deg - d.sensitivity_deg).abs() < 1e-6);
        assert!((input.fov_deg - d.fov_deg).abs() < 1e-4);
        assert_eq!(perf_overlay_from_json(text), lg_profile::OverlayMode::Off);
    }

    #[test]
    fn player_sections_win_over_package_defaults() {
        let defaults = r#"{"graphics": {"aa": "smaa"}, "hud": {"perf_overlay": "off"}}"#;
        let user = r#"{"hud": {"perf_overlay": "detailed"}}"#;
        let merged = merge_settings(Some(defaults), Some(user)).unwrap();
        assert_eq!(Graphics::from_json(&merged).aa, AntiAliasing::Smaa);
        assert_eq!(
            perf_overlay_from_json(&merged),
            lg_profile::OverlayMode::Detailed
        );
        assert_eq!(merge_settings(None, None), None);
        // A broken player file does not hide the defaults.
        let merged = merge_settings(Some(defaults), Some("{oops")).unwrap();
        assert_eq!(Graphics::from_json(&merged).aa, AntiAliasing::Smaa);
    }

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
    fn input_section_round_trips_without_clobbering_others() {
        let dir = std::env::temp_dir().join(format!("lg_client_input_{}", std::process::id()));
        let path = dir.join(FILE_NAME);
        let _ = std::fs::remove_dir_all(&dir);
        let g = Graphics {
            aa: AntiAliasing::Smaa,
            render_scale: 0.83,
            sharpen: 0.25,
        };
        g.save_to(&path).unwrap();
        let v = lg_audio::Volumes {
            master: 0.5,
            sfx: 0.25,
        };
        save_section(&path, "audio", audio_json(v)).unwrap();
        let i = Input {
            sensitivity_deg: 0.06,
            fov_deg: 85.0,
        };
        i.save_to(&path).unwrap();
        // Saving graphics again must keep the input + audio sections.
        g.save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(Input::from_json(&text), i, "{text}");
        assert_eq!(audio_volumes_from_json(&text), v);
        assert_eq!(Graphics::from_json(&text), g);
        // Forgiving reads: defaults, clamping.
        assert_eq!(Input::from_json("{}"), Input::default());
        let odd = Input::from_json(r#"{"input": {"sensitivity": 9, "fov": "wide"}}"#);
        assert_eq!(odd.sensitivity_deg, Input::SENSITIVITY_MAX);
        assert_eq!(odd.fov_deg, Input::default().fov_deg);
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

    #[test]
    fn perf_overlay_mode_persists_in_the_hud_section() {
        use lg_profile::OverlayMode;
        // Default: the FPS line, like the old always-on "Show FPS".
        assert_eq!(perf_overlay_from_json("{}"), OverlayMode::Fps);
        assert_eq!(perf_overlay_from_json("nope"), OverlayMode::Fps);
        assert_eq!(
            perf_overlay_from_json(r#"{"hud": {"perf_overlay": "bogus"}}"#),
            OverlayMode::Fps
        );
        let dir = std::env::temp_dir().join(format!("lg_client_hud_{}", std::process::id()));
        let path = dir.join(FILE_NAME);
        let _ = std::fs::remove_dir_all(&dir);
        Graphics::default().save_to(&path).unwrap();
        for mode in OverlayMode::ALL {
            save_section(&path, "hud", hud_section(mode)).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(perf_overlay_from_json(&text), mode, "{text}");
            // The other sections survive.
            assert_eq!(Graphics::from_json(&text), Graphics::default(), "{text}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
