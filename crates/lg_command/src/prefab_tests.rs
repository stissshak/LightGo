//! Tests: scene migrations, prefab instances, overrides, refresh, nesting, cycles, ids,
//! and undo/redo of every prefab command.

use std::path::PathBuf;

use lg_ecs::World;
use lg_engine::reflect::register_world_types;
use lg_math::{Transform, Vec3};
use lg_reflect::Value;
use serde_json::json;

use crate::identity::{find_by_id, find_by_name};
use crate::prefab::{
    self, PREFAB_SUFFIX, Prefab, PrefabLibrary, PrefabSource, derived_id, nested_key,
};
use crate::scene::{SCENE_FORMAT_VERSION, migrate_scene_json};
use crate::{EntityFilter, History, Scene, ScenePaths, load_scene, save_scene};

const PILLAR: &str = "prefabs/pillar.prefab.json";

/// base (root) + shaft + cap, the cap tinted grey.
fn pillar() -> Prefab {
    Prefab::from_json(
        &json!({
            "format": "lightgo.prefab", "format_version": 1,
            "entities": [
                {"id": 1, "name": "base", "components": {
                    "Transform": {"scale": [1, 0.2, 1]},
                    "StaticMesh": {"mesh": "crate_cube/0"},
                    "BoxCollider": {}}},
                {"id": 2, "name": "shaft", "components": {
                    "Transform": {"translation": [0, 1.5, 0], "scale": [0.5, 3, 0.5]},
                    "StaticMesh": {"mesh": "crate_cube/0"}}},
                {"id": 3, "name": "cap", "components": {
                    "Transform": {"translation": [0, 3.1, 0], "scale": [1, 0.2, 1]},
                    "StaticMesh": {"mesh": "crate_cube/0"},
                    "MaterialOverride": {"base_color": [0.5, 0.5, 0.5, 1]}}}
            ]
        })
        .to_string(),
    )
    .unwrap()
}

fn world_with(lib: PrefabLibrary) -> World {
    let mut w = World::new();
    register_world_types(&mut w);
    w.insert_resource(lib);
    w
}

fn mem_world() -> World {
    let mut lib = PrefabLibrary::in_memory();
    lib.insert(PILLAR, pillar()).unwrap();
    world_with(lib)
}

fn exec(h: &mut History, w: &mut World, v: serde_json::Value) -> serde_json::Value {
    h.execute_value(w, &v)
        .unwrap_or_else(|e| panic!("{e}\n  for {v}"))
}

fn get(h: &mut History, w: &mut World, entity: &str, component: &str, path: &str) -> Value {
    let r = exec(
        h,
        w,
        json!({"op": "get_field", "entity": entity, "component": component, "path": path}),
    );
    Value::from_json(&r["value"])
}

fn f(v: &Value) -> f64 {
    v.as_f64().unwrap()
}

fn snapshot(w: &mut World) -> Scene {
    save_scene(w, &EntityFilter::default()).unwrap()
}

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("lg_prefab_{tag}_{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(root.join("prefabs")).unwrap();
    std::fs::create_dir_all(root.join("scenes")).unwrap();
    root
}

// ---- scene format versions -----------------------------------------------------------------

#[test]
fn v1_scenes_migrate_to_the_current_version() {
    let mut doc = json!({"format": "lightgo.scene", "version": 1, "entities": [
        {"id": 1, "name": "a", "components": {"Transform": {}}}]});
    assert_eq!(migrate_scene_json(&mut doc).unwrap(), 1);
    assert_eq!(doc["format_version"], SCENE_FORMAT_VERSION);
    assert!(doc.get("version").is_none());
    let scene = Scene::try_from(json!({"format": "lightgo.scene", "version": 1,
        "entities": []}))
    .unwrap();
    assert_eq!(scene.format_version, SCENE_FORMAT_VERSION);
    // Saving writes the latest version, which loads unchanged.
    let text = scene.to_json();
    assert!(text.contains("\"format_version\": 2") && !text.contains("\"version\""));
    assert_eq!(Scene::from_json(&text).unwrap(), scene);
    // `import_scene` accepts old documents too (migration inside Deserialize).
    let mut w = mem_world();
    let mut h = History::new();
    exec(
        &mut h,
        &mut w,
        json!({"op": "import_scene", "scene": {"format": "lightgo.scene", "version": 1,
            "entities": [{"id": 4, "name": "x", "components": {"Transform": {}}}]}}),
    );
    assert!(find_by_id(&w, 4).is_some());
}

