//! Keeps the LLM guide (`docs/llm/mcp-guide.md`, `docs/llm/level-conventions.md`) true.
//!
//! 1. **Cold read:** every ```` ```json recipe=... ```` block of the guide is executed, in
//!    order, against an offline server exactly as written (the way a model that only read
//!    the guide would call the tools). The saved scene is then loaded the way the client
//!    loads `LIGHTGO_LEVEL=scenes/x.json`, and a simulated player walks up the stairs onto
//!    the platform.
//! 2. **World numbers:** the reach limits the guide promises (step, jump, gap, headroom)
//!    are measured with the real movement code, so a `MoveConfig` change that makes them
//!    wrong fails here and points at the docs to update.

use std::f32::consts::FRAC_PI_2;
use std::path::PathBuf;

use lg_command::ScenePaths;
use lg_ecs::World;
use lg_engine::reflect::register_world_types;
use lg_engine::{
    Aabb, AabbWorld, CollisionWorld, MoveConfig, MoveState, PlayerInput, SharedCollision,
    collision_boxes, step, sync_level_collision,
};
use lg_math::{Vec2, Vec3};
use mcp::resources::{GUIDE, LEVEL_CONVENTIONS};
use mcp::{McpServer, ServerConfig};
use serde_json::{Value, json};

const DT: f32 = 1.0 / 64.0;

/// The tool calls of every recipe block, in document order, with the recipe name.
fn recipe_calls(doc: &str) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let mut rest = doc;
    while let Some(start) = rest.find("```json recipe=") {
        let block = &rest[start + "```json recipe=".len()..];
        let (name, body) = block.split_once('\n').expect("recipe header line");
        let end = body.find("```").expect("closed recipe block");
        // One JSON object per call; pretty-printed calls span several lines.
        for call in serde_json::Deserializer::from_str(&body[..end]).into_iter::<Value>() {
            out.push((name.trim().to_owned(), call.expect("recipe JSON parses")));
        }
        rest = &body[end + 3..];
    }
    out
}

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lg_mcp_guide_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("scenes")).unwrap();
    dir
}

fn call_tool(s: &mut McpServer, name: &str, args: &Value) -> Result<Value, String> {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": name, "arguments": args}})
    .to_string();
    let reply: Value = serde_json::from_str(&s.handle_line(&line).unwrap()).unwrap();
    let result = &reply["result"];
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    if result["isError"] == true {
        Err(text.to_owned())
    } else {
        Ok(serde_json::from_str(text).unwrap_or(Value::Null))
    }
}

fn run(
    world: &dyn CollisionWorld,
    mut s: MoveState,
    input: &PlayerInput,
    ticks: usize,
) -> MoveState {
    let cfg = MoveConfig::default();
    for _ in 0..ticks {
        s = step(&s, input, &cfg, world, DT);
    }
    s
}

fn forward() -> PlayerInput {
    PlayerInput {
        move_axis: Vec2::new(0.0, 1.0),
        ..PlayerInput::default()
    }
}

