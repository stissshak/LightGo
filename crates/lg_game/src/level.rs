//! Loading the level and turning it into collision, identically on client and server.

use std::path::PathBuf;

use lg_assets::SceneAsset;
use lg_engine::AabbWorld;

/// The level loaded when `LIGHTGO_LEVEL` is not set, relative to the workspace root.
pub const DEFAULT_LEVEL: &str = "assets/levels/test_level.glb";

/// `LIGHTGO_LEVEL`, or the default test level. Relative paths are tried from the current
/// directory first, then from the workspace root (so `cargo run` works from anywhere in
/// the repository).
#[must_use]
pub fn level_path() -> PathBuf {
    let path = std::env::var_os("LIGHTGO_LEVEL")
        .map_or_else(|| PathBuf::from(DEFAULT_LEVEL), PathBuf::from);
    if path.is_relative() && !path.exists() {
        // CARGO_MANIFEST_DIR is crates/lg_game at compile time: two levels up is the root.
        let from_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(&path);
        if from_root.exists() {
            return from_root;
        }
    }
    path
}

/// The collision world for `level`: one solid box per scene node (its world-space AABB).
///
/// The test level is made only of axis-aligned boxes, so each node's AABB *is* its exact
/// shape (arbitrary meshes need a real physics engine: a later milestone).
///
/// Determinism: on an exact tie between two boxes the *first* one wins inside the sweep,
/// so the box order matters. We keep the file's node order, which is the same on every
/// machine that loads the same file. Client and server must load the same level file.
#[must_use]
pub fn collision_from_scene(level: &SceneAsset) -> AabbWorld {
    AabbWorld::from_aabbs(
        level
            .nodes
            .iter()
            .map(|node| (node.aabb.min, node.aabb.max)),
    )
}