#[test]
fn every_checked_in_scene_loads_migrates_and_round_trips() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let files: Vec<PathBuf> = std::fs::read_dir(root.join("scenes"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    // (The template's scene uses its game's own types: `apps/lightgo-cli` tests it.)
    assert!(files.len() >= 4, "{files:?}");
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let scene = Scene::from_json(&text).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        assert_eq!(scene.format_version, SCENE_FORMAT_VERSION);
        // Prefabs these scenes use come from their project's prefabs/ folder.
        let project = file.parent().unwrap().parent().unwrap().to_path_buf();
        let mut w = world_with(PrefabLibrary::new(ScenePaths::new(&project)));
        load_scene(&mut w, &scene).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        let saved = snapshot(&mut w);
        assert_eq!(
            saved.entities.len(),
            scene.entities.len(),
            "{}",
            file.display()
        );
        assert_eq!(
            saved.instances.len(),
            scene.instances.len(),
            "{}",
            file.display()
        );
        // Saved (latest version) -> loaded -> saved again: identical text.
        let mut w2 = world_with(PrefabLibrary::new(ScenePaths::new(&project)));
        load_scene(&mut w2, &Scene::from_json(&saved.to_json()).unwrap()).unwrap();
        assert_eq!(
            snapshot(&mut w2).to_json(),
            saved.to_json(),
            "{}",
            file.display()
        );
    }
}

// ---- instances ---------------------------------------------------------------------------------

#[test]
fn instances_have_deterministic_ids_names_and_world_transforms() {
    let mut w = mem_world();
    let mut h = History::new();
    let r = exec(
        &mut h,
        &mut w,
        json!({"op": "instantiate_prefab", "prefab": PILLAR,
               "transform": {"translation": [10, 0, 0], "rotation": {"yaw_pitch_roll_deg": [90, 0, 0]}}}),
    );
    assert_eq!(r["result"], "instantiated");
    assert_eq!(r["name"], "pillar_1");
    let id = r["id"].as_u64().unwrap();
    assert_eq!(
        r["members"],
        json!([derived_id(id, 2), derived_id(id, 3)]),
        "members are instance << 32 | prefab id"
    );
    assert!(derived_id(id, 3) < (1 << 53), "exact in JavaScript clients");
    // Names: root = instance, members = instance/name.
    let cap_y = get(&mut h, &mut w, "pillar_1/cap", "Transform", "translation.y");
    assert!((f(&cap_y) - 3.1).abs() < 1e-5);
    // Rotated 90 degrees about Y: the shaft's local +Y offset stays +Y; x stays at 10.
    let shaft_x = get(
        &mut h,
        &mut w,
        "pillar_1/shaft",
        "Transform",
        "translation.x",
    );
    assert!((f(&shaft_x) - 10.0).abs() < 1e-5);
    // The second gets the next name.
    let r2 = exec(
        &mut h,
        &mut w,
        json!({"op": "instantiate_prefab", "prefab": PILLAR}),
    );
    assert_eq!(r2["name"], "pillar_2");
    // The same scene loads with the same ids in a fresh world.
    let scene = snapshot(&mut w);
    assert_eq!(scene.instances.len(), 2);
    assert!(scene.entities.is_empty(), "instances are saved collapsed");
    let mut w2 = mem_world();
    load_scene(&mut w2, &scene).unwrap();
    assert!(find_by_id(&w2, derived_id(id, 3)).is_some());
    assert_eq!(snapshot(&mut w2), scene);
    // Undo removes the whole instance, redo brings it back with the same ids.
    h.undo(&mut w).unwrap();
    h.undo(&mut w).unwrap();
    assert_eq!(w.len(), 0);
    h.redo(&mut w).unwrap();
    assert!(find_by_id(&w, derived_id(id, 2)).is_some());
}

