//! {{NAME}}: a game made with the LightGo engine.
//!
//! ```sh
//! cargo run                       # play (offline: the server's rules run in-process)
//! cargo run -- editor             # edit scenes/main.json (Ctrl+S saves it)
//! cargo run -- server             # headless dedicated server, UDP port 27015
//! cargo run -- --connect 127.0.0.1:27015   # play on that server
//! ```
//!
//! The whole game is [`game`]: data (name, folder, first level, `weapons.json`,
//! `mode.json`) plus plugins (code). The engine's guides: `docs/learn/21-game-projects.md`
//! (projects) and `docs/learn/24-gameplay-framework.md` (weapons, server hooks, modes).
//!
//! Rules files (plain JSON, read at start; the server sends them to every client):
//! - `weapons.json`: the weapons (damage, fire rate, recoil, rockets, ammo, sounds).
//! - `mode.json`: the game mode: deathmatch, first to 20 (`"teams": 2` makes it team
//!   deathmatch).

use lightgo::prelude::*;

/// A component of this game: turns its entity around the vertical axis. Because
/// [`SpinPlugin`] registers it, the editor shows it (inspector, Add Component), MCP
/// tools can set it, and scene files save it (see `scenes/main.json`, entity "beacon").
///
/// The `///` comments become the docs tools show for the type and its fields.
#[derive(Debug, Clone, PartialEq, Reflect)]
#[reflect(default)]
pub struct Spinner {
    /// Turn speed in degrees per second (negative: clockwise seen from above).
    #[reflect(range(-720.0, 720.0))]
    pub degrees_per_second: f32,
}

// `#[reflect(default)]` lets a scene or tool give only some fields; the rest come from
// here.
impl Default for Spinner {
    fn default() -> Self {
        Self {
            degrees_per_second: 45.0,
        }
    }
}

/// This game's code, plugged into the engine.
struct SpinPlugin;

impl GamePlugin for SpinPlugin {
    fn name(&self) -> &str {
        "spin"
    }

    fn register_types(&self, registry: &mut TypeRegistry) {
        registry.register::<Spinner>();
    }

    /// Every rendered frame, on the client (and the editor's Play mode). Presentation
    /// only: the server never runs it, so spin decorations, not walls players collide
    /// with (the beacon has no `BoxCollider`).
    fn update(&self, world: &mut World, dt: f32) {
        for (transform, spinner) in world.query::<(&mut Transform, &Spinner)>() {
            let turn = Quat::from_rotation_y(spinner.degrees_per_second.to_radians() * dt);
            transform.rotation = (turn * transform.rotation).normalize();
        }
    }
}

/// A server rule of this game: stepping on a jump pad is worth 5 points (the
/// `jump_pad` entity in `scenes/main.json`).
///
/// Server hooks (`on_*`) run only on the server, inside its 64 Hz tick, and never in
/// client prediction: the score reaches every client through the replicated scoreboard
/// (Tab). Like all simulation code they must be deterministic (no wall clock, no
/// unseeded randomness).
struct PadPoints;

impl GamePlugin for PadPoints {
    fn name(&self) -> &str {
        "pad points"
    }

    fn on_trigger(&self, ctx: &mut ServerCtx<'_>, trigger: &TriggerEvent) {
        if trigger.kind == TriggerKind::JumpPad {
            ctx.add_score(trigger.player, 5);
        }
    }
}

/// The game: what the engine needs to know about it.
fn game() -> anyhow::Result<Game> {
    // `env!("CARGO_MANIFEST_DIR")` is this folder (where Cargo.toml is), baked in at
    // compile time: the engine looks for `scenes/` and `assets/` here first, then in the
    // engine's own folder (default meshes and sounds).
    Ok(Game::new("{{NAME}}", env!("CARGO_MANIFEST_DIR"))
        .with_default_level("scenes/main.json")
        .with_weapons_file("weapons.json")?
        // Deathmatch or team deathmatch, from the file (`lightgo::lg_fpskit`).
        .with_mode_file("mode.json")?
        .with_plugin(PadPoints)
        .with_plugin(SpinPlugin))
}

fn main() -> anyhow::Result<()> {
    // `client` (default), `server` or `editor`, picked from the command line.
    lightgo::run(game()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightgo::lg_reflect::ReflectWorldExt;

    /// The first level loads with the engine's and this game's components (headless: no
    /// window or GPU needed).
    #[test]
    fn main_scene_loads() {
        let mut world = World::new();
        lightgo::lg_engine::reflect::register_world_types(&mut world);
        game().unwrap().register_types(world.registry_mut());
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/scenes/main.json");
        let text = std::fs::read_to_string(path).expect("scenes/main.json");
        let scene = lightgo::lg_command::Scene::from_json(&text).expect("a scene file");
        // The scene places prefabs (`prefabs/`): read them from this folder.
        world.insert_resource(lightgo::lg_command::PrefabLibrary::new(
            lightgo::lg_command::ScenePaths::new(env!("CARGO_MANIFEST_DIR")),
        ));
        lightgo::lg_command::load_scene(&mut world, &scene).expect("every component known");
        assert_eq!(world.query::<&Spinner>().count(), 1);
    }

    /// The rules files load: two weapons, deathmatch, and this game's plugins.
    #[test]
    fn rules_files_load() {
        let game = game().unwrap();
        assert_eq!(game.weapons.len(), 2);
        let names: Vec<&str> = game.plugins.iter().map(|p| p.name()).collect();
        assert_eq!(names, ["Deathmatch", "pad points", "spin"]);
    }
}
