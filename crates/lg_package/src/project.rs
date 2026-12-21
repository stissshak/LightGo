//! What is being packaged: read with `cargo metadata` (the same information Cargo itself
//! uses, so we never parse `Cargo.toml` by hand).
//!
//! Two kinds of project are understood:
//!
//! 1. **A game project** (`lightgo new`): one package with a binary that depends on the
//!    `lightgo` facade. Its own features decide what the binary contains (template
//!    `Cargo.toml`): `default = ["client", "editor"]`, `client = ["lightgo/client"]`,
//!    `editor = ["lightgo/editor"]`. The player build is `--no-default-features --features
//!    client` (no editor), the dedicated server `--no-default-features` (headless).
//! 2. **A workspace that says how to package itself** in
//!    `[workspace.metadata.lightgo.package]`: the engine repository does, for the arena
//!    (its client and server are separate launcher packages, `apps/client` and
//!    `apps/server`).
//!
//! Both read optional settings from `[package.metadata.lightgo]` /
//! `[workspace.metadata.lightgo.package]`: `name`, `id`, `scene_folders`, `data_files`,
//! `levels`, `extra_files` (see [`ProjectInfo`]).

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::Value;

/// How to build one executable with Cargo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildSpec {
    /// `-p <package>`.
    pub package: String,
    /// `--bin <bin>`.
    pub bin: String,
    /// `--no-default-features`.
    pub no_default_features: bool,
    /// `--features a,b`.
    pub features: Vec<String>,
    /// The executable's file name in the package (without `.exe`).
    pub exe_name: String,
}

impl BuildSpec {
    /// The package/feature selection arguments, shared by `cargo build` and `cargo tree`
    /// (so the license list and the headless check see exactly what is built).
    #[must_use]
    pub fn select_args(&self) -> Vec<String> {
        let mut a = vec!["-p".to_owned(), self.package.clone()];
        if self.no_default_features {
            a.push("--no-default-features".into());
        }
        if !self.features.is_empty() {
            a.push("--features".into());
            a.push(self.features.join(","));
        }
        a
    }
}

/// Everything packaging needs to know about a project.
#[derive(Debug, Clone)]
pub struct ProjectInfo {
    /// Where `cargo` runs (the folder with the `Cargo.toml` given).
    pub cargo_dir: PathBuf,
    /// The game's data folder: `scenes/`, `assets/`, `prefabs/`, `weapons.json`.
    pub root: PathBuf,
    /// The engine checkout providing the default data (`assets/levels/test_level.glb`,
    /// `assets/sounds/`): where Cargo found the `lightgo` crate.
    pub engine_root: Option<PathBuf>,
    /// Display name ("My Game").
    pub name: String,
    /// File-system-safe id (`lg_core::package::safe_id`).
    pub id: String,
    pub version: String,
    /// The player's build.
    pub client: BuildSpec,
    /// The headless dedicated server build, `None` if the project cannot make one (with
    /// the reason).
    pub server: Result<BuildSpec, String>,
    /// Folders (of [`ProjectInfo::root`]) whose scene files are shipped. Default
    /// `scenes`, `assets`.
    pub scene_folders: Vec<String>,
    /// Rules files shipped if present (default `weapons.json`, `mode.json`).
    pub data_files: Vec<String>,
    /// Levels shipped even if no scene folder has them (a glTF default level).
    pub levels: Vec<String>,
    /// Extra files or folders to ship.
    pub extra_files: Vec<String>,
    /// Notes for the user (an old template without features, ...).
    pub notes: Vec<String>,
}

/// Run `cargo metadata` in `dir`.
///
/// # Errors
/// If cargo fails (no `Cargo.toml`, a broken manifest, no network for a new git
/// dependency with `offline` off ...).
pub fn cargo_metadata(dir: &Path, offline: bool) -> Result<Value> {
    cargo_metadata_for(dir, offline, None)
}