#[test]
fn overrides_are_saved_reverted_and_survive_a_prefab_edit() {
    let mut w = mem_world();
    let mut h = History::new();
    for i in 0..8 {
        exec(
            &mut h,
            &mut w,
            json!({"op": "instantiate_prefab", "prefab": PILLAR,
                   "transform": {"translation": [f64::from(i) * 4.0, 0, 0]}}),
        );
    }
    // Override: pillar_3's cap is red, and pillar_3 lost its base collider.
    exec(
        &mut h,
        &mut w,
        json!({"op": "set_field", "entity": "pillar_3/cap", "component": "MaterialOverride",
               "path": "base_color", "value": [1, 0, 0, 1]}),
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "remove_component", "entity": "pillar_3", "component": "BoxCollider"}),
    );
    let inst = exec(
        &mut h,
        &mut w,
        json!({"op": "get_instance", "entity": "pillar_3/cap"}),
    );
    let overrides = inst["instance"]["overrides"].as_array().unwrap();
    assert_eq!(overrides.len(), 1, "{inst}");
    assert_eq!(overrides[0]["entity"], 3);
    assert_eq!(overrides[0]["path"], "base_color");
    assert_eq!(inst["instance"]["removed"][0]["component"], "BoxCollider");
    // Other instances: pristine (transform round trips do not create overrides).
    let p1 = exec(
        &mut h,
        &mut w,
        json!({"op": "get_instance", "entity": "pillar_1"}),
    );
    assert!(p1["instance"].get("overrides").is_none(), "{p1}");

    // Edit the prefab once: taller shaft, blue caps.
    let mut doc = pillar();
    doc.entities[1].components.insert(
        "Transform",
        Value::from_json(&json!({"translation": [0, 2, 0], "scale": [0.5, 4, 0.5]})),
    );
    doc.entities[2].components.insert(
        "MaterialOverride",
        Value::from_json(&json!({"base_color": [0, 0, 1, 1]})),
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "save_prefab", "path": PILLAR, "prefab": serde_json::to_value(&doc).unwrap()}),
    );
    for i in 1..=8 {
        let shaft = format!("pillar_{i}/shaft");
        assert!((f(&get(&mut h, &mut w, &shaft, "Transform", "scale.y")) - 4.0).abs() < 1e-5);
        assert!(
            (f(&get(&mut h, &mut w, &shaft, "Transform", "translation.x"))
                - (f64::from(i) - 1.0) * 4.0)
                .abs()
                < 1e-4
        );
        let cap = format!("pillar_{i}/cap");
        let red = f(&get(
            &mut h,
            &mut w,
            &cap,
            "MaterialOverride",
            "base_color.x",
        ));
        assert_eq!(red, if i == 3 { 1.0 } else { 0.0 }, "pillar_{i}");
    }
    assert!(
        exec(
            &mut h,
            &mut w,
            json!({"op": "get_entity", "entity": "pillar_3"})
        )["entity"]["components"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c != "BoxCollider"),
        "the removed component stays removed"
    );
    // Undo the prefab edit: everything back, overrides intact.
    exec(&mut h, &mut w, json!({"op": "undo"}));
    assert!(
        (f(&get(
            &mut h,
            &mut w,
            "pillar_5/shaft",
            "Transform",
            "scale.y"
        )) - 3.0)
            .abs()
            < 1e-5
    );
    assert_eq!(
        f(&get(
            &mut h,
            &mut w,
            "pillar_3/cap",
            "MaterialOverride",
            "base_color.x"
        )),
        1.0
    );
    exec(&mut h, &mut w, json!({"op": "redo"}));
    assert!(
        (f(&get(
            &mut h,
            &mut w,
            "pillar_5/shaft",
            "Transform",
            "scale.y"
        )) - 4.0)
            .abs()
            < 1e-5
    );

    // revert_override of one field, undoable.
    exec(
        &mut h,
        &mut w,
        json!({"op": "revert_override", "entity": "pillar_3/cap", "component": "MaterialOverride", "path": "base_color"}),
    );
    assert_eq!(
        f(&get(
            &mut h,
            &mut w,
            "pillar_3/cap",
            "MaterialOverride",
            "base_color.x"
        )),
        0.0
    );
    exec(&mut h, &mut w, json!({"op": "undo"}));
    assert_eq!(
        f(&get(
            &mut h,
            &mut w,
            "pillar_3/cap",
            "MaterialOverride",
            "base_color.x"
        )),
        1.0
    );
    // Revert the whole instance: collider back, cap blue.
    exec(
        &mut h,
        &mut w,
        json!({"op": "revert_override", "entity": "pillar_3"}),
    );
    let p3 = exec(
        &mut h,
        &mut w,
        json!({"op": "get_instance", "entity": "pillar_3"}),
    );
    assert!(
        p3["instance"].get("overrides").is_none() && p3["instance"].get("removed").is_none(),
        "{p3}"
    );
    exec(&mut h, &mut w, json!({"op": "undo"}));
    let p3 = exec(
        &mut h,
        &mut w,
        json!({"op": "get_instance", "entity": "pillar_3"}),
    );
    assert_eq!(p3["instance"]["overrides"].as_array().unwrap().len(), 1);
}

#[test]
fn moving_the_root_moves_the_instance_and_undo_restores_it() {
    let mut w = mem_world();
    let mut h = History::new();
    exec(
        &mut h,
        &mut w,
        json!({"op": "instantiate_prefab", "prefab": PILLAR}),
    );
    let before = snapshot(&mut w);
    exec(
        &mut h,
        &mut w,
        json!({"op": "set_field", "entity": "pillar_1", "component": "Transform", "path": "translation", "value": [5, 1, -2]}),
    );
    let cap = get(&mut h, &mut w, "pillar_1/cap", "Transform", "translation");
    let cap: Vec3 = lg_reflect::Reflect::from_value(&cap).unwrap();
    assert!((cap - Vec3::new(5.0, 4.1, -2.0)).length() < 1e-5, "{cap}");
    let inst = exec(
        &mut h,
        &mut w,
        json!({"op": "get_instance", "entity": "pillar_1"}),
    );
    assert!(
        inst["instance"].get("overrides").is_none(),
        "moving is placement, not overrides: {inst}"
    );
    exec(&mut h, &mut w, json!({"op": "undo"}));
    assert_eq!(snapshot(&mut w), before);
}

