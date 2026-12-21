//! Packaged games: "am I running from a folder made by `lightgo package`?"
//!
//! `lightgo package` (the `lg_package` crate, `docs/learn/26-packaging.md`) writes a
//! self-contained folder for players:
//!
//! ```text
//! MyGame/
//!   my_game(.exe)            the game (client)
//!   lightgo-package.json     <- this file marks the folder as a packaged game
//!   assets/ scenes/ prefabs/ settings.json ...
//! ```
//!
//! At startup the engine looks for [`MANIFEST_FILE`] **next to the executable**
//! (`std::env::current_exe()`), not in the current folder: a player may start the game
//! from a desktop shortcut, a file manager or a terminal anywhere, and the current folder
//! is then whatever that program chose. The executable's own location is the one thing
//! that is always right. If the file is there, the process is a *packaged* game:
//!
//! - its folder is the game root *and* the engine root (`crate::paths`): every file comes
//!   from the package, never from the engine checkout the binary was built from (that
//!   path is baked into the binary by `env!("CARGO_MANIFEST_DIR")`, and on the developer's
//!   own machine it still exists, which would hide a missing file in the package);
//! - ship mode is on (`crate::ship`): a log file in the user's data folder, a crash
//!   report on panic, no remote-control endpoint unless the package allows it.
//!
//! Why a marker file and not a Cargo feature (`--features shipping`)? A feature would
//! compile every engine crate a second time with different settings, for a decision that
//! is about *where the binary sits*, not what it contains. The file also carries data the
//! game wants at run time (name, version, whether remote control is allowed), and a
//! developer can run the very binary that ships (`target/release/my_game`, no marker
//! there) with the normal developer behaviour.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Value, json};

/// The marker + manifest file next to a packaged game's executable.
pub const MANIFEST_FILE: &str = "lightgo-package.json";
/// The `format` field of [`MANIFEST_FILE`].
pub const MANIFEST_FORMAT: &str = "lightgo.package";
/// The current `format_version`.
pub const MANIFEST_VERSION: u32 = 1;

/// What `lightgo package` wrote into [`MANIFEST_FILE`]. Reading is forgiving (missing or
/// bad fields get defaults): a damaged manifest must not stop a player's game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageManifest {
    /// Display name ("My Game").
    pub name: String,
    /// File-system-safe id ("my_game"): the folder name of the player's settings, logs
    /// and crash reports.
    pub id: String,
    /// The game's version (its Cargo package version).
    pub version: String,
    /// The engine version (and git commit, when known) it was built with.
    pub engine_version: String,
    /// `"linux-x86_64"`, `"windows-x86_64"`, ...
    pub target: String,
    /// `"release"` or `"debug"`.
    pub profile: String,
    /// File name of the client executable in the package.
    pub client: Option<String>,
    /// File name of the dedicated server executable, if packaged.
    pub server: Option<String>,
    /// `lightgo package --remote`: the client may open the remote-control endpoint
    /// (`--remote`) that `lightgo-mcp` drives. Off by default: a shipped game should not
    /// accept control connections, even on loopback, unless its maker wants that.
    pub allow_remote: bool,
    /// When it was packaged (seconds since 1970).
    pub built_unix: u64,
}

impl Default for PackageManifest {
    fn default() -> Self {
        Self {
            name: "LightGo Game".into(),
            id: "game".into(),
            version: "0.0.0".into(),
            engine_version: env!("CARGO_PKG_VERSION").into(),
            target: String::new(),
            profile: "release".into(),
            client: None,
            server: None,
            allow_remote: false,
            built_unix: 0,
        }
    }
}

impl PackageManifest {
    /// From the file's JSON text; anything missing or of the wrong type is the default.
    #[must_use]
    pub fn from_json(text: &str) -> Self {
        let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        let d = Self::default();
        let s = |k: &str, default: String| {
            v[k].as_str()
                .filter(|s| !s.is_empty())
                .map_or(default, str::to_owned)
        };
        let id = s("id", d.id);
        Self {
            name: s("name", d.name),
            // The id names folders: keep only safe characters even if the file was edited.
            id: safe_id(&id),
            version: s("version", d.version),
            engine_version: s("engine_version", d.engine_version),
            target: s("target", d.target),
            profile: s("profile", d.profile),
            client: v["client"].as_str().map(str::to_owned),
            server: v["server"].as_str().map(str::to_owned),
            allow_remote: v["allow_remote"].as_bool().unwrap_or(false),
            built_unix: v["built_unix"].as_u64().unwrap_or(0),
        }
    }

