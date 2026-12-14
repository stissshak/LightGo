//! {{NAME}}: a game made with the LightGo engine.
//!
//! ```sh
//! cargo run                       # play (offline: the server's rules run in-process)
//! cargo run -- editor             # edit scenes/main.json (Ctrl+S saves it)
//! cargo run -- server             # headless dedicated server, UDP port 27015
//! cargo run -- --connect 127.0.0.1:27015   # play on that server
//! ```
//!
//! The whole game is [`game`]: data (name, folder, first level) plus plugins (code). The
//! engine's guide to all of this: `docs/learn/21-game-projects.md` in the engine.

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

/// The game: what the engine needs to know about it.
fn game() -> Game {
    // `env!("CARGO_MANIFEST_DIR")` is this folder (where Cargo.toml is), baked in at
    // compile time: the engine looks for `scenes/` and `assets/` here first, then in the
    // engine's own folder (default meshes and sounds).
    Game::new("{{NAME}}", env!("CARGO_MANIFEST_DIR"))
        .with_default_level("scenes/main.json")
        .with_plugin(SpinPlugin)
}

fn main() -> anyhow::Result<()> {
    // `client` (default), `server` or `editor`, picked from the command line.
    lightgo::run(game())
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
        game().register_types(world.registry_mut());
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/scenes/main.json");
        let text = std::fs::read_to_string(path).expect("scenes/main.json");
        let scene = lightgo::lg_command::Scene::from_json(&text).expect("a scene file");
        lightgo::lg_command::load_scene(&mut world, &scene).expect("every component known");
        assert_eq!(world.query::<&Spinner>().count(), 1);
    }
}