#[test]
fn apply_overrides_updates_the_prefab_and_other_instances_keep_theirs() {
    let mut w = mem_world();
    let mut h = History::new();
    for _ in 0..3 {
        exec(
            &mut h,
            &mut w,
            json!({"op": "instantiate_prefab", "prefab": PILLAR}),
        );
    }
    // pillar_2 keeps its own cap color; pillar_1 changes its shaft and gets applied.
    exec(
        &mut h,
        &mut w,
        json!({"op": "set_field", "entity": "pillar_2/cap", "component": "MaterialOverride", "path": "base_color", "value": [0, 1, 0, 1]}),
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "set_field", "entity": "pillar_1/shaft", "component": "Transform", "path": "scale.y", "value": 6}),
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "add_component", "entity": "pillar_1/cap", "component": "PointLight", "value": {}}),
    );
    let before = snapshot(&mut w);
    exec(
        &mut h,
        &mut w,
        json!({"op": "apply_overrides_to_prefab", "entity": "pillar_1/shaft"}),
    );
    let doc = exec(&mut h, &mut w, json!({"op": "get_prefab", "path": PILLAR}));
    assert_eq!(
        doc["prefab"]["entities"][1]["components"]["Transform"]["scale"]["y"],
        6.0
    );
    assert!(
        doc["prefab"]["entities"][2]["components"]
            .get("PointLight")
            .is_some()
    );
    for i in 1..=3 {
        let s = f(&get(
            &mut h,
            &mut w,
            &format!("pillar_{i}/shaft"),
            "Transform",
            "scale.y",
        ));
        assert!((s - 6.0).abs() < 1e-5, "pillar_{i}");
    }
    assert_eq!(
        f(&get(
            &mut h,
            &mut w,
            "pillar_2/cap",
            "MaterialOverride",
            "base_color.y"
        )),
        1.0
    );
    let p1 = exec(
        &mut h,
        &mut w,
        json!({"op": "get_instance", "entity": "pillar_1"}),
    );
    assert!(
        p1["instance"].get("overrides").is_none() && p1["instance"].get("added").is_none(),
        "{p1}"
    );
    // Undo: prefab and every instance as before.
    exec(&mut h, &mut w, json!({"op": "undo"}));
    let doc = exec(&mut h, &mut w, json!({"op": "get_prefab", "path": PILLAR}));
    assert_eq!(
        doc["prefab"],
        serde_json::to_value(pillar()).unwrap(),
        "the original document, as written"
    );
    assert_eq!(snapshot(&mut w), before);
    exec(&mut h, &mut w, json!({"op": "redo"}));
    assert!(
        (f(&get(
            &mut h,
            &mut w,
            "pillar_3/shaft",
            "Transform",
            "scale.y"
        )) - 6.0)
            .abs()
            < 1e-5
    );
}

