//! The game project API (unstable, first version): what a game built on LightGo tells the
//! engine about itself. See `docs/learn/21-game-projects.md`.
//!
//! A game is mostly **data** ([`Game`]: a name, its folder, the level to start with, the
//! folders tools may write, the starting weapons) plus a few **plugins**
//! ([`GamePlugin`]: register its own components, update them every rendered frame). The
//! launchers (`lightgo::run_client`, `run_server`, `run_editor`) [`install`] it once at
//! startup; the engine code that needs a game setting reads it from here
//! ([`default_level`], [`scene_paths`], [`crate::loadout`], ...).
//!
//! ```
//! use lg_game::project::{Game, GamePlugin};
//!
//! struct Hello;
//! impl GamePlugin for Hello {
//!     fn name(&self) -> &str {
//!         "hello"
//!     }
//! }
//!
//! let game = Game::new("My Game", "/path/to/my_game")
//!     .with_default_level("scenes/main.json")
//!     .with_plugin(Hello);
//! assert_eq!(game.default_level, "scenes/main.json");
//! assert_eq!(game.plugins.len(), 1);
//! // A launcher then calls `lg_game::project::install(game)` once.
//! ```
//!
//! Why data + plugins and not a big `trait Game` with a method per engine hook? Most of
//! what differs between games today *is* data (which level, which folders, which weapons
//! at spawn), and data is easy to read, print, test and later load from a file. Plugins
//! cover the code a game must run; each hook has a default, so a plugin implements only
//! what it needs, and adding a hook later does not break existing games.
//!
//! Why a process-wide "installed game"? One process runs one game, and the settings are
//! needed deep inside code that runs in many places (every `World` the editor creates
//! registers the game's components; the server *and* each client must start players with
//! the same weapons). Reading the installed game there, like [`crate::move_config`] does
//! for movement, makes "client and server agree" true by construction. `OnceLock` makes
//! it write-once: nothing can swap the game halfway through. Without an installed game
//! (unit tests, tools) everything falls back to the engine defaults, which are the arena
//! game's settings.
//!
//! What is *not* configurable yet (honest list, see the doc page): the weapon table
//! (`lg_engine::combat::WEAPONS`, part of the wire format), movement tuning, player
//! count, the HUD and menu layout, server-side game rules (damage, game modes).

use std::path::PathBuf;
use std::sync::OnceLock;

use lg_command::ScenePaths;
use lg_ecs::World;
use lg_engine::combat::Loadout;
use lg_reflect::TypeRegistry;

/// A game built on LightGo: plain data plus [`GamePlugin`]s. Build it with [`Game::new`]
/// and the `with_*` methods, then hand it to a launcher.
pub struct Game {
    /// Shown in window titles (`"<name>"`, `"<name> Editor"`) and logs.
    pub name: String,
    /// The game project's folder: its `scenes/` and `assets/`, searched before the
    /// engine's (`lg_core::paths`). Usually `env!("CARGO_MANIFEST_DIR")` of the game crate.
    pub root: PathBuf,
    /// The level loaded when `LIGHTGO_LEVEL` is not set: a scene file (`.json`) or a glTF
    /// file, relative to the asset roots (game folder first, then engine folder).
    pub default_level: String,
    /// Top-level folders of [`Game::root`] that tools (editor File menu, MCP
    /// `save_scene`) may read and write scene files in (`lg_command::ScenePaths`).
    pub scene_folders: Vec<String>,
    /// The weapons players spawn with, on the server and in every client's prediction.
    pub loadout: Loadout,
    /// The game's code: components to register, per-frame updates.
    pub plugins: Vec<Box<dyn GamePlugin>>,
}

impl Game {
    /// A game called `name` living in folder `root`, with the engine defaults: the
    /// engine's test level, scene folders `assets/` and `scenes/`, the default loadout,
    /// no plugins.
    #[must_use]
    pub fn new(name: impl Into<String>, root: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            root: root.into(),
            default_level: crate::level::DEFAULT_LEVEL.to_owned(),
            scene_folders: ScenePaths::DEFAULT_ALLOWED
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            loadout: Loadout::default(),
            plugins: Vec::new(),
        }
    }

    /// Start with this level (path relative to the asset roots, e.g. `scenes/main.json`).
    #[must_use]
    pub fn with_default_level(mut self, path: impl Into<String>) -> Self {
        self.default_level = path.into();
        self
    }

    /// Let tools use these top-level folders of the game root (replaces the default
    /// `assets`, `scenes`).
    #[must_use]
    pub fn with_scene_folders<S: Into<String>>(
        mut self,
        folders: impl IntoIterator<Item = S>,
    ) -> Self {
        self.scene_folders = folders.into_iter().map(Into::into).collect();
        self
    }

    /// Players spawn with these weapons.
    #[must_use]
    pub fn with_loadout(mut self, loadout: Loadout) -> Self {
        self.loadout = loadout;
        self
    }

    /// Add a plugin (its hooks run in the order plugins were added).
    #[must_use]
    pub fn with_plugin(mut self, plugin: impl GamePlugin) -> Self {
        self.plugins.push(Box::new(plugin));
        self
    }

    /// Every plugin's [`GamePlugin::register_types`].
    pub fn register_types(&self, registry: &mut TypeRegistry) {
        for p in &self.plugins {
            p.register_types(registry);
        }
    }

    /// Every plugin's [`GamePlugin::update`].
    pub fn update(&self, world: &mut World, dt: f32) {
        for p in &self.plugins {
            p.update(world, dt);
        }
    }
}