/// [`cargo_metadata`] resolved for one target triple (default: this machine's).
/// Filtering matters: unfiltered, Cargo wants the source of every platform's
/// dependencies (macOS audio crates on a Linux machine), which an offline machine or CI
/// cache does not have.
///
/// # Errors
/// See [`cargo_metadata`].
pub fn cargo_metadata_for(dir: &Path, offline: bool, triple: Option<&str>) -> Result<Value> {
    let triple = triple.map(str::to_owned).or_else(host_triple);
    let mut cmd = Command::new(cargo());
    cmd.args(["metadata", "--format-version", "1"])
        .current_dir(dir);
    if let Some(t) = &triple {
        cmd.args(["--filter-platform", t]);
    }
    if offline {
        cmd.arg("--offline");
    }
    let out = cmd
        .output()
        .with_context(|| format!("cannot run cargo metadata in {}", dir.display()))?;
    if !out.status.success() {
        bail!(
            "cargo metadata failed in {}:\n{}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    serde_json::from_slice(&out.stdout).context("cargo metadata printed invalid JSON")
}

/// `path` made absolute with symlinks resolved, in the form Cargo prints. On Windows
/// `canonicalize` returns "verbatim" paths (`\\?\C:\game`), which never compare equal to
/// the `C:\game\Cargo.toml` that `cargo metadata` reports; the prefix is dropped for
/// ordinary drive paths.
///
/// # Errors
/// The folder does not exist.
pub fn canonical(path: &Path) -> Result<PathBuf> {
    let p = path
        .canonicalize()
        .with_context(|| format!("project folder {} not found", path.display()))?;
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => Ok(PathBuf::from(rest)),
        _ => Ok(p),
    }
}

/// Two paths name the same file (compared canonically when they exist).
fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((canonical(a), canonical(b)), (Ok(x), Ok(y)) if x == y)
}

/// This machine's target triple (`rustc -vV`'s `host:` line).
#[must_use]
pub fn host_triple() -> Option<String> {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let out = Command::new(rustc).arg("-vV").output().ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .map(|s| s.trim().to_owned())
}

/// The `cargo` to run: the one that runs us if any (`CARGO`, set by `cargo run`/`cargo
/// test`), else from `PATH`.
#[must_use]
pub fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned())
}

fn strings(v: &Value) -> Option<Vec<String>> {
    v.as_array().map(|a| {
        a.iter()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect()
    })
}

fn build_spec(v: &Value, default_exe: &str) -> Option<BuildSpec> {
    let package = v["package"].as_str()?.to_owned();
    let bin = v["bin"].as_str().unwrap_or(&package).to_owned();
    Some(BuildSpec {
        exe_name: v["exe"].as_str().unwrap_or(default_exe).to_owned(),
        package,
        bin,
        no_default_features: v["no_default_features"].as_bool().unwrap_or(false),
        features: strings(&v["features"]).unwrap_or_default(),
    })
}

/// Read the project in `dir` (see the module docs).
///
/// # Errors
/// No Cargo project there, or one that is neither kind of project.
pub fn inspect(dir: &Path, offline: bool) -> Result<ProjectInfo> {
    let dir = canonical(dir)?;
    let meta = cargo_metadata(&dir, offline)?;
    inspect_metadata(&dir, &meta)
}

