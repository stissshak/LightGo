# 22. Profiling: measure before you optimize

Every item of the optimization track (LODs, culling, BLAS compaction, a job system...)
starts with the same question: *where does the time go?* Guessing is usually wrong. This
milestone adds three tools, from "always there" to "opt in":

| tool | what | how |
|---|---|---|
| perf overlay | frame time, FPS, 1% low, frame-time graph, CPU per phase, GPU per pass, counts | **F3** in the client (Off / FPS / Detailed), **View > Performance** in the editor |
| benchmark mode | a fixed run of a scene, written as a JSON + CSV report | `LIGHTGO_BENCH=20` (or `--bench 20`) |
| Tracy | every zone of every frame on a timeline, CPU and GPU | `cargo run -p client --features profile` + the Tracy 0.15.0 viewer |

Code: `crates/lg_profile` (statistics, zones, reports), `crates/lg_render/src/perf_overlay.rs`
(drawing), `crates/lg_client/src/perf.rs` (client glue), `crates/lg_editor/src/perf_panel.rs`
(editor panel).

## CPU time vs GPU time

The CPU and the GPU are two processors working **in parallel**, one or two frames apart:

```text
CPU:  [frame N: input, sim, record commands] [frame N+1 ...] [frame N+2 ...]
GPU:                     [frame N: trace, denoise, post]  [frame N+1 ...]
```

The CPU *records* a command buffer and submits it; the GPU *executes* it later, while the
CPU already works on the next frame. A frame takes as long as the **slower** of the two:

- **CPU-bound**: the GPU finishes early and waits for the next submission. Making shaders
  faster changes nothing. In the overlay: CPU phases add up to the frame time, `waits:
  fence` is near 0.
- **GPU-bound**: the CPU finishes early and then *waits* in `vkWaitForFences` for the GPU
  to free a frame slot. In the overlay: `render` is big, but most of it is `waits: fence`,
  and `GPU ms total` is close to the frame time.
- **Presentation-bound** (vsync, or the compositor): the CPU waits in
  `vkAcquireNextImageKHR` (`waits: acquire`). Neither processor is busy: the frame rate is
  the monitor's (or KWin throttling a hidden window, ~20 FPS).

That is why the overlay shows both, plus the waits: "render 12 ms" alone says nothing.

## Why frame time beats FPS

FPS is `1000 / frame time`, **averaged over a second**. Two problems:

1. **It is not linear.** 60 -> 50 FPS is 16.7 -> 20 ms: +3.3 ms. 200 -> 190 FPS is 5.0 ->
   5.3 ms: +0.26 ms. "We lost 10 FPS" means wildly different costs. Milliseconds add up:
   2 ms of shadows + 3 ms of denoising = 5 ms, at any frame rate.
2. **The average hides hitches.** 59 frames of 10 ms and one of 400 ms is "~1 s per 60
   frames = 60 FPS", but the player saw a 0.4 s freeze.

So the overlay leads with milliseconds and shows a **frame-time graph**: one bar per frame,
newest on the right, guide lines at 16.7 ms (60 FPS) and 33.3 ms (30 FPS). A flat graph is
smooth; a comb of tall bars is stutter, whatever the FPS counter says.

## Percentiles and the 1% low

Sort the frame times of a run. The **p-th percentile** is the time p% of the frames beat:

- **p50** (median): the typical frame. Unlike the average, one hitch does not move it.
- **p95 / p99**: the slow tail. p99 = 20 ms means 1 frame in 100 took 20 ms or more.
- **max**: the single worst frame (noisy: one OS hiccup).
- **1% low**: the frame rate of the slowest 1% of frames. Definitions differ between
  benchmark sites; ours is `1000 / average time of the slowest 1% of frames` (at least one
  frame), which is steadier than `1000 / p99` with few frames. `lg_profile::stats` has
  the code and tests with worked numbers (99 frames of 10 ms + one of 100 ms: average
  10.9 ms, p50 10 ms, 1% low 10 FPS).

Percentiles interpolate between the two nearest ranks (the spreadsheet `PERCENTILE.INC`
rule), so the p99 of 240 frames does not jump as frames come and go.

The overlay computes them over a **rolling window** of the last 240 frames (a ring buffer:
no allocation per frame) and refreshes the numbers twice a second so they can be read.

## GPU timestamp queries, and why they lag

