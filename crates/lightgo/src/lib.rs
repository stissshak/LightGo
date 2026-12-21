//! **LightGo for game projects** (unstable, first version): the one dependency a game
//! crate needs. See `docs/learn/21-game-projects.md` and the `lightgo new` generator
//! (`cargo run -p lightgo-cli -- new ../my_game`).
//!
//! A game is a [`Game`] value (data: name, folder, default level, scene folders, starting
//! weapons) plus [`GamePlugin`]s (code: its own components, per-frame updates), handed
//! to a launcher:
//!
//! ```no_run
//! use lightgo::prelude::*;
//!
//! fn main() -> anyhow::Result<()> {
//!     let game = Game::new("My Game", env!("CARGO_MANIFEST_DIR"))
//!         .with_default_level("scenes/main.json");
//!     // `my_game client|server|editor [args]` (client when no subcommand is given).
//!     lightgo::run(game)
//! }
//! ```
//!
//! | launcher            | what                                    | feature  |
//! |---------------------|-----------------------------------------|----------|
//! | [`run`]             | picks one of the below from the command line | -   |
//! | [`run_server`]      | headless dedicated server (UDP, 64 Hz)  | always   |
//! | `run_client`        | the game window: offline, `--connect`, `--remote` | `client` |
//! | `run_editor`        | the level editor on the game's scenes   | `editor` |
//!
//! The engine crates are re-exported under their own names (`lightgo::lg_ecs::World`,
//! `lightgo::lg_engine::StaticMesh`, ...), so the engine's docs and examples read the
//! same; [`prelude`] has the handful of items almost every game uses.
//!
//! One rule from the engine applies to games too: `#[derive(Reflect)]` generates code
//! that names the `lg_reflect` crate, so a game that derives it lists `lg_reflect` as a
//! direct dependency (the template does).
//!
//! Gameplay (docs/learn/24-gameplay-framework.md): weapons as data
//! ([`Game::with_weapons_file`]), server-side rule hooks ([`GamePlugin`]'s `on_*`
//! methods, [`lg_game::rules`]), game modes ([`lg_fpskit`]: Deathmatch, Team Deathmatch)
//! and replicated components (`#[derive(Replicate)]`).
//!
//! Stability: everything here may change between engine versions while Stage 3 is in
//! progress; the doc page lists what is missing (HUD hooks, packaging, ...).

mod server;

pub use lg_assets;
pub use lg_command;
pub use lg_core;
pub use lg_ecs;
pub use lg_engine;
pub use lg_fpskit;
pub use lg_game;
pub use lg_math;
pub use lg_net;
pub use lg_reflect;

pub use lg_game::project::{Game, GamePlugin};
pub use server::run_server;

/// The items most game code uses: `use lightgo::prelude::*;`.
pub mod prelude {
    pub use lg_command::Name;
    pub use lg_ecs::{Entity, World};
    pub use lg_engine::combat::{Loadout, WeaponTable};
    pub use lg_engine::{MaterialOverride, StaticMesh};
    pub use lg_fpskit::GameModeExt;
    pub use lg_game::project::{Game, GamePlugin};
    pub use lg_game::rules::{
        DamageEvent, DamageVerdict, KillEvent, ModeConfig, ServerCtx, TriggerEvent, TriggerKind,
    };
    pub use lg_math::{Quat, Transform, Vec3};
    pub use lg_reflect::{Reflect, ReplicaRegistry, Replicate, TypeRegistry};
}

/// The game window (offline play, `--connect host:port`, `--remote`): see the `lg_client`
/// crate. `args` are the client's command line arguments without the program name.
///
/// # Errors
/// Bad arguments or a failure to start (no Vulkan device, missing level, ...).
#[cfg(feature = "client")]
pub fn run_client(game: Game, args: Vec<String>) -> anyhow::Result<()> {
    lg_client::run(game, args)
}

/// The level editor on the game's scenes, with its components: see the `lg_editor`
/// crate. `args` are the editor's arguments (`[LEVEL] [--port N] [--no-remote]`).
///
/// # Errors
/// Bad arguments or a failure to start.
/// Editor plugins (API v0, unstable): `game.with_editor_plugin(MyPanel)` adds panels,
/// menu items, inspector widgets and viewport drawings to the editor. See
/// `lg_editor::EditorPlugin` and `docs/learn/25-editor-for-makers.md`.
#[cfg(feature = "editor")]
pub mod editor {
    pub use lg_editor::{EditorPlugin, GameEditorExt, PluginCx, egui};
}

