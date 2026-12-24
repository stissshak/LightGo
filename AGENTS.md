# AGENTS.md: working on LightGo as a coding agent

LightGo is a 3D engine for online shooters: Rust (edition 2024, MSRV 1.87) + Vulkan (`ash`)
with hardware ray tracing where the GPU has it (a raster-only picture without shadows where it
does not), our own archetype ECS, and an authoritative dedicated server with
client-side prediction. The owner is a solo developer *learning* Rust, Vulkan and netcode
through it. This file is self-contained; `CLAUDE.md` holds the same rules for Claude Code,
and `docs/learn/*.md` explain each subsystem (read the page for the area you touch).

## Commands

```sh
cargo build                                    # whole workspace (needs glslc for lg_render)
cargo test                                     # all unit, integration and doc tests
cargo clippy --all-targets -- -D warnings      # lints are errors
cargo fmt --check                              # rustfmt.toml: max_width = 100
cargo doc --no-deps --workspace                # must build without warnings
cargo +nightly miri test -p lg_ecs             # when lg_ecs (or any storage `unsafe`) changes
cargo run -p client --features profile         # Tracy zones (viewer 0.15.0), docs/learn/22
LIGHTGO_BENCH=20 cargo run --release -p client # benchmark report in target/bench/
cargo test -p <crate> <name> -- --nocapture    # one test with output
cargo deny check                               # dependency licenses, advisories, duplicates, sources (deny.toml)
scripts/fuzz.sh <target> <seconds>             # fuzz code that reads network input (nightly + cargo-fuzz), docs/learn/31
scripts/gate.sh                                # the whole merge gate below, one line per step
```

**Merge gate** (all must pass): build, test, clippy `-D warnings`, `fmt --check`, doc
without warnings, no Vulkan validation-layer errors in a debug run of the client
(`LIGHTGO_SMOKE_TEST_SECS=4 cargo run -p client`, then read the log), and Miri for `lg_ecs`
or any crate whose `unsafe` code changed.

