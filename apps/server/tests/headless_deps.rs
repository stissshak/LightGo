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
    for banned in [
        "lg_render",
        "lg_platform",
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
