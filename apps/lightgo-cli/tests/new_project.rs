//! `lightgo new` end to end: generate a project into a temporary folder and check it.
//!
//! - `generates_a_complete_project` (fast): files, placeholders, dependency lines.
//! - `template_scene_loads_with_the_engine`: the first level loads with the engine's
//!   real scene loader (and a copy of the template's `Spinner` component).
//! - `generated_project_builds` (`#[ignore]`: it compiles the whole engine into a
//!   separate target folder, minutes the first time): `cargo check --all-targets` and
//!   `cargo test` in the generated project, exactly what a user runs. Run it with
//!   `cargo test -p lightgo-cli -- --ignored --nocapture`.

use std::path::{Path, PathBuf};
use std::process::Command;

use lightgo_cli::{EngineSource, NewProject, engine_root, generate};

/// A fresh, empty temporary folder for one test.
fn temp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("lightgo_new_{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn new_project(dir: &Path, name: Option<&str>) -> Vec<PathBuf> {
    generate(&NewProject {
        path: dir.to_owned(),
        name: name.map(str::to_owned),
        engine: EngineSource::Path(engine_root()),
    })
    .expect("generate")
}

#[test]
fn generates_a_complete_project() {
    let dir = temp_dir("files").join("rocket_arena");
    let files = new_project(&dir, Some("Rocket Arena"));
    for rel in [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        ".gitignore",
        "README.md",
        "src/main.rs",
        "scenes/main.json",
        "prefabs/lamp_post.prefab.json",
        "weapons.json",
        "mode.json",
        "assets/README.md",
    ] {
        assert!(files.contains(&dir.join(rel)), "{rel} not written");
        let text = std::fs::read_to_string(dir.join(rel)).unwrap();
        assert!(!text.contains("{{"), "{rel} has an unfilled placeholder");
    }
    let cargo = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap();
    assert!(cargo.contains("name = \"rocket_arena\""), "{cargo}");
    assert!(cargo.contains("\n[workspace]\n"), "own workspace: {cargo}");
    assert!(
        cargo.contains("lightgo = { path = \"") && cargo.contains("crates/lightgo\""),
        "{cargo}"
    );
    // The engine's windowed parts are the project's own features (so `lightgo package`
    // can leave the editor out, or build a headless server).
    assert!(
        cargo.contains("default = [\"client\", \"editor\"]")
            && cargo.contains("client = [\"lightgo/client\"]")
            && cargo.contains("editor = [\"lightgo/editor\"]"),
        "{cargo}"
    );
    let main = std::fs::read_to_string(dir.join("src/main.rs")).unwrap();
    assert!(main.contains("Game::new(\"Rocket Arena\""));
    // The project folder must not exist or be empty.
    assert!(
        generate(&NewProject {
            path: dir.clone(),
            name: None,
            engine: EngineSource::Path(engine_root()),
        })
        .is_err()
    );
}

/// The template's `Spinner`, mirrored here (the engine crates cannot see the template's
/// code); same name and fields, so the scene's component loads.
#[derive(Debug, Clone, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
struct Spinner {
    degrees_per_second: f32,
}

impl Default for Spinner {
    fn default() -> Self {
        Self {
            degrees_per_second: 45.0,
        }
    }
}

#[test]
fn template_scene_loads_with_the_engine() {
    use lg_reflect::ReflectWorldExt;
    let mut world = lg_ecs::World::new();
    lg_engine::reflect::register_world_types(&mut world);
    world.registry_mut().register::<Spinner>();
    let scene = lg_command::Scene::from_json(lightgo_cli::T_SCENE).expect("valid scene");
    // The scene places the template's prefab (as the game would read it from prefabs/).
    let mut prefabs = lg_command::PrefabLibrary::in_memory();
    prefabs
        .insert(
            "prefabs/lamp_post.prefab.json",
            lg_command::Prefab::from_json(lightgo_cli::T_PREFAB).expect("valid prefab"),
        )
        .unwrap();
    world.insert_resource(prefabs);
    lg_command::load_scene(&mut world, &scene).expect("loads");
    assert_eq!(scene.instances.len(), 4);
    assert_eq!(world.query::<&lg_engine::StaticMesh>().count(), 9 + 4 * 2);
    assert_eq!(world.query::<&lg_engine::JumpPad>().count(), 1);
    assert_eq!(world.query::<&lg_engine::PointLight>().count(), 4);
    assert_eq!(world.query::<&lg_engine::DirectionalLight>().count(), 1);
    let spin: Vec<f32> = world
        .query::<&Spinner>()
        .map(|s| s.degrees_per_second)
        .collect();
    assert_eq!(spin, [90.0]);
    // The spawn area (5 m around the origin, y 0..2) is free of colliders, the floor top
    // is at y = 0 (docs/llm/level-conventions.md).
    for (t, _) in world.query::<(&lg_math::Transform, &lg_engine::BoxCollider)>() {
        let (min, max) = (t.translation - t.scale * 0.5, t.translation + t.scale * 0.5);
        let in_spawn = min.x < 5.0 && max.x > -5.0 && min.z < 5.0 && max.z > -5.0;
        let in_height = max.y > 0.001 && min.y < 2.0;
        assert!(
            !(in_spawn && in_height),
            "collider in the spawn area: {t:?}"
        );
    }
}

#[test]
fn template_rules_files_load() {
    // The engine's own rifle and rocket launcher, and a deathmatch.
    let weapons = lg_engine::combat::WeaponTable::from_json(lightgo_cli::T_WEAPONS).unwrap();
    assert_eq!(weapons, lg_engine::combat::WeaponTable::builtin());
    let mode = lg_game::rules::ModeConfig::from_json(lightgo_cli::T_MODE).unwrap();
    assert_eq!(mode.teams, 0);
    assert_eq!(mode.score_limit, 20);
}

/// Run `cargo <args>` in `dir`, panicking with its output on failure.
fn cargo(dir: &Path, target: &Path, args: &[&str]) {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    println!("$ cargo {} (in {})", args.join(" "), dir.display());
    let status = Command::new(cargo)
        .args(args)
        .current_dir(dir)
        .env("CARGO_TARGET_DIR", target)
        // The engine's tests run with this set; the generated project's need no GPU
        // either, but don't let the outer value change its behavior.
        .env_remove("RUSTFLAGS")
        .status()
        .expect("run cargo");
    assert!(
        status.success(),
        "cargo {} failed in {}",
        args.join(" "),
        dir.display()
    );
}

#[test]
#[ignore = "compiles the whole engine in a separate target folder (minutes); run with --ignored"]
fn generated_project_builds() {
    let dir = temp_dir("build").join("my_game");
    new_project(&dir, None);
    // A target folder that survives between runs, so the second run is incremental.
    let target = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("lightgo_new_target");
    // `--offline`: the copied Cargo.lock pins versions the engine already downloaded.
    cargo(&dir, &target, &["check", "--all-targets", "--offline"]);
    cargo(&dir, &target, &["test", "--offline"]);
}
