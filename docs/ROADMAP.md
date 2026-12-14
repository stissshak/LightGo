# LightGo roadmap

Agreed with the owner. Order can change; each item becomes one or more agent tasks.
Status as of 2026-12-14.

## Stage 2: visuals (almost done)
Done: lights, PBR, SVGF denoiser + A-SVGF, AA options (FXAA/SMAA/TAA/TAAU, CAS, presets),
hybrid raster visibility buffer, RT reflections with reflection denoising.

Next:
- **GI (diffuse bounce)**, ideally with a radiance cache that rough reflections can reuse.
- **Reflections, quality** (from how other engines do it; see "Reflections research" below):
  1. Neighbour ray reuse with a ratio estimator (Frostbite SSSR / SEED): trace once per
     pixel (or at half res), resolve each pixel from several neighbours' hits weighted by
     BRDF/PDF. Biggest win for mid-roughness noise, also while moving.
  2. Hit-distance-driven spatial filter (NVIDIA NRD ReBLUR): blur radius grows with hit
     distance and roughness, specular filtered in a view-facing plane.
  3. Rough reflections from the GI radiance cache (Lumen) instead of one ray per pixel.
  4. Local reflection probes as the fallback indoors instead of the sky.
  5. DLSS Ray Reconstruction as an optional plugin (replaces our denoisers on NVIDIA).
- DLSS / FSR upscaler plugins; multi-scattering energy compensation for rough metals.

## Stage 3: engine for other people
Done: CI (Linux + Windows); game project API v0 (`lightgo` facade, `Game` data +
`GamePlugin` hooks, `run`/`run_client`/`run_server`/`run_editor`, asset roots), the arena
as the first game crate (`games/arena`), client and editor as libraries, `lightgo new`
template + generator (`apps/lightgo-cli`); `docs/learn/21-game-projects.md`.
Next: hot reload (scene files, then Rust hot patching at `GamePlugin` boundaries),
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
  reprojection, roughness-aware spatial filter, parallax-driven history length.
