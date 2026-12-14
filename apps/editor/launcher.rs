//! `cargo run -p editor [LEVEL] [--port N] [--no-remote]`: edit the arena game's scenes.
//! Options and environment variables are documented at the top of
//! `crates/lg_editor/src/lib.rs`.
//!
//! The whole editor is the `lg_editor` library; this binary only chooses the game. (The
//! file is not `src/main.rs` so that git can follow the old `apps/editor/src/` files to
//! `crates/lg_editor/src/` when merging older branches.)

fn main() -> anyhow::Result<()> {
    lg_editor::run(arena::game(), std::env::args().skip(1).collect())
}
