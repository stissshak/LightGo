//! The arena shooter: the game LightGo grew up with, now a game built on the engine's
//! game project API like any other (`docs/learn/21-game-projects.md`).
//!
//! It is the engine's defaults on purpose: the arena *is* what the engine's built-in
//! rules do (movement, rifle + rocket launcher, pickups, jump pads, teleporters), so
//! its [`game`] is mostly a name and a folder. Its content predates game projects and
//! stays where every tool, test and doc already expects it: `scenes/` and `assets/` at
//! the repository root, which is therefore this game's root folder too.
//!
//! Launchers: `apps/client` (`cargo run -p client`), `apps/server` (`cargo run -p
//! server`), `apps/editor` (`cargo run -p editor`). Each one calls [`game`] and hands it
//! to the engine.

use std::path::PathBuf;

use lightgo::lg_engine::combat::Loadout;
use lightgo::lg_game::level::DEFAULT_LEVEL;
use lightgo::prelude::*;

/// The arena game. Window title "LightGo" (unchanged from before game projects).
#[must_use]
pub fn game() -> Game {
    Game::new("LightGo", root())
        // The box-only test level; `LIGHTGO_LEVEL=scenes/arena_demo.json` for the arena
        // demo with jump pads, teleporters and pickups.
        .with_default_level(DEFAULT_LEVEL)
        .with_scene_folders(["assets", "scenes", "prefabs"])
        // Rifle only: the rocket launcher is a pickup (Quake style).
        .with_loadout(Loadout::default())
}

/// The repository root (`games/arena/../..`), where the arena's `scenes/` and `assets/`
/// are. Canonicalized only to read better in logs; a missing folder (a release build
/// copied to another machine) stays as is, and the engine then falls back to the current
/// folder (`lg_core::paths`).
fn root() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    root.canonicalize().unwrap_or(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_content_is_where_the_game_says() {
        let game = game();
        assert!(game.root.join(&game.default_level).is_file());
        assert!(game.root.join("scenes/arena_demo.json").is_file());
        assert_eq!(game.name, "LightGo");
        assert!(game.plugins.is_empty());
    }
}