impl std::fmt::Debug for Game {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Game")
            .field("name", &self.name)
            .field("root", &self.root)
            .field("default_level", &self.default_level)
            .field("scene_folders", &self.scene_folders)
            .field("loadout", &self.loadout)
            .field(
                "plugins",
                &self.plugins.iter().map(|p| p.name()).collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// A piece of game code the engine calls at fixed points. Every hook has an empty
/// default: implement only what you need.
///
/// `Send + Sync + 'static`: the installed game lives for the whole process and may be
/// read from any thread, so plugins hold no borrowed data and no thread-bound state.
pub trait GamePlugin: Send + Sync + 'static {
    /// A short name for logs.
    fn name(&self) -> &str;

    /// Register the game's reflected components and resources
    /// (`registry.register::<MyComponent>()`): they then show in the editor (inspector,
    /// Add Component), in MCP tools (`list_component_types`), and load/save in scene
    /// files. Runs for every world the engine creates (client, editor, play mode).
    fn register_types(&self, _registry: &mut TypeRegistry) {}

    /// Once per rendered frame on the client's level world (offline and online) and on
    /// the editor's Play world, after the simulation ran; `dt` is the frame time in
    /// seconds.
    ///
    /// **Presentation only**: spin a decoration, pulse a light. The server never runs
    /// this, so nothing here may change what the simulation sees (collision boxes, jump
    /// pads, pickups): online it would differ from the server. Real gameplay rules need
    /// server hooks, which this first version does not have yet.
    fn update(&self, _world: &mut World, _dt: f32) {}
}

static INSTALLED: OnceLock<Game> = OnceLock::new();

/// Make `game` the game of this process: record its folder as the first asset root
/// (`lg_core::paths::set_game_root`), make every new world register its types
/// (`lg_engine::reflect::set_game_types`), and keep it for the getters below. Call once,
/// at startup, before loading anything. A second call keeps the first game (with a
/// warning) and returns it.
pub fn install(game: Game) -> &'static Game {
    let name = game.name.clone();
    let mut fresh = false;
    let installed = INSTALLED.get_or_init(|| {
        fresh = true;
        game
    });
    if !fresh {
        log::warn!(
            "game {name:?} not installed: {:?} already is (one game per process)",
            installed.name
        );
        return installed;
    }
    lg_core::paths::set_game_root(installed.root.clone());
    lg_engine::reflect::set_game_types(register_installed_types);
    log::info!(
        "Game {:?}: root {}, default level {}, {} plugin(s)",
        installed.name,
        installed.root.display(),
        installed.default_level,
        installed.plugins.len()
    );
    installed
}

/// The hook given to `lg_engine::reflect::set_game_types` (a plain `fn`, see there).
fn register_installed_types(registry: &mut TypeRegistry) {
    if let Some(game) = installed() {
        game.register_types(registry);
    }
}

/// The installed game, if a launcher installed one.
#[must_use]
pub fn installed() -> Option<&'static Game> {
    INSTALLED.get()
}

/// The installed game's name, or `"LightGo"`.
#[must_use]
pub fn name() -> &'static str {
    installed().map_or("LightGo", |g| g.name.as_str())
}

/// The installed game's default level, or the engine's test level.
#[must_use]
pub fn default_level() -> &'static str {
    installed().map_or(crate::level::DEFAULT_LEVEL, |g| g.default_level.as_str())
}

/// The file policy for tools: the project root (`crate::project_root`) with the
/// installed game's scene folders, or with the folders listed in `LIGHTGO_MCP_ALLOW`
/// (comma separated) if that is set, as for `lightgo-mcp`.
#[must_use]
pub fn scene_paths() -> ScenePaths {
    let root = crate::project_root();
    if let Ok(list) = std::env::var("LIGHTGO_MCP_ALLOW")
        && !list.trim().is_empty()
    {
        return ScenePaths::with_allowed(root, list.split(',').map(str::to_owned));
    }
    match installed() {
        Some(game) => ScenePaths::with_allowed(root, game.scene_folders.iter().cloned()),
        None => ScenePaths::new(root),
    }
}

/// Run the installed game's per-frame [`GamePlugin::update`]s on `world` (no-op without
/// a game).
pub fn update_plugins(world: &mut World, dt: f32) {
    if let Some(game) = installed() {
        game.update(world, dt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Default, lg_reflect::Reflect)]
    #[reflect(default)]
    struct Spin {
        speed: f32,
    }

    struct SpinPlugin;
    impl GamePlugin for SpinPlugin {
        fn name(&self) -> &str {
            "spin"
        }
        fn register_types(&self, registry: &mut TypeRegistry) {
            registry.register::<Spin>();
        }
        fn update(&self, world: &mut World, dt: f32) {
            for spin in world.query::<&mut Spin>() {
                spin.speed += dt;
            }
        }
    }

    #[test]
    fn plugins_register_types_and_update_in_order() {
        // `install` is process-wide, so this test uses the `Game` value directly.
        let game = Game::new("T", "/nowhere")
            .with_scene_folders(["levels"])
            .with_plugin(SpinPlugin);
        assert_eq!(game.scene_folders, ["levels"]);
        assert_eq!(game.default_level, crate::level::DEFAULT_LEVEL);
        let mut registry = TypeRegistry::default();
        game.register_types(&mut registry);
        assert!(registry.get("Spin").is_some());

        let mut world = World::new();
        let e = world.spawn((Spin { speed: 1.0 },));
        game.update(&mut world, 0.5);
        assert_eq!(world.get::<Spin>(e).unwrap().speed, 1.5);
        assert!(format!("{game:?}").contains("spin"));
    }

    #[test]
    fn without_a_game_the_engine_defaults_apply() {
        // No test in this crate installs a game.
        assert!(installed().is_none());
        assert_eq!(name(), "LightGo");
        assert_eq!(default_level(), crate::level::DEFAULT_LEVEL);
        assert_eq!(crate::loadout(), Loadout::default());
    }
}
