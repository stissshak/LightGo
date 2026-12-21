//! `cargo run -p editor [LEVEL] [--port N] [--no-remote]`: edit the arena game's scenes.
//! Options and environment variables are documented at the top of
//! `crates/lg_editor/src/lib.rs`.
//!
//! The whole editor is the `lg_editor` library; this binary only chooses the game. (The
//! file is not `src/main.rs` so that git can follow the old `apps/editor/src/` files to
//! `crates/lg_editor/src/` when merging older branches.)

mod spawn_points;

use lg_editor::GameEditorExt;

fn main() -> anyhow::Result<()> {
    // The arena plus an example editor plugin ("Spawn points" tab, Plugins menu,
    // Teleporter inspector button, viewport markers): see `spawn_points.rs`.
    let game = arena::game().with_editor_plugin(spawn_points::SpawnPoints);
    lg_editor::run(game, std::env::args().skip(1).collect())
}
