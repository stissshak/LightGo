//! Editor preferences that outlive a session: the gizmo snap steps (View > Snapping).
//!
//! Stored as a small JSON file in the user's config folder, not in the project: snap
//! steps are a personal habit, like a key binding, not part of a level.
//!
//! | OS      | file                                                          |
//! |---------|---------------------------------------------------------------|
//! | Windows | `%APPDATA%\LightGo\editor_settings.json`                      |
//! | Linux   | `$XDG_CONFIG_HOME/lightgo/editor_settings.json` (default `~/.config/...`) |
//! | macOS   | `~/Library/Application Support/LightGo/editor_settings.json`  |
//!
//! `LIGHTGO_EDITOR_SETTINGS=/some/file.json` overrides the location (tests, automation).
//!
//! Why environment variables and not a crate like `dirs`: those three rules are all it
//! would do for us, and every dependency is code to audit and compile. Reading is
//! forgiving: a missing file, bad JSON or a missing field just means "default" (a settings
//! file must never stop the editor from starting).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// The settings file's name inside the config folder.
pub const FILE_NAME: &str = "editor_settings.json";
/// Environment variable overriding the settings file path.
pub const PATH_ENV: &str = "LIGHTGO_EDITOR_SETTINGS";

/// Gizmo snap steps, used while Ctrl is held during a drag.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SnapSettings {
    /// Translate: grid step in meters (world space: the coordinate is rounded; local space:
    /// the distance moved).
    pub translate: f32,
    /// Rotate: angle step in degrees.
    pub rotate_deg: f32,
    /// Scale: step of the scale factor (axis handles: the scale value itself; the uniform
    /// handle: the multiplier).
    pub scale: f32,
}

impl Default for SnapSettings {
    fn default() -> Self {
        Self {
            translate: 0.5,
            rotate_deg: 15.0,
            scale: 0.1,
        }
    }
}

/// Everything the settings file holds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EditorSettings {
    pub snap: SnapSettings,
}

impl EditorSettings {
    /// Smallest allowed step for each value: a step of 0 would divide by zero when
    /// rounding.
    const MIN_STEP: f32 = 0.001;

    /// From the JSON text of a settings file; anything missing or invalid is the default.
    #[must_use]
    pub fn from_json(text: &str) -> Self {
        let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        let d = SnapSettings::default();
        let get = |key: &str, default: f32| {
            v["snap"][key]
                .as_f64()
                .map(|x| x as f32)
                .filter(|x| x.is_finite() && *x >= Self::MIN_STEP)
                .unwrap_or(default)
        };
        Self {
            snap: SnapSettings {
                translate: get("translate", d.translate),
                rotate_deg: get("rotate_deg", d.rotate_deg),
                scale: get("scale", d.scale),
            },
        }
    }

    /// The settings file's JSON text.
    #[must_use]
    pub fn to_json(self) -> String {
        let v = json!({"snap": {
            "translate": self.snap.translate,
            "rotate_deg": self.snap.rotate_deg,
            "scale": self.snap.scale,
        }});
        serde_json::to_string_pretty(&v).unwrap_or_default()
    }

    /// Load from [`settings_path`] (defaults if there is none or it is unreadable).
    #[must_use]
    pub fn load() -> Self {
        match settings_path() {
            Some(path) => Self::load_from(&path),
            None => Self::default(),
        }
    }

    #[must_use]
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                log::info!("Editor settings from {}", path.display());
                Self::from_json(&text)
            }
            Err(_) => Self::default(),
        }
    }

    /// Write to [`settings_path`], creating the folder. Failures are logged, not fatal.
    pub fn save(self) {
        let Some(path) = settings_path() else {
            log::warn!("editor settings not saved: no config folder (set {PATH_ENV})");
            return;
        };
        if let Err(e) = self.save_to(&path) {
            log::warn!("editor settings not saved to {}: {e}", path.display());
        }
    }

    /// # Errors
    /// If the folder cannot be created or the file written.
    pub fn save_to(self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, self.to_json())
    }
}

/// Where the settings file lives (see the module docs), `None` if no config folder can be
/// found (no `HOME`/`APPDATA`).
#[must_use]
pub fn settings_path() -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(p) = var(PATH_ENV) {
        return Some(p);
    }
    let dir = if cfg!(windows) {
        var("APPDATA").map(|d| d.join("LightGo"))
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|h| h.join("Library/Application Support/LightGo"))
    } else {
        var("XDG_CONFIG_HOME")
            .or_else(|| var("HOME").map(|h| h.join(".config")))
            .map(|d| d.join("lightgo"))
    };
    dir.map(|d| d.join(FILE_NAME))
}

/// View > Snapping: one row per step. Returns `true` when a value was committed (the
/// caller saves): typing Enter, or the end of a drag on the number, not every frame of it.
pub fn snap_menu(ui: &mut egui::Ui, settings: &mut EditorSettings) -> bool {
    let mut commit = false;
    let mut row = |ui: &mut egui::Ui, label: &str, value: &mut f32, range, speed, suffix| {
        ui.horizontal(|ui| {
            ui.label(label);
            let r = ui.add(
                egui::DragValue::new(value)
                    .range(range)
                    .speed(speed)
                    .suffix(suffix),
            );
            if r.drag_stopped() || (r.changed() && !r.dragged()) {
                commit = true;
            }
        });
    };
    let s = &mut settings.snap;
    row(ui, "Move step", &mut s.translate, 0.01..=100.0, 0.01, " m");
    row(ui, "Rotate step", &mut s.rotate_deg, 0.1..=180.0, 0.5, "°");
    row(ui, "Scale step", &mut s.scale, 0.01..=10.0, 0.01, "");
    ui.label(egui::RichText::new("Hold Ctrl while dragging a gizmo to snap.").weak());
    if ui.button("Reset to defaults").clicked() {
        settings.snap = SnapSettings::default();
        commit = true;
    }
    commit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trip_and_forgiving_reads() {
        let s = EditorSettings {
            snap: SnapSettings {
                translate: 0.25,
                rotate_deg: 5.0,
                scale: 0.5,
            },
        };
        assert_eq!(EditorSettings::from_json(&s.to_json()), s);
        // Missing, invalid and nonsensical values fall back to the defaults.
        let d = SnapSettings::default();
        assert_eq!(EditorSettings::from_json("not json").snap, d);
        let partial = EditorSettings::from_json(r#"{"snap": {"rotate_deg": 45, "scale": 0}}"#);
        assert_eq!(partial.snap.rotate_deg, 45.0);
        assert_eq!(partial.snap.translate, d.translate);
        assert_eq!(partial.snap.scale, d.scale, "a zero step is refused");
    }

    #[test]
    fn save_and_load_a_file() {
        let dir = std::env::temp_dir().join(format!("lg_editor_settings_{}", std::process::id()));
        let path = dir.join("sub").join(FILE_NAME);
        let mut s = EditorSettings::default();
        s.snap.translate = 2.0;
        s.save_to(&path).unwrap();
        assert_eq!(EditorSettings::load_from(&path), s);
        assert_eq!(
            EditorSettings::load_from(&dir.join("missing.json")),
            EditorSettings::default()
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