#[test]
fn create_prefab_from_entities_and_unpack_are_undoable() {
    let root = temp_root("create");
    let mut w = world_with(PrefabLibrary::new(ScenePaths::new(&root)));
    let mut h = History::new();
    exec(
        &mut h,
        &mut w,
        json!({"op": "spawn", "name": "lamp_post", "components": {
        "Transform": {"translation": [3, 0, 3]}, "StaticMesh": {"mesh": "pole"}}}),
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "spawn", "name": "lamp", "components": {
        "Transform": {"translation": [3, 2, 3]}, "PointLight": {}}}),
    );
    let before = snapshot(&mut w);
    let r = exec(
        &mut h,
        &mut w,
        json!({"op": "create_prefab_from_entities", "entities": ["lamp_post", "lamp"],
               "path": "prefabs/lamp.prefab.json"}),
    );
    assert_eq!(r["name"], "lamp_post");
    let id = r["id"].as_u64().unwrap();
    assert_eq!(id, 1, "the root keeps its id");
    let text = std::fs::read_to_string(root.join("prefabs/lamp.prefab.json")).unwrap();
    let doc = Prefab::from_json(&text).unwrap();
    // Prefab space is centered on the root.
    let lamp_t: Transform =
        lg_reflect::Reflect::from_value(doc.entities[1].components.get("Transform").unwrap())
            .unwrap();
    assert!((lamp_t.translation - Vec3::new(0.0, 2.0, 0.0)).length() < 1e-5);
    // In the world nothing moved.
    let y = get(
        &mut h,
        &mut w,
        "lamp_post/lamp",
        "Transform",
        "translation.x",
    );
    assert!((f(&y) - 3.0).abs() < 1e-5);
    // Again with the same path: refused.
    let again = h.execute_value(&mut w, &json!({"op": "create_prefab_from_entities", "entities": ["lamp_post"], "path": "prefabs/lamp.prefab.json"}));
    assert!(again.unwrap_err().to_string().contains("already exists"));
    // Unpack: plain entities, same ids.
    exec(
        &mut h,
        &mut w,
        json!({"op": "unpack_prefab", "entity": "lamp_post/lamp"}),
    );
    assert!(snapshot(&mut w).instances.is_empty());
    assert!(find_by_id(&w, derived_id(1, 2)).is_some());
    exec(&mut h, &mut w, json!({"op": "undo"}));
    assert_eq!(snapshot(&mut w).instances.len(), 1);
    // Undo the creation: the original entities (the file stays).
    exec(&mut h, &mut w, json!({"op": "undo"}));
    assert_eq!(snapshot(&mut w), before);
    exec(&mut h, &mut w, json!({"op": "redo"}));
    assert_eq!(snapshot(&mut w).instances.len(), 1);
    let listed = exec(&mut h, &mut w, json!({"op": "list_prefabs"}));
    assert_eq!(
        listed["prefabs"],
        json!([{"path": "prefabs/lamp.prefab.json", "instances": 1}])
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn nested_prefabs_flatten_and_cycles_are_refused() {
    let mut lib = PrefabLibrary::in_memory();
    lib.insert(PILLAR, pillar()).unwrap();
    // A gate: a beam root plus two nested pillars.
    let gate = Prefab::from_json(
        &json!({"format": "lightgo.prefab", "format_version": 1,
            "entities": [{"id": 1, "name": "beam", "components": {"Transform": {"translation": [0, 4, 0]}}}],
            "instances": [
                {"id": 2, "name": "left", "prefab": PILLAR, "transform": {"translation": [-2, 0, 0]}},
                {"id": 3, "name": "right", "prefab": PILLAR, "transform": {"translation": [2, 0, 0]},
                 "overrides": [{"entity": 3, "component": "MaterialOverride", "path": "base_color", "value": [1, 1, 0, 1]}]}
            ]})
        .to_string(),
    )
    .unwrap();
    lib.insert("prefabs/gate.prefab.json", gate).unwrap();
    let mut w = world_with(lib);
    let mut h = History::new();
    let r = exec(
        &mut h,
        &mut w,
        json!({"op": "instantiate_prefab", "prefab": "prefabs/gate.prefab.json", "transform": {"translation": [0, 0, 10]}}),
    );
    assert_eq!(
        r["members"].as_array().unwrap().len(),
        3 + 3,
        "two nested pillars, no beam (root)"
    );
    let x = get(
        &mut h,
        &mut w,
        "gate_1/right/cap",
        "Transform",
        "translation.x",
    );
    assert!((f(&x) - 2.0).abs() < 1e-5);
    let id = r["id"].as_u64().unwrap();
    let key = nested_key(3, 3);
    assert!(
        find_by_id(&w, derived_id(id, key)).is_some(),
        "nested keys are deterministic"
    );
    assert_eq!(
        f(&get(
            &mut h,
            &mut w,
            "gate_1/right/cap",
            "MaterialOverride",
            "base_color.y"
        )),
        1.0
    );
    // Editing the inner pillar updates the gate's pillars too.
    let mut doc = pillar();
    doc.entities[1]
        .components
        .insert("StaticMesh", Value::from_json(&json!({"mesh": "tall"})));
    exec(
        &mut h,
        &mut w,
        json!({"op": "save_prefab", "path": PILLAR, "prefab": serde_json::to_value(&doc).unwrap()}),
    );
    assert_eq!(
        get(&mut h, &mut w, "gate_1/left/shaft", "StaticMesh", "mesh"),
        Value::from("tall")
    );
    // Applying a nested member's override writes the nested record (not the pillar).
    exec(
        &mut h,
        &mut w,
        json!({"op": "set_field", "entity": "gate_1/left/cap", "component": "MaterialOverride", "path": "base_color", "value": [0, 0, 0, 1]}),
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "apply_overrides_to_prefab", "entity": "gate_1"}),
    );
    let gate = exec(
        &mut h,
        &mut w,
        json!({"op": "get_prefab", "path": "prefabs/gate.prefab.json"}),
    );
    assert_eq!(
        gate["prefab"]["instances"][0]["overrides"][0]["entity"], 3,
        "{gate}"
    );
    let pil = exec(&mut h, &mut w, json!({"op": "get_prefab", "path": PILLAR}));
    assert_eq!(
        pil["prefab"]["entities"][2]["components"]["MaterialOverride"]["base_color"],
        json!([0.5, 0.5, 0.5, 1]),
        "the nested pillar's own file is untouched"
    );

    // A cycle: the pillar containing a gate.
    let mut cyclic = pillar();
    cyclic.instances.push(prefab::InstanceRecord::new(
        9,
        None,
        "prefabs/gate.prefab.json",
        &Transform::IDENTITY,
    ));
    let e = h
        .execute_value(&mut w, &json!({"op": "save_prefab", "path": PILLAR, "prefab": serde_json::to_value(&cyclic).unwrap()}))
        .unwrap_err();
    assert!(e.to_string().contains("prefab cycle"), "{e}");
    // Refused atomically: the old pillar is still in use.
    assert_eq!(
        get(&mut h, &mut w, "gate_1/left/shaft", "StaticMesh", "mesh"),
        Value::from("tall")
    );
    // A prefab containing itself directly.
    let mut lib = PrefabLibrary::in_memory();
    let mut selfish = pillar();
    selfish.instances.push(prefab::InstanceRecord::new(
        7,
        None,
        PILLAR,
        &Transform::IDENTITY,
    ));
    lib.insert(PILLAR, selfish).unwrap();
    let mut reg = lg_reflect::TypeRegistry::new();
    lg_engine::reflect::register_types(&mut reg);
    let e = lib.flatten(&reg, PILLAR).unwrap_err();
    assert!(
        e.to_string().contains(&format!("{PILLAR} -> {PILLAR}")),
        "{e}"
    );
}

