//! The arena shooter: the game LightGo grew up with, now a game built on the engine's
//! game project API like any other (`docs/learn/21-game-projects.md`).
//!
//! It is the engine's defaults on purpose: the arena *is* what the engine's built-in
//! rules do (movement, rifle + rocket launcher, pickups, jump pads, teleporters), so
//! its [`game`] is mostly a name and a folder, plus two data files next to this crate:
//!
//! - `games/arena/weapons.json`: the weapon table (exactly the engine's built-in numbers;
//!   a test checks it against a copy of the table the arena shipped with before weapons
//!   became data).
//! - `games/arena/mode.json`: free-for-all deathmatch ([`lightgo::lg_fpskit`]), first to
//!   20, 10 minutes, 10 s warmup.
//!
//! Its content predates game projects and stays where every tool, test and doc already expects it: `scenes/` and `assets/` at
//! the repository root, which is therefore this game's root folder too.
//!
//! Launchers: `apps/client` (`cargo run -p client`), `apps/server` (`cargo run -p
//! server`), `apps/editor` (`cargo run -p editor`). Each one calls [`game`] and hands it
//! to the engine.

use std::path::PathBuf;

use std::path::Path;

use lightgo::lg_engine::combat::Loadout;
use lightgo::lg_game::level::DEFAULT_LEVEL;
use lightgo::lg_game::rules::ModeConfig;
use lightgo::prelude::*;

/// The data files, relative to the root (= the repository root, see [`root`]).
const WEAPONS_FILE: &str = "games/arena/weapons.json";
const MODE_FILE: &str = "games/arena/mode.json";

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
        .with_weapons(weapons(&root()))
        .with_plugin_arc(lightgo::lg_fpskit::mode_for(mode(&root())))
}

/// The file `rel` under `root`, or (a release build copied without its folder) the copy
/// compiled into the binary. Editing the file changes the game without a rebuild; a broken
/// file stops the game with the file's name and the error (better than playing with
/// numbers nobody asked for).
fn data_file(root: &Path, rel: &str, built_in: &'static str) -> String {
    std::fs::read_to_string(root.join(rel)).unwrap_or_else(|_| built_in.to_owned())
}

fn weapons(root: &Path) -> WeaponTable {
    let text = data_file(root, WEAPONS_FILE, include_str!("../weapons.json"));
    WeaponTable::from_json(&text).unwrap_or_else(|e| panic!("{WEAPONS_FILE}: {e}"))
}

fn mode(root: &Path) -> ModeConfig {
    let text = data_file(root, MODE_FILE, include_str!("../mode.json"));
    ModeConfig::from_json(&text).unwrap_or_else(|e| panic!("{MODE_FILE}: {e}"))
}

/// The repository root (`games/arena/../..`), where the arena's `scenes/` and `assets/`
/// are. Canonicalized only to read better in logs; a missing folder (a release build
/// copied to another machine) stays as is, and the engine then falls back to the current
/// folder (`lg_core::paths`).
fn root() -> PathBuf {
    // A packaged arena (`lightgo package`) keeps the same relative layout next to the
    // executable (`games/arena/weapons.json`, ...): see `lg_core::package`.
    if let Some(packaged) = lightgo::lg_core::package::root() {
        return packaged.to_owned();
    }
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
        assert!(game.root.join(WEAPONS_FILE).is_file());
        assert!(game.root.join(MODE_FILE).is_file());
        assert_eq!(game.plugins.len(), 1);
        assert_eq!(game.plugins[0].name(), "Deathmatch");
    }

    /// The arena's weapons file is exactly the table the arena shipped with before
    /// weapons became data (a literal copy of the old `lg_engine::combat::WEAPONS`), and
    /// the engine's built-in table. Changing a number in `weapons.json` must be a
    /// deliberate game change: update this copy with it.
    #[test]
    fn arena_weapons_equal_the_old_table() {
        use lightgo::lg_engine::combat::{
            FireMode, HitscanDef, ProjectileDef, RecoilDef, WeaponDef,
        };
        let old = vec![
            WeaponDef {
                name: "rifle".into(),
                fire: FireMode::Hitscan(HitscanDef {
                    range: 200.0,
                    falloff_start: 25.0,
                    falloff_end: 80.0,
                    min_falloff: 0.6,
                }),
                damage: 25.0,
                headshot_multiplier: 3.0,
                fire_interval_ticks: 6,
                magazine: 30,
                max_reserve: 180,
                spawn_reserve: 90,
                reload_ticks: 141,
                switch_ticks: 16,
                recoil: RecoilDef {
                    kick_per_shot: 0.006,
                    max_kick: 0.05,
                    sway: 0.012,
                    jitter_base: 0.0,
                    jitter_per_shot: 0.0012,
                    recovery_ticks: 24,
                },
                sound: "rifle_shot".into(),
                effect: "tracer".into(),
            },
            WeaponDef {
                name: "launcher".into(),
                fire: FireMode::Projectile(ProjectileDef {
                    speed: 25.0,
                    gravity: 0.0,
                    radius: 0.1,
                    lifetime_ticks: 320,
                    splash_radius: 3.5,
                    splash_min_factor: 0.2,
                    self_damage_factor: 0.5,
                    knockback: 9.0,
                }),
                damage: 100.0,
                headshot_multiplier: 1.0,
                fire_interval_ticks: 51,
                magazine: 4,
                max_reserve: 20,
                spawn_reserve: 6,
                reload_ticks: 160,
                switch_ticks: 24,
                recoil: RecoilDef {
                    kick_per_shot: 0.0,
                    max_kick: 0.0,
                    sway: 0.0,
                    jitter_base: 0.0,
                    jitter_per_shot: 0.0,
                    recovery_ticks: 0,
                },
                sound: "rocket_launch".into(),
                effect: "rocket".into(),
            },
        ];
        let game = game();
        assert_eq!(game.weapons.weapons, old);
        assert_eq!(game.weapons, WeaponTable::builtin());
        // Bit-exact, not just `==` on floats (-0.0 == 0.0): the simulation must not move.
        assert_eq!(format!("{:?}", game.weapons.weapons), format!("{old:?}"));
        // The compiled-in fallback is the same file.
        assert_eq!(weapons(Path::new("/nonexistent")), WeaponTable::builtin());
    }

    #[test]
    fn arena_mode_is_deathmatch_to_20() {
        let m = mode(&root());
        assert_eq!(m.teams, 0);
        assert_eq!(m.score_limit, 20);
        assert_eq!(m.respawn_ticks, lightgo::lg_engine::combat::RESPAWN_TICKS);
    }
}
