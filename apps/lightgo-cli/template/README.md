# {{NAME}}

A game made with the LightGo engine (Rust + Vulkan, hardware ray
tracing: needs an RTX 20-class GPU or newer, and `glslc` on the `PATH` to build the
shaders).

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

## Next steps

- Add a level piece: `cargo run -- editor`, Create menu, or ask an LLM through
  `lightgo-mcp` (engine `docs/llm/mcp-guide.md`; run the MCP server with
  `LIGHTGO_PROJECT_ROOT` set to this folder so `save_scene` writes here).
- Add a component: copy `Spinner` in `src/main.rs`, register it in a plugin.
- Read the engine's `docs/learn/21-game-projects.md` for what the game API can and cannot
  do yet.
