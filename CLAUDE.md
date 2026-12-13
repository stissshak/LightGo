# LightGo

A 3D game engine for online shooters: Rust + Vulkan (ash), ray tracing required (RTX 20+),
ECS-based, authoritative-server netcode. Architecture doc: https://claude.ai/artifact/933dwxJkhCEX6RrFkTvHS5

## Owner
Solo developer learning Rust, Vulkan and netcode through this project. Explain *why* in
comments for every non-obvious concept (Vulkan objects, sync, ECS storage, netcode), and add
a short explainer under `docs/learn/` when a milestone introduces a new topic.

## Layout
- `crates/lg_core`: logging, `FixedClock`, `Tick`. No engine deps.
- `crates/lg_math`: glam re-export + `Transform`.
- `crates/lg_ecs`: our own archetype ECS.
- `crates/lg_platform`: winit window + input as plain data.
- `crates/lg_assets`: glTF loading into CPU data (no Vulkan; the server uses it too).
- `crates/lg_engine`: `App` + stages/plugins, input mapping, deterministic movement and
  combat building blocks (`combat`: weapons as data, predicted weapon state, hitboxes, ray
  casts, projectiles; libm only: see `clippy.toml` in that crate), player ECS glue. Never
  depends on render/platform.
- `crates/lg_render`: Vulkan backend + render modes.
- `crates/lg_audio`: sound effects on kira (silent fallback without a device / `LIGHTGO_MUTE=1`),
  our own 3D attenuation + panning, footstep tracker, `gen_sounds` example writing
  `assets/sounds/*.wav`. Client/editor only; never a dependency of the server or simulation.
- `crates/lg_reflect` (+ `lg_reflect_derive`): `#[derive(Reflect)]`, `Value` trees, schemas,
  field paths, `TypeRegistry` (component name -> vtable). Headless.
- `crates/lg_command`: Command API shared by the editor and the LLM/MCP front-end: stable
  `EntityId`/`Name`, JSON commands, undo/redo `History`, change events, JSON scene files,
  resource commands, Command JSON Schema, `ScenePaths` file allowlist.
- `crates/lg_remote`: loopback TCP control endpoint any app can host (`pump` once per frame;
  `RemoteHost` hooks), blocking `RemoteClient`, `demo` headless reference host.
- `crates/lg_game`: rules shared by client and server (level collision, spawns, server
  combat + lag compensation, client weapon prediction/effects/HUD data, aim bot) + the
  `GameServer` tick and `NetSession` client frame. Headless; same libm `clippy.toml` guard.
- `apps/client`: game client binary (`game.rs` = local simulation, `main.rs` = window glue).
- `apps/server`: headless dedicated server binary (+ `examples/bot_client.rs` test bot).
- `apps/mcp`: `lightgo-mcp`, the MCP (LLM) server over stdio; live via `lg_remote` or offline.
- `apps/levelgen`: writes `assets/levels/test_level.glb` (box-only test level).
- `shaders/`: GLSL, compiled to SPIR-V with `glslc` (from shaderc).

## Rules
- Simulation crates (`lg_ecs`, `lg_physics`, `lg_net`) never depend on `lg_render`/`lg_platform`.
- Gameplay never reads wall-clock time; it uses `Tick` and `FixedClock::dt()`.
- Every `unsafe` block has a `// SAFETY:` comment.
- Gate before merge: `cargo build`, `cargo test`, `cargo clippy --all-targets -- -D warnings`,
  `cargo fmt --check`, no validation-layer errors in debug runs, and for `lg_ecs` (or any crate
  with storage `unsafe`): `cargo +nightly miri test -p <crate>`.
- Dev machine has an NVIDIA RTX 4060 Laptop plus an Intel iGPU: always prefer the discrete GPU.
