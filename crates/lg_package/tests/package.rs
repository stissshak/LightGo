//! Packaging end to end without compiling: asset collection on a made-up project, the
//! written folder's layout, and the whole `package` pipeline on the engine repository
//! (the arena) with stand-in executables (`PackageOptions::prebuilt`).
//!
//! The real build (`cargo build --release` of a game) is exercised by
//! `apps/lightgo-cli/tests/new_project.rs` (`generated_project_packages`, `#[ignore]`)
//! and by the CI `package` job.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use lg_core::package::{MANIFEST_FILE, PackageManifest};
use lg_package::assets::{AssetSpec, collect};
use lg_package::{PackageOptions, write_package};

fn temp(tag: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("lg_package_{tag}"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// A game folder and an engine folder with a bit of everything.
fn sample_project(base: &Path) -> (PathBuf, PathBuf) {
    let game = base.join("game");
    let engine = base.join("engine");
    write(
        &game,
        "scenes/main.json",
        r#"{"format": "lightgo.scene", "format_version": 2,
            "mesh_libraries": ["assets/models/rock.gltf", "assets/models/missing.glb"],
            "entities": [{"id": 1, "components": {"StaticMesh": {"mesh": "rock/0/0"},
                          "Sound": {"file": "assets/sfx/hum.wav"}}}],
            "instances": [{"id": 9, "prefab": "prefabs/tower.prefab.json"}]}"#,
    );
    // Not a scene: ignored.
    write(
        &game,
        "scenes/notes.json",
        r#"{"todo": "assets/unused.glb"}"#,
    );
    write(
        &game,
        "prefabs/tower.prefab.json",
        r#"{"format": "lightgo.prefab", "format_version": 1, "entities": [],
            "instances": [{"id": 2, "prefab": "prefabs/lamp.prefab.json"}]}"#,
    );
    write(
        &game,
        "prefabs/lamp.prefab.json",
        r#"{"format": "lightgo.prefab", "format_version": 1, "entities": []}"#,
    );
    write(&game, "prefabs/unused.prefab.json", "{}");
    write(
        &game,
        "assets/models/rock.gltf",
        r#"{"buffers": [{"uri": "rock%20data.bin"}, {"uri": "data:application/octet-stream;base64,AA=="}],
            "images": [{"uri": "textures/rock.png"}, {"uri": "textures/gone.png"}]}"#,
    );
    write(&game, "assets/models/rock data.bin", "bin");
    write(&game, "assets/models/textures/rock.png", "png");
    write(&game, "assets/sfx/hum.wav", "wav");
    write(&game, "assets/unused.glb", "glb");
    write(&game, "weapons.json", "{}");
    write(&engine, "assets/levels/test_level.glb", "glb");
    write(&engine, "assets/sounds/jump.wav", "wav");
    write(&engine, "assets/sounds/land.wav", "wav");
    (game, engine)
}

#[test]
fn referenced_assets_are_collected_and_missing_ones_warned_about() {
    let (game, engine) = sample_project(&temp("collect"));
    let spec = AssetSpec {
        roots: vec![game.clone(), engine.clone()],
        scene_folders: vec!["scenes".into(), "assets".into()],
        data_files: vec!["weapons.json".into(), "mode.json".into()],
        ..AssetSpec::default()
    };
    let plan = collect(&spec);
    let files: Vec<&str> = plan.files.keys().map(String::as_str).collect();
    assert_eq!(
        files,
        [
            "assets/levels/test_level.glb",
            "assets/models/rock data.bin",
            "assets/models/rock.gltf",
            "assets/models/textures/rock.png",
            "assets/sfx/hum.wav",
            "assets/sounds/jump.wav",
            "assets/sounds/land.wav",
            "prefabs/lamp.prefab.json",
            "prefabs/tower.prefab.json",
            "scenes/main.json",
            "weapons.json",
        ],
        "{plan:#?}"
    );
    // Engine files come from the engine root, game files from the game root.
    assert!(plan.files["assets/sounds/jump.wav"].starts_with(&engine));
    assert!(plan.files["scenes/main.json"].starts_with(&game));
    // Exactly two warnings, each naming the file that referenced the missing one.
    assert_eq!(plan.warnings.len(), 2, "{:#?}", plan.warnings);
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.starts_with("scenes/main.json references `assets/models/missing.glb`"))
    );
    assert!(plan.warnings.iter().any(|w| {
        w.starts_with("assets/models/rock.gltf references `assets/models/textures/gone.png`")
    }));

    // --all-assets adds the unreferenced files too.
    let all = collect(&AssetSpec {
        all_assets: true,
        ..spec
    });
    assert!(all.files.contains_key("assets/unused.glb"));
    assert!(all.files.contains_key("prefabs/unused.prefab.json"));
}

