# LightGo roadmap

Agreed with the owner. Order can change; each item becomes one or more agent tasks.
Status as of 2026-12-14.

## The bigger plan (agreed 2026-12-14)

This supersedes the stage order below where they differ; the stage sections remain as the record of what is done.

### Where we are
- Rendering is strong: hybrid raster+RT, GI, reflections, denoisers, AA, and a profiler.
- Most other systems are thin: physics is boxes only, there is no animation, no prefabs, a fixed weapon table, one map format, and a single-threaded frame.

### Missing architecture foundations (the "bigger" part)
1. **Job system + parallel ECS:** run systems on all cores; workers for assets, culling and netcode.
2. **Render graph:** passes declare their inputs and outputs, and the graph handles barriers, resource aliasing and async compute. New effects then don't need manual sync.
3. **Asset pipeline:**
   - an import → cook → pack database with GUIDs and dependency tracking
   - hot reload of assets
   - BC7 textures, LODs at import time
4. **Prefabs / scene nesting:** reusable objects, overrides, and versioned scene files with migrations.
5. **World streaming:** big maps in cells, loading and unloading in the background (render + collision + net relevance).
6. **Physics:** a real character controller on meshes, plus rigid bodies (Rapier, or our own deterministic one for gameplay).
7. **Animation:** skeletons and skinning, blend trees, first-person view model, server-side hitboxes from poses.
8. **Gameplay framework:**
   - data-driven weapons/abilities/rules
   - server hooks and game modes
   - replicated components declared with `#[derive(Replicate)]` instead of hand-written snapshots
9. **Networking at scale:**
   - interest management
   - dedicated server builds, master server / server browser, relay/NAT
   - 32–64 players
   - replays and killcam from the snapshot stream
10. **UI framework:** a retained game UI (menus, HUD, scoreboard) that games can style, plus mouse and gamepad.
11. **Hot patching (Rust) and WASM mods** at plugin boundaries.
12. **Editor at scale:**
    - asset browser, prefab editing, multi-select
    - terrain/brush tools, lightmap-free lighting preview
    - editor plugins
13. **Platforms and shipping:** Windows/Linux packaging, crash reporter, settings/key binding UI, Steam integration later.

### Proposed order (game-maker features first)
- A: asset pipeline + prefabs + hot reload (scenes, assets, then Rust patching).
- B: gameplay framework: data-driven weapons/rules, server hooks, game modes, `#[derive(Replicate)]`.
- C: editor for makers: asset browser, prefab editing, multi-select, editor plugins, packaging button.
- D: game UI framework (menus/HUD/scoreboard games can style) + key binding settings.
- E: animation + physics upgrade (character controller on meshes, rigid bodies).
- F: under the hood when needed: job system + render graph, then streaming, net scale, LOD/culling.

### Progress
- A1 done (2026-12-20): versioned scene files (`format_version` + migration chain),
  prefabs (files, instances with diffed overrides, nesting, editor browser/inspector,
  MCP tools), hot reload of scenes, prefabs, glTF meshes and textures (editor on by
  default, client/server opt-in). See `docs/learn/23-prefabs-and-hot-reload.md`.
  Still open in A: the asset database (GUIDs, cook/pack, BC7, LODs), sound hot reload,
  Rust hot patching at `GamePlugin` boundaries (plan in docs/learn/23), editing a prefab
  "in isolation" in the editor, multi-select.
- B done (2026-12-20): weapons as data (`WeaponTable`, `weapons.json`), welcome handshake
  sending weapons + movement + loadout + replicated types with a content hash (protocol
  `0x4C470005`), server hooks (`on_server_start/tick/player_join/leave/damage/kill/pickup/
  trigger`, `is_relevant`), game modes (`ModeRules`; Deathmatch / TDM in `lg_fpskit`; the
  arena plays deathmatch), Tab scoreboard, `#[derive(Replicate)]` (whole-component deltas),
  MCP `get_game_data`/`set_game_data`, `TestMatch`. See docs/learn/24. Still open in B:
  per-field replication deltas + quantized floats, interest management behind
  `is_relevant`, client keys for weapon slots 3..7, game-defined sounds/effects, rules hot
  reload, HUD hooks (stage D).