/// [`inspect`] on `cargo metadata` output (tests feed it directly).
///
/// # Errors
/// See [`inspect`].
pub fn inspect_metadata(dir: &Path, meta: &Value) -> Result<ProjectInfo> {
    let packages = meta["packages"].as_array().cloned().unwrap_or_default();
    let engine_root = packages
        .iter()
        .find(|p| p["name"] == "lightgo")
        .and_then(|p| p["manifest_path"].as_str())
        // crates/lightgo/Cargo.toml -> the engine checkout.
        .and_then(|m| Path::new(m).ancestors().nth(3).map(Path::to_owned));
    let manifest = dir.join("Cargo.toml");
    let root_package = packages.iter().find(|p| {
        p["manifest_path"]
            .as_str()
            .is_some_and(|m| same_file(Path::new(m), &manifest))
    });
    let ws_conf = &meta["metadata"]["lightgo"]["package"];

    // A game project: a package with a binary that depends on `lightgo`.
    if let Some(pkg) = root_package
        && ws_conf.is_null()
        && pkg["dependencies"]
            .as_array()
            .is_some_and(|d| d.iter().any(|d| d["name"] == "lightgo"))
    {
        let package = pkg["name"].as_str().unwrap_or("game").to_owned();
        let bin = pkg["targets"]
            .as_array()
            .and_then(|t| {
                t.iter()
                    .find(|t| strings(&t["kind"]).is_some_and(|k| k.iter().any(|k| k == "bin")))
            })
            .and_then(|t| t["name"].as_str())
            .map(str::to_owned)
            .with_context(|| format!("{package} has no binary to package"))?;
        let conf = &pkg["metadata"]["lightgo"];
        let features = &pkg["features"];
        let mut notes = Vec::new();
        let has_client = features.get("client").is_some();
        let client = BuildSpec {
            package: package.clone(),
            bin: bin.clone(),
            no_default_features: has_client,
            features: if has_client {
                vec!["client".into()]
            } else {
                Vec::new()
            },
            exe_name: bin.clone(),
        };
        let server = if has_client {
            Ok(BuildSpec {
                no_default_features: true,
                features: Vec::new(),
                exe_name: format!("{bin}-server"),
                ..client.clone()
            })
        } else {
            Err(format!(
                "{package} has no `client` feature, so its binary cannot be built without the \
                 window: add the [features] table of the `lightgo new` template \
                 (docs/learn/26-packaging.md)"
            ))
        };
        if !has_client {
            notes.push(format!(
                "{package} has no `client` feature: the packaged game is built with its default \
                 features (the editor too, if `lightgo` has `editor` on). Add the template's \
                 [features] table to ship the game alone (docs/learn/26-packaging.md)."
            ));
        }
        return Ok(ProjectInfo {
            cargo_dir: dir.to_owned(),
            root: dir.to_owned(),
            engine_root,
            name: conf["name"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| name_from_source(dir))
                .unwrap_or_else(|| package.clone()),
            id: lg_core::package::safe_id(conf["id"].as_str().unwrap_or(&package)),
            version: pkg["version"].as_str().unwrap_or("0.0.0").to_owned(),
            client,
            server,
            scene_folders: strings(&conf["scene_folders"])
                .unwrap_or_else(|| vec!["scenes".into(), "assets".into()]),
            data_files: strings(&conf["data_files"])
                .unwrap_or_else(|| vec!["weapons.json".into(), "mode.json".into()]),
            levels: strings(&conf["levels"]).unwrap_or_default(),
            extra_files: strings(&conf["extra_files"]).unwrap_or_default(),
            notes,
        });
    }

    // A workspace with packaging instructions (the engine repository: the arena).
    if !ws_conf.is_null() {
        let ws_root = meta["workspace_root"]
            .as_str()
            .map_or_else(|| dir.to_owned(), PathBuf::from);
        let name = ws_conf["name"].as_str().unwrap_or("Game").to_owned();
        let id = lg_core::package::safe_id(ws_conf["id"].as_str().unwrap_or(&name));
        let client = build_spec(&ws_conf["client"], &id)
            .context("[workspace.metadata.lightgo.package] needs client = { package = ... }")?;
        let server = build_spec(&ws_conf["server"], &format!("{id}-server"))
            .ok_or_else(|| "no `server` in [workspace.metadata.lightgo.package]".to_owned());
        let version = packages
            .iter()
            .find(|p| p["name"].as_str() == Some(client.package.as_str()))
            .and_then(|p| p["version"].as_str())
            .unwrap_or("0.0.0")
            .to_owned();
        return Ok(ProjectInfo {
            cargo_dir: dir.to_owned(),
            root: ws_root.clone(),
            engine_root: engine_root.or(Some(ws_root)),
            name,
            id,
            version,
            client,
            server,
            scene_folders: strings(&ws_conf["scene_folders"])
                .unwrap_or_else(|| vec!["scenes".into(), "assets".into()]),
            data_files: strings(&ws_conf["data_files"])
                .unwrap_or_else(|| vec!["weapons.json".into(), "mode.json".into()]),
            levels: strings(&ws_conf["levels"]).unwrap_or_default(),
            extra_files: strings(&ws_conf["extra_files"]).unwrap_or_default(),
            notes: Vec::new(),
        });
    }
    bail!(
        "{} is not a LightGo game project: no package depending on `lightgo` and no \
         [workspace.metadata.lightgo.package] (create one with `lightgo new`)",
        dir.display()
    )
}

