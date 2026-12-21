//! The game project API (unstable, first version): what a game built on LightGo tells the
//! engine about itself. See `docs/learn/21-game-projects.md`.
//!
//! A game is mostly **data** ([`Game`]: a name, its folder, the level to start with, the
//! folders tools may write, its weapons, movement tuning and starting weapons) plus a few
//! **plugins** ([`GamePlugin`]: register its own components, update them every rendered
//! frame, and run *server hooks* on the authoritative tick: see [`crate::rules`] and
//! `docs/learn/24-gameplay-framework.md`). The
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
//! What is *not* configurable yet (honest list, see the doc pages): player count, the HUD
//! and menu layout, spawn points per team. Weapons, movement tuning, server-side rules
//! (hooks) and game modes are (docs/learn/24).

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use lg_command::ScenePaths;
use lg_ecs::{Entity, World};
use lg_engine::MoveConfig;
use lg_engine::combat::{Loadout, WeaponTable};
use lg_reflect::{ReplicaRegistry, TypeRegistry};

use crate::rules::{DamageEvent, DamageVerdict, KillEvent, ServerCtx, TriggerEvent};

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
    /// The game's weapons (default: the engine's built-in rifle + rocket launcher). The
    /// server sends them to every client in the welcome message.
    pub weapons: WeaponTable,
    /// Movement tuning (default: `MoveConfig::default()`), also sent in the welcome.
    pub movement: MoveConfig,
    /// The game's code: components to register, per-frame updates, server hooks. `Arc`
    /// so the server can hold its own list (tests add plugins to one server only).
    pub plugins: Vec<Arc<dyn GamePlugin>>,
    /// Editor-only extensions (panels, menu items, inspector widgets), stored
    /// *type-erased*: this crate is headless and must not know the editor's
    /// `EditorPlugin` trait (that would pull egui into the server). `lg_editor` adds them
    /// with its `GameEditorExt::with_editor_plugin` and downcasts them back; nothing else
    /// looks at this list.
    pub editor_extensions: Vec<Arc<dyn std::any::Any + Send + Sync>>,
}

impl Game {
    /// A game called `name` living in folder `root`, with the engine defaults: the
    /// engine's test level, scene folders `assets/` and `scenes/`, the default loadout,
    /// no plugins.
    ///
    /// In a packaged game (`lg_core::package`: `lightgo package` put a
    /// `lightgo-package.json` next to the executable) `root` is ignored and the
    /// executable's folder is used instead. `root` is usually `env!("CARGO_MANIFEST_DIR")`,
    /// a folder on the machine that *built* the game: on a player's machine it does not
    /// exist, and on the developer's own machine it would quietly read the project instead
    /// of the package. Doing it here means `with_weapons_file`/`with_mode_file` (which
    /// read relative to the root right away) find the packaged copies too.
    #[must_use]
    pub fn new(name: impl Into<String>, root: impl Into<PathBuf>) -> Self {
        let root = lg_core::package::root().map_or_else(|| root.into(), PathBuf::from);
        Self {
            name: name.into(),
            root,
            default_level: crate::level::DEFAULT_LEVEL.to_owned(),
            scene_folders: ScenePaths::DEFAULT_ALLOWED
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            loadout: Loadout::default(),
            weapons: WeaponTable::builtin(),
            movement: MoveConfig::default(),
            plugins: Vec::new(),
            editor_extensions: Vec::new(),
        }
    }

    /// Use this weapon table.
    #[must_use]
    pub fn with_weapons(mut self, weapons: WeaponTable) -> Self {
        self.weapons = weapons;
        self
    }

    /// Load the weapon table from a JSON file (`{"weapons": [...]}`, see
    /// `lg_engine::combat::WeaponTable`), relative to [`Game::root`].
    ///
    /// # Errors
    /// The file is missing, is not valid JSON, or the table is invalid (the message says
    /// which weapon and field).
    pub fn with_weapons_file(self, path: impl AsRef<std::path::Path>) -> anyhow::Result<Self> {
        let path = self.root.join(path);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
        let table = WeaponTable::from_json(&text)
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        Ok(self.with_weapons(table))
    }

    /// Use this movement tuning (server and, via the welcome, every client).
    #[must_use]
    pub fn with_move_config(mut self, movement: MoveConfig) -> Self {
        self.movement = movement;
        self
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
        self.plugins.push(Arc::new(plugin));
        self
    }

    /// [`Game::with_plugin`] for an already shared plugin (one chosen at run time, e.g.
    /// from a mode file).
    #[must_use]
    pub fn with_plugin_arc(mut self, plugin: Arc<dyn GamePlugin>) -> Self {
        self.plugins.push(plugin);
        self
    }

