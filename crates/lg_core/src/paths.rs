//! Where files come from: the **game project root** and the **engine root**, searched in
//! that order (the *asset roots*).
//!
//! A game made with LightGo lives in its own folder (`docs/learn/21-game-projects.md`):
//!
//! ```text
//! my_game/                 <- game root: the game's own scenes/ and assets/
//!   scenes/main.json
//!   assets/...
//! LightGo/                 <- engine root: data every game shares
//!   assets/levels/test_level.glb    (the default mesh library: crate_cube/0, ...)
//!   assets/sounds/*.wav             (default sound effects)
//! ```
//!
//! A relative path like `assets/sounds` or `scenes/main.json` is looked up in the game
//! root first, then in the engine root ([`resolve`]). So a game can *override* an engine
//! file by putting its own at the same relative path, and a brand new game works before it
//! has any art of its own. Shaders are not files at run time: they are compiled into the
//! renderer (`include_bytes!`), so they need no root.
//!
//! How each root is found (first match wins):
//!
//! | root   | 1. env var             | 2. packaged game                 | 3. set by the launcher           | 4. fallback                                  |
//! |--------|------------------------|----------------------------------|----------------------------------|----------------------------------------------|
//! | game   | `LIGHTGO_PROJECT_ROOT` | the executable's folder          | [`set_game_root`] (if it exists) | current dir if it has `assets/` or `scenes/`, else the engine root |
//! | engine | `LIGHTGO_ENGINE_ROOT`  | the executable's folder          |                                  | the source tree this crate was built from (if it exists), else the current dir |
//!
//! A *packaged game* is one started from a folder made by `lightgo package`, recognised by
//! the `lightgo-package.json` next to the executable ([`crate::package`]). There, both
//! roots are the executable's folder and the build machine's source tree is **never**
//! used, even if it exists (on the developer's own machine it does, and it would hide a
//! file missing from the package). No environment variable is needed; the two variables
//! still win, for debugging a package.
//!
//! Why a process-wide setting instead of passing a `Paths` value everywhere? One process
//! runs one game, and the roots are known before anything loads; the launcher
//! (`lightgo::run_client` & co.) calls [`set_game_root`] once at startup. Passing it
//! through every loader would touch dozens of call sites for a value that never changes.
//! `OnceLock` makes "set once, then read-only" a rule the compiler and runtime enforce.
//!
//! Why the compile-time source path as the engine fallback? `cargo run` from a game
//! folder (engine as a path or git dependency) then finds the engine's data with no
//! setup: `env!("CARGO_MANIFEST_DIR")` is baked in when the engine compiles. A packaged
//! game ships the data next to the executable instead (`docs/learn/26-packaging.md`).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The game root chosen by the launcher ([`set_game_root`]).
static GAME_ROOT: OnceLock<PathBuf> = OnceLock::new();

