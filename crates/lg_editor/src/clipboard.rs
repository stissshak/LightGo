//! Copy / paste of entities, through the OS clipboard as **scene JSON**.
//!
//! Ctrl+C writes the selection as a small scene document (`lightgo.scene`, no resources):
//! plain entities with their components, prefab instances as records *with their
//! overrides* (`lg_command::multi::export_ids`, the same export `duplicate` uses). Ctrl+V
//! imports it with fresh ids and free names, as one undo step.
//!
//! Why plain scene JSON and not a private format? It is already versioned and migrated,
//! it pastes into another scene (File > Open in between), into another editor window, or
//! into a text editor as a valid scene file, and an LLM can read and write it (MCP
//! `import_scene` takes the same document). The editor also keeps the last copied text
//! itself, so Edit > Paste works where the OS clipboard does not (no clipboard manager,
//! a headless test).

use lg_command::{Command, CommandError, Scene};
use lg_ecs::World;
use lg_reflect::ReflectWorldExt;

/// The selection `ids` as clipboard text (pretty scene JSON). Members of a selected
/// instance come along with their root.
///
/// # Errors
/// No type registry, or an instance whose prefab cannot be read.
pub fn copy_text(world: &mut World, ids: &[u64]) -> Result<String, CommandError> {
    let reg = world.registry().cloned().ok_or(CommandError::NoRegistry)?;
    let scene = lg_command::multi::export_ids(world, &reg, ids)?;
    Ok(scene.to_json())
}

/// The `import_scene` that pastes `text` into `world`: fresh ids, names made unique
/// against what `world` already has. Resources in the text are dropped (pasting a few
/// crates must not overwrite the level's sky).
///
/// # Errors
/// The text is not a LightGo scene (message for the status bar).
pub fn paste_command(world: &World, text: &str) -> Result<Command, String> {
    let mut scene = Scene::from_json(text.trim())
        .map_err(|e| format!("the clipboard has no LightGo entities ({e})"))?;
    scene.resources = lg_reflect::Map::new();
    if scene.entities.is_empty() && scene.instances.is_empty() {
        return Err("the clipboard scene has no entities".into());
    }
    lg_command::multi::prepare_copies(world, &mut scene, lg_math::Vec3::ZERO);
    Ok(Command::ImportScene {
        scene,
        keep_ids: false,
    })
}

/// The new top-level ids from a paste's response (plain entities and instance roots).
#[must_use]
pub fn pasted_ids(response: &lg_command::Response) -> Vec<u64> {
    match response {
        lg_command::Response::Batch { results } => lg_command::multi::top_level_spawned(results),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_command::{History, PrefabLibrary};
    use lg_math::{Transform, Vec3};
    use serde_json::json;

    fn world() -> World {
        let mut w = World::new();
        lg_engine::reflect::register_world_types(&mut w);
        let mut lib = PrefabLibrary::in_memory();
        lib.insert(
            "prefabs/post.prefab.json",
            lg_command::Prefab::from_json(
                &json!({"format": "lightgo.prefab", "format_version": 1, "entities": [
                    {"id": 1, "name": "base", "components": {"Transform": {}}},
                    {"id": 2, "name": "lamp", "components": {"Transform": {"translation": [0, 3, 0]},
                        "MaterialOverride": {"base_color": [1, 1, 1, 1]}}}]})
                .to_string(),
            )
            .unwrap(),
        )
        .unwrap();
        w.insert_resource(lib);
        w
    }

    fn run(h: &mut History, w: &mut World, v: serde_json::Value) -> lg_command::Response {
        h.execute(w, &Command::from_json(&v.to_string()).unwrap())
            .unwrap()
    }

    /// Copy two entities (one an instance with an override) from one world, paste into
    /// another twice: names stay unique, the override survives, one undo per paste.
    #[test]
    fn copy_paste_round_trip_between_worlds() {
        let mut a = world();
        let mut h = History::new();
        run(
            &mut h,
            &mut a,
            json!({"op": "spawn", "name": "crate", "components": {"Transform": {"translation": [1, 2, 3]}}}),
        );
        run(
            &mut h,
            &mut a,
            json!({"op": "instantiate_prefab", "prefab": "prefabs/post.prefab.json", "name": "post"}),
        );
        run(
            &mut h,
            &mut a,
            json!({"op": "set_field", "entity": "post/lamp", "component": "MaterialOverride",
                   "path": "base_color", "value": [0, 1, 0, 1]}),
        );
        let ids: Vec<u64> = ["crate", "post", "post/lamp"]
            .iter()
            .map(|n| {
                lg_command::identity::id_of(&a, lg_command::identity::find_by_name(&a, n)[0])
                    .unwrap()
            })
            .collect();
        let text = copy_text(&mut a, &ids).unwrap();
        assert!(text.contains("\"overrides\""), "{text}");

        let mut b = world();
        let mut hb = History::new();
        for round in 0..2 {
            let cmd = paste_command(&b, &text).unwrap();
            let r = hb.execute(&mut b, &cmd).unwrap();
            assert_eq!(
                pasted_ids(&r).len(),
                2,
                "crate + instance root, round {round}"
            );
        }
        for n in ["crate", "crate_2", "post", "post_2", "post_2/lamp"] {
            assert_eq!(lg_command::identity::find_by_name(&b, n).len(), 1, "{n}");
        }
        let lamp = lg_command::identity::find_by_name(&b, "post_2/lamp")[0];
        let color = b
            .get::<lg_engine::MaterialOverride>(lamp)
            .unwrap()
            .base_color;
        assert_eq!(color.y, 1.0);
        assert_eq!(color.x, 0.0, "the override was pasted");
        let c = lg_command::identity::find_by_name(&b, "crate_2")[0];
        assert_eq!(
            b.get::<Transform>(c).unwrap().translation,
            Vec3::new(1.0, 2.0, 3.0),
            "pasted in place"
        );
        hb.undo(&mut b).unwrap();
        assert!(lg_command::identity::find_by_name(&b, "crate_2").is_empty());
        assert_eq!(lg_command::identity::find_by_name(&b, "crate").len(), 1);
    }

    #[test]
    fn junk_on_the_clipboard_is_explained() {
        let w = world();
        assert!(
            paste_command(&w, "hello")
                .unwrap_err()
                .contains("no LightGo")
        );
        let empty = Scene::new(Vec::new()).to_json();
        assert!(
            paste_command(&w, &empty)
                .unwrap_err()
                .contains("no entities")
        );
    }
}