`scripts/gate.sh` runs all of it with the cargo commands of CI's `check` job (`--workspace
--locked`, rustdoc `-D warnings`, plus the two steps for code behind features: `facade` =
`lightgo` with `client,editor`, `profile` = Tracy); change `ci.yml` and the script together.
It prints one line per step and, for a failing step, only the lines that matter (compiler
errors, failed tests, validation messages); full logs go to `target/gate/<step>.log`. Exit
status: 0 passed, 1 a step failed, 2 wrong options. Inherited `LIGHTGO_*` variables are
dropped for every step. The smoke run uses a fresh settings file and fails on `ERROR vulkan`
log lines, a panic on any thread, a non-zero exit, a client that hangs (60 s) or stops early,
or a log that does not show validation was on; validation *warnings* are only counted. Miri
runs only when, against `--base` (default `main`; committed, uncommitted and untracked files),
anything in `crates/lg_ecs` changed or a changed `.rs` file of another crate contains
`unsafe`; `lg_render`, `lg_platform` and `lg_core` are FFI that Miri cannot run, so they get
a note instead. `--miri` adds `lg_ecs` to that; `--no-miri` / `--no-smoke` leave a step out
(the last line then says `WITHOUT:`, so it is not a full gate).

## CI

`.github/workflows/ci.yml` (GitHub Actions; every PR and push to `main`):
- `check` on `ubuntu-latest` and `windows-latest`: `cargo build --workspace --all-targets`,
  `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings` (all `--locked`),
  plus `cargo fmt --check` and `cargo doc --no-deps --workspace` with
  `RUSTDOCFLAGS=-D warnings` on Linux. glslc: apt `glslc` (Linux), LunarG Vulkan SDK
  (Windows, via `GLSLC`).
- `miri`: `cargo +nightly miri test -p lg_ecs`.
- `check` also runs `cargo clippy -p lightgo --features client,editor` (the facade's
  windowed launchers, which nothing in the workspace enables; see `crates/lightgo/Cargo.toml`).
- `release` (pushes to `main` only, after `check`): release `client`, `server`, `editor`,
  `lightgo-mcp` + `assets/`, `scenes/` uploaded as artifacts per OS.
- `package` (pushes to `main` after `check`, or *Run workflow* on any branch):
  `lightgo package --server` of the arena and of a fresh `lightgo new` project on Linux and
  Windows, each packaged server started from a temp folder; folders uploaded as artifacts.

`.github/workflows/deny.yml` (every PR, push to `main`, and weekly): `cargo deny check` for
the main and the `fuzz/` workspace, policy in `deny.toml`. Never add an `ignore`, `exceptions`,
`clarify` or `skip` entry there, or a license to `allow`, without asking the owner.

The toolchain comes from `rust-toolchain.toml` (1.93 + clippy, rustfmt); bump it there,
deliberately (new clippy lints, egui's MSRV). CI runners have **no GPU and no display**:
tests must never create a window or a Vulkan device. A test that truly needs one must skip
(return early, printing why) when `LIGHTGO_NO_GPU=1` is set (CI sets it) or no Vulkan device
exists, and still run locally. CI does not replace the validation-layer smoke run of the
merge gate. Keep `Cargo.lock` committed and current (`--locked`).

## Workspace map

| path | what | depends on render/platform? |
|---|---|---|
| `crates/lg_core` | logging (+ in-memory log ring for remote `logs`), `FixedClock`, `Tick` | no |
| `crates/lg_math` | glam re-export + `Transform` | no |
| `crates/lg_ecs` | archetype ECS (`World`, queries, resources, `Schedule`); contains `unsafe` | no |
| `crates/lg_reflect`, `lg_reflect_derive` | `#[derive(Reflect)]`, `Value`, JSON Schema, `TypeRegistry`; `#[derive(Replicate)]` (compact binary encoding, net ids, `ReplicaRegistry`) | no |
| `crates/lg_command` | Command API: ids/names, commands, undo `History`, scene files (`format_version` + migrations), prefabs (`prefab.rs`), schemas, type catalog | no |
| `crates/lg_engine` | `App` + fixed 64 Hz loop, deterministic movement, combat, level components, lights (`lights.rs`: entities + `Environment`), `sim_math` | no |
| `crates/lg_assets` | glTF loading into CPU data: meshes (UVs, MikkTSpace tangents), PBR materials, images kept encoded (`decode` feature: renderer only) | no |
| `crates/lg_net` | UDP transport, snapshots, prediction, interpolation | no |
| `crates/lg_game` | game rules shared by server and client: level loading (prefabs expanded), spawns, combat, server/client loops (welcome handshake), bots, `hot_reload` (file watcher), `rules` (server hooks' events + `ServerCtx`, scores, `MatchState`, `GameMode`/`ModeRules`, `Scoreboard`), `replicate` (game world <-> snapshot entities), `testing::TestMatch` | no |
| `crates/lg_fpskit` | optional shooter kit: `Deathmatch`, `TeamDeathmatch`, `with_mode_file` (docs/learn/24) | no |
| `crates/lg_remote` | loopback TCP endpoint so tools drive a running app | no |
| `crates/lg_profile` | profiling: `zone!` (Tracy with `--features profile`, nothing otherwise), frame-time stats (percentiles, 1% low), `PerfMonitor` for the overlay/panel, benchmark reports + `bench_compare` example (docs/learn/22) | no |
| `crates/lg_audio` | sound effects (kira/cpal): silent fallback without a device, own 3D attenuation/panning, footstep tracker, generator of `assets/sounds/*.wav` (`committed_files_match_the_generator`); client and editor only, never the server | no |
| `crates/lg_platform` | winit window + input as plain data | yes (is platform) |
| `crates/lg_render` | Vulkan renderer (ray traced scene, overlay/HUD) | yes (is render) |
| `crates/lg_client` | the game client as a library, `lg_client::run(game, args)` (offline, `--connect`, `--remote`; sessions, HUD, menu, settings, audio) | yes |
| `crates/lg_editor` | the egui level editor as a library, `lg_editor::run(game, args)` | yes |
| `crates/lightgo` | facade for game projects: re-exports, `Game`/`GamePlugin`, `run`, `run_server` (the server loop); `run_client`/`run_editor` behind the `client`/`editor` features, which no workspace package may enable (feature unification would make the server link them) | no (features: yes) |
| `games/arena` | the arena game, `arena::game()` (the engine defaults; content in the root `scenes/`, `assets/`) | no |
| `apps/client`, `apps/editor`, `apps/server` | thin launchers (`launcher.rs`) running `arena::game()` in `lg_client` / `lg_editor` / `lightgo::run_server` | client/editor yes |
| `apps/lightgo-cli` | `lightgo new <path>`: generates a standalone game project from `template/`; `lightgo package`: builds it for players | no |
| `crates/lg_package` | packaging as a library (CLI, editor File > Package game, MCP `package_game`): `cargo metadata` project inspection, client/server `cargo build`, referenced-asset walk, license notices (`cargo tree`), folder + zip/tar.gz, background `Job` (docs/learn/26) | no |
| `apps/server` | dedicated server launcher; `examples/bot_client.rs`; `tests/headless_deps.rs` | no |
| `apps/mcp` | `lightgo-mcp`, MCP server for LLMs (tools, resources, prompts) | no |
| `apps/levelgen` | writes `assets/levels/test_level.glb` (with procedural PBR textures; `committed_level_is_up_to_date` checks it) | no |
| `scripts/` | `gate.sh`: the merge gate; `fetch_sample_assets.{sh,ps1}`: Khronos sample models into git-ignored `assets/external/` (licenses in `assets/external/LICENSES.md`); `fuzz.sh <target> <seconds>` | |
| `fuzz/` | cargo-fuzz targets for everything that reads network input: `lg_net` decoders, replicated components, `lg_game` client and server dispatch (own workspace: not in `cargo build`/CI); `support/` = fixtures + `gen_seeds` (docs/learn/31) | |
| `shaders/` | GLSL compiled to SPIR-V by `crates/lg_render/build.rs` | |
| `docs/learn/` | explainer per milestone; `docs/llm/`: docs for LLMs operating the engine | |

## Hard rules

1. **Simulation crates never depend on `lg_render` or `lg_platform`** (`lg_ecs`,
   `lg_engine`, `lg_net`, `lg_game`, `lg_command`, `lg_reflect`, `lg_remote`, and later
   `lg_physics`): the dedicated server is headless and links them. Nor on `lg_audio`:
   audio is presentation, fed one way by events (`lg_game::GameSound`), never read back
   (`apps/server/tests/headless_deps.rs` checks the server's tree).
2. **Gameplay never reads wall-clock time.** Use `Tick` / `CurrentTick` and
   `FixedClock::dt()` / `FixedDt`. Systems in `Stage::FixedUpdate` must be deterministic;
   `Stage::Update` / `Extract` must not change server-relevant state.
3. **Bit-exact simulation.** Client prediction compares states with `==`. In simulation code
   only `+ - * /`, `sqrt`, `abs/min/max/clamp/floor/round/%` and glam ops built from them;
   trig and transcendental functions come from `lg_engine::sim_math` (pure-Rust `libm`);
   no `mul_add`, no glam helpers with hidden trig (`Quat::from_rotation_y`, `slerp`, ...).
   Enforced by `disallowed-methods` in `crates/lg_engine/clippy.toml` and
   `crates/lg_game/clippy.toml` (keep the two in sync). Simulate with `input.quantized()`.
   Details: `docs/learn/04-game-loop-and-movement.md`, "Determinism rules".
4. **The golden test** `lg_engine::demo::tests::golden_demo_final_position` pins the bits of
   a scripted movement run. If it fails after your change, you changed simulation results:
   that is a determinism/compatibility event, not a number to update casually. Update
   `GOLDEN` only for an intended movement change, and say so in the commit.
5. **Every `unsafe` block has a `// SAFETY:` comment** saying why it is sound. Storage
   `unsafe` (mostly `lg_ecs`) must pass Miri.
6. **Prefer the discrete GPU** (the dev machine has an RTX 4060 Laptop plus an Intel iGPU).
   Ray tracing is optional: without it the renderer takes a raster-only path (no shadows yet,
   `docs/learn/32-without-ray-tracing.md`). Everything that touches rays must check for it.
7. **Explain the why.** Comment every non-obvious concept (Vulkan objects, sync, ECS
   storage, netcode) for a learner, and add a page under `docs/learn/` when a milestone
   introduces a new topic.
8. Commit only on a branch; the owner merges after review.

## How to

**Add a component** (editable by tools, saved in scenes):
1. Define it next to the system that uses it with
   `#[derive(Debug, Clone, PartialEq, lg_reflect::Reflect)]`, `#[reflect(default)]` plus a
   `Default` impl so partial JSON works; `///` docs on the type and fields become the
   schema docs tools show; `#[reflect(readonly)]`, `#[reflect(range(min, max))]`,
   `#[reflect(skip)]` as needed (see `crates/lg_reflect/src/lib.rs`).
2. Register it in `crates/lg_engine/src/reflect.rs` (`register_types`, or
   `register_resource` for a resource; `register_scene_resource` if scene files should
   save it, like `Environment`), or, for a game's own component, in a `GamePlugin`'s
   `register_types` (`docs/learn/21-game-projects.md`). Name color fields
   `*color*` (`Vec3` RGB or `Vec4` RGBA, linear): the editor shows a color picker for them.
3. Update the registered-type lists asserted in `crates/lg_command/src/tests.rs` and
   `crates/lg_engine/src/reflect.rs`; it then appears in `list_component_types` and in the
   MCP `lightgo://catalog` automatically (`crates/lg_command/src/catalog.rs` test checks
   its minimal example works).

**Add a system:** a `fn(&mut World)`; add it with
`app.add_system(Stage::FixedUpdate, my_system)` (order of `add_system` = run order within
a stage) or bundle it in a `Plugin` (`crates/lg_engine/src/app.rs`, `player.rs` for an
example). Read `FixedDt` / `CurrentTick` resources, never `Instant`. If the server must
run it too, it goes into `lg_engine`/`lg_game`, not an app.

**Keys and key bindings** (`docs/learn/33-key-bindings.md`): never test a `KeyCode` for a
game action. Actions are rows of `lg_engine::bindings::ACTIONS` (id, label, category,
default inputs); `Bindings::frame_input` turns inputs into a `FrameInput` for the client
*and* the editor's Play mode, which pass a closure "is the input with this name down?". A
new action: a row there, its use in `frame_input` (or `Bindings::is_down`), the test
`default_table_equals_the_old_keys`. A new key: `bindings/names.rs`, in `INPUTS` *and* in
`named_input_functions!`. Action ids and input names are stored in players' files: never
rename one. Fixed keys (`fixed_reason`): Escape, Tab, F1..F12, arrows, Enter, Backspace; a
new hotkey of the engine should be an F key and must do nothing while
`Menu::is_capturing()`. Stored in the `bindings` section of `client_settings.json`, which
`lg_core::settings_file` reads and writes (one section per topic: `save_section` replaces a
whole section, so give new data its own).

**Add or tune a weapon:** weapons are data: a row in the game's `weapons.json`
(`WeaponTable`; the arena's is `games/arena/weapons.json`, the engine default
`WeaponTable::builtin()` in `crates/lg_engine/src/combat/weapon.rs`). No wire change: the
server sends its table in the welcome (`crates/lg_net/src/replication/welcome.rs`) and
clients predict with it; the snapshot sends ammo for as many weapons as the table has.
Limits: 1..=7 weapons (`PlayerInput::weapon_slot` is 3 bits), `WeaponTable::validate`
rules; keys 1 to 7 select the slots (`lg_engine::bindings::ACTIONS`); `sound` must be an `lg_audio::Sfx` stem, `effect` `tracer`/`rocket`.
The arena's file must stay equal to the old table (`games/arena/src/lib.rs`
`arena_weapons_equal_the_old_table`): change both on purpose. MCP: `get_game_data` /
`set_game_data`. A *new field* in `WeaponDef` is a welcome format change: encoder and
decoder in `welcome.rs` destructure it exhaustively (the compiler points there), bump
`PROTOCOL_ID`. Background: `docs/learn/07` and `docs/learn/24-gameplay-framework.md`.

**Add a server rule / game mode:** a `GamePlugin` with `on_*` hooks
(`crates/lg_game/src/project.rs`, events and `ServerCtx` in `rules.rs`), or a `GameMode`
wrapped in `ModeRules` (`lg_fpskit` for examples). Hooks run only on the server, inside
the tick (order in `crates/lg_game/src/server.rs` module docs), never in client
prediction; deterministic like all simulation code. State clients must see: a
`#[derive(Replicate)]` component registered in `register_replicated`, spawned in
`ctx.world`. Test with `lg_game::testing::TestMatch` (`crates/lg_game/tests/gameplay.rs`,
`crates/lg_fpskit/tests/modes.rs`). Recipe: `docs/llm/game-projects.md` section 6.

**Extend the snapshot / any wire format safely:**
1. Change encode and decode together (`crates/lg_net/src/replication/messages.rs`; input
   bytes in `crates/lg_engine/src/input.rs`), and the format comment above `encode`.
2. Bump the low byte of `PROTOCOL_ID` in `crates/lg_net/src/transport/mod.rs` so old and
   new builds ignore each other (`0x4C470005` today: the welcome handshake, replicated
   entities, 3-bit weapon slot).
3. Respect the size limits: one packet is at most `MAX_PACKET_SIZE` = 1200 B, a snapshot
   must fit one message (`MAX_MESSAGE_SIZE` = 1174 B, no fragmentation). Re-check the
   worst case (`crates/lg_game/tests/combat.rs`, 16 players + 20 rockets + 32 events) and
   `cargo test -p lg_net bandwidth -- --nocapture`; bound every new list (`MAX_SNAPSHOT_*`).
4. Tests: round trip full and delta (`delta_snapshots_equal_full_and_are_small`),
   prediction stays bit-exact (`rtt_100ms_with_loss_reconciles_bit_exact`), and
   `malformed_bytes_never_panic` (decoders must reject, never panic, on any input).
5. Fuzz it: after changing code that reads network input (`lg_net` decoders,
   `#[derive(Replicate)]` field kinds, `lg_game` client/server dispatch), run the matching
   `scripts/fuzz.sh` target. A new message, event or field kind also needs a seed in
   `gen_seeds` (`fuzz/support`): without one the fuzzer may never reach it.

**Add an MCP tool** (`apps/mcp/src/tools.rs`):
- A new Command API op: add the `Command` variant (`crates/lg_command/src/command.rs`),
  execute it in `exec.rs` (a mutation also returns its inverse command, which is how undo works), add it to `OPS`
  and `op_params` in `crates/lg_command/src/schema.rs` (a compile-time match reminds you),
  then one row in `COMMAND_TOOLS`. The schema test deserializes a sample built from it.
- An app-side action (like `screenshot`): add the method to `crates/lg_remote`
  (`protocol.rs` method list, a `RemoteHost` hook with a default in `endpoint.rs`,
  implement it in `crates/lg_client/src/remote.rs` / `crates/lg_remote/src/demo.rs`), then an
  `Action` variant and a `Tool` entry in `tools.rs`, handled in `McpServer::run`
  (`apps/mcp/src/lib.rs`).
- Write descriptions for an LLM (when to use it, what returns), keep `readOnlyHint` honest,
  and add tests to `apps/mcp/tests/mcp.rs` (in-process JSON-RPC; live tests use the demo
  host). If tool behavior or numbers change, update `docs/llm/mcp-guide.md` /
  `level-conventions.md`; `apps/mcp/tests/guide.rs` runs the guide's recipes verbatim.

**Materials and textures** (`docs/learn/13-pbr-materials.md`): GPU structs must match the
shader byte for byte (`GpuMaterial` 96 B, `GpuMeshInfo` 32 B, `GpuInstanceData` 112 B, size
tests in `scene.rs`/`dynamic.rs`); the BRDF and ray cone LOD have CPU copies with tests in
`crates/lg_render/src/pbr.rs`: change both together. Never enable `lg_assets/decode` from a
crate the server links (`apps/server/tests/headless_deps.rs` checks `cargo tree`).
Extra glTF files for a scene go in its `mesh_libraries` (names `<stem>/<mesh>/<prim>`).

**Denoiser** (`docs/learn/14-denoising.md`, `crates/lg_render/src/denoise/`): `rt_scene.comp`
writes a G-buffer + split lighting (`shaders/gbuffer.glsl`, one descriptor set); four
compute passes (`denoise_*.comp`) filter it, plus A-SVGF temporal gradients (the trace's
`gradient_mode` dispatch before the trace + `denoise_gradient.comp`; docs/learn/14 9b).
The binding table in `denoise/pass.rs`, the
push constants (`DenoisePush` 64 B, trace push 256 B) and the CPU math copies in
`denoise/math.rs` have tests that tie them to the shaders: change both together. Moving
things need a stable `key` (`LevelInstance`/`DynamicInstance`) for motion vectors; a
teleport/cut of the camera sets `FrameParams::reset_history`. Debug with
`LIGHTGO_DEBUG_VIEW=motion|history|variance|noisy|gradient|...`; per-pass GPU ms are in the
client's once-a-second log line.

**Anti-aliasing / upscaling** (`docs/learn/15-anti-aliasing-and-upscaling.md`,
`crates/lg_render/src/post/`): after the composite (tonemapped image at render
resolution = output x `render_scale`): FXAA, SMAA (3 passes) or TAA/TAAU, then a bicubic
upscale (non-TAA modes below scale 1), then CAS; the final image is blitted from GENERAL.
`PostPush` (44 B), the bindings in `post_common.glsl` and the TAA constants have tests in
`post/pass.rs` / `post/math.rs`. TAA jitters the primary rays; motion vectors stay
*unjittered* (do not change that without reading section 3 of the doc). SMAA's lookup
textures are third-party data (`crates/lg_render/data/smaa/README.md`, MIT). Player
options live in `RenderSettings` (`aa`, `render_scale`, `sharpen`, `QualityPreset`); the
client saves them (`crates/lg_client/src/settings.rs`).

**GPUs without ray tracing** (`docs/learn/32-without-ray-tracing.md`): `Device::ray_tracing` is
`None` (no extension enabled) when the GPU lacks it or with `LIGHTGO_RT=off`;
`Renderer::supports_ray_tracing()` tells apps. `LIGHTGO_GPU=<part of the name>` picks a GPU
(`intel` on the dev machine is a real GPU without ray tracing). Rules for new render code:
(1) objects, usage flags, descriptor types, stages and access masks of the ray tracing
extensions only `if device.ray_tracing.is_some()`; (2) shader code that traces goes inside
`#ifndef NO_RAY_TRACING` in `scene_shading.glsl`; (3) a setting that needs rays is limited in
`crates/lg_render/src/features.rs`, never in the app's `RenderSettings`; (4) a shader that also
runs without rays joins the list in `vulkan/shader.rs`
(`ray_free_shaders_declare_no_ray_tracing`). GPU choice: `vulkan/select.rs` (pure, tested).
Check a render change on both paths: `LIGHTGO_RT=off cargo run -p client`.

**Hybrid renderer** (`docs/learn/18-hybrid-rendering.md`, `RenderSettings.primary` =
`Raster` (default) | `RayTraced`, client `LIGHTGO_PRIMARY=raster|rt`): a raster pass
(`raster_pass.rs`, `gbuffer_raster.vert/.frag`, dynamic rendering, reversed-Z, vertex
pulling, one draw per TLAS instance in TLAS order) writes a *visibility buffer* (instance
id + 1, triangle; G-buffer binding 11); `hybrid_shade.comp` then runs the same shader as
`rt_scene.comp` (both are `scene_shading.glsl`, `#ifdef RASTER_PRIMARY`), intersecting the
pixel's camera ray with that triangle instead of tracing it. Edit shading in
`scene_shading.glsl` only. GPU timer labels: `raster` + `shade` vs `trace`.

**RT reflections** (`docs/learn/19-rt-reflections.md`; `RenderSettings.reflections`, set by the
preset: on for Balanced (default), off for Competitive/Performance, `QualityPreset::reflections`;
+ `reflection_cutoff` 0.6; client `LIGHTGO_REFLECTIONS=on|off|<cutoff>`;
`reflected_highlights` (default off, `LIGHTGO_REFLECTED_HIGHLIGHTS=on|off`): lamp highlights
on what a reflection ray hits, noisy, doc 19 "Highlights inside reflections"; debug view
`Reflections`): in `scene_shading.glsl`, pixels below the cutoff trace one VNDF-sampled GGX
ray (`trace_reflection`: simplified hit material, 1 shadow ray per light, sky on miss) that
replaces the sky-only specular ambient (linear blend over the last 0.1 roughness), written
to `lit_specular` (rgb + hit distance in `.a`, 0 = none). Denoising: temporal specular
history fetched with surface motion blended with *virtual motion* by roughness
(`denoise_temporal.comp`; `DenoisePush` is 208 bytes: + `prev_view_proj`, `inv_view_proj`,
`camera_position`) + the clamp (raw box: 3x3; 5x5 for reflections blurrier than 8 px with
`reflected_highlights` on); reflections that blurry also get a small recurrent blur of the history, an outlier limit, a
~27-frame history and a "did the reflected light change" test (doc 19, "Flickering
highlights"), then a spatial filter at read time in `denoise_composite.comp` (only pixels
with a traced reflection). CPU copies + tests: `denoise/math.rs` `reflection_virtual_point`,
`specular_virtual_weight`, `specular_filter_radius`, `specular_filter_weight`,
`history_blur_radius`, `firefly_scale`, `change_alpha`. `gi_trace.comp` also sets
`g_reflection_hit`: rules only for the image's own reflections hang on `g_mirror_hit`.
Cutoff = `TracePushConstants.reflection_cutoff` (offset 236, 0 = off). CPU copies and
tests: `pbr.rs` `sample_ggx_vndf`, `ggx_vndf_pdf`, `reflection_blend`.

**Global illumination / DDGI** (`docs/learn/20-global-illumination.md`; `lg_engine::gi`
(`GiVolume` component: Transform = center, `half_extents`, `probe_spacing`, `rays_per_probe`,
`hysteresis`, biases, `intensity`, `enabled`; `ProbeGrid` math; `gi_source(world, level_bounds)`
= first enabled volume, all disabled = off, none = auto-fit around `Renderer::level_bounds()`,
computed live, never added to the scene), `RenderSettings.gi` (`Off`/`Ddgi`, on in every
preset) + `gi_rays_per_probe` (Performance 64) + `gi_probes` (sphere display), client
`LIGHTGO_GI`, `LIGHTGO_GI_RAYS`, `LIGHTGO_GI_PROBES`, debug view `GiIrradiance` ("gi", a
shading-pass flag, the composite shows it as Final). Renderer: `crates/lg_render/src/gi/`
(`math.rs` CPU copies + tests, `pass.rs` atlases/buffers + `GiState`), apps call
`Renderer::set_gi(&GiSettings)` per frame. Passes before raster/trace, sharing the trace pass
layout (set 0 bindings 6-12, `gi_common.glsl`): `gi_trace.comp` (includes
`scene_shading.glsl` with `SCENE_SHADING_NO_MAIN`), `gi_update_irradiance/distance.comp`
(`gi_update.glsl`, border fused), `gi_probe_state.comp`; timer labels `gi_trace`,
`gi_update`, `gi_probes`. Lookups (`gi_sample.glsl` `gi_lookup`, modes DIFFUSE/DIR2/CHEAP)
replace the hemisphere ambient in `indirect_light`; GI goes to `lit_base` (not denoised).
Tiles are 8x8 for both atlases (`GI_DISTANCE_TEXELS` 8 on purpose: measured, see the doc).
Demo + round-trip test: `scenes/gi_demo.json` (`lg_game` level.rs `gi_demo_world`).

**Exposure / sky light** (`docs/learn/30-exposure-and-sky-light.md`): `Environment.sky_light`
(false = `env_horizon.w` 0: no hemisphere ambient, secondary rays see black; CPU-side,
`lg_render::lights::sky_light_strength`), `Environment.exposure_mode` Manual/Auto +
`exposure_*` limits, `ExposureZone` component (`lg_engine::exposure`, `world_exposure(world,
camera)`), apps call `Renderer::set_auto_exposure(Option<&AutoExposure>)` per frame.
Renderer: `crates/lg_render/src/exposure/` (`math.rs` CPU copies + tests, `pass.rs` state
buffer = denoise set binding 14, adapt pipeline, readbacks). The composite meters a 64-bin
log2 histogram (`FLAG_METER`), `exposure_adapt.comp` adapts (timer `exposure`), frozen in
reference mode. Constants are duplicated in `lg_engine::exposure`, `exposure/math.rs` and
`shaders/exposure_common.glsl` (tests compare them). Client `LIGHTGO_EXPOSURE`,
`LIGHTGO_EXPOSURE_EV`, `LIGHTGO_SKY_LIGHT`.

**GI quality check** (`scripts/gi_check.sh`, `docs/testing-reference.md` "Automated GI
check"): scores real-time GI against the reference path tracer on gi_demo with NVIDIA FLIP
(needs the RTX GPU and a visible window; not in CI). Before a GI or shading change run
`--save-baseline`, after it `--baseline main` (exit 0 ok, 1 worse, 2 the check failed). Two
methods in one build: `--set LIGHTGO_GI=... --save-baseline a`, then `--set ... --baseline a`.
Measured noise 0.0056, threshold 0.01. FLIP favours dark images: read RT/Ref lum and the `gi`
rows too. After changing shared shading, lights or the path tracer: `--regen-reference`.
Still camera only: check motion by eye.

**Arena volumes** (`docs/learn/16-arena-gameplay-volumes.md`, `crates/lg_engine/src/gameplay.rs`,
`crates/lg_game/src/gameplay.rs`): `TriggerVolume` + `JumpPad` / `Teleporter` (destination
by entity `Name`, exit faces its -Z). Applied right after `step` by `step_with_volumes` on
the server *and* in client prediction (pads must never cause corrections); anything they
change lives in `MoveState` (`trigger_cooldown`, `teleport_seq`) so replays rewind it. Server
and online client build `(collision, volumes)` with `lg_game::level_simulation` from the same
`LIGHTGO_LEVEL` (glTF or scene file). `teleport_seq` is replicated (protocol `0x4C470003`):
remote interpolation snaps on change. Demo: `scenes/arena_demo.json`; online test
`crates/lg_game/tests/arena.rs`.
Pickups (`lg_engine::pickup`, `docs/learn/16` section 6): `Pickup { kind: Health | Armor |
Ammo | Weapon, respawn_secs, radius }` on a `Transform` entity (no mesh; the client draws
items). Server-only rules in `lg_game::pickups` (after combat; lowest player id wins a
tie); `lg_game::level_pickups` numbers items in entity order on both sides. Snapshots
carry an availability bitset (`ItemStates`, <= 64 items, sent only when it changed vs.
the baseline) + `Pickup { item, player }` events; own combat has armor, reserve ammo and
owned weapons (protocol `0x4C470004`). Not predicted; ammo/weapon grants are replayed on
the client's weapon prediction (no corrections). Players spawn with `Loadout::default()`
(rifle only; the server's loadout reaches clients in the welcome). Health cap 100 (overheal 200,
-1/s), armor cap 100 absorbing 2/3. Online test `crates/lg_game/tests/pickups.rs`.

**Add a shader:** put `name.<stage>` (`.comp`, `.vert`, `.frag`, `.rgen`, ...) in
`shaders/`; `crates/lg_render/build.rs` compiles every stage file with `glslc
--target-env=vulkan1.3 -Werror` into `OUT_DIR`, and the renderer embeds it with
`include_bytes!` (`crates/lg_render/src/vulkan/shader.rs`). Shared code goes in `.glsl`
include files. `GLSLC=/path/to/glslc` overrides the compiler.

**Scene format / prefabs / hot reload** (`docs/learn/23-prefabs-and-hot-reload.md`):
- Changing the scene file format: bump `SCENE_FORMAT_VERSION` in
  `crates/lg_command/src/scene.rs`, append a `fn(&mut serde_json::Value)` migration to
  `MIGRATIONS` (raw JSON, old version -> new), update `scene_schema` in `schema.rs` and
  the `v1_scenes_migrate...`/`every_checked_in_scene...` tests in `prefab_tests.rs`. Never
  edit an old migration. Prefab files have their own `PREFAB_FORMAT_VERSION`.
- Prefabs: `prefabs/*.prefab.json` (`Prefab`), instances in scenes (`InstanceRecord`:
  prefab, placement, overrides by field path, added/removed components, removed members).
  In a World an instance is expanded (`PrefabInstance` on the root, `PrefabMember` on every
  entity; derived ids `(instance << 32) | key`); `export_scene` collapses it again by
  diffing against the prefab (`prefab::collapse`). Ops: `instantiate_prefab`,
  `create_prefab_from_entities`, `apply_overrides_to_prefab`, `revert_override`,
  `unpack_prefab`, `save_prefab`, `get_prefab`, `get_instance`, `list_prefabs`. A World
  that loads scenes with instances needs a `PrefabLibrary` resource (`spawn_level` adds
  one with `project::scene_paths()`; tests use `PrefabLibrary::new(ScenePaths::new(dir))`
  or `in_memory()`).
- Hot reload: `lg_game::hot_reload` (notify watcher + pure `Debouncer` + `ContentMemo`
  for self-writes). Editor: on by default (`LIGHTGO_HOT_RELOAD=0` disables); client and
  server: `LIGHTGO_HOT_RELOAD=1`. Mesh/texture reload = `lg_game::reload_meshes` +
  `Renderer::load_scene` (waits for the GPU to be idle; re-add meshes added later, like
  the client's player/effect meshes).

**Game projects** (`docs/learn/21-game-projects.md`, LLM steps in
`docs/llm/game-projects.md`): `cargo run -p lightgo-cli -- new ../my_game [--name N]
[--git URL]` writes a standalone project (its own workspace, engine by path/git, the
engine's `Cargo.lock` and toolchain). A game = `lg_game::project::Game` (data: name, root,
default level, scene folders, loadout) + `GamePlugin`s (`register_types`, `update`:
client/editor-Play presentation only). Launchers `install` it once (`OnceLock`); engine
code reads it via `lg_game::level_path()`, `project::scene_paths()`, `lg_game::loadout()`,
`project::name()` and the `lg_engine::reflect::set_game_types` hook in
`register_world_types`. Relative files resolve through asset roots
(`lg_core::paths`: game root, then engine root; `LIGHTGO_PROJECT_ROOT`,
`LIGHTGO_ENGINE_ROOT`). Template: `apps/lightgo-cli/template/` (its scene is loaded by
`tests/new_project.rs`; `generated_project_builds` is `#[ignore]`: run with
`cargo test -p lightgo-cli -- --ignored` after changing the facade or template).
Never enable `lightgo/client` or `lightgo/editor` from a workspace package
(`apps/server/tests/headless_deps.rs` fails).

**Packaging** (`docs/learn/26-packaging.md`, `crates/lg_package`): `lightgo package
[--server] [--archive zip|tar.gz] [--target linux|windows] [--all-assets] [--remote]
[--debug]` in a game folder (`cargo run -p lightgo-cli -- package` packages the arena via
`[workspace.metadata.lightgo.package]` in the root `Cargo.toml`). A packaged game is
recognised by `lightgo-package.json` next to its executable (`lg_core::package`): both
asset roots become the exe folder (never the compile-time source tree), `Game::new`
ignores its root argument, and ship mode applies (`lg_core::ship::init(app)`: log file +
crash-report panic hook; hot reload off; `--remote` only if packaged with `--remote`;
player settings in `<config>/<id>/` over the package's `settings.json`). Launchers call
`lg_core::ship::init` instead of `log_init::init`. Data shipped = scene folders' scenes
and what they reference (keep references as project-relative strings: `mesh_libraries`,
`prefab`, any `*.glb/.gltf/.png/.wav` value); anything loaded by a computed name needs
`[package.metadata.lightgo] extra_files`. The template's `[features]` table
(`client`/`editor` forwarded to `lightgo`) is what lets the package leave out the editor
and build a headless server (`generated_server_build_is_headless`).
`lg_package::DEFAULT_SETTINGS` must match the client's defaults (test in
`lg_client/src/settings.rs`). `LIGHTGO_CRASH_TEST=1`, `LIGHTGO_NO_DIALOG=1` for testing.

**Run things:**
```sh
cargo run -p client                                    # offline (server rules in-process)
LIGHTGO_DEMO_BOTS=4 cargo run -p client                # + 4 in-process AimBot players
LIGHTGO_RT=off cargo run -p client                     # as on a GPU without ray tracing (editor too)
LIGHTGO_GPU=intel cargo run -p client                  # choose the GPU by a part of its name
cargo run -p server                                    # UDP 0.0.0.0:27015 (LIGHTGO_PORT)
cargo run -p client -- --connect 127.0.0.1:27015       # online client
cargo run -p server --example bot_client -- --connect 127.0.0.1:27015 --script shoot --secs 20
cargo run -p client -- --remote                        # client + loopback control port 27016
cargo run -p lg_remote --example headless_host         # live target for lightgo-mcp, no GPU
cargo run -q --release -p mcp                          # the MCP server (what .mcp.json runs)
cargo run -p levelgen                                  # regenerate the test level
cargo run -p lightgo-cli -- new ../my_game             # a new game project
LIGHTGO_LEVEL=scenes/x.json cargo run --release -p client   # play a scene file (offline)
LIGHTGO_NETSIM="latency=40,jitter=5,loss=2" ...       # simulate a bad network
```
Client env vars are listed at the top of `crates/lg_client/src/lib.rs`.
Offline play and the editor's Play mode host the real `GameServer` in-process
(`lg_game::LocalHost` over `MemoryNetwork`, see `docs/learn/16` section 7): same rules,
HUD, kill feed and sounds as online. `LIGHTGO_SIMPLE_OFFLINE=1` keeps the old
movement-only client simulation (collision follows live tool edits).

**Where tests live:** unit tests in `#[cfg(test)] mod tests` (or `src/tests.rs`) of each
crate; integration tests in `crates/lg_game/tests/` (online play, combat, local play),
`crates/lg_net/tests/transport.rs`, `crates/lg_remote/tests/endpoint.rs`,
`apps/mcp/tests/` (MCP protocol, guide recipes and world numbers); the movement suite is
`crates/lg_engine/src/movement/tests.rs`. Renderer changes have no automated test: run
the client (smoke test, `LIGHTGO_SCREENSHOT=out.png`) and check validation output.

## Pitfalls learned

- **Wayland throttles hidden windows:** a minimized, covered or screen-locked client runs
  at ~20 FPS on KWin (vsync blocks in acquire/present). The FPS log line flags it; do not
  read it as a performance regression. While minimized nothing renders, so a remote
  `screenshot` waits (MCP gives up after 20 s).
- **KDE/KWin may ignore window resize requests:** the smoke test's
  `request_inner_size(960, 540)` is not guaranteed to resize, so it does not prove
  swapchain recreation; resize by hand to test that.
- **The golden determinism test** fails on any change to movement math, libm, glam or a
  disallowed std call slipping in; treat it as a compatibility alarm (rule 4).
- Clippy's determinism guard only covers `lg_engine` and `lg_game` (nearest
  `clippy.toml`); simulation code placed elsewhere is unguarded.
- **Replicated components have a size limit:** at most 512 bytes encoded each and 32 per
  entity. The server leaves out the rest and warns once; clients never see it.
- **Tick numbers from the network can be anything:** write `a.saturating_sub(b) > limit`,
  never `a > b + limit`, which overflows near `u32::MAX` (a panic in debug builds).
- **A server slot is not reused while its events are unread** (`lg_net` transport): or the
  game applies the old client's last messages to the new one and kicks the wrong player.
  Keep it that way when touching the transport.
- `Name` is not a reflected component: tools set names through `spawn {name}` / `rename`.
- `assets/levels/test_level.glb` is generated: change `apps/levelgen`, then re-run it;
  scene-file levels use it as their mesh library, so mesh names (`crate_cube/0`, ...) are an
  interface (MCP guide, saved scenes).
- `serde_json` has `preserve_order` on: field order in JSON follows declaration order,
  and tests compare against that.