#[test]
fn guide_recipes_build_a_level_the_client_can_play() {
    let calls = recipe_calls(GUIDE);
    let recipes: Vec<&str> = calls.iter().map(|(r, _)| r.as_str()).collect();
    for expected in [
        "start",
        "build_room",
        "platform_with_stairs",
        "recolor",
        "duplicate_group",
        "verify",
        "save",
        "prefab_pillars",
    ] {
        assert!(recipes.contains(&expected), "recipe {expected} missing");
    }

    let root = temp_root("cold_read");
    let mut s = McpServer::new(ServerConfig {
        port: 1,
        token: None,
        scene_paths: ScenePaths::new(&root),
        auto_connect: false,
    });
    for (recipe, call) in &calls {
        let name = call["name"].as_str().expect("call has a name");
        let out = call_tool(&mut s, name, &call["arguments"])
            .unwrap_or_else(|e| panic!("recipe {recipe}: {name} failed: {e}"));
        // The verify recipe's filters must find nothing wrong.
        if recipe == "verify" && name == "list_entities" {
            assert_eq!(out["count"], 0, "verify found problems: {out}");
        }
    }

    // Load the saved file exactly like `LIGHTGO_LEVEL=scenes/llm_test.json` does.
    let file = root.join("scenes/llm_test.json");
    // The test works in a temp dir; `LIGHTGO_KEEP_SCENE=1` also copies the result into the
    // repository's `scenes/` (git-ignored) so you can play the level the "LLM" built:
    // `LIGHTGO_LEVEL=scenes/llm_test.json cargo run --release -p client`.
    if std::env::var_os("LIGHTGO_KEEP_SCENE").is_some() {
        let repo_scenes = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scenes");
        std::fs::create_dir_all(&repo_scenes).unwrap();
        std::fs::copy(&file, repo_scenes.join("llm_test.json")).unwrap();
    }
    let level = lg_game::load_level(&file).expect("scene level loads");
    let mut world = World::new();
    register_world_types(&mut world);
    let n = lg_game::spawn_level(&mut world, &level).expect("mesh names valid");
    assert_eq!(n, 15 + 1, "15 pieces + the default Sun");
    sync_level_collision(&mut world);
    let collision = world.resource::<SharedCollision>().unwrap().clone();
    let col: &dyn CollisionWorld = &*collision.0;

    // Spawn rule: nothing solid within 5 m of the origin above the floor.
    for b in collision_boxes(&world) {
        let dx = (0.0f32).clamp(b.min.x, b.max.x);
        let dz = (0.0f32).clamp(b.min.z, b.max.z);
        let near = Vec2::new(dx, dz).length() < 5.0;
        assert!(!near || b.max.y <= 0.0, "spawn area blocked by {b:?}");
    }

    let cfg = MoveConfig::default();
    // The offline client spawns at the origin: it stands on the floor.
    let s0 = run(
        col,
        MoveState::new(Vec3::ZERO, &cfg),
        &PlayerInput::default(),
        8,
    );
    assert!(
        s0.on_ground && (s0.position.y - 0.01).abs() < 1e-3,
        "{s0:?}"
    );

    // Walk east (+X, yaw -90 deg) up the 0.3 m steps onto the platform (x 6..10, top 1.5).
    let start = MoveState {
        yaw: -FRAC_PI_2,
        ..MoveState::new(Vec3::new(2.0, 0.0, -8.75), &cfg)
    };
    let s1 = run(col, start, &forward(), 70); // ~1.1 s at 7 m/s
    assert!(s1.on_ground, "{s1:?}");
    assert!(
        (s1.position.y - 1.51).abs() < 0.01,
        "on the platform: {s1:?}"
    );
    assert!((6.0..10.0).contains(&s1.position.x), "{s1:?}");

    // Dropped from above, the platform holds (it is collidable, not just drawn).
    let drop = MoveState::new(Vec3::new(8.0, 6.0, -8.0), &cfg);
    let s2 = run(col, drop, &PlayerInput::default(), 128);
    assert!(
        s2.on_ground && (s2.position.y - 1.51).abs() < 0.01,
        "{s2:?}"
    );

    // The prefab recipe: 8 instances saved collapsed, expanded on load, the prefab edit
    // reached every instance and the recolored one kept its override.
    let text = std::fs::read_to_string(root.join("scenes/llm_prefabs.json")).unwrap();
    let scene = lg_command::Scene::from_json(&text).unwrap();
    assert_eq!(scene.instances.len(), 8, "{text}");
    assert_eq!(
        scene.entities.len(),
        15,
        "the pillars are instances, not entities"
    );
    let level = lg_game::load_level(&root.join("scenes/llm_prefabs.json")).unwrap();
    let mut world = World::new();
    register_world_types(&mut world);
    world.insert_resource(lg_command::PrefabLibrary::new(ScenePaths::new(&root)));
    let n = lg_game::spawn_level(&mut world, &level).expect("prefab level loads");
    assert_eq!(
        n,
        15 + 8 * 2 + 1,
        "15 pieces + 8 two-entity instances + the Sun"
    );
    for i in 2..=8 {
        let e = lg_command::identity::find_by_name(&world, &format!("pillar_{i}/shaft"))[0];
        let t = world.get::<lg_math::Transform>(e).unwrap();
        assert!((t.scale.y - 3.4).abs() < 1e-4, "pillar_{i}: {t:?}");
        assert!((t.translation.y - 1.9).abs() < 1e-4, "pillar_{i}: {t:?}");
    }
    let red = lg_command::identity::find_by_name(&world, "pillar_4/shaft")[0];
    assert!(world.get::<lg_engine::MaterialOverride>(red).is_some());
    let plain = lg_command::identity::find_by_name(&world, "pillar_5/shaft")[0];
    assert!(world.get::<lg_engine::MaterialOverride>(plain).is_none());
    assert_eq!(collision_boxes(&world).len(), 15 + 16, "instances collide");
    let _ = std::fs::remove_dir_all(&root);
}

/// Floor plus one box; the player starts at the origin and runs toward -Z.
fn obstacle(b: Aabb) -> AabbWorld {
    AabbWorld::from_aabbs([
        Aabb::new(Vec3::new(-50.0, -0.5, -50.0), Vec3::new(50.0, 0.0, 50.0)),
        b,
    ])
}