#[test]
fn despawning_a_member_is_saved_and_the_root_takes_the_instance() {
    let mut w = mem_world();
    let mut h = History::new();
    exec(
        &mut h,
        &mut w,
        json!({"op": "instantiate_prefab", "prefab": PILLAR}),
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "despawn", "entity": "pillar_1/cap"}),
    );
    let s = snapshot(&mut w);
    assert_eq!(s.instances[0].removed_entities, [3]);
    let mut w2 = mem_world();
    load_scene(&mut w2, &s).unwrap();
    assert!(find_by_name(&w2, "pillar_1/cap").is_empty());
    exec(
        &mut h,
        &mut w,
        json!({"op": "despawn", "entity": "pillar_1"}),
    );
    assert_eq!(w.len(), 0, "the root despawns the instance");
    exec(&mut h, &mut w, json!({"op": "undo"}));
    assert_eq!(snapshot(&mut w), s);
    // Renaming the root renames the members.
    exec(
        &mut h,
        &mut w,
        json!({"op": "rename", "entity": "pillar_1", "name": "big"}),
    );
    assert_eq!(find_by_name(&w, "big/shaft").len(), 1);
    exec(&mut h, &mut w, json!({"op": "undo"}));
    assert_eq!(find_by_name(&w, "pillar_1/shaft").len(), 1);
}

