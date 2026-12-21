# Testing the real-time image against the reference path tracer

Branch `exp/reference-path-tracer`. The reference is a progressive path tracer of the
same scene at the same camera (docs/learn/27). Whatever differs between it and the
real-time image, once the reference has converged, is an error of the real-time path.

## Run

```sh
cargo run -p client                                   # default level, F7 to switch
LIGHTGO_LEVEL=scenes/gi_demo.json cargo run -p client
LIGHTGO_LEVEL=scenes/lights_demo.json cargo run -p client
LIGHTGO_LEVEL=scenes/pbr_demo.json cargo run -p client
cargo run -p editor                                   # View > Reference path tracer
```

Useful extras: `LIGHTGO_RENDER_MODE=reference` (start in reference mode),
`LIGHTGO_REFERENCE_SPP=1024` (stop at 1024 samples per pixel), `LIGHTGO_REFERENCE_DEPTH=8`
(max bounces; 1 = direct light only, 2 = one bounce), `LIGHTGO_PRESENT_MODE=mailbox`
(no vsync cap: converges faster), `--release` (faster CPU side, same GPU time).

## Keys (client)

| key | what |
|---|---|
| F7 | real-time <-> reference, same camera. Top-right: `REFERENCE n spp`. |
| F8 | diffuse indirect only (GI alone, on white surfaces) in either mode: real-time = DDGI probes, reference = path traced. |
| F3 | perf overlay (GPU ms per pass: `reference` is the path tracer) |

Stand still and wait: the count goes up, the noise goes down (about 1/sqrt(spp): 4x the
samples for half the noise). Any camera move, light or object change restarts it. Going
F7 to real-time and back at the same spot keeps the samples.

The editor: *View > Reference path tracer* (checkbox) and *View > Reference settings*
(max bounces, sample cap, diffuse indirect only). The label is in the viewport's corner.
Fly the camera, release the mouse, wait.

## What to compare

Best done with F7 / F8 flips at one spot, or two screenshots (your OS screenshot tool)
side by side.
Give the reference a few hundred samples first; under ~64 spp noise hides the details.

1. **Bounce light brightness** (F8 in both modes, then F7): is the DDGI irradiance too
   bright or too dark compared with the path traced diffuse indirect light? gi_demo
   (closed room, sun through a hole) is the main case: the walls and ceiling near the
   lit floor patch, the color bleeding from the red wall.
2. **Leaks**: light inside closed rooms or under objects where the reference is dark
   (the probes are 1-3 m apart; light from the other side of a thin wall). gi_demo corners,
   default level under the platform and ledge, the corridor.
3. **Blotches**: probe-sized bright/dark patches on flat walls in real time that the
   reference does not have (F8 shows them best).
4. **Contact shadows / ambient occlusion**: where a crate meets the floor, inner corners,
   the stairs. The reference darkens these exactly; the real-time GI is coarse there.
5. **Noise / stability of real-time** (move the camera in real-time mode): grain or
   crawling in shadows, reflections, bounce light. The reference is the noise-free
   target, so the question is how far the denoised real-time image is from it.
6. **Lights and materials**: lights_demo (point and spot lights: highlight size and
   shape, falloff, soft shadow width), pbr_demo (metal and rough surfaces: reflection
   brightness, the sky-only reflections on rough surfaces versus traced ones).
7. **Direct light only** (`LIGHTGO_REFERENCE_DEPTH=1`): should match real-time with GI
   off (`LIGHTGO_GI=off`) except for the ambient term; a quick check of the direct light
   and the shadows alone.

## Known, by design

- The lights themselves are invisible to camera rays in both modes (mirrors show them in
  the reference).
- The reference has no hemisphere ambient and no occlusion texture; it computes both.
- Accumulation restarts when anything in the scene moves: a moving bot, a door, an
  animated model, a network correction of your own player. In online play or with bots
  it may never converge; use local play without bots (the default) or the editor.
- The image is the same tone mapping and exposure as real time; the exposure can be
  changed without losing samples. With Auto exposure (gi_demo) the EV is frozen while
  the reference shows: switch with F7 from the real-time view so it keeps the real-time
  EV. Started directly with `LIGHTGO_RENDER_MODE=reference` it begins at EV 0 (clamped);
  `LIGHTGO_EXPOSURE_EV=-2` locks both modes to the same value.
- No validation-layer errors are expected (`cargo run` debug builds load the layer).
  Report any you see.