#[cfg(feature = "editor")]
pub fn run_editor(game: Game, args: Vec<String>) -> anyhow::Result<()> {
    lg_editor::run(game, args)
}

/// What [`run`] does with a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    Client(Vec<String>),
    Server(Vec<String>),
    Editor(Vec<String>),
    Help,
}

/// Split a command line (without the program name) into the app and its arguments:
/// `client|server|editor [args]`; anything else (including nothing, or a first argument
/// starting with `-` like `--connect`) is the client with all arguments.
#[must_use]
pub fn parse_launch(args: Vec<String>) -> Launch {
    parse_launch_or(args, true)
}

/// [`parse_launch`], with the app used when no subcommand is given: the client if
/// `client_default`, else the server with all arguments. [`run`] passes whether the
/// `client` feature is on: a binary built without it (`lightgo package --server` builds
/// the game's dedicated server that way, docs/learn/26) is a server when started with no
/// subcommand, `my_game-server --port 27020`.
#[must_use]
pub fn parse_launch_or(mut args: Vec<String>, client_default: bool) -> Launch {
    let first = args.first().map(String::as_str);
    let take = |args: &mut Vec<String>| args.drain(1..).collect::<Vec<_>>();
    match first {
        Some("client") => Launch::Client(take(&mut args)),
        Some("server") => Launch::Server(take(&mut args)),
        Some("editor") => Launch::Editor(take(&mut args)),
        Some("help" | "--help" | "-h") => Launch::Help,
        _ if client_default => Launch::Client(args),
        _ => Launch::Server(args),
    }
}

/// The usual `main` of a game: `my_game [client|server|editor] [args]`, from the process
/// command line. A subcommand whose feature is off fails with a message saying which
/// feature to enable.
///
/// # Errors
/// Whatever the chosen launcher returns.
pub fn run(game: Game) -> anyhow::Result<()> {
    let launch = parse_launch_or(std::env::args().skip(1).collect(), cfg!(feature = "client"));
    match launch {
        Launch::Server(args) => run_server(game, args),
        Launch::Client(args) => client(game, args),
        Launch::Editor(args) => editor(game, args),
        Launch::Help => {
            println!(
                "usage: {} [client|server|editor] [args]\n  \
                 client  [--connect host:port] [--remote]   play (default)\n  \
                 server  [--port N]                         headless dedicated server\n  \
                 editor  [scenes/level.json] [--no-remote]  level editor\n\
                 Environment variables: see docs/learn/21-game-projects.md",
                game.name
            );
            Ok(())
        }
    }
}

#[cfg(feature = "client")]
fn client(game: Game, args: Vec<String>) -> anyhow::Result<()> {
    run_client(game, args)
}

#[cfg(not(feature = "client"))]
fn client(_game: Game, _args: Vec<String>) -> anyhow::Result<()> {
    anyhow::bail!("built without the client: enable the `client` feature of the lightgo crate")
}

#[cfg(feature = "editor")]
fn editor(game: Game, args: Vec<String>) -> anyhow::Result<()> {
    run_editor(game, args)
}

#[cfg(not(feature = "editor"))]
fn editor(_game: Game, _args: Vec<String>) -> anyhow::Result<()> {
    anyhow::bail!("built without the editor: enable the `editor` feature of the lightgo crate")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn launch_picks_the_app_from_the_first_argument() {
        assert_eq!(parse_launch(args(&[])), Launch::Client(vec![]));
        assert_eq!(
            parse_launch(args(&["server", "--port", "27020"])),
            Launch::Server(args(&["--port", "27020"]))
        );
        assert_eq!(
            parse_launch(args(&["editor", "scenes/a.json"])),
            Launch::Editor(args(&["scenes/a.json"]))
        );
        assert_eq!(
            parse_launch(args(&["client", "--remote"])),
            Launch::Client(args(&["--remote"]))
        );
        // No subcommand: everything goes to the client.
        assert_eq!(
            parse_launch(args(&["--connect", "127.0.0.1"])),
            Launch::Client(args(&["--connect", "127.0.0.1"]))
        );
        assert_eq!(parse_launch(args(&["--help"])), Launch::Help);
        // A server-only build (no `client` feature): no subcommand means the server.
        assert_eq!(
            parse_launch_or(args(&["--port", "27020"]), false),
            Launch::Server(args(&["--port", "27020"]))
        );
        assert_eq!(
            parse_launch_or(args(&["client"]), false),
            Launch::Client(vec![])
        );
    }
}
