//! A tiny REPL over the Command API: type one JSON command per line, get the JSON reply.
//!
//! ```text
//! cargo run -p lg_command --example cli
//! > {"op": "list_entities"}
//! > {"op": "set_field", "entity": "Crate", "component": "Transform", "path": "translation.y", "value": 3}
//! > {"op": "undo"}
//! ```
//!
//! Also: `help`, `save <file>`, `load <file>`, `quit`. Works with pipes too:
//! `echo '{"op":"list_component_types"}' | cargo run -p lg_command --example cli`.
//!
//! This is exactly what an MCP server will do, minus the transport: text in,
//! `History::execute_json`, text out.

use std::io::{BufRead, Write};

use lg_command::{History, scene};
use lg_ecs::World;
use lg_engine::{Camera, MoveConfig, reflect::register_world_types, spawn_player};
use lg_math::Vec3;

const HELP: &str = r#"One JSON command per line. Examples:
  {"op": "list_entities"}
  {"op": "list_entities", "filter": {"with": ["Camera"]}, "include_values": true}
  {"op": "get_entity", "entity": "Crate"}
  {"op": "list_component_types"}
  {"op": "describe_type", "component": "Camera", "path": "fov_y"}
  {"op": "spawn", "name": "Box", "components": {"Transform": {"translation": [0, 1, 0]}}}
  {"op": "set_field", "entity": "Box", "component": "Transform", "path": "translation.x", "value": 4}
  {"op": "set_component", "entity": "Box", "component": "Transform", "value": {"scale": [2, 2, 2]}}
  {"op": "add_component", "entity": "Box", "component": "Camera", "value": {"fov_y": 1.2}}
  {"op": "remove_component", "entity": "Box", "component": "Camera"}
  {"op": "rename", "entity": "Box", "name": "BigBox"}
  {"op": "despawn", "entity": "BigBox"}
  {"op": "batch", "commands": [{"op": "spawn", "name": "A"}, {"op": "spawn", "name": "B"}]}
  {"op": "undo"}    {"op": "redo"}
  {"op": "export_scene"}
  {"op": "list_resources"}
  {"op": "set_resource", "resource": "MoveConfig", "path": "gravity", "value": 15}
  {"op": "set_field", "entity": "Lamp", "component": "Transform", "path": "rotation", "value": {"yaw_pitch_roll_deg": [90, 0, 0]}}
Other: help, save <file>, load <file>, quit"#;

fn demo_world() -> World {
    let mut world = World::new();
    register_world_types(&mut world);
    world.insert_resource(MoveConfig::default());
    let mut h = History::new();
    // Built with commands, like a tool would.
    for json in [
        r#"{"op": "spawn", "name": "Ground", "components": {"Transform": {"scale": [50, 1, 50]}}}"#,
        r#"{"op": "spawn", "name": "Crate", "components": {"Transform": {"translation": [2, 0.5, -3]}}}"#,
        r#"{"op": "spawn", "name": "Lamp", "components": {"Transform": {"translation": [0, 4, 0], "rotation": [0, 0.3826834, 0, 0.9238795]}}}"#,
    ] {
        let reply = h.execute_json(&mut world, json);
        assert!(!reply.contains("\"error\""), "{reply}");
    }
    // And a player spawned by game code (it gets an id on the first command).
    let player = spawn_player(
        &mut world,
        1,
        Vec3::new(0.0, 0.0, 5.0),
        &MoveConfig::default(),
    );
    world.insert(player, Camera::default());
    world
}

fn main() {
    let mut world = demo_world();
    let mut history = History::new();
    let stdin = std::io::stdin();
    let interactive = std::env::args().all(|a| a != "--quiet");
    if interactive {
        eprintln!("LightGo command REPL. Type `help` for examples, `quit` to exit.");
    }
    let mut out = std::io::stdout();
    loop {
        if interactive {
            eprint!("> ");
            let _ = std::io::stderr().flush();
        }
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            break; // EOF
        }
        let line = line.trim();
        let reply = match line.split_once(' ').unwrap_or((line, "")) {
            ("", _) => continue,
            ("quit" | "exit", _) => break,
            ("help", _) => {
                println!("{HELP}");
                continue;
            }
            ("save", path) => match scene::save_scene_file(&mut world, path.trim()) {
                Ok(()) => serde_json::json!({"result": "saved", "path": path.trim()}).to_string(),
                Err(e) => e.to_json().to_string(),
            },
            ("load", path) => {
                // Loading replaces the world (keeping the registry), like opening a file.
                let mut fresh = World::new();
                register_world_types(&mut fresh);
                match scene::load_scene_file(&mut fresh, path.trim()) {
                    Ok(ids) => {
                        world = fresh;
                        history.clear();
                        serde_json::json!({"result": "loaded", "ids": ids}).to_string()
                    }
                    Err(e) => e.to_json().to_string(),
                }
            }
            _ => history.execute_json(&mut world, line),
        };
        let _ = writeln!(out, "{reply}");
        let events = history.drain_events();
        if !events.is_empty() && interactive {
            eprintln!(
                "events: {}",
                serde_json::to_string(&events).unwrap_or_default()
            );
        }
    }
}
