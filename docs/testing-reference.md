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

# Automated GI check

Flipping with F7 shows *what* is wrong; it does not say whether yesterday's change made it
better or worse. `scripts/gi_check.sh` puts a number on it: it photographs `gi_demo` from
fixed cameras in both modes and measures how different the two pictures look.

It needs the RTX GPU and a visible desktop (it opens the client window about ten times),
so it is a local tool, not part of CI. Keep the window visible: Wayland throttles hidden
or locked windows, which makes a run very slow (the scores stay right, because everything
is counted in frames, not seconds).

## What one run does

1. **Reference.** The path tracer renders each camera to 4096 samples per pixel. This is
   slow (about 30 s per image) and does not depend on the real-time GI, so the images are
   cached in `target/gi_check/reference/`.
2. **Real time.** The client holds the same camera still for 600 frames, so that the
   probes, the denoiser and TAA settle, then saves 8 frames, 100 frames apart.
3. **Score.** NVIDIA FLIP compares every saved frame with the reference. FLIP estimates
   what a person sees when flipping between two images: 0 = no visible difference,
   1 = as different as possible. The score is the mean over all pixels and the 8 frames.

Five cameras (`spawn`, `back`, `se_corner`, `block`, `red_floor`; the list at the top of
`scripts/gi_check.py` says what each looks at) times two views: `full` (the final image)
and `gi` (diffuse indirect light only, the F8 view).

To make the two pictures comparable, both modes get the same window size, a locked
exposure and default client settings, and `LIGHTGO_*` variables from your shell are
ignored. The script stops with an error if a capture has another size, another exposure,
or a reference that did not reach its sample count.

## Run it

```sh
scripts/gi_check.sh                          # build, capture, print the table
scripts/gi_check.sh --save-baseline          # ... and remember this run as "main"
scripts/gi_check.sh --baseline main          # compare with it
scripts/gi_check.sh --cameras back --views gi --baseline main    # a quick partial check
scripts/gi_check.sh --help
```

The usual loop: on the code *before* your change run `--save-baseline`, make the change,
run `--baseline main`.

Exit status: 0 = nothing got worse, 1 = at least one camera/view got worse than the
baseline, 2 = the check itself failed (bad arguments, a failed capture, a baseline that
cannot be compared).

Everything is in `target/gi_check/`: `run/` is the last run (`report.json`; `compare/` has
strips real time | reference | FLIP heatmap, where bright = different; `logs/`), and
`baselines/<name>/` the saved ones.

## Read the table

```text
camera     view    FLIP +-frame    p95 RT/Ref lum
-------------------------------------------------
spawn      full  0.3085  0.0018  0.473       +46%
spawn      gi    0.3497  0.0023  0.523       +40%
back       full  0.3550  0.0022  0.528       +20%
back       gi    0.3522  0.0018  0.546       +45%
se_corner  full  0.3103  0.0014  0.398       +87%
se_corner  gi    0.4314  0.0017  0.550       +69%
block      full  0.3727  0.0018  0.489       +24%
block      gi    0.4258  0.0016  0.587       +61%
red_floor  full  0.3606  0.0020  0.534       +26%
red_floor  gi    0.3886  0.0022  0.557       +56%
mean       full  0.3414
mean       gi    0.3896
```

- **FLIP**: the score. Lower is better.
- **+-frame**: how much the score moves between the 8 frames of one run. This is shimmer:
  the probes trace new random rays every frame.
- **p95**: 95% of the pixels are better than this. It rises when a small area is very
  wrong even if the mean barely moves (a leak in one corner).
- **RT/Ref lum**: how much brighter (+) or darker (-) the real-time image is, before tone
  mapping, without the clipped pixels (sun patch, sky).
- With `--baseline`: the baseline's score, the **delta** (minus = better) and `WORSE`,
  `better` or `same`.

FLIP says *how much* two images differ, not *why*, and it does not judge taste. Look at
the strips before believing a verdict.

## Noise and the threshold

Running the same build twice gives the same score to about 0.000002: the random rays depend
on the frame number only. That does **not** mean a difference of 0.001 is real. Almost any
code change reshuffles those random numbers, and then the score moves although nothing got
better or worse. To measure that movement, unchanged code was scored on seven separate
groups of 8 frames (frames 699-1399, 1499-2199, ... 5499-6199):

| | largest difference between two groups |
|---|---|
| one camera and view | 0.0056 (`se_corner gi`); 0.002-0.0043 for the other nine |
| the `mean` rows (all five cameras) | 0.0026 |

