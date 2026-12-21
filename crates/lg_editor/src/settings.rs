//! Editor preferences that outlive a session: the gizmo snap steps (View > Snapping), the
//! group pivot, the window layout (panel sizes, which panels and bottom tab are open) and
//! the recent files (File > Open recent).
//!
//! Stored as a small JSON file in the user's config folder, not in the project: snap
//! steps and panel sizes are a personal habit, like a key binding, not part of a level.
//!
//! | OS      | file                                                          |
//! |---------|---------------------------------------------------------------|
//! | Windows | `%APPDATA%\LightGo\editor_settings.json`                      |
//! | Linux   | `$XDG_CONFIG_HOME/lightgo/editor_settings.json` (default `~/.config/...`) |
//! | macOS   | `~/Library/Application Support/LightGo/editor_settings.json`  |
//!
//! `LIGHTGO_EDITOR_SETTINGS=/some/file.json` overrides the location (tests, automation).
//!
//! (`lg_core::config` finds the folder.) Reading is forgiving: a missing file, bad JSON or a missing field just means "default" (a settings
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

/// Where a multi-selection rotates / scales around (toolbar "Pivot").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PivotChoice {
    /// The center of the selection's bounding box (of the entity origins).
    #[default]
    Center,
    /// The active entity (the one clicked last).
    Active,
    /// Every entity around its own origin.
    Individual,
}

impl PivotChoice {
    pub const ALL: [Self; 3] = [Self::Center, Self::Active, Self::Individual];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Center => "center",
            Self::Active => "active",
            Self::Individual => "individual",
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Center => "Center",
            Self::Active => "Active",
            Self::Individual => "Individual",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == s)
    }
}

/// The window layout: restored at startup so the editor opens the way it was left.
///
/// Sizes are what the user dragged the panel edges to (egui panels are resizable; we
/// pass the saved size as the panel's *default* size, which egui uses the first frame).
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub hierarchy_width: f32,
    pub inspector_width: f32,
    pub bottom_height: f32,
    pub show_hierarchy: bool,
    pub show_inspector: bool,
    pub show_bottom: bool,
    /// The bottom tab ("console", "assets", "prefabs", or a plugin tab's title).
    pub bottom_tab: String,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            hierarchy_width: 220.0,
            inspector_width: 320.0,
            bottom_height: 190.0,
            show_hierarchy: true,
            show_inspector: true,
            show_bottom: true,
            bottom_tab: "console".to_owned(),
        }
    }
}

/// How many recent files File > Open recent keeps.
pub const MAX_RECENT: usize = 8;

/// Everything the settings file holds.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EditorSettings {
    pub snap: SnapSettings,
    pub pivot: PivotChoice,
    pub layout: Layout,
    /// Recently opened / saved scenes, most recent first (project-relative paths).
    pub recent: Vec<String>,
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
        let dl = Layout::default();
        let l = &v["layout"];
        // Panel sizes: sane range only (a corrupted 0 or 1e9 would hide the viewport).
        let size = |key: &str, default: f32| {
            l[key]
                .as_f64()
                .map(|x| x as f32)
                .filter(|x| x.is_finite() && (80.0..=2000.0).contains(x))
                .unwrap_or(default)
        };
        let flag = |key: &str, default: bool| l[key].as_bool().unwrap_or(default);
        Self {
            snap: SnapSettings {
                translate: get("translate", d.translate),
                rotate_deg: get("rotate_deg", d.rotate_deg),
                scale: get("scale", d.scale),
            },
            pivot: v["pivot"]
                .as_str()
                .and_then(PivotChoice::parse)
                .unwrap_or_default(),
            layout: Layout {
                hierarchy_width: size("hierarchy_width", dl.hierarchy_width),
                inspector_width: size("inspector_width", dl.inspector_width),
                bottom_height: size("bottom_height", dl.bottom_height),
                show_hierarchy: flag("show_hierarchy", dl.show_hierarchy),
                show_inspector: flag("show_inspector", dl.show_inspector),
                show_bottom: flag("show_bottom", dl.show_bottom),
                bottom_tab: l["bottom_tab"]
                    .as_str()
                    .map_or(dl.bottom_tab, str::to_owned),
            },
            recent: v["recent"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .take(MAX_RECENT)
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// The settings file's JSON text.
    #[must_use]
    pub fn to_json(&self) -> String {
        let l = &self.layout;
        let v = json!({
            "snap": {
                "translate": self.snap.translate,
                "rotate_deg": self.snap.rotate_deg,
                "scale": self.snap.scale,
            },
            "pivot": self.pivot.as_str(),
            "layout": {
                "hierarchy_width": l.hierarchy_width,
                "inspector_width": l.inspector_width,
                "bottom_height": l.bottom_height,
                "show_hierarchy": l.show_hierarchy,
                "show_inspector": l.show_inspector,
                "show_bottom": l.show_bottom,
                "bottom_tab": l.bottom_tab,
            },
            "recent": self.recent,
        });
        serde_json::to_string_pretty(&v).unwrap_or_default()
    }

    /// Put `path` at the top of the recent files (moving it if already there).
    pub fn push_recent(&mut self, path: &str) {
        self.recent.retain(|p| p != path);
        self.recent.insert(0, path.to_owned());
        self.recent.truncate(MAX_RECENT);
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
    pub fn save(&self) {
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
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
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
    lg_core::config::user_config_file(FILE_NAME, PATH_ENV)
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
        let mut s = EditorSettings {
            snap: SnapSettings {
                translate: 0.25,
                rotate_deg: 5.0,
                scale: 0.5,
            },
            pivot: PivotChoice::Individual,
            ..EditorSettings::default()
        };
        s.layout.inspector_width = 400.0;
        s.layout.show_bottom = false;
        s.layout.bottom_tab = "assets".into();
        s.push_recent("scenes/a.scene.json");
        assert_eq!(EditorSettings::from_json(&s.to_json()), s);
        // Missing, invalid and nonsensical values fall back to the defaults.
        let d = SnapSettings::default();
        assert_eq!(EditorSettings::from_json("not json").snap, d);
        let partial = EditorSettings::from_json(r#"{"snap": {"rotate_deg": 45, "scale": 0}}"#);
        assert_eq!(partial.snap.rotate_deg, 45.0);
        assert_eq!(partial.snap.translate, d.translate);
        assert_eq!(partial.snap.scale, d.scale, "a zero step is refused");
        let bad = EditorSettings::from_json(r#"{"layout": {"inspector_width": 3}, "pivot": "x"}"#);
        assert_eq!(bad.layout, Layout::default(), "a tiny panel is refused");
        assert_eq!(bad.pivot, PivotChoice::Center);
    }

    /// Recent files: most recent first, no duplicates, capped.
    #[test]
    fn recent_files_are_a_capped_most_recent_first_list() {
        let mut s = EditorSettings::default();
        for i in 0..12 {
            s.push_recent(&format!("scenes/{i}.scene.json"));
        }
        s.push_recent("scenes/5.scene.json");
        assert_eq!(s.recent.len(), MAX_RECENT);
        assert_eq!(s.recent[0], "scenes/5.scene.json");
        assert_eq!(s.recent[1], "scenes/11.scene.json");
        assert_eq!(
            s.recent
                .iter()
                .filter(|p| p.ends_with("/5.scene.json"))
                .count(),
            1
        );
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