    /// The game's replicated component types: the engine's built-ins
    /// ([`crate::rules::register_builtin_replicated`]) plus every plugin's.
    #[must_use]
    pub fn replica_registry(&self) -> ReplicaRegistry {
        replica_registry_with(&self.plugins)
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
            .field("weapons", &self.weapons.len())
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
/// Hooks take `&self`: a plugin keeps its *state* in the server's [`World`]
/// (`ctx.world`: resources and components), not in itself. That keeps several servers in
/// one process (tests, offline play) independent, and keeps all game state where the
/// replication and the tools can see it.
///
/// # Where the hooks run
///
/// | hook | runs on | in client prediction? |
/// |------|---------|-----------------------|
/// | [`register_types`](Self::register_types), [`register_replicated`](Self::register_replicated) | every process | - |
/// | [`update`](Self::update) | clients and editor Play, every rendered frame | presentation only |
/// | `on_server_start`, `on_tick`, `on_player_join`, `on_player_leave`, `on_damage`, `on_kill`, `on_pickup`, `on_trigger` | the authoritative server tick only (dedicated server, and the in-process server of offline play) | **never** |
/// | [`is_relevant`](Self::is_relevant) | server, when building snapshots | - |
///
/// Clients never run server hooks; they only see their *results* (snapshots, replicated
/// components). So a hook that changes something the client predicts (a player's
/// position via `ctx.teleport`, their weapon ammo) causes one prediction correction for
/// that player, like any other server decision; that is fine for rare events (a respawn,
/// a teleport), but per-tick movement changes belong in the predicted simulation
/// (`lg_engine`), not in a hook.
///
/// # Determinism
///
/// Server hooks run in a fixed order: plugins in the order they were added; players in
/// ascending id order; damage in the order combat produced it. They get the tick and the
/// fixed `dt` from [`ServerCtx`]: never read the wall clock, never use an unseeded random
/// generator, never iterate a `HashMap` to decide something. Then the same inputs give
/// the same game, which is what replays, tests and lag compensation rely on. Float math
/// in `lg_game` is checked by its `clippy.toml` (libm via `lg_engine::sim_math`); game
/// crates should follow the same rule for anything that feeds back into the simulation.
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
    /// pads, pickups): online it would differ from the server. Gameplay rules go in the
    /// server hooks below.
    fn update(&self, _world: &mut World, _dt: f32) {}

    /// Register the game's `#[derive(Replicate)]` components
    /// (`registry.register::<Flag>()`): the server sends them to clients in snapshots
    /// (see [`crate::replicate`]). Server and client must register the same set (the
    /// handshake checks it).
    fn register_replicated(&self, _registry: &mut ReplicaRegistry) {}

    /// Once, when the server starts (before any player joins): spawn game entities,
    /// insert resources (scores, round state).
    fn on_server_start(&self, _ctx: &mut ServerCtx<'_>) {}

    /// Every server tick, after movement, combat, pickups and triggers.
    fn on_tick(&self, _ctx: &mut ServerCtx<'_>) {}

    /// A player joined (after the welcome handshake; their entity exists already, see
    /// [`ServerCtx::player_entity`]).
    fn on_player_join(&self, _ctx: &mut ServerCtx<'_>, _player: u32) {}

    /// A player left (their entity still exists during this call, then it is despawned).
    fn on_player_leave(&self, _ctx: &mut ServerCtx<'_>, _player: u32) {}

    /// Damage is about to be applied. Change `event.amount` / `event.knockback` to modify
    /// it, or return [`DamageVerdict::Cancel`] to drop it (no damage, no knockback, no hit
    /// marker). The first plugin to cancel wins; later plugins are not asked.
    fn on_damage(&self, _ctx: &mut ServerCtx<'_>, _event: &mut DamageEvent) -> DamageVerdict {
        DamageVerdict::Apply
    }

    /// A player died (after the death was applied; `ctx.set_respawn_tick` can change when
    /// they come back).
    fn on_kill(&self, _ctx: &mut ServerCtx<'_>, _kill: &KillEvent) {}

    /// A player took a pickup item.
    fn on_pickup(&self, _ctx: &mut ServerCtx<'_>, _pickup: &crate::PickupTaken) {}

    /// A living player *entered* a gameplay volume (`TriggerVolume`, with or without a jump
    /// pad / teleporter on it) this tick. Fires once per entry, not every tick inside.
    fn on_trigger(&self, _ctx: &mut ServerCtx<'_>, _trigger: &TriggerEvent) {}

    /// Interest management (a stub for now): may `player` receive replicated entity
    /// `entity`? Default: yes. Return `false` to hide it from that player (it is despawned
    /// on their client). Called per (entity, player) on snapshot ticks; keep it cheap.
    fn is_relevant(&self, _world: &World, _entity: Entity, _player: u32) -> bool {
        true
    }
}

/// The engine's built-in replicated types plus `plugins`' (what a server and its clients
/// agree on in the handshake).
#[must_use]
pub fn replica_registry_with(plugins: &[Arc<dyn GamePlugin>]) -> ReplicaRegistry {
    let mut registry = ReplicaRegistry::new();
    crate::rules::register_builtin_replicated(&mut registry);
    for p in plugins {
        p.register_replicated(&mut registry);
    }
    registry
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

/// The installed game's plugins (empty without a game).
#[must_use]
pub fn plugins() -> Vec<Arc<dyn GamePlugin>> {
    installed().map_or_else(Vec::new, |g| g.plugins.clone())
}

/// The installed game's replicated types (the built-ins without a game).
#[must_use]
pub fn replica_registry() -> ReplicaRegistry {
    replica_registry_with(&plugins())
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
