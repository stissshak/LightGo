# 32. Running without ray tracing

The engine was built around hardware ray tracing: shadows, reflections, bounced light and
even "what does this pixel see" started as rays. Many players have a card that cannot do
that. This page is about the **raster-only path**: how the engine starts and draws a correct,
playable picture on such a GPU, and what that picture lacks for now.

Try it on any machine, also one with an RTX card:

```sh
LIGHTGO_RT=off cargo run -p client      # act as if no GPU had ray tracing
LIGHTGO_GPU=intel cargo run -p client   # pick the GPU by a part of its name
LIGHTGO_RT=off cargo run -p editor      # both work for the editor too
```

The log says what happened: `Selected GPU: ... (ray tracing off: <why>)`.

Read `01-vulkan-basics.md` (devices, extensions), `03-ray-tracing-basics.md` (BLAS, TLAS, ray
queries) and `18-hybrid-rendering.md` (the raster visibility pass) first.

Code map:

| File | What it does |
|---|---|
| `crates/lg_render/src/vulkan/device.rs` | asks each GPU what it can do; `Device::ray_tracing` is `Some` or `None` |
| `crates/lg_render/src/vulkan/select.rs` | which GPU to use: a pure function with tests; the two switches |
| `crates/lg_render/src/features.rs` | what the settings become when they ask for rays |
| `shaders/raster_shade.comp` | the shading pass with every ray compiled out |
| `crates/lg_render/src/vulkan/accel.rs`, `scene.rs`, `trace_pass.rs` | skip acceleration structures, their descriptors and flags |

## 1. Why some cards have no ray tracing

Finding what a ray hits means walking a tree of boxes (the BVH) and testing triangles, with
a different path for every ray. Ordinary shader cores can do it, slowly. NVIDIA RTX 20 and
AMD RX 6000 were the first generations of their makers with **dedicated units** for these
tests. Older cards, and most integrated GPUs, have none, and their drivers usually do not
offer the Vulkan extensions at all.

"Usually" hides a trap: NVIDIA's driver offers the extensions on some GTX 10 and GTX 16
cards and *emulates* them on the shader cores. The engine believes the driver, so it would
trace rays there, slowly. `LIGHTGO_RT=off` is the way out today. An automatic decision
belongs in `use_ray_tracing` in `select.rs`; it needs measurements on such a card first.

## 2. Optional extensions and features

Vulkan 1.3 is one API for very different GPUs. What goes beyond its core is an **extension**
(new functions, structs, flags) or a **feature** (an on/off switch). Both are opt-in: we ask
what exists, then list what we want in `vkCreateDevice`. Asking for something the GPU lacks
makes device creation fail.

So the checks are split in two groups:

- **Required** (the swapchain extension, dynamic rendering, synchronization2, buffer device
  address, 256 bytes of push constants, ...): a GPU without one is rejected, with the reason.
- **Ray tracing** (4 extensions, 3 features): all of them or none. A GPU without them is
  accepted and `Device::ray_tracing` stays `None`.

The ranking is: discrete before integrated, then ray tracing before none. A discrete card
without ray tracing beats an integrated GPU with it, because it is usually much faster.

**Not enabled means not mentioned.** It is not enough to never trace a ray. Everything an
extension defines is forbidden when it is off, including names that look harmless:

- the buffer usage flag `ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY` on vertex buffers,
- the descriptor type `ACCELERATION_STRUCTURE` in a set layout or a pool,
- the acceleration structure build stage and access masks in a barrier,
- the query structs in a `pNext` chain when asking for features and limits.

Many drivers would ignore such a mistake; others crash. The validation layer reports it, so
the raster-only path is tested with validation on a GPU that really has no ray tracing (the
Intel iGPU), not only on the RTX card with the switch.

`Device::ray_tracing` being an `Option` helps here: the function pointers for acceleration
structures live inside it, so code cannot call them without first saying what happens when
it is `None`.

## 3. A shader without rays

A compiled shader (SPIR-V) starts with a list of **capabilities** it needs. One
`rayQueryEXT` anywhere, even behind an `if` that is never true, puts `RayQueryKHR` in that
list, and then the module may not be loaded on a device without the feature. A run-time
switch cannot solve that. The code has to be gone when the shader is *compiled*:

```glsl
// raster_shade.comp, the whole file
#version 460
#define RASTER_PRIMARY 1
#define NO_RAY_TRACING 1
#include "scene_shading.glsl"
```