/// Record the game project's root folder. Call once, at startup, before loading
/// anything; later calls are ignored (returns `false`), because files already loaded from
/// the old root would silently disagree with the new one.
pub fn set_game_root(root: impl Into<PathBuf>) -> bool {
    GAME_ROOT.set(root.into()).is_ok()
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Everything the root choice depends on, gathered once so the choice itself
/// ([`pick_game_root`], [`pick_engine_root`]) is a pure function tests can drive.
#[derive(Debug, Clone, Default)]
pub struct RootInputs {
    /// `LIGHTGO_PROJECT_ROOT`.
    pub env_project: Option<PathBuf>,
    /// `LIGHTGO_ENGINE_ROOT`.
    pub env_engine: Option<PathBuf>,
    /// The packaged game's folder (next to the executable), if packaged.
    pub package: Option<PathBuf>,
    /// [`set_game_root`]'s folder, if set and existing.
    pub launcher_game: Option<PathBuf>,
    /// The current folder has `assets/` or `scenes/`.
    pub cwd_has_data: bool,
    /// The engine source tree this crate was built from, if it still has `assets/`.
    pub built_from: Option<PathBuf>,
}

impl RootInputs {
    /// The inputs of this process (environment, package, launcher, disk).
    #[must_use]
    pub fn current() -> Self {
        let here = Path::new(".");
        // This file is crates/lg_core/src/paths.rs: two folders above the crate is the
        // repository root, which holds `assets/`.
        let built_from = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        Self {
            env_project: env_path("LIGHTGO_PROJECT_ROOT"),
            env_engine: env_path("LIGHTGO_ENGINE_ROOT"),
            package: crate::package::root().map(Path::to_owned),
            launcher_game: GAME_ROOT.get().filter(|p| p.is_dir()).cloned(),
            cwd_has_data: here.join("assets").is_dir() || here.join("scenes").is_dir(),
            built_from: built_from.join("assets").is_dir().then_some(built_from),
        }
    }
}

/// The engine root for `inputs` (see the module docs' table).
#[must_use]
pub fn pick_engine_root(inputs: &RootInputs) -> PathBuf {
    if let Some(p) = &inputs.env_engine {
        return p.clone();
    }
    // A packaged game never reads the build machine's source tree.
    if let Some(p) = &inputs.package {
        return p.clone();
    }
    if let Some(p) = &inputs.built_from {
        return p.clone();
    }
    PathBuf::from(".")
}

/// The game root for `inputs` (see the module docs' table).
#[must_use]
pub fn pick_game_root(inputs: &RootInputs) -> PathBuf {
    if let Some(p) = &inputs.env_project {
        return p.clone();
    }
    if let Some(p) = &inputs.package {
        return p.clone();
    }
    if let Some(p) = &inputs.launcher_game {
        return p.clone();
    }
    if inputs.cwd_has_data {
        return PathBuf::from(".");
    }
    pick_engine_root(inputs)
}

/// The engine's data folder (`assets/levels/test_level.glb`, `assets/sounds/`). See the
/// module docs for the search order.
#[must_use]
pub fn engine_root() -> PathBuf {
    pick_engine_root(&RootInputs::current())
}

/// The game project's folder: where its `scenes/` and `assets/` are, the root of the
/// file allowlist tools get (`lg_command::ScenePaths`). See the module docs for the
/// search order.
#[must_use]
pub fn game_root() -> PathBuf {
    pick_game_root(&RootInputs::current())
}

/// The asset roots in search order: the game root, then the engine root (once if they
/// are the same folder).
#[must_use]
pub fn asset_roots() -> Vec<PathBuf> {
    let game = game_root();
    let engine = engine_root();
    let same = match (game.canonicalize(), engine.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => game == engine,
    };
    if same { vec![game] } else { vec![game, engine] }
}

/// Find `path`: as given if it is absolute or exists relative to the current directory,
/// else the first asset root that has it. `None` if no root has it.
#[must_use]
pub fn resolve(path: impl AsRef<Path>) -> Option<PathBuf> {
    let path = path.as_ref();
    if path.is_absolute() {
        return path.exists().then(|| path.to_owned());
    }
    if path.exists() {
        return Some(path.to_owned());
    }
    asset_roots()
        .into_iter()
        .map(|root| root.join(path))
        .find(|p| p.exists())
}

/// [`resolve`], or `path` unchanged when nothing has it (so the error message that
/// follows names the path the user wrote).
#[must_use]
pub fn resolve_or_keep(path: impl AsRef<Path>) -> PathBuf {
    resolve(&path).unwrap_or_else(|| path.as_ref().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_root_has_the_engine_assets() {
        // Tests run from the crate folder (crates/lg_core), so this only passes through
        // the built-from fallback.
        if std::env::var_os("LIGHTGO_ENGINE_ROOT").is_none() {
            assert!(engine_root().join("assets/levels/test_level.glb").is_file());
        }
    }

    #[test]
    fn relative_paths_resolve_through_the_roots() {
        if std::env::var_os("LIGHTGO_ENGINE_ROOT").is_some() {
            return;
        }
        let p = resolve("assets/levels/test_level.glb").expect("found in the engine root");
        assert!(p.is_file());
        assert!(resolve("assets/no/such/file.glb").is_none());
        assert_eq!(
            resolve_or_keep("assets/no/such/file.glb"),
            PathBuf::from("assets/no/such/file.glb")
        );
        assert!(!asset_roots().is_empty());
    }

    #[test]
    fn a_packaged_game_uses_its_own_folder_and_never_the_source_tree() {
        let pkg = PathBuf::from("/games/MyGame");
        let src = PathBuf::from("/home/dev/LightGo");
        let dev = RootInputs {
            launcher_game: Some("/home/dev/my_game".into()),
            built_from: Some(src.clone()),
            ..RootInputs::default()
        };
        // A developer build: the game's folder, then the engine checkout.
        assert_eq!(pick_game_root(&dev), PathBuf::from("/home/dev/my_game"));
        assert_eq!(pick_engine_root(&dev), src);
        // The same binary inside a package: the executable's folder for both, even though
        // the source tree exists and the launcher passed its compile-time folder.
        let shipped = RootInputs {
            package: Some(pkg.clone()),
            ..dev.clone()
        };
        assert_eq!(pick_game_root(&shipped), pkg);
        assert_eq!(pick_engine_root(&shipped), pkg);
        // The variables still win (debugging a package).
        let debug = RootInputs {
            env_engine: Some("/nonexistent".into()),
            ..shipped
        };
        assert_eq!(pick_engine_root(&debug), PathBuf::from("/nonexistent"));
        assert_eq!(pick_game_root(&debug), pkg);
        // Nothing at all: the current folder.
        assert_eq!(
            pick_game_root(&RootInputs::default()),
            PathBuf::from(".")
        );
    }
}
