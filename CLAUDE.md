# LightGo

A 3D game engine for online shooters: Rust + Vulkan (ash), hardware ray tracing optional (RTX 20+ recommended),
ECS-based, authoritative-server netcode. Architecture doc: https://claude.ai/artifact/933dwxJkhCEX6RrFkTvHS5

## Owner
Solo developer learning Rust, Vulkan and netcode through this project. Explain *why* in
comments for every non-obvious concept (Vulkan objects, sync, ECS storage, netcode), and add
a short explainer under `docs/learn/` when a milestone introduces a new topic.

## Layout
- `crates/lg_core`: logging, `FixedClock`, `Tick`, the client's settings file
  (`settings_file`). No engine deps.
- `crates/lg_math`: glam re-export + `Transform`.
- `crates/lg_ecs`: our own archetype ECS.
- `crates/lg_platform`: winit window + input as plain data.
- `crates/lg_assets`: glTF loading into CPU data (no Vulkan; the server uses it too).
- `crates/lg_net`: UDP transport, snapshots, client prediction, interpolation.
- `crates/lg_engine`: `App` + stages/plugins, input mapping, deterministic movement and
  combat building blocks (`combat`: weapons as data, predicted weapon state, hitboxes, ray
  casts, projectiles; libm only: see `clippy.toml` in that crate), player ECS glue, key
  bindings (`bindings`, docs/learn/33). Never depends on render/platform.
- `crates/lg_render`: Vulkan backend + render modes.
- `crates/lg_profile`: `zone!` / `frame_mark` (Tracy only with an app's `--features profile`;
  compiled out otherwise), frame-time statistics, `PerfMonitor` (perf overlay F3 / editor
  View > Performance), benchmark reports (`LIGHTGO_BENCH`). Headless. docs/learn/22.
- `crates/lg_audio`: sound effects on kira (silent fallback without a device / `LIGHTGO_MUTE=1`),
  our own 3D attenuation + panning, footstep tracker, `gen_sounds` example writing
  `assets/sounds/*.wav`. Client/editor only; never a dependency of the server or simulation.
- `crates/lg_reflect` (+ `lg_reflect_derive`): `#[derive(Reflect)]`, `Value` trees, schemas,
  field paths, `TypeRegistry` (component name -> vtable); `#[derive(Replicate)]` (binary
  net encoding, FNV net ids, `ReplicaRegistry`). Headless.
- `crates/lg_command`: Command API shared by the editor and the LLM/MCP front-end: stable
  `EntityId`/`Name`, JSON commands, undo/redo `History`, change events, JSON scene files,
  resource commands, Command JSON Schema, `ScenePaths` file allowlist, scene `format_version`
  + migrations, prefabs (`prefabs/*.prefab.json`, instances with overrides). docs/learn/23.
- `crates/lg_remote`: loopback TCP control endpoint any app can host (`pump` once per frame;
  `RemoteHost` hooks), blocking `RemoteClient`, `demo` headless reference host.
- `crates/lg_game`: rules shared by client and server (level collision, spawns, server
  combat + lag compensation, client weapon prediction/effects/HUD data, aim bot) + the
  `GameServer` tick (welcome handshake: weapons/movement/loadout/replicated types + hash)
  and `NetSession` client frame, `rules` (server hooks: events, `ServerCtx`, scores,
  `MatchState`, `GameMode`/`ModeRules`, `Scoreboard`), `replicate` (Replicate components
  in snapshots), `testing::TestMatch`, `hot_reload` (file watcher: editor on by default,
  client/server with `LIGHTGO_HOT_RELOAD=1`). Headless; same libm `clippy.toml` guard.
  docs/learn/24.
- `crates/lg_fpskit`: optional shooter kit: Deathmatch / Team Deathmatch game modes,
  `with_mode_file`. Headless, libm guard.
- `crates/lg_client`: the game client as a library (`run(game, args)`; `game.rs` = simple
  local simulation, `net_game.rs` = local/online play, `lib.rs` = window glue).
- `crates/lg_editor`: the editor as a library (`run(game, args)`).
- `crates/lightgo`: facade for game projects (re-exports, `Game`/`GamePlugin`, `run`,
  `run_server`; `run_client`/`run_editor` behind features no workspace package enables).
- `games/arena`: the arena game (`arena::game()`, rules in `games/arena/weapons.json` +
  `mode.json`: deathmatch), launched by the apps below.
- `apps/client`, `apps/editor`: thin launchers of the arena in `lg_client` / `lg_editor`.
- `apps/server`: headless dedicated server launcher (+ `examples/bot_client.rs` test bot).
- `apps/lightgo-cli`: `lightgo new <path>` game project generator (`template/`),
  `lightgo package` (builds a game for players).
- `crates/lg_package`: packaging library (CLI, editor File > Package game, MCP
  `package_game`): release client without the editor + headless server, referenced
  assets, license notices, zip/tar.gz. Packaged games: `lg_core::package` (marker
  `lightgo-package.json` next to the exe) + `lg_core::ship` (log file, crash reports).
  docs/learn/26.
- `apps/mcp`: `lightgo-mcp`, the MCP (LLM) server over stdio; live via `lg_remote` or offline.
- `apps/levelgen`: writes `assets/levels/test_level.glb` (box-only test level).
- `shaders/`: GLSL, compiled to SPIR-V with `glslc` (from shaderc).
- `fuzz/`: cargo-fuzz targets for everything that reads network input (`lg_net` decoders,
  replicated components, `lg_game` client and server dispatch); its own workspace (never
  built by `cargo build`/CI). `scripts/fuzz.sh <target> <seconds>`. docs/learn/31.

## Rules
- Before changing a subsystem, read its section in `AGENTS.md` ("How to", "Pitfalls learned")
  and the matching `docs/learn/` page.
- Simulation crates (`lg_ecs`, `lg_engine`, `lg_net`, `lg_game`, `lg_command`, `lg_reflect`,
  `lg_remote`; `lg_physics` once it exists) never depend on `lg_render`/`lg_platform`.
- `lg_audio` is presentation only: never a dependency of the server or of simulation crates
  (`apps/server/tests/headless_deps.rs` checks it).
- Gameplay never reads wall-clock time; it uses `Tick` and `FixedClock::dt()`.
- Bit-exact simulation: only `+ - * /`, `sqrt`, `abs/min/max/clamp/floor/round/%` and glam ops
  built from them; trig/transcendentals via `lg_engine::sim_math` (libm), no `mul_add`, no glam
  helpers with hidden trig (enforced by `clippy.toml` in `lg_engine` and `lg_game`).
- The golden test `golden_demo_final_position` pins movement bits: never update `GOLDEN`
  unless the movement change is intended, and say so in the commit.
- Every `unsafe` block has a `// SAFETY:` comment.
- Gate before merge: `cargo build`, `cargo test`, `cargo clippy --all-targets -- -D warnings`,
  `cargo fmt --check`, `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace`, no
  validation-layer errors in debug runs, and for `lg_ecs` (or any crate with storage
  `unsafe`): `cargo +nightly miri test -p <crate>`.
  `scripts/gate.sh` runs all of it: one line per step, the relevant errors of failing ones,
  logs in `target/gate/`, non-zero exit on failure; Miri only when `lg_ecs` or other storage
  `unsafe` changed against `main`.
- Commit only on a branch; the owner merges into `main` after review.
- Dev machine has an NVIDIA RTX 4060 Laptop plus an Intel iGPU: always prefer the discrete GPU.