`scene_shading.glsl` keeps everything that traces inside `#ifndef NO_RAY_TRACING`. The other
shaders see no difference (their compiled code did not change by one byte), and there is
still only one copy of the lighting math. The test
`ray_free_shaders_declare_no_ray_tracing` reads the compiled files and fails if a ray gets
into any shader that runs without ray tracing.

Two pieces of the ray traced engine stay, because they are plain data:

- **The instance list.** Each frame the CPU writes one 64-byte entry per object: its matrix,
  mesh and material. The TLAS is built from that buffer, but the raster shading also reads
  it to find the triangle under a pixel. Without ray tracing we still write it, with "no
  BLAS" in each entry, and simply do not build anything from it.
- **The GI probe images.** Bound and empty. The shading asks the probes for indirect light,
  is told "no volume here", and uses the sky and ground colors instead.

## 4. What happens to the settings

The default quality preset asks for reflections and GI, and a tool or `LIGHTGO_PRIMARY=rt` can
ask for more. Refusing to start would be silly, and changing the app's `RenderSettings` would
be worse: the client saves the player's options from them, and the file may move to a better
machine later. So the limit is applied inside `Renderer::set_*`, on the renderer's own copy
(`features.rs`), and one log line at startup says what is unavailable. Apps can ask
`Renderer::supports_ray_tracing()`, for example to grey out menu entries.

The **denoiser** is off as well. It averages the noise of random rays over time and over
neighbors. Without rays every pixel's light is computed exactly, so there is no noise, and
the filter would only cost time. Its last step (put color and light back together) always
runs. Anti-aliasing, exposure and upscaling work as usual.

## 5. What is missing, and what comes next

| | with ray tracing | without, today | planned |
|---|---|---|---|
| Shadows | soft, from every light | **none: light passes through walls** | R2: shadow maps |
| Contact darkening in corners | from GI | none | R3: SSAO |
| Reflections | the real scene | sky colors only | R3: simple screen-space or probe reflections |
| Bounced light | DDGI probes | flat sky/ground ambient | R4: baked GI |
| Reference path tracer (F7) | yes | no | no |

The first row matters most. A room lit through a window (`scenes/gi_demo.json`) looks plainly
wrong: the sun shines through the roof onto the whole floor, and surfaces facing away from it
are black because that scene has no ambient light. Outdoor levels look much closer to the
real thing, only flatter.

It also matters for **fairness**: a player without shadows does not see the shadow of someone
behind a corner, and sees better in dark places. A competitive game should decide what it
allows once shadow maps exist.

**R2, shadow maps:** draw the scene's depth once from each light; a pixel is in shadow if
something in that picture is closer to the light than the pixel. The result goes exactly
where the shadow ray's answer goes now (`visibility` in `direct_light`).
**R3, SSAO and screen-space reflections:** estimate both from the depth buffer of the current
frame. Cheap, but blind to everything off screen.
**R4, baked GI:** compute the bounced light once, in the editor on a machine with ray tracing,
and store the probes in a file.

## 6. Measurements

1280x720, preset Balanced (TAA, sharpening), slowly turning camera, release build, 8 seconds
(`LIGHTGO_BENCH=8 LIGHTGO_BENCH_CAMERA=spin`). Average GPU time per frame:

| Scene | RTX 4060, ray tracing on | RTX 4060, `LIGHTGO_RT=off` | Intel iGPU (ADL GT2) |
|---|---|---|---|
| default level | 4.0 ms | 0.8 ms | 6.9 ms |
| `lights_demo` | 4.8 ms | 0.9 ms | 8.1 ms |

On the Intel GPU in the default level: shading 3.4 ms, TAA 1.7, composite 1.1, sharpening 0.5,
the raster pass 0.2. With alpha-tested models close up (`pbr_demo`) the raster pass alone
takes about 2.9 ms there. The Intel runs also had about one frame in a hundred that took 55 ms
or more; the cause is not known yet (measured in a hidden desktop that draws on the same GPU).
These numbers are for a picture without shadows: shadow maps will
add to them.

## Exercises

1. Start with `LIGHTGO_RT=off` and open `scenes/lights_demo.json`. Find a place where light
   passes through a pillar. Which line of `direct_light` would have to know about it?
2. Remove one `#ifndef NO_RAY_TRACING` pair in `scene_shading.glsl` and run
   `cargo test -p lg_render ray_free`. Read which capability came back.
3. Add a third GPU to a test in `select.rs`: an integrated one *with* ray tracing next to an
   old discrete card. Which one wins, and do you agree?
