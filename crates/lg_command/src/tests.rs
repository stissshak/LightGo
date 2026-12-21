//! Tests: every command, undo/redo exactness, batches, queries, errors, scenes.

use lg_ecs::World;
use lg_engine::{
    Camera, MoveConfig, MoveState, Player, reflect::register_world_types, spawn_player,
};
use lg_math::{Transform, Vec3};
use lg_reflect::{Reflect, ReflectWorldExt, Value};

use crate::identity::{find_by_id, find_by_name};
use crate::{
    ChangeEvent, Command, CommandError, EntityFilter, History, Response, Scene, load_scene,
    save_scene,
};

/// AI state of a test enemy.
#[derive(Reflect, Debug, Clone, PartialEq)]
enum Ai {
    Idle,
    Chase { target: u64, speed: f32 },
}

/// Test component with an enum, an option, a range and a read-only field.
#[derive(Reflect, Debug, Clone, PartialEq)]
struct Enemy {
    #[reflect(range(0, 100))]
    hp: i32,
    #[reflect(readonly)]
    kind: String,
    ai: Ai,
    home: Option<Vec3>,
}

fn world() -> World {
    let mut w = World::new();
    register_world_types(&mut w);
    w.register_component::<Enemy>();
    w
}

fn cmd(json: &str) -> Command {
    Command::from_json(json).unwrap_or_else(|e| panic!("{e}: {json}"))
}

fn run(h: &mut History, w: &mut World, json: &str) -> Response {
    h.execute(w, &cmd(json))
        .unwrap_or_else(|e| panic!("{e}\n  for {json}"))
}

fn fail(h: &mut History, w: &mut World, json: &str) -> CommandError {
    match h.execute(w, &cmd(json)) {
        Ok(r) => panic!("expected an error, got {r:?} for {json}"),
        Err(e) => e,
    }
}

/// The whole reflected world state, for "restored exactly" comparisons.
fn snapshot(w: &mut World) -> Scene {
    save_scene(w, &EntityFilter::default()).unwrap()
}

const CRATE: &str = r#"{"op": "spawn", "name": "Crate", "components": {
    "Transform": {"translation": [1, 2, 3]},
    "Enemy": {"hp": 50, "kind": "box", "ai": "Idle", "home": null}
}}"#;

fn spawned_id(r: &Response) -> u64 {
    match r {
        Response::Spawned { id, .. } => *id,
        other => panic!("not a spawn: {other:?}"),
    }
}