#[test]
fn hot_reload_from_disk_refreshes_instances_and_ignores_our_own_writes() {
    let root = temp_root("reload");
    std::fs::write(root.join(PILLAR), pillar().to_json()).unwrap();
    let mut w = world_with(PrefabLibrary::new(ScenePaths::new(&root)));
    let mut h = History::new();
    exec(
        &mut h,
        &mut w,
        json!({"op": "instantiate_prefab", "prefab": PILLAR}),
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "set_field", "entity": "pillar_1/cap", "component": "StaticMesh", "path": "mesh", "value": "custom"}),
    );
    // Unchanged file (e.g. our own save echoing through the watcher): nothing happens.
    assert!(
        prefab::refresh_prefab(&mut w, PILLAR, PrefabSource::Disk)
            .unwrap()
            .is_none()
    );
    // Someone edits the file.
    let mut doc = pillar();
    doc.entities[1]
        .components
        .insert("StaticMesh", Value::from_json(&json!({"mesh": "edited"})));
    std::fs::write(root.join(PILLAR), doc.to_json()).unwrap();
    let events = prefab::refresh_prefab(&mut w, PILLAR, PrefabSource::Disk)
        .unwrap()
        .unwrap();
    assert!(!events.is_empty());
    assert_eq!(
        get(&mut h, &mut w, "pillar_1/shaft", "StaticMesh", "mesh"),
        Value::from("edited")
    );
    assert_eq!(
        get(&mut h, &mut w, "pillar_1/cap", "StaticMesh", "mesh"),
        Value::from("custom")
    );
    // A second event for the same text: ignored.
    assert!(
        prefab::refresh_prefab(&mut w, PILLAR, PrefabSource::Disk)
            .unwrap()
            .is_none()
    );
    // A broken file: error, instances untouched.
    std::fs::write(root.join(PILLAR), "{ not json").unwrap();
    assert!(prefab::refresh_prefab(&mut w, PILLAR, PrefabSource::Disk).is_err());
    assert_eq!(
        get(&mut h, &mut w, "pillar_1/shaft", "StaticMesh", "mesh"),
        Value::from("edited")
    );
    // save_prefab writes the file; its echo is ignored.
    exec(
        &mut h,
        &mut w,
        json!({"op": "save_prefab", "path": PILLAR, "prefab": serde_json::to_value(pillar()).unwrap()}),
    );
    assert!(
        prefab::refresh_prefab(&mut w, PILLAR, PrefabSource::Disk)
            .unwrap()
            .is_none()
    );
    assert!(PILLAR.ends_with(PREFAB_SUFFIX));
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn bad_input_is_explained() {
    let mut w = mem_world();
    let mut h = History::new();
    let err = |h: &mut History, w: &mut World, v: serde_json::Value| {
        h.execute_value(w, &v).unwrap_err().to_string()
    };
    assert!(
        err(
            &mut h,
            &mut w,
            json!({"op": "instantiate_prefab", "prefab": "prefabs/x.json"})
        )
        .contains(".prefab.json")
    );
    assert!(
        err(
            &mut h,
            &mut w,
            json!({"op": "instantiate_prefab", "prefab": "prefabs/nope.prefab.json"})
        )
        .contains("not found")
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "spawn", "name": "plain", "components": {"Transform": {}}}),
    );
    assert!(
        err(
            &mut h,
            &mut w,
            json!({"op": "get_instance", "entity": "plain"})
        )
        .contains("not part of a prefab instance")
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "instantiate_prefab", "prefab": PILLAR}),
    );
    assert!(err(&mut h, &mut w, json!({"op": "set_field", "entity": "pillar_1", "component": "PrefabMember", "path": "local", "value": 5})).contains("read-only"));
    assert!(err(&mut h, &mut w, json!({"op": "create_prefab_from_entities", "entities": ["pillar_1/cap"], "path": "prefabs/y.prefab.json"})).contains("part of a prefab instance"));
}

// ---- several entities: duplicate, transform_entities, group drags ---------------------------

/// The fix for "duplicating an instance drops its overrides": `duplicate` copies the
/// instance *record*, overrides included, and the copy saves the same overrides.
#[test]
fn duplicating_an_instance_keeps_its_overrides() {
    let mut w = mem_world();
    let mut h = History::new();
    exec(
        &mut h,
        &mut w,
        json!({"op": "instantiate_prefab", "prefab": PILLAR, "name": "p",
               "transform": {"translation": [1, 0, 0]}}),
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "set_field", "entity": "p/cap", "component": "MaterialOverride",
               "path": "base_color", "value": [1, 0, 0, 1]}),
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "spawn", "name": "lamp", "components": {"Transform": {"translation": [5, 0, 0]}}}),
    );
    // A member listed with its root is carried by it (not copied twice).
    let r = exec(
        &mut h,
        &mut w,
        json!({"op": "duplicate", "entities": ["p", "p/cap", "lamp"], "offset": [0, 0, 2]}),
    );
    assert_eq!(r["result"], "duplicated");
    let ids: Vec<u64> = r["ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    assert_eq!(ids.len(), 2, "{r}");
    let copy = find_by_id(&w, ids[0]).unwrap();
    let copy_name = crate::identity::name_of(&w, copy).unwrap();
    assert_eq!(copy_name, "p_2");
    // The override came along...
    let cap = get(&mut h, &mut w, "p_2/cap", "MaterialOverride", "base_color");
    assert_eq!(f(cap.as_map().unwrap().get("x").unwrap()), 1.0);
    // ... and is an override of the copy (saved as such), not a baked-in value.
    let scene = snapshot(&mut w);
    let rec = scene
        .instances
        .iter()
        .find(|r| r.name.as_deref() == Some("p_2"))
        .unwrap();
    assert_eq!(rec.overrides.len(), 1, "{:?}", rec.overrides);
    assert_eq!(rec.prefab, PILLAR);
    // Placed by the offset.
    let t = get(&mut h, &mut w, "p_2", "Transform", "translation");
    assert_eq!(f(t.as_map().unwrap().get("z").unwrap()), 2.0);
    let lamp = get(&mut h, &mut w, "lamp_2", "Transform", "translation");
    assert_eq!(f(lamp.as_map().unwrap().get("x").unwrap()), 5.0);
    // One undo removes every copy, members included.
    let before = w.len();
    exec(&mut h, &mut w, json!({"op": "undo"}));
    assert_eq!(w.len(), before - 4, "3 pillar entities + the lamp copy");
    assert!(find_by_name(&w, "p_2/cap").is_empty());
    exec(&mut h, &mut w, json!({"op": "redo"}));
    assert_eq!(find_by_name(&w, "p_2/cap").len(), 1);
}