- C1 done (2026-12-21): editor for makers: multi-select (Ctrl/Shift click, box select,
  group gizmo around center / active / individual pivots, mixed values "—" in the
  inspector, duplicate keeping prefab overrides, group rename, copy/paste as scene JSON),
  asset browser (folders, search, type filter, texture thumbnails, drag meshes into the
  view, sound preview), prefab editing in isolation (breadcrumb, Save / Back), editor
  plugins v0 (`with_editor_plugin`: panels, menus, inspector widgets, viewport drawing;
  "Spawn points" example), recent files, unsaved-changes prompt, layout persistence,
  resize-lag fix; Command API `duplicate` / `transform_entities`; MCP `get_selection`,
  `select_entities`, `open_prefab`, `close_prefab`. See docs/learn/25. Still open in C:
  per-entity textures (`MaterialOverride` has colors only), mesh preview thumbnails,
  dockable panels.
- C2 done (2026-12-21): packaging (`lightgo package [--server] [--archive zip|tar.gz]
  [--target linux|windows] [--all-assets] [--remote]`, `lg_package`): release build without
  the editor + headless server build (template features `client`/`editor`), referenced
  assets only (scenes -> prefabs -> glTF -> buffers/images, missing-file warnings), license
  notices from `cargo tree`, archives; packaged games find their data next to the exe
  (`lightgo-package.json`) and run in ship mode (log file, crash reports, no remote unless
  allowed, no hot reload); editor File > Package game; MCP `package_game`/`package_status`;
  CI `package` job (Linux + Windows artifacts). See docs/learn/26-packaging.md. Still open:
  AppImage/installers, code signing, cross-compiling to Windows (needs MinGW, untested).

- Rendering, exposure and sky light (2026-12-21): `Environment.sky_light` (closed
  levels: no sky lighting at all; gi_demo uses it), auto exposure (GPU histogram,
  center-weighted percentile metering, asymmetric adaptation, min/max EV, compensation,
  `ExposureZone`s with an editor gizmo, frozen in reference mode, F3 readout). See
  docs/learn/30. Still open: local exposure (UE5-style), a metering mask, a histogram
  debug view; the remaining real-time vs reference GI gap in gi_demo is DDGI smearing and
  leaks (docs/learn/20), not the ambient.

### Decided
- "Bigger" first means more features for game makers (2026-12-14).

### Questions for you
- Should the engine stay shooter-focused, or become general-purpose like Godot?
  - You lean general-purpose. My suggestion: a general 3D core (no shooter code in the engine crates, shooter parts become an optional "fps kit" plugin), but keep "best-in-class multiplayer + RT" as the identity. Skip 2D and mobile: RTX-only rules out mobile anyway, and a focused engine gets finished.
- Is a target "real game" and date useful, to drive priorities?
  - Answer: no fixed game or date; engine first, games later. A big goal is that LLMs can build games in LightGo, so every feature also ships its MCP tools, a schema/catalog entry and docs in docs/llm (as today).
  - Suggestion: after each stage, a test where an LLM builds a small game through MCP alone; whatever it struggles with becomes the next fix.

## Stage 2: visuals (almost done)
Done: lights, PBR, SVGF denoiser + A-SVGF, AA options (FXAA/SMAA/TAA/TAAU, CAS, presets),
hybrid raster visibility buffer, RT reflections with reflection denoising.

Next:
- **GI (diffuse bounce)**, ideally with a radiance cache that rough reflections can reuse.
- **Reflections, quality** (from how other engines do it; see "Reflections research" below):
  1. Done (M7e): neighbour ray reuse with a ratio estimator (Frostbite SSSR / SEED),
     `denoise_reflect.comp`, `reflection_reuse` setting. Still one ray per pixel at
     full res; half-res tracing is left for later (docs/learn/19, "Noise while moving").
  2. Done (M7e): hit-distance-driven spatial filter (ReBLUR-style blur width, limited
     by curvature) and history length sized by the same width. Not done: filtering in a
     view-facing plane (taps are screen-space).
  2b. Done (M7f): the boiling patches. Spatiotemporal blue noise for the reflection rays
     (our own texture, `blue_noise.rs`), BRDF sample bias toward the mirror direction
     (`reflection_bias`, default 0.5), ReBLUR-style history fix in the spatial filter.
     Tried and dropped: hit distance averaged over time, anti-firefly clamp, looser TAA
     clip (docs/learn/19, "Round 2"). Left: lag while the reflection slides.
  3. Rough reflections from the GI radiance cache (Lumen) instead of one ray per pixel.
  4. Local reflection probes as the fallback indoors instead of the sky.
  5. DLSS Ray Reconstruction as an optional plugin (replaces our denoisers on NVIDIA).
- DLSS / FSR upscaler plugins; multi-scattering energy compensation for rough metals.