So the default threshold is **0.01**, about twice the largest value: a smaller delta is
reported as `same`. (Scoring a single frame instead of 8 would be two to three times as
noisy; that is why there are 8.)

Measure again after changing the cameras, the size, `--frames` or `--spacing`, and for a
GI method that shimmers more than DDGI (compare the `+-frame` column):

```sh
scripts/gi_check.sh --save-baseline noise_a
scripts/gi_check.sh --warmup 1400 --baseline noise_a      # other frames, same code
scripts/gi_check.sh --warmup 2200 --baseline noise_a
```

The largest delta is the noise. (The script warns that the frames differ: here that is the
point.) Put it in `NOISE_MEASURED` in `scripts/gi_check.py` and keep `DEFAULT_THRESHOLD`
at about twice that or more.

## When references go stale

A cached reference is right as long as nothing that the path tracer draws has changed. The
script re-renders an image by itself when it is missing or its settings changed. When a
*file* the references depend on changed (the path tracer, shared shading, lights, exposure,
the level), it cannot know whether the picture changed too, so it only warns:
`the reference images may be stale`. Then run

```sh
scripts/gi_check.sh --regen-reference
```

It says for every image `unchanged` or `CHANGED`. Unchanged images keep their old file, so
your baselines stay valid; this is also the way to prove that a change to shared shader
code did not touch the reference. If an image did change, the old baselines cannot be
compared any more (the script refuses): save new ones, starting with the old code.

GI probe shaders (`gi_*.glsl/comp`) do not trigger the warning: the path tracer never
calls them. The list is in `reference_inputs()`; it cannot cover every file of the
renderer, so re-render after big renderer changes even without a warning.

## Compare two GI methods

One build can score both; `--set` passes a client variable to the real-time runs only, and
both runs use the same references:

```sh
scripts/gi_check.sh --set LIGHTGO_GI=ddgi --save-baseline ddgi
scripts/gi_check.sh --no-build --set LIGHTGO_GI=<other method> --baseline ddgi
```

`WORSE` / exit status 1 then means "worse than the other method", not a bug. The script
prints which `--set` values are being compared, refuses variables that the client does not
have and stops when the client rejects a value. Some numbers are
ignored or capped silently (`LIGHTGO_GI_RAYS=abc`; or 256, when the level's GI volume asks
for 128): if every delta is zero the script warns you.

If the two methods end up close (within about 0.02), compare them again with a cleaner
reference; it gets its own cache folder and leaves the normal one alone:

```sh
scripts/gi_check.sh --spp 16384 --depth 32 --set LIGHTGO_GI=ddgi --save-baseline ddgi_hq
```

## Can the numbers be trusted?

What was checked (December 2026, RTX 4060 Laptop):

| check | result | what it shows |
|---|---|---|
| a reference against itself | FLIP 0 | the metric's zero is zero |
| the same reference rendered twice | below 0.00001 | the path tracer repeats itself |
| 4096 against 16384 samples per pixel | 0.024-0.041 | grain left in the references (1024: 0.043-0.075) |
| direct light only: `--depth 1 --set LIGHTGO_GI=off --views full --ev-full 2` | 0.0004-0.0013, brightness within 1% | same camera, exposure and tone mapping in both modes; moving one image by a single pixel makes it worse |
| a closed room of evenly glowing walls (the light must be the same everywhere) | `gi` -2%, `full` +3% brightness | both modes measure indirect light in the same unit |

So the large scores on gi_demo are a real GI difference: DDGI is too bright there
(docs/learn/30, section 5, found the same by another method).

## Limits

- **The references are not perfect.** Their leftover grain alone scores 0.02-0.04, so even
  a perfect real-time image would not reach 0. And 8 bounces are not infinitely many: with
  32 the reference is 0.4-1.7% brighter and DDGI's scores drop by 0.007-0.015. Both errors
  are the same for every method, so comparisons between scores hold; do not read
  meaning into the absolute value.
- **FLIP is kind to darkness.** In a dark picture, too dark looks less wrong than too
  bright. With GI switched off, `se_corner full` is completely black and still scores
  0.27, *better* than DDGI's 0.31. So never judge by one row: read RT/Ref lum next to FLIP
  (it says -100% there) and look at the `gi` rows, where GI off is clearly worst (0.64
  against 0.43).
- **Still camera only.** Lag, ghosting and noise while moving or when a light changes are
  not measured. A method that looks good here can still smear in motion: test by hand.
- **One scene.** gi_demo is a closed room with one sun. In open levels DDGI is too *dark*
  instead (docs/learn/30).
- **Speed is not measured.** Use the F3 overlay or `LIGHTGO_BENCH`.