#[test]
fn a_game_file_overrides_the_engine_file_at_the_same_path() {
    let (game, engine) = sample_project(&temp("override"));
    write(&game, "assets/sounds/jump.wav", "mine");
    let plan = collect(&AssetSpec {
        roots: vec![game.clone(), engine],
        scene_folders: vec!["scenes".into()],
        ..AssetSpec::default()
    });
    // The first root with `assets/sounds/` provides the whole set (as at run time).
    assert!(plan.files["assets/sounds/jump.wav"].starts_with(&game));
    assert!(!plan.files.contains_key("assets/sounds/land.wav"));
}

#[test]
fn the_package_folder_layout() {
    let base = temp("layout");
    let (game, engine) = sample_project(&base);
    let plan = collect(&AssetSpec {
        roots: vec![game, engine],
        scene_folders: vec!["scenes".into()],
        ..AssetSpec::default()
    });
    let exe = base.join("built_exe");
    std::fs::write(&exe, "exe").unwrap();
    let folder = base.join("dist/My_Game");
    let manifest = PackageManifest {
        name: "My Game".into(),
        id: "my_game".into(),
        client: Some("my_game".into()),
        ..PackageManifest::default()
    };
    let files = write_package(
        &folder,
        &manifest,
        &[(exe.clone(), "my_game".into())],
        &plan,
        lg_package::DEFAULT_SETTINGS,
        "notices",
    )
    .unwrap();
    for f in [
        "my_game",
        MANIFEST_FILE,
        "settings.json",
        "README.txt",
        "THIRD_PARTY_LICENSES.txt",
        "scenes/main.json",
        "prefabs/lamp.prefab.json",
        "assets/sounds/jump.wav",
    ] {
        assert!(folder.join(f).is_file(), "{f} missing");
        assert!(files.contains(&f.to_owned()), "{f} not reported");
    }
    // The folder is recognised as a package, with its manifest.
    let pkg = lg_core::package::detect(&folder.join("my_game")).expect("a package");
    assert_eq!(pkg.manifest, manifest);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(folder.join("my_game"))
            .unwrap()
            .permissions();
        assert_eq!(mode.mode() & 0o111, 0o111, "executable");
    }
    // Repackaging replaces the old package; a foreign folder is never deleted.
    write_package(&folder, &manifest, &[], &plan, "{}", "").unwrap();
    assert!(!folder.join("my_game").exists());
    let foreign = base.join("dist/Photos");
    write(&foreign, "cat.jpg", "meow");
    assert!(write_package(&foreign, &manifest, &[], &plan, "{}", "").is_err());
    assert!(foreign.join("cat.jpg").exists());
}

/// The whole pipeline on this repository (the arena, `[workspace.metadata.lightgo]`),
/// with stand-in executables instead of a release build.
#[test]
fn the_arena_packages_with_prebuilt_executables() {
    let base = temp("arena");
    let (client, server) = (base.join("c"), base.join("s"));
    std::fs::write(&client, "client").unwrap();
    std::fs::write(&server, "server").unwrap();
    let mut events = Vec::new();
    let report = lg_package::package(
        &PackageOptions {
            project: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."),
            out: Some(base.join("dist")),
            server: true,
            archive: Some(lg_package::ArchiveKind::TarGz),
            prebuilt: Some((client, Some(server))),
            offline: true,
            ..PackageOptions::default()
        },
        &mut |e| events.push(e),
        &Arc::new(AtomicBool::new(false)),
    )
    .expect("packaged");
    let folder = base.join("dist/LightGo_Arena");
    assert_eq!(report.folder, folder);
    let suffix = std::env::consts::EXE_SUFFIX;
    for f in [
        format!("arena{suffix}"),
        format!("arena-server{suffix}"),
        "games/arena/weapons.json".into(),
        "games/arena/mode.json".into(),
        "assets/levels/test_level.glb".into(),
        "assets/sounds/rifle_shot.wav".into(),
        "scenes/arena_demo.json".into(),
        "scenes/prefab_demo.json".into(),
        "prefabs/pillar.prefab.json".into(),
    ] {
        assert!(
            folder.join(&f).is_file(),
            "{f} missing: {:#?}",
            report.files
        );
    }
    let m = lg_core::package::detect(&folder.join("arena"))
        .unwrap()
        .manifest;
    assert_eq!(m.name, "LightGo Arena");
    assert_eq!(m.server.as_deref(), Some(&*format!("arena-server{suffix}")));
    assert!(!m.allow_remote);
    // License notices list real crates from `cargo tree`, with license texts.
    let notices = std::fs::read_to_string(folder.join("THIRD_PARTY_LICENSES.txt")).unwrap();
    assert!(
        notices.contains("ash 0.38"),
        "{}",
        &notices[..2000.min(notices.len())]
    );
    assert!(notices.contains("lg_render 0.1.0"));
    assert!(
        notices.contains("Permission is hereby granted"),
        "MIT text included"
    );
    // The client is built without the editor: no egui in its tree.
    assert!(!notices.contains("\negui "), "editor crates listed");
    assert!(report.archive.as_ref().is_some_and(|a| a.is_file()));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, lg_package::Event::Step(s) if s.starts_with("Collecting")))
    );
}