## Stage 3: engine for other people
Done: CI (Linux + Windows); game project API v0 (`lightgo` facade, `Game` data +
`GamePlugin` hooks, `run`/`run_client`/`run_server`/`run_editor`, asset roots), the arena
as the first game crate (`games/arena`), client and editor as libraries, `lightgo new`
template + generator (`apps/lightgo-cli`); `docs/learn/21-game-projects.md`.
Next: Rust hot patching at `GamePlugin` boundaries (scene/prefab/asset hot reload done, A1),
server-side game hooks (rules, modes), weapons/HUD/movement per game, packaging
(exe/AppImage) from the editor, "first game in 30 minutes" tutorial.

## Stage 4: arena building blocks
Done: jump pads, teleporters, trigger volumes, pickups, local play with bots.
Next: doors/moving platforms, game modes (DM, TDM, CTF), sample arena map.

## Stage 5+
Skeletal animation + view model, game UI and replays/killcam/spectators, path tracing
mode, WASM mods, optional Rapier physics.

## Optimization track (planned, not started)
Mechanics an engine for other people needs so big levels stay fast. Order to be decided;
most need the profiler first.

**Measure first**
- Done (docs/learn/22-profiling.md): Tracy CPU + GPU zones behind `--features profile`
  (`lg_profile`), the in-game perf overlay (F3: Off / FPS / Detailed, saved) and the
  editor's View > Performance panel, benchmark mode (`LIGHTGO_BENCH`, JSON/CSV reports,
  `bench_compare`, `scripts/bench_baselines.sh`) with first baselines.
- Next: calibrated GPU timestamps (`VK_EXT_calibrated_timestamps`) for exact GPU zone
  placement in Tracy; a headless benchmark for the simulation/server (no GPU) that CI can
  run.

**Geometry**
- Mesh LODs: automatic simplification on import (meshoptimizer), LOD selection by screen
  size with hysteresis, dithered cross-fade (TAA hides the dither).
- HLOD: merge distant groups of objects into one simplified mesh.
- Impostors: octahedral impostors (pre-rendered views on a texture atlas) for far props
  and foliage.
- Meshlets / mesh shaders, Nanite-style cluster LOD (long term).
- Instancing for repeated meshes (one BLAS, many instances; already true for RT).

**Culling and GPU-driven rendering**
- Frustum culling on the GPU, Hi-Z two-phase occlusion culling.
- GPU-driven indirect draws (multi-draw-indirect) instead of one CPU draw per instance.
- Portal / PVS visibility for indoor arena maps (classic Quake-style, also usable for
  network relevance).

**Ray tracing specific**
- BLAS compaction, TLAS refit instead of rebuild, BLAS LODs for far geometry.
- Light culling (clustered lights) and many-light sampling (ReSTIR DI) so shadow rays
  scale with light count.
- Ray budgets per effect, half-res tracing with upscaled reconstruction.

**Textures and memory**
- GPU texture compression (BC7/BC5 via KTX2 / Basis), texture streaming by mip, virtual
  texturing (long term). Async uploads instead of blocking submits.

**Shading**
- Variable rate shading, async compute overlap (denoiser/post), shader permutation trim.

**CPU and simulation**
- Parallel ECS system scheduling / job system, cache-friendly hot loops, allocation-free
  frame loop.

**Network**
- Interest management (relevancy by distance / PVS), per-client snapshot budgets,
  bandwidth profiling.

## Reflections research (2026-12-14)
- Unreal Lumen: screen traces first, then hardware RT; hit-point lighting from a coarse
  Surface Cache by default, full "Hit Lighting" for quality; rough reflections reuse the
  GI screen-space radiance cache; filtering happens in a downsampled radiance cache.
- NVIDIA NRD ReBLUR: separate diffuse/specular signals, hit distance guides blur radius and
  enables specular occlusion; specular filtered in a view-facing plane.
- AMD FidelityFX Hybrid Reflections: stochastic SSR (hierarchical depth march) per pixel,
  ray tracing only where screen space fails, cubemap fallback above a roughness threshold,
  reflections can run at lower resolution and be upscaled.
- Frostbite / SEED: half-res stochastic rays, neighbour ray reuse with a BRDF/PDF ratio
  estimator to reconstruct full res, then temporal filtering.
- What LightGo already has: VNDF GGX rays, hit shading, hit distance, virtual-motion
  reprojection, neighbour ray reuse with a ratio estimator, a spatial filter and a
  parallax threshold sized by the reflection's blur width (hit distance, roughness,
  curvature), DDGI as the rough fallback (blended over 0.1 roughness below the cutoff).
