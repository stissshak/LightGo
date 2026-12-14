# Creating a LightGo game project (for LLM agents)

How to create a new game that uses the LightGo engine, build a first level in it, and
run it. Background and design: `docs/learn/21-game-projects.md`. Level-building rules:
`docs/llm/level-conventions.md`; tool recipes: `docs/llm/mcp-guide.md`.

## 1. Generate the project

From the engine repository root:

```sh
cargo run -p lightgo-cli -- new ../my_game --name "My Game"
```

- The folder must not exist (or be empty). The package name is derived from `--name`
  (or the folder name): lowercase, `_` for other characters.
- The engine is a path dependency by default (written relative to the project).
  `--git URL [--branch B | --tag T | --rev R]` uses a git dependency instead.
- Result: `Cargo.toml`, `Cargo.lock` (copy of the engine's), `rust-toolchain.toml`,
  `src/main.rs`, `scenes/main.json`, `README.md`, `.gitignore`, `assets/README.md`.

Check it builds (the first build compiles the engine: minutes):

```sh
cd ../my_game && cargo check && cargo test
```

## 2. What to edit

- **The level**: `scenes/main.json` (a scene file, same format `save_scene` writes). Meshes
  come from the engine's default library: `floor_cube/0`, `wall_cube/0`, `pillar_cube/0`,
  `stairs_cube/0`, `platform_cube/0`, `ledge_cube/0`, `crate_cube/0`, `corridor_cube/0`
  (all unit cubes; scale them). Keep the floor top at y = 0 and nothing solid within 5 m
  of the origin (players spawn on a ring 1.25..4.5 m around it).
- **The game**: `src/main.rs`, function `game()`:
  `Game::new(name, env!("CARGO_MANIFEST_DIR"))` with `.with_default_level(path)`,
  `.with_scene_folders([...])`, `.with_loadout(Loadout::all())`, `.with_plugin(P)`.
- **A new component**: copy `Spinner`: `#[derive(Debug, Clone, PartialEq, Reflect)]`,
  `#[reflect(default)]` + a `Default` impl, `///` docs on the type and fields (tools show
  them), then `registry.register::<T>()` in a plugin's `register_types`. Per-frame
  behavior goes in the plugin's `update(world, dt)`: client and editor Play only, never
  the server, so only visual changes (no colliders, pads or pickups).

## 3. Build a level with the MCP tools

Option A, live (sees the game's own components):

```sh
cd ../my_game
cargo run --release -- editor        # remote endpoint on by default (port 27016)
# or: cargo run --release -- --remote  (the game client)
```

Then use `lightgo-mcp` as usual (`status`, `spawn`, `set_field`, `save_scene` to
`scenes/<name>.json`). In the editor, Ctrl+S (or File > Save) writes into the game's
`scenes/`.

Option B, offline (engine components only): run `lightgo-mcp` with
`LIGHTGO_PROJECT_ROOT=/abs/path/to/my_game` so `load_scene` / `save_scene` use the game's
`scenes/` folder. Offline it rejects scenes that contain the game's own components
(e.g. `Spinner`: "unknown component type"); use option A for those.

## 4. Run it

```sh
cargo run                                   # play the default level
LIGHTGO_LEVEL=scenes/other.json cargo run   # another level
cargo run -- server                         # dedicated server (same LIGHTGO_LEVEL as clients)
cargo run -- --connect 127.0.0.1:27015      # join it
LIGHTGO_SMOKE_TEST_SECS=4 cargo run         # start, run 4 s, exit (check the log)
```

## Limits of the game API (first version)

No server-side game code (rules, modes), no per-game weapon table (only the starting
loadout), no HUD/menu hooks, movement tuning is the engine's. Do not try to work around
these from the game crate; they need engine changes (`docs/learn/21-game-projects.md`,
section 8).
