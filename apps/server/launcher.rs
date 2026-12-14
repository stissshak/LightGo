//! `cargo run -p server [--port N]`: host the arena game as a headless dedicated server.
//! The loop and its environment variables: `crates/lightgo/src/server.rs`
//! (`lightgo::run_server`).

fn main() -> anyhow::Result<()> {
    lightgo::run_server(arena::game(), std::env::args().skip(1).collect())
}
