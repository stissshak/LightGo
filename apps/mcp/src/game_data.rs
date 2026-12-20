//! The game's data files (weapons, game mode) as MCP tools: `get_game_data` /
//! `set_game_data`.
//!
//! They are plain JSON files in the game's folder (`weapons.json`: `WeaponTable`,
//! `mode.json`: `ModeConfig`; docs/learn/24-gameplay-framework.md), read when the server
//! (or the offline game) starts. Editing them here works the same with or without a live
//! app: the tools validate the whole file with the engine's own parser before writing, so
//! a file the tool wrote always loads. A running server keeps its rules until restarted
//! (online clients then get the new numbers in the welcome handshake).

use std::path::{Component, Path, PathBuf};

use lg_engine::combat::WeaponTable;
use lg_game::rules::ModeConfig;
use lg_reflect::Reflect;
use serde_json::{Value, json};

/// Which file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Weapons,
    Mode,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "weapons" => Some(Self::Weapons),
            "mode" => Some(Self::Mode),
            _ => None,
        }
    }

    fn file_name(self) -> &'static str {
        match self {
            Self::Weapons => "weapons.json",
            Self::Mode => "mode.json",
        }
    }

    /// Where games keep the file: the project root (the `lightgo new` template), or
    /// `games/<name>/` in the engine repository (the arena).
    fn candidates(self, root: &Path) -> Vec<PathBuf> {
        let mut out = vec![root.join(self.file_name())];
        if let Ok(dir) = std::fs::read_dir(root.join("games")) {
            let mut games: Vec<PathBuf> = dir
                .filter_map(Result::ok)
                .map(|e| e.path().join(self.file_name()))
                .collect();
            games.sort();
            out.extend(games);
        }
        out
    }

    fn schema(self) -> Value {
        match self {
            Self::Weapons => WeaponTable::schema().to_json_schema(),
            Self::Mode => ModeConfig::schema().to_json_schema(),
        }
    }

    /// Parse and validate `text`; returns the normalized JSON (defaults filled in).
    fn check(self, text: &str) -> Result<String, String> {
        match self {
            Self::Weapons => WeaponTable::from_json(text).map(|t| t.to_json()),
            Self::Mode => ModeConfig::from_json(text).map(|m| lg_reflect::to_json(&m)),
        }
    }

    fn notes(self) -> &'static str {
        match self {
            Self::Weapons => {
                "Weapon slot = position in `weapons` (1 = first, at most 7). fire is \
                 {\"Hitscan\": {...}} or {\"Projectile\": {...}}. Times are ticks (64 per \
                 second). sound = a sound stem (rifle_shot, rocket_launch), effect = tracer or \
                 rocket. Restart the server (or the offline game) to use the new numbers; online \
                 clients get them from the server."
            }
            Self::Mode => {
                "teams 0 = free-for-all deathmatch, 2..=4 = team deathmatch. Times are ticks (64 \
                 per second); 0 = no limit / no warmup. Restart the server to use it."
            }
        }
    }
}

/// The file to use: `file` (project-relative `.json`, inside the root) or the first
/// existing default location (for writing: the first existing one, else `<root>/<name>`).
fn resolve(root: &Path, kind: Kind, file: Option<&str>) -> Result<PathBuf, String> {
    if let Some(f) = file {
        let p = Path::new(f.trim());
        if p.is_absolute()
            || p.components().any(|c| matches!(c, Component::ParentDir))
            || p.extension().and_then(|e| e.to_str()) != Some("json")
        {
            return Err(format!(
                "{f:?}: give a project-relative .json path without `..` (e.g. \"{}\")",
                kind.file_name()
            ));
        }
        return Ok(root.join(p));
    }
    let candidates = kind.candidates(root);
    Ok(candidates
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .unwrap_or_else(|| candidates[0].clone()))
}

fn relative(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

/// `get_game_data {kind, file?}`.
pub fn get(root: &Path, args: &Value) -> Result<Value, String> {
    let kind = kind_arg(args)?;
    let path = resolve(root, kind, args["file"].as_str())?;
    let (data, exists) = match std::fs::read_to_string(&path) {
        Ok(text) => {
            let normalized = kind
                .check(&text)
                .map_err(|e| format!("{}: {e}", relative(root, &path)))?;
            (
                serde_json::from_str::<Value>(&normalized).unwrap_or(Value::Null),
                true,
            )
        }
        // No file: the engine's defaults (what a game without the file uses).
        Err(_) => {
            let defaults = match kind {
                Kind::Weapons => WeaponTable::builtin().to_json(),
                Kind::Mode => lg_reflect::to_json(&ModeConfig::default()),
            };
            (
                serde_json::from_str::<Value>(&defaults).unwrap_or(Value::Null),
                false,
            )
        }
    };
    Ok(json!({
        "kind": args["kind"],
        "file": relative(root, &path),
        "exists": exists,
        "data": data,
        "schema": kind.schema(),
        "notes": kind.notes(),
    }))
}

/// `set_game_data {kind, data, file?}`: validate, then write.
pub fn set(root: &Path, args: &Value) -> Result<Value, String> {
    let kind = kind_arg(args)?;
    let data = args
        .get("data")
        .filter(|d| d.is_object())
        .ok_or("set_game_data needs \"data\": the whole file as a JSON object (get_game_data shows the current one)")?;
    let normalized = kind.check(&data.to_string())?;
    let path = resolve(root, kind, args["file"].as_str())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&path, format!("{normalized}\n"))
        .map_err(|e| format!("cannot write {}: {e}", relative(root, &path)))?;
    Ok(json!({
        "file": relative(root, &path),
        "written": true,
        "data": serde_json::from_str::<Value>(&normalized).unwrap_or(Value::Null),
        "notes": kind.notes(),
    }))
}

fn kind_arg(args: &Value) -> Result<Kind, String> {
    args["kind"]
        .as_str()
        .and_then(Kind::parse)
        .ok_or_else(|| "kind must be \"weapons\" or \"mode\"".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_in_the_project() {
        let root = Path::new("/p");
        assert!(resolve(root, Kind::Mode, Some("../x.json")).is_err());
        assert!(resolve(root, Kind::Mode, Some("/etc/x.json")).is_err());
        assert!(resolve(root, Kind::Mode, Some("mode.txt")).is_err());
        assert_eq!(
            resolve(root, Kind::Mode, Some("games/a/mode.json")).unwrap(),
            root.join("games/a/mode.json")
        );
    }
}
