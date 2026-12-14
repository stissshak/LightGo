//! `cargo run -p client`: play the arena game. Options and environment variables are
//! documented at the top of `crates/lg_client/src/lib.rs`.
//!
//! The whole client is the `lg_client` library; this binary only chooses the game. (The
//! file is not `src/main.rs` so that git can follow the old `apps/client/src/` files to
//! `crates/lg_client/src/` when merging older branches.)

fn main() -> anyhow::Result<()> {
    lg_client::run(arena::game(), std::env::args().skip(1).collect())
}
