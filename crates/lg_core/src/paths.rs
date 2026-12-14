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
//! | root   | 1. env var             | 2. set by the launcher              | 3. fallback                                  |
//! |--------|------------------------|-------------------------------------|----------------------------------------------|
//! | game   | `LIGHTGO_PROJECT_ROOT` | [`set_game_root`] (if it exists)    | current dir if it has `assets/` or `scenes/`, else the engine root |
//! | engine | `LIGHTGO_ENGINE_ROOT`  |                                     | the source tree this crate was built from (if it exists), else the current dir |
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
//! game (later milestone) ships the data next to the executable and sets the variables or
//! runs from that folder.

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

/// The engine's data folder (`assets/levels/test_level.glb`, `assets/sounds/`). See the
/// module docs for the search order.
#[must_use]
pub fn engine_root() -> PathBuf {
    if let Some(p) = env_path("LIGHTGO_ENGINE_ROOT") {
        return p;
    }
    // This file is crates/lg_core/src/paths.rs: two folders above the crate is the
    // repository root, which holds `assets/`.
    let built_from = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if built_from.join("assets").is_dir() {
        return built_from;
    }
    PathBuf::from(".")
}

/// The game project's folder: where its `scenes/` and `assets/` are, the root of the
/// file allowlist tools get (`lg_command::ScenePaths`). See the module docs for the
/// search order.
#[must_use]
pub fn game_root() -> PathBuf {
    if let Some(p) = env_path("LIGHTGO_PROJECT_ROOT") {
        return p;
    }
    if let Some(p) = GAME_ROOT.get().filter(|p| p.is_dir()) {
        return p.clone();
    }
    let here = Path::new(".");
    if here.join("assets").is_dir() || here.join("scenes").is_dir() {
        return PathBuf::from(".");
    }
    engine_root()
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
}