The CPU cannot time GPU work with a stopwatch: recording a command is not executing it.
Instead the command buffer contains **timestamp queries** (`vkCmdWriteTimestamp2`): "when
you get here, write your clock into slot k of this query pool". The renderer writes one
before the first pass and one after each pass (`lg_render::gpu_timer`, labels like
`shade`, `atrous`, `taa`); a pass's time is the difference of two neighbours times
`timestampPeriod` nanoseconds per tick.

The values exist only once the GPU has **executed** the frame. The renderer reads them when
it reuses that frame's slot, right after waiting on its fence: with two frames in flight,
that is **two frames later**. GPU numbers therefore describe a frame the player saw ~2
frames ago, and a GPU spike shows up in the overlay a moment after the CPU spike that
caused it. Reading earlier would mean either stalling the CPU until the GPU is done (which
destroys the parallelism we are trying to measure) or polling for results that are not
there yet.

The `ALL_COMMANDS` stage on each timestamp makes it wait for *all* earlier work, so the
spans are back to back and add up to the frame's GPU time (`GPU ms: total`).

## Tracy

[Tracy](https://github.com/wolfpld/tracy) is a frame profiler: the program sends every
**zone** (a named span of time on a thread) to a viewer app over the network, and the
viewer draws them on a timeline, frame by frame, with statistics per zone.

### Running it

```sh
cargo run -p client --features profile          # or --release, see below
cargo run -p editor --features profile
cargo run -p server --features profile
```

Then start the **Tracy viewer, version 0.15.0** (`tracy-profiler`) and click *Connect*
(the program broadcasts itself on the local network; it is listed by name). The version
must match: our `tracy-client` 0.19.1 / `tracy-client-sys` 0.31 speak Tracy 0.15.0's
protocol (`lg_profile::TRACY_VIEWER_VERSION`, the table in the tracy-client README). An
older or newer viewer refuses with a protocol mismatch. When upgrading the crate, check
that table and update the viewer.

Getting the viewer:
- **Windows**: download `windows-0.15.0.zip` from the Tracy GitHub releases and run
  `tracy-profiler.exe`. Run the game as administrator if you want context switches and CPU
  sampling (optional).
- **Linux**: build it from the `v0.15.0` tag (`cmake -B build -S profiler && cmake --build
  build`; needs a C++20 compiler, cmake, and the GLFW/freetype/dbus dev packages), or use
  your distribution's or the AUR's package *if* it is exactly 0.15.0. Context switches and
  sampling need root or `perf_event_paranoid` <= 1; without them everything else works.

Profile **release** builds for real numbers (`--release --features profile`): debug builds
of our crates are many times slower and show the wrong bottlenecks. Debug is fine for
"is this zone called at all?".

Built **with** `profile` but **without** a viewer attached, nothing is collected (the
`ondemand` feature): the program runs normally and memory does not grow.

### What is instrumented

- **Frames**: a frame mark per rendered frame (client, editor) and per server tick.
- **Client main loop**: `input`, `simulate` (prediction, local server, network), `audio`,
  `tools`, `scene`, `hud`, `render`, the same phases as the overlay.
- **Renderer**: `render: wait GPU fence`, `acquire image`, `record commands`, `submit`,
  `present`.
- **Network** (client): `net: receive + snapshots`, `net: predict + send inputs`,
  `net: send`.
- **Server tick** (`lg_game::GameServer::tick`): net receive, respawns, movement, combat +
  lag compensation, pickups, build + send snapshots, net send.
- **ECS**: one zone per stage (`Stage::FixedUpdate`, `Update`, `Extract`) and per system
  (named by its type name).
- **Editor**: `camera`, `ui` (egui), `tools`, `scene`, `render`.
- **GPU**: every labeled pass as a GPU zone on a "Vulkan graphics queue" row. Durations are
  exact; the *position* on the timeline is approximate (we place each frame's passes at the
  moment the CPU recorded it, or right after the previous frame's GPU work; real alignment
  would need `VK_EXT_calibrated_timestamps`).
- **Plots**: `frame ms`, `GPU frame ms`, `entities`, `TLAS instances`.

To add a zone:

```rust
fn rebuild_navmesh() {
    let _zone = lg_profile::zone!("rebuild navmesh");
    // ...
} // ends here
```

Bind it to a named variable: `let _ = zone!(..)` drops it at once. Names known only at run
time use `lg_profile::zone_named(name)`. Without `--features profile` both compile to
nothing at all (a zero-sized value with no `Drop`), so instrumenting hot code is free in
normal builds. The `cfg` lives inside `lg_profile` (two definitions of the macro), and
Cargo's feature unification turns zones on in every crate when an app enables
`lg_profile/profile`. A test (`crates/lg_profile/tests/default_build_has_no_tracy.rs`)
checks with `cargo tree` that no default build links Tracy.

Why `tracy-client` and not `tracing` + `tracing-tracy`: the engine logs with `log`; adding
`tracing` would mean a second instrumentation system plus a subscriber just to forward
spans, and the GPU context API we need is `tracy-client`'s anyway.

### Reading a capture

- **Top bar: the frame graph.** One bar per frame mark; click a tall one to jump there.
- **Timeline.** One row per thread, zones nested under their callers (the client's
  `render` phase contains `render: wait GPU fence`, `record commands`, ...). The GPU row is
  separate. Hover a zone for its duration; zoom with the mouse wheel.
- **Find zone / Statistics** (toolbar): every zone's count, total, mean, median and
  histogram over the whole capture. Sort by *total time* to see where a frame goes on
  average; look at the *max* and the histogram for spikes.
- **Compare** (toolbar): load two saved captures (`.tracy`) and compare zone statistics,
  like `bench_compare` for reports.
- **Plots** appear as graphs under the timeline.

A frame where the main thread is mostly inside `render: wait GPU fence` is GPU-bound: look
at the GPU row. A frame where `simulate` or `record commands` fills it is CPU-bound.

## Benchmark mode

```sh
LIGHTGO_BENCH=20 LIGHTGO_LEVEL=scenes/gi_demo.json LIGHTGO_QUALITY=balanced \
    LIGHTGO_WINDOW_SIZE=1920x1080 cargo run --release -p client
scripts/bench_baselines.sh        # the four standard scenes, Balanced 1080p
cargo run -p lg_profile --example bench_compare -- target/bench/a.json target/bench/b.json
```

A run is: **warm-up** (3 s, `LIGHTGO_BENCH_WARMUP`: shaders, the denoiser's history and the
GI probes settle), then **recording** for the given seconds with a fixed camera path
(`LIGHTGO_BENCH_CAMERA=spin` turns on the spot at the spawn, one turn per 20 s, the
default; `still`; `spin:<secs>`), then the report and exit. It presents uncapped
(MAILBOX) unless `LIGHTGO_PRESENT_MODE` is set, never saves settings, and turns the overlay
off (`LIGHTGO_PERF_OVERLAY` overrides). `LIGHTGO_BENCH_NAME` names the report,
`LIGHTGO_BENCH_OUT` moves it (default `target/bench/`).

The report (`<name>-<preset>-<w>x<h>-<unix time>.json`, plus a `.csv` of `metric,value`
rows):

```json
{
  "version": 1, "name": "gi_demo", "scene": ".../scenes/gi_demo.json",
  "preset": "Balanced", "settings": "TAA + CAS 0.5 (Balanced)",
  "render_res": [1920, 1080], "output_res": [1920, 1080],
  "gpu_name": "NVIDIA GeForce RTX 4060 Laptop GPU", "present_mode": "mailbox",
  "build": "release", "camera": "spin:20", "warmup_secs": 3.0, "duration_secs": 20.0,
  "frames": 1467,
  "frame_ms": {"avg": 13.643, "p50": 16.237, "p95": 20.282, "p99": 34.365, "min": 0.244, "max": 85.31},
  "fps_avg": 73.299, "fps_1_low": 22.24, "gpu_total_ms": 9.771,
  "gpu_ms": [{"label": "shade", "avg_ms": 3.593, "frames": 1467}, ...],
  "cpu_ms": [{"label": "render", "avg_ms": 13.82, "frames": 1467}, ...]
}
```

`gpu_ms` averages each pass per measured frame (a pass that only runs some frames counts
its cost per frame). `bench_compare` prints both reports side by side with the change in
percent and flags changes beyond 3% (`--threshold`): run-to-run noise is typically 1-3% on
a quiet machine, more on a laptop (boost clocks, temperature). Compare reports of the
same scene, preset, resolution and build; run twice before believing a small change.

### Baselines (2026-12-14)

RTX 4060 Laptop GPU, Manjaro/KWin Wayland, release build, Balanced (TAA + CAS 0.5, 100%
render scale), 1920x1080 window, 20 s spin after 3 s warm-up, MAILBOX:

| scene | frames | avg ms | p50 | p95 | p99 | FPS | 1% low | GPU ms |
|---|---|---|---|---|---|---|---|---|
| default (test_level.glb) | 1120 | 17.89 | 16.76 | 25.24 | 33.26 | 56 | 29 | 14.31 |
| pbr_demo | 2026 | 9.88 | 8.38 | 16.81 | 16.98 | 101 | 58 | 6.32 |
| lights_demo | 1589 | 12.60 | 8.96 | 17.02 | 25.19 | 79 | 39 | 8.05 |
| gi_demo | 1467 | 13.64 | 16.24 | 20.28 | 34.37 | 73 | 22 | 9.77 |

GPU ms per pass (the biggest):

| scene | shade | atrous | temporal | taa | composite | variance | cas | GI (3 passes) |
|---|---|---|---|---|---|---|---|---|
| default | 5.13 | 3.48 | 1.70 | 1.28 | 1.24 | 0.53 | 0.30 | 0.31 |
| pbr_demo | 2.37 | 1.35 | 0.60 | 0.55 | 0.50 | 0.22 | 0.17 | 0.29 |
| lights_demo | 3.83 | 1.34 | 0.61 | 0.54 | 0.50 | 0.26 | 0.17 | 0.41 |
| gi_demo | 3.59 | 3.09 | 1.08 | 0.81 | 0.27 | 0.18 | 0.21 | 0.20 |

How to read them, and their limits:
- The CPU side is tiny (`simulate` ~0.04 ms, `scene` ~0.01 ms); `render` is almost all
  waiting. These scenes are **GPU- or presentation-bound**, and the shading pass (`shade`:
  lights, shadow and reflection rays) plus the a-trous denoiser are the first targets.
- The frame times are noisy: on KWin the compositor paces even MAILBOX windows (`waits:
  acquire` of several ms), and other GPU work on the machine at the time (another program
  was using the GPU during these runs) moves them by 20-50% between runs. **The GPU pass
  times are the more reliable numbers**; record your own baseline on a quiet machine before
  comparing (`scripts/bench_baselines.sh`, twice).

## How to find a bottleneck

1. **Reproduce it in numbers.** Open the overlay (F3 twice: Detailed) where it is slow, or
   write a benchmark report. Note frame time, p99 and 1% low, not FPS.
2. **CPU or GPU?** Compare `GPU ms total` with the frame time, and look at the waits:
   - GPU total close to the frame time, `fence` wait large: **GPU-bound**, go to 3.
   - CPU phases (minus waits) close to the frame time: **CPU-bound**, go to 4.
   - `acquire` wait large, both small: vsync or the compositor. Nothing to optimize; use
     `LIGHTGO_PRESENT_MODE=mailbox` (and a visible window) to measure.
3. **GPU-bound**: the per-pass list says which pass. Change one thing that pass depends on
   (render scale, `LIGHTGO_REFLECTIONS=off`, `LIGHTGO_GI=off`, fewer a-trous iterations,
   another debug view) and see which number moves. In Tracy the GPU row shows the same per
   frame, so you can find the one frame that spiked.
4. **CPU-bound**: the overlay says which phase (`simulate`, `scene`, `hud`, `record
   commands` inside `render`); Tracy says which zone inside it, down to single ECS
   systems. Add `zone!`s where a phase is a black box.
5. **Spikes, not averages?** Look at the graph: a regular comb is periodic work (snapshot
   ticks, anything done every Nth frame); a single spike is
   a one-off (a BLAS build, a texture upload, a log line flushed to disk). In Tracy, click
   the tall frame in the frame graph and read what was different.
6. **Fix one thing, measure again** with the same benchmark, and keep the before/after
   reports: `bench_compare before.json after.json`.

## Known limits

- GPU zones in Tracy are placed approximately on the timeline (no calibrated timestamps).
- Overlay and benchmark GPU times lag two frames (by design of timestamp queries).
- Tracy captures were not exercised against a real viewer in CI (CI only compiles the
  `profile` feature, Linux; it needs the stock C++ compiler and no extra package).
- The editor's Performance panel open/closed state is not saved between runs.