    /// The file's JSON text.
    #[must_use]
    pub fn to_json(&self) -> String {
        let v = json!({
            "format": MANIFEST_FORMAT,
            "format_version": MANIFEST_VERSION,
            "name": self.name,
            "id": self.id,
            "version": self.version,
            "engine_version": self.engine_version,
            "target": self.target,
            "profile": self.profile,
            "client": self.client,
            "server": self.server,
            "allow_remote": self.allow_remote,
            "built_unix": self.built_unix,
        });
        serde_json::to_string_pretty(&v).unwrap_or_default() + "\n"
    }
}

/// `id` with every character outside `[a-z0-9_-]` replaced by `_` (lowercased); `game`
/// if nothing is left. Used for folder names.
#[must_use]
pub fn safe_id(id: &str) -> String {
    let out: String = id
        .trim()
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let out = out.trim_matches('_').to_owned();
    if out.is_empty() { "game".into() } else { out }
}

/// A packaged game: its folder and manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// The folder holding the executable and the data (`assets/`, `scenes/`, ...).
    pub root: PathBuf,
    pub manifest: PackageManifest,
}

/// The package whose executable is `exe`, if [`MANIFEST_FILE`] sits next to it. The
/// pure part of [`current`] (tests call it with a temporary folder).
#[must_use]
pub fn detect(exe: &Path) -> Option<Package> {
    let dir = exe.parent()?;
    let file = dir.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&file).ok()?;
    Some(Package {
        root: dir.to_owned(),
        manifest: PackageManifest::from_json(&text),
    })
}

/// The package this process runs from, or `None` (a developer build: `cargo run`,
/// `target/release/...`). Looked up once and cached.
#[must_use]
pub fn current() -> Option<&'static Package> {
    static CURRENT: OnceLock<Option<Package>> = OnceLock::new();
    CURRENT
        .get_or_init(|| {
            // `canonicalize` follows a symlink to the real executable (a launcher link in
            // ~/bin should still find the data next to the real file).
            let exe = std::env::current_exe().ok()?;
            let exe = exe.canonicalize().unwrap_or(exe);
            detect(&exe)
        })
        .as_ref()
}

/// The packaged game's folder, if this is a packaged game.
#[must_use]
pub fn root() -> Option<&'static Path> {
    current().map(|p| p.root.as_path())
}

/// `true` in a packaged game (ship mode).
#[must_use]
pub fn is_packaged() -> bool {
    current().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_round_trips_and_reads_forgivingly() {
        let m = PackageManifest {
            name: "My Game".into(),
            id: "my_game".into(),
            version: "1.2.3".into(),
            engine_version: "0.1.0 (abc1234)".into(),
            target: "linux-x86_64".into(),
            profile: "release".into(),
            client: Some("my_game".into()),
            server: Some("my_game-server".into()),
            allow_remote: true,
            built_unix: 1_800_000_000,
        };
        assert_eq!(PackageManifest::from_json(&m.to_json()), m);
        // Garbage or an empty file: defaults, never an error.
        assert_eq!(
            PackageManifest::from_json("not json"),
            PackageManifest::default()
        );
        let odd = PackageManifest::from_json(r#"{"id": "../Evil Id!", "allow_remote": "yes"}"#);
        assert_eq!(odd.id, "evil_id");
        assert!(!odd.allow_remote);
    }

    #[test]
    fn safe_ids() {
        assert_eq!(safe_id("My Game"), "my_game");
        assert_eq!(safe_id("  "), "game");
        assert_eq!(safe_id("arena-2"), "arena-2");
    }

    #[test]
    fn detects_the_manifest_next_to_the_executable() {
        let dir = std::env::temp_dir().join(format!("lg_core_pkg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("my_game");
        std::fs::remove_file(dir.join(MANIFEST_FILE)).ok();
        assert_eq!(detect(&exe), None, "no marker: a developer build");
        let m = PackageManifest {
            name: "X".into(),
            ..PackageManifest::default()
        };
        std::fs::write(dir.join(MANIFEST_FILE), m.to_json()).unwrap();
        let p = detect(&exe).expect("packaged");
        assert_eq!(p.root, dir);
        assert_eq!(p.manifest.name, "X");
        std::fs::remove_dir_all(&dir).ok();
        // The test binary itself is not packaged.
        assert!(!is_packaged());
    }
}
