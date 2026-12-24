# {{NAME}}

A game made with the LightGo engine (Rust + Vulkan). It needs a Vulkan 1.3 GPU, and `glslc`
on the `PATH` to build the shaders. Hardware ray tracing (RTX 20 class or newer) is optional:
without it the picture is simpler and has no shadows yet.

```sh
cargo run                                  # play (offline, server rules in-process)
LIGHTGO_DEMO_BOTS=3 cargo run              # ... against 3 bots
cargo run -- editor                        # edit scenes/main.json; Ctrl+S saves it
cargo run -- server                        # headless dedicated server (UDP 27015)
cargo run -- --connect 127.0.0.1:27015     # play on that server
cargo run -- --remote                      # play + let an LLM (lightgo-mcp) drive the game
cargo test                                 # headless tests (the scene loads)
```

The first build compiles the whole engine (a few minutes); later builds only your code.

## Layout

| path | what |
|---|---|
| `src/main.rs` | the game: `game()` (name, folder, first level) and its plugins (`Spinner`) |
| `scenes/main.json` | the first level: floor, walls, sun, spawn pad, a spinning beacon, 4 lamp posts |
| `prefabs/lamp_post.prefab.json` | a prefab (post + glowing lamp + light) the level places 4 times: edit it once (in a text editor, or an instance in the editor + "Apply to prefab") and every lamp changes; the editor reloads it live |
| `assets/` | your own files (sounds in `assets/sounds/` replace the engine's set) |
| `Cargo.toml` | the engine dependency ({{ENGINE_SOURCE}}) |
| `rust-toolchain.toml` | the Rust version the engine is built and tested with |

Files are looked up in this folder first, then in the engine's (`assets/levels/test_level.glb`
holds the default meshes `floor_cube/0`, `wall_cube/0`, ... that the scene uses; the
default sounds are in `assets/sounds/`). Players spawn on a ring around the origin: keep
5 m around it clear (the green pad marks it).

## Ship it

```sh
lightgo package                          # dist/<name>/: the game for players
lightgo package --server --archive zip   # + a headless dedicated server, + a .zip
```

(`lightgo` is the engine's `apps/lightgo-cli`: `cargo install --path <engine>/apps/lightgo-cli`
once, or `cargo run -p lightgo-cli -- package --project <this folder>` from the engine.)
It builds in release **without the editor** (`--no-default-features --features client`:
see the `[features]` table in `Cargo.toml`), copies the files your scenes use (scenes,
prefabs, models, sounds, `weapons.json`, `mode.json`; warnings name missing ones) and
writes a README, default `settings.json` and license notices. The packaged game reads its
data from its own folder, writes logs and crash reports to the user's data folder, and
needs no Rust, engine checkout or environment variable. The editor has the same as
*File > Package game...*. Extra files: `[package.metadata.lightgo] extra_files` in
`Cargo.toml`. Details: the engine's `docs/learn/26-packaging.md`.

## Next steps

- Add a level piece: `cargo run -- editor`, Create menu, or ask an LLM through
  `lightgo-mcp` (engine `docs/llm/mcp-guide.md`; run the MCP server with
  `LIGHTGO_PROJECT_ROOT` set to this folder so `save_scene` writes here).
- Add a component: copy `Spinner` in `src/main.rs`, register it in a plugin.
- Read the engine's `docs/learn/21-game-projects.md` for what the game API can and cannot
  do yet.