#[test]
fn spawn_undo_redo_keeps_the_id() {
    let (mut w, mut h) = (world(), History::new());
    let id = spawned_id(&run(&mut h, &mut w, CRATE));
    let e = find_by_id(&w, id).unwrap();
    assert_eq!(
        w.get::<Transform>(e).unwrap().translation,
        Vec3::new(1.0, 2.0, 3.0)
    );
    assert_eq!(w.get::<Enemy>(e).unwrap().hp, 50);
    let after = snapshot(&mut w);

    assert_eq!(
        run(&mut h, &mut w, r#"{"op": "undo"}"#),
        Response::Undone { op: "spawn".into() }
    );
    assert!(find_by_id(&w, id).is_none());
    assert!(snapshot(&mut w).entities.is_empty());

    run(&mut h, &mut w, r#"{"op": "redo"}"#);
    assert_eq!(
        snapshot(&mut w),
        after,
        "redo restores the same id, name and values"
    );
}

#[test]
fn despawn_undo_restores_exactly() {
    let (mut w, mut h) = (world(), History::new());
    run(&mut h, &mut w, CRATE);
    // A player spawned by game code: gets an id lazily, has an unreflected CurrentInput.
    let p = spawn_player(&mut w, 7, Vec3::new(0.3, 0.0, -1.0), &MoveConfig::default());
    w.insert(p, Camera::default());
    run(&mut h, &mut w, r#"{"op": "list_entities"}"#);
    let pid = crate::identity::id_of(&w, p).unwrap();
    let before = snapshot(&mut w);

    let r = run(
        &mut h,
        &mut w,
        &format!(r#"{{"op": "despawn", "entity": {pid}}}"#),
    );
    match r {
        Response::Despawned {
            id,
            lost_components,
        } => {
            assert_eq!(id, pid);
            assert_eq!(lost_components.len(), 1);
            assert!(lost_components[0].ends_with("CurrentInput"));
        }
        other => panic!("{other:?}"),
    }
    run(&mut h, &mut w, r#"{"op": "despawn", "entity": "Crate"}"#);
    assert!(snapshot(&mut w).entities.is_empty());

    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    assert_eq!(snapshot(&mut w), before);
    let p2 = find_by_id(&w, pid).unwrap();
    assert_eq!(w.get::<Player>(p2), Some(&Player { id: 7 }));
}

#[test]
fn rename_and_name_rules() {
    let (mut w, mut h) = (world(), History::new());
    run(&mut h, &mut w, CRATE);
    run(&mut h, &mut w, r#"{"op": "spawn", "name": "Other"}"#);
    run(
        &mut h,
        &mut w,
        r#"{"op": "rename", "entity": "Crate", "name": "Box"}"#,
    );
    assert_eq!(find_by_name(&w, "Box").len(), 1);
    assert!(find_by_name(&w, "Crate").is_empty());

    let e = fail(
        &mut h,
        &mut w,
        r#"{"op": "rename", "entity": "Box", "name": "Other"}"#,
    );
    assert_eq!(e.kind(), "name_taken");
    let e = fail(&mut h, &mut w, r#"{"op": "spawn", "name": "Other"}"#);
    assert!(e.to_string().contains("already used by entity 2"), "{e}");
    let e = fail(
        &mut h,
        &mut w,
        r#"{"op": "rename", "entity": "Box", "name": " "}"#,
    );
    assert!(e.to_string().contains("must not be empty"), "{e}");

    run(
        &mut h,
        &mut w,
        r#"{"op": "rename", "entity": "Box", "name": null}"#,
    );
    assert!(find_by_name(&w, "Box").is_empty());
    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    assert_eq!(find_by_name(&w, "Crate").len(), 1);
}

#[test]
fn add_set_remove_component_with_exact_undo() {
    let (mut w, mut h) = (world(), History::new());
    run(&mut h, &mut w, CRATE);
    let s0 = snapshot(&mut w);

    // add (partial value: Camera is `#[reflect(default)]`)
    run(
        &mut h,
        &mut w,
        r#"{"op": "add_component", "entity": "Crate", "component": "Camera", "value": {"fov_y": 1.2}}"#,
    );
    let e = find_by_name(&w, "Crate")[0];
    assert_eq!(w.get::<Camera>(e).unwrap().fov_y, 1.2);
    let err = fail(
        &mut h,
        &mut w,
        r#"{"op": "add_component", "entity": "Crate", "component": "Camera"}"#,
    );
    assert_eq!(err.kind(), "component_exists");
    let s1 = snapshot(&mut w);

    // set (partial patch: only y changes)
    run(
        &mut h,
        &mut w,
        r#"{"op": "set_component", "entity": "Crate", "component": "Transform", "value": {"translation": {"y": 9}, "scale": [2, 2, 2]}}"#,
    );
    let t = *w.get::<Transform>(e).unwrap();
    assert_eq!(t.translation, Vec3::new(1.0, 9.0, 3.0));
    assert_eq!(t.scale, Vec3::splat(2.0));
    let s2 = snapshot(&mut w);

    // set_field on an enum and an option
    run(
        &mut h,
        &mut w,
        r#"{"op": "set_field", "entity": "Crate", "component": "Enemy", "path": "ai", "value": {"Chase": {"target": 3, "speed": 0.1}}}"#,
    );
    run(
        &mut h,
        &mut w,
        r#"{"op": "set_field", "entity": "Crate", "component": "Enemy", "path": "home", "value": [1, 1, 1]}"#,
    );
    run(
        &mut h,
        &mut w,
        r#"{"op": "set_field", "entity": "Crate", "component": "Enemy", "path": "ai.Chase.speed", "value": 0.3333333}"#,
    );
    assert_eq!(
        w.get::<Enemy>(e).unwrap().ai,
        Ai::Chase {
            target: 3,
            speed: 0.333_333_3
        }
    );
    let s3 = snapshot(&mut w);

    // remove
    run(
        &mut h,
        &mut w,
        r#"{"op": "remove_component", "entity": "Crate", "component": "Enemy"}"#,
    );
    assert!(!w.contains::<Enemy>(e));
    let err = fail(
        &mut h,
        &mut w,
        r#"{"op": "remove_component", "entity": "Crate", "component": "Enemy"}"#,
    );
    assert!(
        err.to_string()
            .contains("has no `Enemy` component (it has: Camera, Transform)"),
        "{err}"
    );

    // Undo everything step by step, checking each intermediate state.
    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    assert_eq!(snapshot(&mut w), s3);
    for _ in 0..3 {
        run(&mut h, &mut w, r#"{"op": "undo"}"#);
    }
    assert_eq!(snapshot(&mut w), s2);
    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    assert_eq!(snapshot(&mut w), s1);
    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    assert_eq!(snapshot(&mut w), s0);
    // And all the way forward again.
    for _ in 0..6 {
        run(&mut h, &mut w, r#"{"op": "redo"}"#);
    }
    assert!(!w.contains::<Enemy>(find_by_name(&w, "Crate")[0]));
    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    assert_eq!(snapshot(&mut w), s3);
}

#[test]
fn undo_restores_f32_bits() {
    let (mut w, mut h) = (world(), History::new());
    let e = w.spawn((MoveState {
        yaw: 1.0 / 3.0,
        velocity: Vec3::new(0.1, -7.123_456_7, 1e-30),
        ..MoveState::default()
    },));
    let before = *w.get::<MoveState>(e).unwrap();
    run(&mut h, &mut w, r#"{"op": "list_entities"}"#);
    run(
        &mut h,
        &mut w,
        r#"{"op": "set_component", "entity": 1, "component": "MoveState", "value": {"yaw": 2, "velocity": [0, 0, 0]}}"#,
    );
    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    let after = *w.get::<MoveState>(e).unwrap();
    assert_eq!(after.yaw.to_bits(), before.yaw.to_bits());
    assert_eq!(after, before);
}

#[test]
fn batch_is_one_undo_step_and_atomic() {
    let (mut w, mut h) = (world(), History::new());
    run(&mut h, &mut w, CRATE);
    let s0 = snapshot(&mut w);

    let r = run(
        &mut h,
        &mut w,
        r#"{"op": "batch", "commands": [
        {"op": "spawn", "name": "A", "components": {"Transform": {}}},
        {"op": "set_field", "entity": "A", "component": "Transform", "path": "translation.x", "value": 5},
        {"op": "get_field", "entity": "A", "component": "Transform", "path": "translation.x"},
        {"op": "despawn", "entity": "Crate"}
    ]}"#,
    );
    let Response::Batch { results } = r else {
        panic!()
    };
    assert_eq!(
        results[2],
        Response::Value {
            value: Value::Float(5.0)
        }
    );
    assert_eq!(h.undo_labels().collect::<Vec<_>>(), ["spawn", "batch"]);

    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    assert_eq!(snapshot(&mut w), s0, "one undo reverts the whole batch");

    // Failing batch: the 3rd command fails, the first two are rolled back.
    let e = fail(
        &mut h,
        &mut w,
        r#"{"op": "batch", "commands": [
        {"op": "spawn", "name": "B"},
        {"op": "set_field", "entity": "Crate", "component": "Enemy", "path": "hp", "value": 10},
        {"op": "set_field", "entity": "Crate", "component": "Enemy", "path": "hp", "value": 1000}
    ]}"#,
    );
    assert_eq!(e.kind(), "batch_failed");
    assert!(
        e.to_string().starts_with("batch command #2 (set_field) failed, so the whole batch was rolled back: invalid value for `Enemy`: at `hp`: value 1000 is out of range 0..=100"),
        "{e}"
    );
    assert_eq!(snapshot(&mut w), s0);
    assert_eq!(
        h.undo_labels().count(),
        1,
        "a failed command adds no undo step"
    );
}

#[test]
fn history_rules_and_events() {
    let (mut w, mut h) = (world(), History::new());
    assert_eq!(
        fail(&mut h, &mut w, r#"{"op": "undo"}"#).kind(),
        "nothing_to_undo"
    );
    let id = spawned_id(&run(&mut h, &mut w, CRATE));
    run(
        &mut h,
        &mut w,
        r#"{"op": "set_field", "entity": "Crate", "component": "Enemy", "path": "hp", "value": 1}"#,
    );
    run(&mut h, &mut w, r#"{"op": "list_entities"}"#); // queries are not undo steps
    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    assert!(h.can_redo());
    run(
        &mut h,
        &mut w,
        r#"{"op": "rename", "entity": "Crate", "name": "X"}"#,
    );
    assert!(!h.can_redo(), "a new edit clears redo");
    assert_eq!(
        fail(&mut h, &mut w, r#"{"op": "redo"}"#).kind(),
        "nothing_to_redo"
    );

    let events = h.drain_events();
    let changed = ChangeEvent::ComponentChanged {
        id,
        component: "Enemy".into(),
    };
    assert_eq!(
        events,
        [
            ChangeEvent::EntitySpawned { id },
            changed.clone(),
            changed, // the undo
            ChangeEvent::EntityRenamed {
                id,
                name: Some("X".into())
            },
        ]
    );
    assert!(h.drain_events().is_empty());

    // The stateless entry point rejects undo.
    assert_eq!(
        crate::execute(&mut w, &Command::Undo).unwrap_err().kind(),
        "needs_history"
    );
}

#[test]
fn queries() {
    let (mut w, mut h) = (world(), History::new());
    run(&mut h, &mut w, CRATE);
    run(
        &mut h,
        &mut w,
        r#"{"op": "spawn", "name": "High", "components": {"Transform": {"translation": [0, 10, 0]}}}"#,
    );
    run(
        &mut h,
        &mut w,
        r#"{"op": "spawn", "name": "Cam", "components": {"Camera": {}}}"#,
    );

    let names = |r: Response| match r {
        Response::Entities { entities, count } => {
            assert_eq!(count, entities.len());
            entities
                .into_iter()
                .map(|e| e.name.unwrap())
                .collect::<Vec<_>>()
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(
        names(run(&mut h, &mut w, r#"{"op": "list_entities"}"#)),
        ["Crate", "High", "Cam"]
    );
    assert_eq!(
        names(run(
            &mut h,
            &mut w,
            r#"{"op": "list_entities", "filter": {"with": ["Transform"], "without": ["Enemy"]}}"#
        )),
        ["High"]
    );
    assert_eq!(
        names(run(
            &mut h,
            &mut w,
            r#"{"op": "list_entities", "filter": {"name_contains": "a"}}"#
        )),
        ["Crate", "Cam"]
    );
    assert_eq!(
        names(run(
            &mut h,
            &mut w,
            r#"{"op": "list_entities", "filter": {"where": [{"component": "Transform", "path": "translation.y", "op": "gt", "value": 5}]}}"#
        )),
        ["High"]
    );
    assert_eq!(
        names(run(
            &mut h,
            &mut w,
            r#"{"op": "list_entities", "filter": {"where": [{"component": "Enemy", "path": "ai", "op": "eq", "value": "Idle"}]}}"#
        )),
        ["Crate"]
    );
    assert_eq!(
        names(run(
            &mut h,
            &mut w,
            r#"{"op": "list_entities", "filter": {"limit": 1}}"#
        )),
        ["Crate"]
    );

    let Response::Entity { entity } =
        run(&mut h, &mut w, r#"{"op": "get_entity", "entity": "High"}"#)
    else {
        panic!()
    };
    assert_eq!(entity.components, ["Transform"]);
    let values = entity.values.unwrap();
    assert_eq!(
        values
            .get("Transform")
            .unwrap()
            .as_map()
            .unwrap()
            .get("translation")
            .unwrap()
            .to_string(),
        r#"{"x":0.0,"y":10.0,"z":0.0}"#
    );

    let Response::ComponentTypes { types } =
        run(&mut h, &mut w, r#"{"op": "list_component_types"}"#)
    else {
        panic!()
    };
    let type_names: Vec<&str> = types.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        type_names,
        [
            "BoxCollider",
            "Camera",
            "DirectionalLight",
            "Enemy",
            "ExposureZone",
            "GiVolume",
            "JumpPad",
            "MaterialOverride",
            "MoveState",
            "Pickup",
            "Player",
            "PointLight",
            "PrefabInstance",
            "PrefabMember",
            "PreviousTransform",
            "SpotLight",
            "StaticMesh",
            "Teleporter",
            "Transform",
            "TriggerVolume"
        ]
    );

    let Response::Type { schema, .. } = run(
        &mut h,
        &mut w,
        r#"{"op": "describe_type", "component": "Enemy", "path": "hp"}"#,
    ) else {
        panic!()
    };
    assert_eq!(schema["maximum"], 100.0);
    let Response::Type { schema, .. } = run(
        &mut h,
        &mut w,
        r#"{"op": "describe_type", "component": "Camera"}"#,
    ) else {
        panic!()
    };
    assert_eq!(
        schema["properties"]["fov_y"]["description"],
        "Vertical field of view in radians."
    );

    assert!(!h.can_undo() || h.undo_labels().all(|l| l == "spawn"));
}

#[test]
fn error_messages_guide_the_caller() {
    let (mut w, mut h) = (world(), History::new());
    run(&mut h, &mut w, CRATE);
    let msg = |h: &mut History, w: &mut World, j: &str| fail(h, w, j).to_string();

    assert_eq!(
        msg(
            &mut h,
            &mut w,
            r#"{"op": "get_field", "entity": "Crate", "component": "Transfrom"}"#
        ),
        "unknown component type `Transfrom` (did you mean `Transform`?); registered types: BoxCollider, Camera, DirectionalLight, Enemy, ExposureZone, GiVolume, JumpPad, MaterialOverride, MoveState, Pickup, Player, PointLight, PrefabInstance, PrefabMember, PreviousTransform, SpotLight, StaticMesh, Teleporter, Transform, TriggerVolume"
    );
    assert_eq!(
        msg(
            &mut h,
            &mut w,
            r#"{"op": "set_field", "entity": "Crate", "component": "Transform", "path": "translation.w", "value": 1}"#
        ),
        "invalid value for `Transform`: at `translation`: no field `w`; available: x, y, z"
    );
    assert_eq!(
        msg(
            &mut h,
            &mut w,
            r#"{"op": "set_field", "entity": "Crate", "component": "Transform", "path": "translation.x", "value": "far"}"#
        ),
        "invalid value for `Transform`: at `translation.x`: expected a number (f32), found string \"far\""
    );
    assert_eq!(
        msg(
            &mut h,
            &mut w,
            r#"{"op": "set_field", "entity": "Crate", "component": "Enemy", "path": "kind", "value": "rock"}"#
        ),
        "invalid value for `Enemy`: at `kind`: field `kind` of Enemy is read-only"
    );
    assert_eq!(
        msg(&mut h, &mut w, r#"{"op": "get_entity", "entity": "Crat"}"#),
        "no entity named \"Crat\" (did you mean `Crate`?)"
    );
    assert_eq!(
        msg(&mut h, &mut w, r#"{"op": "get_entity", "entity": 99}"#),
        "no entity with id 99"
    );
    assert!(
        msg(
            &mut h,
            &mut w,
            r#"{"op": "add_component", "entity": "Crate", "component": "Player", "value": {}}"#
        )
        .contains("missing field(s) `id` for Player")
    );
    assert!(
        msg(&mut h, &mut w, r#"{"op": "set_component", "entity": "Crate", "component": "Enemy", "value": {"ai": "Run"}}"#)
            .contains("unknown variant `Run` of Ai; variants are: Idle, Chase")
    );
    let parse_err = |j: &str| Command::from_json(j).unwrap_err().to_string();
    let e = parse_err(r#"{"op": "set_feild", "entity": 1}"#);
    assert!(
        e.starts_with("invalid command: unknown variant `set_feild`"),
        "{e}"
    );
    let e = parse_err(r#"{"op": "get_entity", "entity": 1, "extra": true}"#);
    assert!(e.contains("unknown field `extra`"), "{e}");
    let e = msg(
        &mut h,
        &mut w,
        r#"{"op": "list_entities", "filter": {"with": ["Enmy"]}}"#,
    );
    assert!(e.contains("did you mean `Enemy`"), "{e}");
    let e = msg(
        &mut h,
        &mut w,
        r#"{"op": "list_entities", "filter": {"where": [{"component": "Enemy", "path": "hp", "op": "lt", "value": "x"}]}}"#,
    );
    assert_eq!(
        e,
        "invalid filter: `Lt` compares numbers, but the value is string \"x\""
    );

    // JSON form of an error.
    let parse = |s: String| serde_json::from_str::<serde_json::Value>(&s).unwrap();
    let j = parse(h.execute_json(&mut w, r#"{"op": "get_entity", "entity": 99}"#));
    assert_eq!(j["error"]["kind"], "entity_not_found");
    assert_eq!(j["error"]["message"], "no entity with id 99");
    let j = parse(h.execute_json(&mut w, "not json"));
    assert_eq!(j["error"]["kind"], "invalid_command");
}

#[test]
fn ambiguous_names_from_game_code() {
    let (mut w, mut h) = (world(), History::new());
    w.spawn((crate::Name("Dup".into()),));
    w.spawn((crate::Name("Dup".into()),));
    let e = fail(&mut h, &mut w, r#"{"op": "get_entity", "entity": "Dup"}"#);
    assert_eq!(
        e.to_string(),
        "2 entities are named \"Dup\" (ids [1, 2]); refer to one by id"
    );
}

#[test]
fn scene_round_trip_through_json() {
    let (mut w, mut h) = (world(), History::new());
    run(&mut h, &mut w, CRATE);
    let p = spawn_player(&mut w, 2, Vec3::new(4.0, 0.0, 1.5), &MoveConfig::default());
    w.insert(p, Camera::default());
    run(
        &mut h,
        &mut w,
        r#"{"op": "spawn", "components": {"Transform": {"rotation": [0, 0.7071068, 0, 0.7071068]}}}"#,
    );
    let scene = save_scene(&mut w, &EntityFilter::default()).unwrap();
    let json = scene.to_json();
    assert!(json.contains("\"format\": \"lightgo.scene\""));
    assert!(json.contains("\"format_version\": 2"));
    assert!(!json.contains("CurrentInput"));

    let mut w2 = world();
    let ids = load_scene(&mut w2, &Scene::from_json(&json).unwrap()).unwrap();
    assert_eq!(ids, [1, 2, 3]);
    let again = save_scene(&mut w2, &EntityFilter::default()).unwrap();
    assert_eq!(again, scene);
    assert_eq!(again.to_json(), json, "saving is deterministic");
    let p2 = find_by_id(&w2, 2).unwrap();
    assert_eq!(w2.get::<MoveState>(p2), w.get::<MoveState>(p));

    // Loading again with the same ids fails atomically.
    let e = load_scene(&mut w2, &scene).unwrap_err();
    assert!(
        e.to_string().contains("an entity with id 1 already exists"),
        "{e}"
    );
    assert_eq!(
        save_scene(&mut w2, &EntityFilter::default()).unwrap(),
        scene
    );

    // Import with fresh ids is fine, and one undo removes the whole import.
    let mut h2 = History::new();
    let import = Command::ImportScene {
        scene: scene.clone(),
        keep_ids: false,
    };
    let r = h2.execute(&mut w2, &import);
    // Names are unique, so importing the named Crate twice is rejected...
    assert_eq!(r.unwrap_err().kind(), "batch_failed");
    // ...but an unnamed subset imports fine.
    let filtered = save_scene(
        &mut w2,
        &serde_json::from_str(r#"{"without": ["Enemy"]}"#).unwrap(),
    )
    .unwrap();
    h2.execute(
        &mut w2,
        &Command::ImportScene {
            scene: filtered,
            keep_ids: false,
        },
    )
    .unwrap();
    assert_eq!(
        save_scene(&mut w2, &EntityFilter::default())
            .unwrap()
            .entities
            .len(),
        5
    );
    h2.undo(&mut w2).unwrap();
    assert_eq!(
        save_scene(&mut w2, &EntityFilter::default()).unwrap(),
        scene
    );
}

#[test]
fn scene_version_and_format_are_checked() {
    let e = Scene::from_json(
        r#"{"format": "lightgo.scene", "format_version": 3, "entities": [], "layers": []}"#,
    )
    .unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid scene: unsupported format_version 3: written by a newer LightGo (this build \
         reads versions 1 to 2)"
    );
    let e = Scene::from_json(r#"{"version": 1, "entities": []}"#).unwrap_err();
    assert!(e.to_string().contains("format is \"<missing>\""), "{e}");
    let e = Scene::from_json(r#"{"format": "lightgo.scene", "version": 1, "entities": [{"id": 1, "components": {"Transform": {}}, "nmae": "x"}]}"#).unwrap_err();
    assert!(e.to_string().contains("unknown field `nmae`"), "{e}");

    let mut w = world();
    let bad = Scene::from_json(
        r#"{"format": "lightgo.scene", "version": 1, "entities": [
        {"id": 1, "components": {"Transform": {}}},
        {"id": 2, "components": {"Transform": {"translation": [1, 2]}}}
    ]}"#,
    )
    .unwrap();
    let e = load_scene(&mut w, &bad).unwrap_err();
    assert!(e.to_string().contains("batch command #1 (spawn)"), "{e}");
    assert!(
        e.to_string()
            .contains("expected an array of 3 element(s) for Vec3, found 2"),
        "{e}"
    );
    assert!(
        save_scene(&mut w, &EntityFilter::default())
            .unwrap()
            .entities
            .is_empty()
    );
}

#[test]
fn commands_round_trip_as_json() {
    for json in [
        CRATE,
        r#"{"op": "batch", "commands": [{"op": "undo"}, {"op": "list_component_types"}]}"#,
        r#"{"op": "set_field", "entity": "A", "component": "Transform", "path": "translation.x", "value": 1.5}"#,
        r#"{"op": "list_entities", "filter": {"where": [{"component": "Enemy", "path": "hp", "op": "ge", "value": 3}]}, "include_values": true}"#,
    ] {
        let c = cmd(json);
        assert_eq!(cmd(&c.to_json()), c);
    }
}

#[test]
fn ids_are_never_reused() {
    let (mut w, mut h) = (world(), History::new());
    let a = spawned_id(&run(&mut h, &mut w, r#"{"op": "spawn"}"#));
    run(
        &mut h,
        &mut w,
        &format!(r#"{{"op": "despawn", "entity": {a}}}"#),
    );
    let b = spawned_id(&run(&mut h, &mut w, r#"{"op": "spawn"}"#));
    assert_ne!(a, b);
    let c = spawned_id(&run(&mut h, &mut w, r#"{"op": "spawn", "id": 100}"#));
    assert_eq!(c, 100);
    let d = spawned_id(&run(&mut h, &mut w, r#"{"op": "spawn"}"#));
    assert_eq!(d, 101);
    assert_eq!(
        fail(&mut h, &mut w, r#"{"op": "spawn", "id": 100}"#).kind(),
        "id_taken"
    );
}

#[test]
fn resources_get_set_and_undo() {
    let mut w = world();
    let mut h = History::new();
    // Registered but absent: a clear error, and list_resources says so.
    let e = fail(
        &mut h,
        &mut w,
        r#"{"op": "get_resource", "resource": "MoveConfig"}"#,
    );
    assert_eq!(e.kind(), "resource_missing");
    let Response::Resources { resources } = run(&mut h, &mut w, r#"{"op": "list_resources"}"#)
    else {
        panic!()
    };
    let names: Vec<&str> = resources.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["Environment", "MoveConfig", "RenderSettings"]);
    assert!(resources.iter().all(|r| !r.present));

    w.insert_resource(MoveConfig::default());
    let r = run(
        &mut h,
        &mut w,
        r#"{"op": "get_resource", "resource": "MoveConfig", "path": "gravity"}"#,
    );
    assert_eq!(
        r,
        Response::Value {
            value: Value::Float(20.0)
        }
    );

    run(
        &mut h,
        &mut w,
        r#"{"op": "set_resource", "resource": "MoveConfig", "path": "gravity", "value": 15}"#,
    );
    run(
        &mut h,
        &mut w,
        r#"{"op": "set_resource", "resource": "MoveConfig", "value": {"max_speed": 9, "auto_bunnyhop": true}}"#,
    );
    let cfg = *w.resource::<MoveConfig>().unwrap();
    assert_eq!(
        (cfg.gravity, cfg.max_speed, cfg.auto_bunnyhop),
        (15.0, 9.0, true)
    );
    assert_eq!(
        h.drain_events().last(),
        Some(&ChangeEvent::ResourceChanged {
            resource: "MoveConfig".into()
        })
    );

    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    assert_eq!(*w.resource::<MoveConfig>().unwrap(), MoveConfig::default());
    run(&mut h, &mut w, r#"{"op": "redo"}"#);
    assert_eq!(w.resource::<MoveConfig>().unwrap().gravity, 15.0);

    let e = fail(
        &mut h,
        &mut w,
        r#"{"op": "set_resource", "resource": "MoveConfg", "value": {}}"#,
    );
    assert!(e.to_string().contains("did you mean `MoveConfig`"), "{e}");
    let e = fail(
        &mut h,
        &mut w,
        r#"{"op": "set_resource", "resource": "MoveConfig", "path": "gravty", "value": 1}"#,
    );
    assert!(e.to_string().contains("gravity"), "{e}");
}

#[test]
fn execute_value_adds_euler_helpers_and_accepts_them_back() {
    let mut w = world();
    let mut h = History::new();
    let ok = |h: &mut History, w: &mut World, j: serde_json::Value| {
        h.execute_value(w, &j)
            .unwrap_or_else(|e| panic!("{e}: {j}"))
    };
    ok(
        &mut h,
        &mut w,
        serde_json::json!({"op": "spawn", "name": "Lamp", "components": {"Transform": {}}}),
    );
    ok(
        &mut h,
        &mut w,
        serde_json::json!({"op": "set_field", "entity": "Lamp", "component": "Transform",
                           "path": "rotation", "value": {"yaw_pitch_roll_deg": [90, 0, 0]}}),
    );
    let got = ok(
        &mut h,
        &mut w,
        serde_json::json!({"op": "get_entity", "entity": "Lamp"}),
    );
    let rot = &got["entity"]["values"]["Transform"]["rotation"];
    assert_eq!(
        rot["euler_deg"],
        serde_json::json!([90.0, 0.0, 0.0]),
        "{got}"
    );
    // Keys keep declaration order (preserve_order).
    let keys: Vec<&String> = rot.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["x", "y", "z", "w", "euler_deg"]);

    let field = ok(
        &mut h,
        &mut w,
        serde_json::json!({"op": "get_field", "entity": "Lamp", "component": "Transform", "path": "rotation"}),
    );
    assert!(field["value"]["euler_deg"].is_array(), "{field}");

    // Sending the annotated value back is accepted (helper ignored) and changes nothing.
    let before = snapshot(&mut w);
    let transform = got["entity"]["values"]["Transform"].clone();
    ok(
        &mut h,
        &mut w,
        serde_json::json!({"op": "set_component", "entity": "Lamp", "component": "Transform", "value": transform}),
    );
    assert_eq!(snapshot(&mut w), before);

    // Scene exports stay clean.
    let scene = ok(&mut h, &mut w, serde_json::json!({"op": "export_scene"}));
    assert!(!scene.to_string().contains("euler_deg"));

    // Errors come back as CommandError.
    let e = h
        .execute_value(&mut w, &serde_json::json!({"op": "warp"}))
        .unwrap_err();
    assert_eq!(e.kind(), "invalid_command");
}

#[test]
fn scene_paths_allowlist() {
    let dir = std::env::temp_dir().join(format!("lg_scene_paths_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("scenes")).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let paths = crate::ScenePaths::new(&dir);

    let ok = paths.resolve("scenes/a.json", true).unwrap();
    assert!(ok.ends_with("scenes/a.json"));
    // Subfolders are created for writes; `./` is fine; absolute inside is fine.
    assert!(paths.resolve("./scenes/sub/b.json", true).is_ok());
    assert!(dir.join("scenes/sub").is_dir());
    let abs = dir.join("scenes/c.json");
    assert!(paths.resolve(abs.to_str().unwrap(), true).is_ok());

    for (bad, why) in [
        ("", "empty"),
        ("../x.json", "`..`"),
        ("scenes/../src/x.json", "`..`"),
        ("/etc/passwd.json", "absolute"),
        ("src/x.json", "folder `src` is not allowed"),
        ("scenes/a.txt", ".json"),
        ("scenes", "folder, not a file"),
        ("x.json", "not allowed"),
    ] {
        let e = paths.resolve(bad, true).unwrap_err();
        assert_eq!(e.kind(), "path_not_allowed", "{bad}");
        assert!(e.to_string().contains(why), "{bad}: {e}");
        assert!(e.to_string().contains("scenes/"), "lists the rules: {e}");
    }

    // A symlink inside an allowed folder that points outside is caught.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.join("src"), dir.join("scenes/escape")).unwrap();
        let e = paths.resolve("scenes/escape/x.json", true).unwrap_err();
        assert!(e.to_string().contains("symlink"), "{e}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn execute_checked_rolls_back_rejected_results_and_keeps_history() {
    let mut w = world();
    let mut h = History::new();
    run(
        &mut h,
        &mut w,
        r#"{"op": "spawn", "name": "Crate", "components": {"Transform": {}}}"#,
    );
    run(&mut h, &mut w, r#"{"op": "undo"}"#);
    // Redo is available now; a rejected edit must not clear it.
    assert!(h.can_redo());
    let before = snapshot(&mut w);
    // The app's rule: nothing may be higher than y = 10.
    let mut check = |w: &World| -> Result<(), String> {
        for t in w.query_ref::<&Transform>() {
            if t.translation.y > 10.0 {
                return Err(format!("y = {} is above the ceiling", t.translation.y));
            }
        }
        Ok(())
    };
    let spawn_high = cmd(
        r#"{"op": "spawn", "name": "Lamp", "components": {"Transform": {"translation": [0, 20, 0]}}}"#,
    );
    let err = h
        .execute_checked(&mut w, &spawn_high, &mut check)
        .unwrap_err();
    assert_eq!(err.kind(), "rejected");
    assert!(
        err.to_string().contains("spawn was rolled back: y = 20"),
        "{err}"
    );
    // Nothing changed: world, undo stack (none to undo but the original), redo stack.
    assert_eq!(snapshot(&mut w), before);
    assert!(h.can_redo());
    assert!(!h.can_undo());
    // A valid edit passes the same check and is undoable as usual.
    let spawn_low = cmd(
        r#"{"op": "spawn", "name": "Lamp", "components": {"Transform": {"translation": [0, 2, 0]}}}"#,
    );
    h.execute_checked(&mut w, &spawn_low, &mut check).unwrap();
    assert!(h.can_undo());
    // Queries never run the check.
    let mut never = |_: &World| -> Result<(), String> { Err("no".into()) };
    h.execute_checked(&mut w, &cmd(r#"{"op": "list_entities"}"#), &mut never)
        .unwrap();
}

#[test]
fn changes_world_covers_undo_and_redo() {
    assert!(cmd(r#"{"op": "undo"}"#).changes_world());
    assert!(cmd(r#"{"op": "redo"}"#).changes_world());
    assert!(cmd(r#"{"op": "despawn", "entity": 1}"#).changes_world());
    assert!(!cmd(r#"{"op": "list_entities"}"#).changes_world());
    assert!(!cmd(r#"{"op": "export_scene"}"#).changes_world());
}

fn merge(h: &mut History, w: &mut World, json: &str) {
    h.execute_merge(w, &cmd(json), &mut |_| Ok(()))
        .unwrap_or_else(|e| panic!("{e}\n  for {json}"));
}

fn set_x(x: f32) -> String {
    format!(
        r#"{{"op": "set_field", "entity": "Crate", "component": "Transform", "path": "translation.x", "value": {x}}}"#
    )
}

fn crate_x(w: &World) -> f32 {
    let e = find_by_name(w, "Crate")[0];
    w.get::<Transform>(e).unwrap().translation.x
}

/// A drag (many set_fields on one field) is one undo step back to the value from before
/// the drag; redo goes to the value at the end of the drag.
#[test]
fn merged_drag_is_one_undo_step() {
    let (mut w, mut h) = (world(), History::new());
    run(&mut h, &mut w, CRATE);
    let steps_before = h.undo_labels().count();
    for x in [1.5, 2.0, 2.5, 7.25] {
        merge(&mut h, &mut w, &set_x(x));
        assert!(h.is_merging());
    }
    h.end_merge();
    assert!(!h.is_merging());
    assert_eq!(
        h.undo_labels().count(),
        steps_before + 1,
        "one step for the drag"
    );
    assert_eq!(crate_x(&w), 7.25);
    h.undo(&mut w).unwrap();
    assert_eq!(crate_x(&w), 1.0, "back to the value before the drag");
    h.redo(&mut w).unwrap();
    assert_eq!(crate_x(&w), 7.25, "redo restores the end of the drag");

    // A second drag after end_merge is a separate step.
    merge(&mut h, &mut w, &set_x(3.0));
    merge(&mut h, &mut w, &set_x(4.0));
    h.end_merge();
    assert_eq!(h.undo_labels().count(), steps_before + 2);
    h.undo(&mut w).unwrap();
    assert_eq!(crate_x(&w), 7.25);
}

/// Merging never swallows a different field, entity or an unrelated command (e.g. an MCP
/// edit arriving between two drag frames): those close the open step.
#[test]
fn merge_only_joins_the_same_field_and_is_closed_by_other_steps() {
    let (mut w, mut h) = (world(), History::new());
    run(&mut h, &mut w, CRATE);
    let base = h.undo_labels().count();
    merge(&mut h, &mut w, &set_x(2.0));
    // Another field: new step (the x step is closed).
    merge(
        &mut h,
        &mut w,
        r#"{"op": "set_field", "entity": "Crate", "component": "Transform", "path": "translation.y", "value": 9}"#,
    );
    assert_eq!(h.undo_labels().count(), base + 2);
    // An unrelated (non-merge) command in between, then the drag continues on y.
    run(
        &mut h,
        &mut w,
        r#"{"op": "set_field", "entity": "Crate", "component": "Enemy", "path": "hp", "value": 10}"#,
    );
    merge(
        &mut h,
        &mut w,
        r#"{"op": "set_field", "entity": "Crate", "component": "Transform", "path": "translation.y", "value": 11}"#,
    );
    assert_eq!(
        h.undo_labels().count(),
        base + 4,
        "the MCP-like edit closed the drag step"
    );
    // Undo walks back exactly: y 11 -> 9, hp 10 -> 50, y 9 -> 2, x 2 -> 1.
    h.undo(&mut w).unwrap();
    let e = find_by_name(&w, "Crate")[0];
    assert_eq!(w.get::<Transform>(e).unwrap().translation.y, 9.0);
    h.undo(&mut w).unwrap();
    h.undo(&mut w).unwrap();
    assert_eq!(w.get::<Transform>(e).unwrap().translation.y, 2.0);
    h.undo(&mut w).unwrap();
    assert_eq!(crate_x(&w), 1.0);

    // Undo closes an open step: after it, a merge on the same field is a new step.
    merge(&mut h, &mut w, &set_x(5.0));
    let n = h.undo_labels().count();
    h.undo(&mut w).unwrap();
    merge(&mut h, &mut w, &set_x(6.0));
    assert_eq!(h.undo_labels().count(), n);
    assert!(!h.can_redo(), "a new edit clears redo, merged or not");

    // Non-mergeable commands through execute_merge behave like execute.
    h.execute_merge(
        &mut w,
        &cmd(r#"{"op": "despawn", "entity": "Crate"}"#),
        &mut |_| Ok(()),
    )
    .unwrap();
    assert!(!h.is_merging());
    h.undo(&mut w).unwrap();
    assert_eq!(crate_x(&w), 6.0);
}

/// Cancelling a drag (Escape in the editor) restores the value from before it and leaves
/// no undo or redo entry; with no drag open it does nothing.
#[test]
fn cancelled_merge_leaves_no_trace() {
    let (mut w, mut h) = (world(), History::new());
    run(&mut h, &mut w, CRATE);
    let steps = h.undo_labels().count();
    assert!(!h.cancel_merge(&mut w).unwrap(), "nothing open");
    for x in [2.0, 3.5, 4.0] {
        merge(&mut h, &mut w, &set_x(x));
    }
    h.drain_events();
    assert!(h.cancel_merge(&mut w).unwrap());
    assert_eq!(crate_x(&w), 1.0, "back to the value before the drag");
    assert_eq!(h.undo_labels().count(), steps, "no undo entry");
    assert!(!h.can_redo(), "a cancelled drag cannot be redone");
    assert!(!h.is_merging());
    assert!(
        !h.drain_events().is_empty(),
        "the restore is reported like any change"
    );
    // A closed drag is not cancellable.
    merge(&mut h, &mut w, &set_x(5.0));
    h.end_merge();
    assert!(!h.cancel_merge(&mut w).unwrap());
    assert_eq!(crate_x(&w), 5.0);
}

/// A rejected merge (the app's check fails) leaves the open step and world untouched.
#[test]
fn rejected_merge_changes_nothing() {
    let (mut w, mut h) = (world(), History::new());
    run(&mut h, &mut w, CRATE);
    merge(&mut h, &mut w, &set_x(2.0));
    let err = h
        .execute_merge(&mut w, &cmd(&set_x(100.0)), &mut |w| {
            if crate_x(w) > 50.0 {
                Err("too far".into())
            } else {
                Ok(())
            }
        })
        .unwrap_err();
    assert_eq!(err.kind(), "rejected");
    assert_eq!(crate_x(&w), 2.0);
    merge(&mut h, &mut w, &set_x(3.0));
    h.end_merge();
    h.undo(&mut w).unwrap();
    assert_eq!(crate_x(&w), 1.0);
}

/// Scene resources (`Environment`) travel with unfiltered scene exports, are restored on
/// import (inserted first if the world lacks them) and the import undoes them too.
/// Game tuning (`MoveConfig`) is not part of a scene.
#[test]
fn scene_resources_round_trip_with_undo() {
    use lg_engine::{Environment, PointLight};
    let mut w = world();
    let mut h = History::new();
    w.insert_resource(MoveConfig::default());
    w.insert_resource(Environment::default());
    run(
        &mut h,
        &mut w,
        r#"{"op": "spawn", "name": "Lamp", "components": {"Transform": {}, "PointLight": {"intensity": 42}}}"#,
    );
    run(
        &mut h,
        &mut w,
        r#"{"op": "set_resource", "resource": "Environment", "path": "exposure", "value": 2.5}"#,
    );
    let scene = save_scene(&mut w, &EntityFilter::default()).unwrap();
    assert_eq!(
        scene.resources.keys().collect::<Vec<_>>(),
        ["Environment"],
        "only scene resources"
    );
    let json = scene.to_json();
    assert!(json.contains(r#""resources""#), "{json}");
    // A filtered export is a selection of entities, without the level's resources.
    let only_lamp = EntityFilter {
        name: Some("Lamp".into()),
        ..EntityFilter::default()
    };
    assert!(save_scene(&mut w, &only_lamp).unwrap().resources.is_empty());

    // Into a fresh world that has no Environment yet: inserted and set.
    let mut fresh = world();
    let mut fresh_h = History::new();
    fresh_h
        .execute(
            &mut fresh,
            &Command::ImportScene {
                scene: Scene::from_json(&json).unwrap(),
                keep_ids: true,
            },
        )
        .unwrap();
    assert_eq!(fresh.resource::<Environment>().unwrap().exposure, 2.5);
    let lamp = crate::identity::find_by_name(&fresh, "Lamp")[0];
    assert_eq!(fresh.get::<PointLight>(lamp).unwrap().intensity, 42.0);
    // Undo removes the lamp and restores the (default) exposure.
    fresh_h.undo(&mut fresh).unwrap();
    assert!(crate::identity::find_by_name(&fresh, "Lamp").is_empty());
    assert_eq!(
        *fresh.resource::<Environment>().unwrap(),
        Environment::default()
    );
    // Files without "resources" (older scenes) still load and change no resource.
    let old =
        Scene::from_json(r#"{"format": "lightgo.scene", "version": 1, "entities": []}"#).unwrap();
    assert!(old.resources.is_empty());
    assert!(!old.to_json().contains("resources"));
}