#[test]
fn transform_entities_rotates_a_group_around_its_center_in_one_step() {
    let mut w = mem_world();
    let mut h = History::new();
    for (name, x) in [("a", 2.0), ("b", -2.0)] {
        exec(
            &mut h,
            &mut w,
            json!({"op": "spawn", "name": name, "components": {"Transform": {"translation": [x, 0, 0]}}}),
        );
    }
    exec(
        &mut h,
        &mut w,
        json!({"op": "instantiate_prefab", "prefab": PILLAR, "name": "p",
               "transform": {"translation": [0, 0, 4]}}),
    );
    exec(
        &mut h,
        &mut w,
        json!({"op": "transform_entities", "entities": ["a", "b"],
               "rotate": {"yaw_pitch_roll_deg": [90, 0, 0]}, "translate": [0, 1, 0]}),
    );
    let a = get(&mut h, &mut w, "a", "Transform", "translation");
    let m = a.as_map().unwrap();
    assert!(
        (f(m.get("z").unwrap()) + 2.0).abs() < 1e-4 && (f(m.get("y").unwrap()) - 1.0).abs() < 1e-4,
        "{a}"
    );
    // An instance in the group: its members follow the root.
    exec(
        &mut h,
        &mut w,
        json!({"op": "transform_entities", "entities": ["p", "p/shaft"], "translate": [10, 0, 0]}),
    );
    let shaft = get(&mut h, &mut w, "p/shaft", "Transform", "translation");
    assert!(
        (f(shaft.as_map().unwrap().get("x").unwrap()) - 10.0).abs() < 1e-4,
        "moved once: {shaft}"
    );
    // Undo: one step each.
    exec(&mut h, &mut w, json!({"op": "undo"}));
    exec(&mut h, &mut w, json!({"op": "undo"}));
    let a = get(&mut h, &mut w, "a", "Transform", "translation");
    assert!((f(a.as_map().unwrap().get("x").unwrap()) - 2.0).abs() < 1e-5);
    // Bad input is explained.
    let err = h
        .execute_value(&mut w, &json!({"op": "transform_entities", "entities": []}))
        .unwrap_err();
    assert!(err.to_string().contains("empty"), "{err}");
}

/// A group drag sends a batch of edits every frame; merged, it is one undo step and the
/// revert is the state before the drag.
#[test]
fn group_drag_batches_merge_into_one_undo_step() {
    let mut w = mem_world();
    let mut h = History::new();
    for name in ["a", "b"] {
        exec(
            &mut h,
            &mut w,
            json!({"op": "spawn", "name": name, "components": {"Transform": {}}}),
        );
    }
    let frame = |x: f64| {
        crate::Command::from_json(
            &json!({"op": "batch", "commands": [
                {"op": "set_component", "entity": "a", "component": "Transform", "value": {"translation": [x, 0, 0]}},
                {"op": "set_component", "entity": "b", "component": "Transform", "value": {"translation": [x, 1, 0]}}
            ]})
            .to_string(),
        )
        .unwrap()
    };
    let labels_before = h.undo_labels().count();
    for x in [1.0, 2.0, 3.0] {
        h.execute_merge(&mut w, &frame(x), &mut |_| Ok(())).unwrap();
    }
    h.end_merge();
    assert_eq!(
        h.undo_labels().count(),
        labels_before + 1,
        "one step for the drag"
    );
    exec(&mut h, &mut w, json!({"op": "undo"}));
    let b = get(&mut h, &mut w, "b", "Transform", "translation");
    assert_eq!(
        f(b.as_map().unwrap().get("y").unwrap()),
        0.0,
        "back to before the drag"
    );
    // A batch over *other* entities does not join an open step.
    h.execute_merge(&mut w, &frame(4.0), &mut |_| Ok(()))
        .unwrap();
    let other = crate::Command::from_json(
        &json!({"op": "batch", "commands": [
            {"op": "set_component", "entity": "a", "component": "Transform", "value": {"translation": [9, 0, 0]}}
        ]})
        .to_string(),
    )
    .unwrap();
    h.execute_merge(&mut w, &other, &mut |_| Ok(())).unwrap();
    assert_eq!(h.undo_labels().count(), labels_before + 2);
}