/// The display name from `Game::new("My Game", ...)` in `src/main.rs`, for projects that
/// do not set `[package.metadata.lightgo] name`.
fn name_from_source(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("src/main.rs")).ok()?;
    let start = text.find("Game::new(\"")? + "Game::new(\"".len();
    let len = text[start..].find('"')?;
    Some(text[start..start + len].to_owned()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn game_meta(dir: &Path, features: Value) -> Value {
        json!({
            "workspace_root": dir,
            "metadata": null,
            "packages": [
                {
                    "name": "my_game", "version": "1.2.0",
                    "manifest_path": dir.join("Cargo.toml"),
                    "dependencies": [{"name": "lightgo"}, {"name": "anyhow"}],
                    "targets": [{"name": "my_game", "kind": ["bin"]}],
                    "features": features,
                    "metadata": {"lightgo": {"name": "My Game", "extra_files": ["credits.txt"]}}
                },
                {
                    "name": "lightgo", "version": "0.1.0",
                    "manifest_path": "/src/LightGo/crates/lightgo/Cargo.toml",
                    "dependencies": [], "targets": [], "features": {}
                }
            ]
        })
    }

    #[test]
    fn a_game_project_builds_the_client_without_the_editor_and_a_headless_server() {
        let dir = PathBuf::from("/p/my_game");
        let features = json!({"default": ["client", "editor"], "client": ["lightgo/client"], "editor": ["lightgo/editor"]});
        let info = inspect_metadata(&dir, &game_meta(&dir, features)).unwrap();
        assert_eq!(info.name, "My Game");
        assert_eq!(info.id, "my_game");
        assert_eq!(info.version, "1.2.0");
        assert_eq!(info.engine_root, Some(PathBuf::from("/src/LightGo")));
        assert_eq!(
            info.client.select_args(),
            [
                "-p",
                "my_game",
                "--no-default-features",
                "--features",
                "client"
            ]
        );
        let server = info.server.unwrap();
        // Headless: no feature at all, so `lightgo` has neither `client` nor `editor`.
        assert_eq!(
            server.select_args(),
            ["-p", "my_game", "--no-default-features"]
        );
        assert_eq!(server.exe_name, "my_game-server");
        assert_eq!(info.extra_files, ["credits.txt"]);
        assert_eq!(info.data_files, ["weapons.json", "mode.json"]);
    }

    #[test]
    fn an_old_project_without_features_still_packages_but_has_no_server() {
        let dir = PathBuf::from("/p/my_game");
        let info = inspect_metadata(&dir, &game_meta(&dir, json!({}))).unwrap();
        assert_eq!(info.client.select_args(), ["-p", "my_game"]);
        assert!(info.server.is_err());
        assert_eq!(info.notes.len(), 1);
    }

    #[test]
    fn the_engine_workspace_packages_the_arena() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let info = inspect(&root, true).expect("engine workspace");
        assert_eq!(info.client.package, "client");
        assert_eq!(info.client.exe_name, "arena");
        assert_eq!(info.server.as_ref().unwrap().package, "server");
        assert!(
            info.data_files
                .contains(&"games/arena/weapons.json".to_owned())
        );
        assert_eq!(
            info.root.canonicalize().unwrap(),
            root.canonicalize().unwrap()
        );
    }

    #[test]
    fn verbatim_windows_prefixes_are_dropped() {
        // Only meaningful on Windows; elsewhere canonical == canonicalize.
        let here = canonical(Path::new(".")).unwrap();
        assert!(!here.to_string_lossy().starts_with(r"\\?\"));
    }

    #[test]
    fn not_a_game() {
        let meta = json!({"packages": [], "metadata": null});
        assert!(inspect_metadata(Path::new("/x"), &meta).is_err());
    }
}
