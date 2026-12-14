//! The dedicated server must stay headless: no renderer, no window, no GPU API, no audio
//! (`lg_audio` and its sound backend: a server has no speakers, and audio is never part
//! of the simulation), and no image codecs (textures are decoded only by the renderer; `lg_assets` keeps images
//! encoded unless its `decode` feature is on). Checked on the real dependency graph with
//! `cargo tree`, so a new dependency anywhere below the server is caught.

use std::process::Command;

#[test]
fn server_dependency_tree_is_headless() {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let out = Command::new(cargo)
        .args([
            "tree",
            "--offline",
            "-p",
            "server",
            "-e",
            "normal",
            "--prefix",
            "none",
            "-f",
            "{p} {f}",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run cargo tree");
    assert!(
        out.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tree = String::from_utf8_lossy(&out.stdout);
    let crates: Vec<&str> = tree
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert!(crates.contains(&"lg_assets"), "sanity: {tree}");
    // The launcher runs the arena game through the headless facade.
    assert!(
        crates.contains(&"lightgo") && crates.contains(&"arena"),
        "{tree}"
    );
    for banned in [
        "lg_render",
        "lg_platform",
        "lg_client",
        "lg_editor",
        "ash",
        "winit",
        "gpu-allocator",
        "image",
        "png",
        "zune-jpeg",
        "egui",
        "lg_audio",
        "kira",
        "cpal",
    ] {
        assert!(
            !crates.contains(&banned),
            "the server depends on `{banned}`:\n{tree}"
        );
    }
    // lg_assets is built without its `decode` feature for the server.
    for line in tree.lines().filter(|l| l.starts_with("lg_assets ")) {
        assert!(!line.contains("decode"), "lg_assets with decode: {line}");
    }
}

/// Cargo *unifies* features across every package of one build: if any workspace package
/// enabled `lightgo/client` (or `editor`), `cargo build --workspace` (CI's release build
/// too) would give the server's `lightgo` that feature, linking the renderer and audio
/// into the dedicated server. `cargo tree --workspace` resolves features exactly like such
/// a build, so: nothing headless may lead to `lg_client` / `lg_editor` there.
#[test]
fn no_workspace_package_turns_on_windowed_lightgo_features() {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    for windowed in ["lg_client", "lg_editor"] {
        let out = Command::new(&cargo)
            .args([
                "tree",
                "--offline",
                "--workspace",
                "-e",
                "normal",
                "--prefix",
                "none",
                "-f",
                "{p}",
                "-i",
                windowed,
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("run cargo tree");
        assert!(
            out.status.success(),
            "cargo tree failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let tree = String::from_utf8_lossy(&out.stdout);
        let users: Vec<&str> = tree
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        for headless in ["lightgo", "arena", "server"] {
            assert!(
                !users.contains(&headless),
                "`{headless}` depends on `{windowed}` in a workspace build:\n{tree}"
            );
        }
    }
}