/// Run toward -Z from `start_z`, pressing jump on tick `jump_tick` (if any).
fn dash(world: &AabbWorld, start_z: f32, jump_tick: Option<usize>, ticks: usize) -> MoveState {
    let cfg = MoveConfig::default();
    let mut s = MoveState::new(Vec3::new(0.0, 0.0, start_z), &cfg);
    for t in 0..ticks {
        let input = PlayerInput {
            jump: Some(t) == jump_tick,
            ..forward()
        };
        s = step(&s, &input, &cfg, world, DT);
    }
    s
}

fn walks_up(h: f32) -> bool {
    let w = obstacle(Aabb::new(
        Vec3::new(-5.0, 0.0, -10.0),
        Vec3::new(5.0, h, -3.0),
    ));
    dash(&w, 0.0, None, 60).position.y > h
}

fn jumps_onto(h: f32) -> bool {
    let w = obstacle(Aabb::new(
        Vec3::new(-5.0, 0.0, -30.0),
        Vec3::new(5.0, h, -6.0),
    ));
    (0..90).any(|jt| {
        let s = dash(&w, 0.0, Some(jt), 160);
        s.on_ground && s.position.y > h
    })
}

fn jumps_across(gap: f32) -> bool {
    let w = AabbWorld::from_aabbs([
        Aabb::new(Vec3::new(-5.0, -0.5, 0.0), Vec3::new(5.0, 0.0, 30.0)),
        Aabb::new(Vec3::new(-5.0, -0.5, -40.0), Vec3::new(5.0, 0.0, -gap)),
    ]);
    (100..240).any(|jt| {
        let s = dash(&w, 25.0, Some(jt), 330);
        s.position.y > -0.05 && s.position.z < -gap
    })
}

fn passes_under(ceiling: f32, crouch: bool) -> bool {
    let w = obstacle(Aabb::new(
        Vec3::new(-5.0, ceiling, -10.0),
        Vec3::new(5.0, ceiling + 0.5, -3.0),
    ));
    let input = PlayerInput {
        crouch,
        ..forward()
    };
    let s = run(
        &w,
        MoveState::new(Vec3::ZERO, &MoveConfig::default()),
        &input,
        120,
    );
    s.position.z < -4.0
}

#[test]
fn world_numbers_in_the_guide_hold() {
    let cfg = MoveConfig::default();
    // Player box and eyes.
    assert_eq!(
        (cfg.half_width, cfg.stand_height, cfg.crouch_height),
        (0.4, 1.8, 1.2)
    );
    assert_eq!((cfg.stand_eye_height, cfg.crouch_eye_height), (1.65, 1.05));
    assert_eq!((cfg.max_speed, cfg.gravity), (7.0, 20.0));
    assert!((cfg.jump_speed() - 6.32).abs() < 0.005);

    // Apex and air time of a standing jump.
    let w = obstacle(Aabb::new(Vec3::splat(90.0), Vec3::splat(91.0)));
    let mut s = run(
        &w,
        MoveState::new(Vec3::ZERO, &cfg),
        &PlayerInput::default(),
        3,
    );
    let y0 = s.position.y;
    let jump = PlayerInput {
        jump: true,
        ..PlayerInput::default()
    };
    let (mut apex, mut ticks) = (y0, 0);
    loop {
        s = step(&s, &jump, &cfg, &w, DT);
        ticks += 1;
        apex = apex.max(s.position.y);
        if s.on_ground {
            break;
        }
    }
    assert!((apex - y0 - 1.0).abs() < 0.01, "apex {}", apex - y0);
    assert_eq!(ticks, 40, "air time 0.625 s");

    // Reach limits quoted in both documents.
    assert!(walks_up(0.45) && !walks_up(0.46), "step 0.45 m");
    assert!(jumps_onto(1.0) && !jumps_onto(1.01), "ledge 1.0 m");
    assert!(jumps_across(5.2) && !jumps_across(5.3), "gap 5.2 m");
    assert!(
        passes_under(1.81, false) && !passes_under(1.8, false),
        "headroom 1.81 m"
    );
    assert!(
        passes_under(1.21, true) && !passes_under(1.2, true),
        "crouched 1.21 m"
    );

    for doc in [GUIDE, LEVEL_CONVENTIONS] {
        for number in [
            "0.45 m", "1.0 m", "5.2 m", "1.81 m", "1.21 m", "1.65 m", "6.32 m/s",
        ] {
            assert!(doc.contains(number), "docs/llm must quote {number}");
        }
    }
}
