# 15: Anti-aliasing and upscaling (FXAA, SMAA, TAA/TAAU, CAS)

Milestone 14 made the *lighting* clean. The *edges* were still jagged: every pixel was one
ray through its center, so a stair edge is a staircase of whole pixels, and thin things
(mortar lines, a distant railing) flicker as the camera moves. This milestone (M7b stage
1) adds **anti-aliasing (AA)** as a player option, a **render scale** below native with
upscaling, and **sharpening**. All of it is our own code (SMAA's lookup tables are the
reference data, MIT-licensed; see the end).

Read `14-denoising.md` first: TAA reuses its motion vectors and history ideas.

Code map:

| File | What it does |
|---|---|
| `crates/lg_render/src/post/mod.rs` | `AntiAliasing`, `PostSettings`, the `Upscaler` trait (DLSS/FSR boundary) |
| `crates/lg_render/src/post/math.rs` | CPU copies with tests: Halton, jitter, render size, YCoCg, variance clip, Catmull-Rom, CAS, LOD bias |
| `crates/lg_render/src/post/pass.rs` | images, SMAA lookup textures, pipelines, the pass chain (`record_post`) |
| `shaders/post_common.glsl` | bindings, push constants, shared helpers (Catmull-Rom, YCoCg, clipping) |
| `shaders/post_taa.comp` | TAA and TAAU |
| `shaders/post_fxaa.comp` | FXAA 3.11 quality |
| `shaders/post_smaa_{edges,weights,blend}.comp` | SMAA 1x, three passes |
| `shaders/post_upscale.comp`, `post_cas.comp` | bicubic upscale, Contrast Adaptive Sharpening |
| `crates/lg_engine/src/render_settings.rs` | `RenderSettings.aa / render_scale / sharpen`, `QualityPreset` |
| `crates/lg_client/src/settings.rs` | the player's saved choice (`client_settings.json`), F4/F5/F6 |

## 1. Aliasing is a sampling problem

A pixel is a small square of the screen, and its "true" color is the *average* of
everything visible inside that square. One ray through the center measures the scene at a
single point. Where the scene changes faster than one pixel (an edge, a thin line, a fine
texture), one point is not representative: neighboring pixels flip between "all
foreground" and "all background". The result is **jaggies** on still images and
**crawling and shimmer** in motion, because the edge slides across the pixel centers.

Signal processing names this: sampling a signal with detail above half the sampling rate
(the *Nyquist limit*) makes that detail show up as false, lower-frequency patterns,
"aliases". The cures are:

- **More samples per pixel** (supersampling, SSAA). Exact, and N times the cost. Ray
  tracing 4 rays per pixel is 4x the trace and denoise budget: not for a 144 Hz shooter.
- **Pre-filter the signal** before sampling. Textures do this with mip maps (an already
  averaged, smaller copy is sampled when a texel is smaller than a pixel). Geometry edges
  cannot be pre-filtered like that.
- **Guess the missing information** after sampling: post-process AA (FXAA, SMAA) looks
  for edges in the finished image and blends across them.
- **Spread the samples over time**: TAA takes one sample per pixel per frame, but at a
  different position inside the pixel each frame, and averages frames.

## 2. Post-process AA: FXAA vs SMAA

Both look only at the final image of *one* frame, so they cost a fraction of a
millisecond and have no temporal artifacts. Both detect edges by **luma contrast** in
*perceived* brightness (we use the square root of linear luminance, a stand-in for gamma
encoding: both algorithms' thresholds were tuned on gamma-encoded images).

**FXAA 3.11** (Lottes, NVIDIA 2011), `post_fxaa.comp`, quality preset 29:

1. Skip pixels whose 4 neighbors are all within a contrast threshold (most of them).
2. Decide whether the edge is horizontal or vertical, and which side of the pixel it is
   on.
3. Walk along the edge in both directions (1, 1.5, 2, ..., 8 pixel steps) until it ends.
4. The position of this pixel along the edge says how far to shift the final sample
   across it (0 near an end of a staircase step, 0.5 in its middle): the staircase becomes
   a ramp. One bilinear fetch does the blend.

It is cheap and robust, but it cannot tell an edge from texture detail, so it softens
textures a bit, and it cannot fix *sub-pixel* aliasing (a thin wire is missing in some
frames: nothing to blend).

**SMAA 1x** (Jimenez et al. 2012), three passes:

1. **Edges** (`post_smaa_edges.comp`): per pixel, an edge on its left and top side if the
   luma difference passes a threshold *and* is not much smaller than the biggest
   difference around ("local contrast adaptation": next to a strong edge, a faint parallel
   line is texture, not geometry).
2. **Blending weights** (`post_smaa_weights.comp`): for each edge, search along it for its
   two ends (each step reads two edge texels with one bilinear fetch; the *search texture*
   decodes which were set), read the **crossing edges** at both ends (they tell the shape:
   an L, a U, a Z...), and look the distances and shape up in the precomputed **area
   texture**: how much of this pixel the ideal antialiased line covers. Diagonal lines and
   corners get their own handling.
3. **Blend** (`post_smaa_blend.comp`): mix each pixel with its neighbor by those weights.

SMAA reconstructs the *shape* of the edge instead of just blurring along it, so it is
noticeably sharper than FXAA on textures, at a similar cost (three cheap passes). Like
FXAA it is single-frame: no ghosting, but no sub-pixel stability either.

## 3. TAA: samples spread over time

### Sub-pixel jitter (Halton)

Every frame the projection is shifted by a sub-pixel offset (`post::math::
jittered_projection`): the primary ray of pixel `p` goes through `p + 0.5 + jitter`
instead of the center. The offsets come from the **Halton sequence** in bases 2 and 3
(`halton`): a *low-discrepancy* sequence, meaning any first few elements already cover the
square evenly (random offsets clump). The cycle is 8 positions at native resolution and
grows with the upscale ratio squared (each output pixel then sees a sample less often),
`jitter_phase_count`: 8 at 1.0, 18 at 0.67, 32 at 0.5.

A translation of clip space moves NDC by the same amount, and one pixel is `2 / size` in
NDC, so the jittered matrix is `translate(-2 * jitter / size) * projection`: moving the
*sample* by `+jitter` moves the *image* by `-jitter`. Depth and clip `w` do not change
(the test `jittered_projection_moves_samples_by_the_jitter` checks all of this).

### History and reprojection

The TAA keeps a **history** image at *output* resolution: the running average of past
frames. Each frame, for each output pixel:

1. Find where its surface was last frame: the motion vector (from the G-buffer, of the
   *front-most* surface in the 3x3 neighborhood so silhouettes move with the foreground),
   and fetch the history there. The fetch is **Catmull-Rom bicubic** (9 bilinear taps,
   `sample_catmull_rom`): every reprojection resamples the history, and bilinear
   resampling, repeated every frame, blurs it more and more; Catmull-Rom passes exactly
   through texel values and keeps it sharp.
2. Blend: `history = mix(history, current, alpha)`.

### Neighborhood clamping: variance clipping in YCoCg

The history may be *wrong*: the object that was there moved away (disocclusion), the
lighting changed, the motion vectors are imperfect (they never are perfect: transparent
things, shadows moving over a static floor, a reflection). Blending wrong history makes
**ghosting**: trails behind moving things.

The trick (Lottes, Karis 2014; Salvi 2016): whatever the history says, the true color of
this pixel should look like *something in its current neighborhood*. So:

- Compute the mean `μ` and standard deviation `σ` of the 3x3 neighborhood in this frame.
- The allowed region is the box `μ ± γσ` (γ = 1.25, `TAA_CLIP_GAMMA`), intersected with the
  neighborhood's min/max box. This is **variance clipping**; a plain min/max box is wider
  (one outlier stretches it) and lets more ghosts through.
- Do it in **YCoCg** (luma + two chroma axes; `rgb_to_ycocg`): the colors of a
  neighborhood mostly vary in brightness, which in RGB is a diagonal, so an RGB box is
  loose. In YCoCg brightness is one axis and the box hugs the data.
- History outside the box is **clipped**: moved along the line toward the box center until
  it touches the box (`clip_to_box`). Clamping each channel separately would also land in
  the box but can invent a color that was in neither the history nor the neighborhood.
- In color the box counts as at least 5% as wide as in brightness (`TAA_CHROMA_FLOOR`,
  December 2026). Without this, edges next to very bright surfaces **sparkled**. Take a dark
  metal face beside a white-hot highlight (`lights_demo`, second pillar): the 3x3 box is huge
  in brightness (half range 0.47) and almost flat in color (0.0004), as white and dark grey
  are both nearly colorless. "Outside" is measured in boxes, so color noise of 0.0005, which
  nobody can see, already counted as outside, and the line to the box center dragged the
  *brightness* along, toward half white. The pixel jumped from 55 to 130 (of 255) for a few
  frames, although TAA's input was calm. The floor halves the flicker of that edge line.

  Correcting brightness and color separately was calmer still (2.7 instead of 3.6 levels),
  but left 35% more of a ghost behind an object that moves away, so it was not kept.

### Blend weight: velocity and confidence

`alpha` (the weight of this frame) is `taa_alpha`:

- 0.1 for a still pixel, rising to 0.2 when it moves 8+ output pixels per frame: a moving
  pixel's history has been resampled more, so trust it less (less blur, less ghosting).
- times the frame's **confidence** for this pixel: how close this frame's nearest jittered
  sample landed to the output pixel's center (a Gaussian, `exp(-2.29 d²)`). Samples near
  the center count fully; a pixel no sample came near this frame mostly keeps its history.

What goes into the history is a *narrow*-kernel estimate of this frame's color
(`exp(-9 d²)`): almost a point sample from inside the pixel. Averaged over the jitter
cycle, those point samples are exactly supersampling. (Our first version used the wide
kernel for this too, which mixed ~40% of a neighbor into every frame's contribution: the
converged image was visibly blurry.) Pixels **without** valid history (camera cut,
reprojected off-screen, disoccluded behind the camera) take a smooth wide-kernel
reconstruction instead.

History is thrown away on the same triggers as the denoiser's (`ResetReason`): first
frame, resize, render-scale change (the traced size changes), camera cut, app request
(editor play/stop, focus), plus switching TAA on.

### Jitter and the denoiser

The jitter changes *where* each pixel samples the scene every frame. Two ways to feed
that to the denoiser, which reprojects its lighting history with the same motion
vectors:

1. Motion vectors between the *jittered* images (`prev_jittered(P) - pixel center`). They
   then contain `j_cur - j_prev` even for a still camera, so the denoiser fetches its
   history at a fractional position every frame. Bilinear resampling, every frame: the
   lighting history blurs steadily. We tried this first; shadow edges went soft.
2. Motion vectors of the *scene alone*: both positions unjittered
   (`prev_unjittered(P) - (pixel + 0.5 + jitter)`, `rt_scene.comp`). A still camera has
   zero motion, the denoiser and the TAA read history at exact texel centers, and the
   denoiser's history simply becomes the average of lighting samples taken at different
   places inside the pixel: AA'd lighting, for free.

LightGo does (2). The history keeps the *unjittered* view-projection as "last frame's
camera"; only the rays use the jittered matrix (`Renderer::render_frame`). The
history-validation depth test already tolerates sub-pixel offsets (its slope term), and
an edge pixel whose sample alternates between two objects simply restarts its lighting
history more often, which the TAA then averages. Check it yourself: `LIGHTGO_DEBUG_VIEW=motion`
with TAA on is a flat grey with a still camera.

### Texture LOD bias

TAA averages samples spread over the whole pixel. Textures were already filtered once by
their mip map (chosen so a texel is about a pixel), so they get filtered twice and look
softer than one sample per pixel. TAA renderers therefore pick sharper mips: the trace's
texture LOD gets `log2(render / output) - 1` (`texture_lod_bias`, AMD's rule for FSR 2;
DLSS's is the same idea). The extra aliasing a sharper mip brings is exactly what the
temporal accumulation removes. Without TAA the bias is 0: one frame could not resolve it,
textures would shimmer.

### Why TAA looks soft, and what we changed (measured)

The first version of native TAA made brick textures much softer than Off/SMAA
(`target/screenshots/aa/compare_stairs_off_fxaa_smaa_taa.png`). We measured each
suspect, changing one thing at a time on the stairs/brick view of the default level, with
a sharpness number: the mean absolute Laplacian (|4·center - 4 neighbors|) of the
luminance over a brick patch (bigger = more fine detail; it also counts aliasing, so Off is
an upper bound, not the goal). Off 28.6, SMAA 27.8, FXAA 23.0, TAA 10.8.

| experiment | bricks | what it tells |
|---|---|---|
| TAA, no jitter (`jitter = 0`, everything else on) | 30.8 | without jitter TAA is as sharp as Off (sharper: the -1 mip bias) |
| TAA, one frame only (no history) | 16.5 | this frame's 3x3 color kernel alone already halves the detail |
| narrow color kernel (delta) | 9.9 | ...but over many frames it does not matter |
| sharper confidence weighting (k = 6, 12) | 10.6, 10.3 | no measurable effect (8 jitter phases are spread over the whole pixel) |
| clip with min/max only (no variance box) | 11.5 | the 1σ clip costs a little detail |
| offline: the no-jitter image blurred by a 1-pixel tent | 7.8 | the expected result of averaging samples over the pixel |

**Root cause.** Not a bug in the resampling: with a still camera the history is fetched
at exact texel centers (unjittered motion, Catmull-Rom weights 0/1/0/0: no blur, checked),
and nothing accumulates. The softness is what TAA *is*: it averages samples spread over
the whole pixel, i.e. a ~1-pixel box filter of the scene. A single-sample image (Off,
SMAA) is point-sampled: crisper, and aliased. Every shipped TAA therefore pairs the
accumulation with a negative mip bias (we already had -1) and a sharpening pass.

What we changed:

- **Color kernel at native = a delta** (`TAA_COLOR_SHARPNESS_NATIVE = 40`, σ ≈ 0.11 px;
  `color_sharpness()` blends to the old σ ≈ 0.24 px kernel between scale 1.0 and 0.8):
  at native every output pixel has its own render sample, so weighting in the neighbors
  only smears. Small effect on the converged image, but each frame's contribution (and so
  motion, where history is mostly rejected) is sharper.
- **Clip γ 1.0 -> 1.25**: thin dark mortar lines lie outside mean ± 1σ of their own
  neighborhood; at 1.0 the clip pulled their history toward the local mean every frame.
- **Balanced preset sharpen 0.2 -> 0.5** (CAS, after the TAA, never fed back into the
  history): bricks 10.8 -> 19.3 (Off 28.6, FXAA 23.0). At 1.0 it reaches 28 but halos the
  stair edges.

Result: `target/screenshots/aa/compare_stairs_after.png` (Off, FXAA, SMAA, TAA Balanced),
`compare_stairs_before_after_taa.png` (Off, SMAA, TAA before, TAA after). Brick detail is
close to SMAA, edges stay smooth. Stability: two still-camera captures 0.2 s apart
(`still_taa_balanced_two_frames.png`) differ by RMSE 0.4% and only 42 of 518k pixels by
more than 3%: no shimmer.

### Ghosting vs blur

Every temporal technique trades **ghosting** (keeping history that is wrong) against
**blur and noise** (throwing history away, or resampling it). The knobs: alpha (more
current frame = less ghosting, more shimmer), the clip γ (tighter = less ghosting, more
flicker on fine detail), the history filter (bilinear = blur, Catmull-Rom = sharper but
can ring), velocity weighting.

### Why competitive players often turn TAA off

- **Motion softness**: while you turn, every pixel is reprojected and partly rejected; the
  image is a little softer exactly when you are tracking a target.
- **Ghosting** on fast thin things (a distant player strafing against the sky).
- **Latency of detail**: new information (a head peeking around a corner) is blended in
  over a few frames; with clipping it appears immediately but softened.
- **Consistency**: post-process AA and no AA look the same every frame; what you see is
  what was rendered.

That is why AA is a player option here, with a `Competitive` preset (SMAA, native, no
sharpening).

## 4. Render scale and upscaling

`render_scale` (0.5..1) traces and denoises `round(output * scale)` pixels per side
(`render_extent`): 0.67 traces 45% of the pixels, 0.5 a quarter. The ray tracing and the
denoiser cost scale roughly with the pixel count. The output rectangle (window, or the
editor viewport) keeps its size, and the camera's aspect ratio always comes from it, so
rounding can never stretch the picture. Every image is allocated at swapchain size and
only the top-left part is used, so scale changes and editor panel drags never reallocate.

How the render image becomes the output image depends on the mode:

- **TAA** upscales by itself (**TAAU**): the history is at output resolution, and each
  frame's jittered samples land at different sub-positions of the output pixels. With the
  confidence weighting each output pixel accumulates the samples that fell near it, so
  detail finer than the render resolution is *reconstructed* over a few frames. The jitter
  cycle is longer (up to 32 positions) so all output pixels get hit.
- **Off, FXAA, SMAA** run at render resolution, then a **bicubic (Catmull-Rom)** upscale
  (`post_upscale.comp`). Sharper than bilinear, but it has only the render pixels: no new
  detail. Edges get bigger, softer stairs. (This is what FSR 1 also is at heart: a better
  spatial filter plus sharpening.)

## 5. Sharpening: CAS

**Contrast Adaptive Sharpening** (AMD FidelityFX CAS, MIT; we implemented it from the
published algorithm, `post_cas.comp`, CPU copy `cas_channel`): a sharpen kernel (center
minus a fraction of the 4 neighbors), scaled per pixel and channel by how much headroom the
3x3 neighborhood has before black or white (`sqrt(min(min, 1 - max) / max)`). Soft detail
gets the full amount; an edge that already spans 0..1 gets almost none, so it does not
ring or clip like a plain unsharp mask. It runs last, on the output image; never on the
TAA history (a sharpened history would sharpen itself again every frame).

`sharpen` 0 skips the pass; 0..1 maps to CAS's sharpness (lobe -1/8 .. -1/5).

## 6. Where AA runs: after the tonemap

The composite pass tonemaps (ACES) and every post pass works on that display-referred
image (linear, 0..1). Reasons: FXAA/SMAA need perceived contrast; CAS needs 0..1; and
for TAA, HDR values make the neighborhood box useless (one 50x-bright sun glint in a 3x3
stretches it over everything) and make averaged outliers flicker. The cost: blending
after the tonemap is not physically linear (a bright-dark edge resolves slightly darker
than an HDR resolve). Engines that resolve in HDR use a *reversible* tonemap around the
TAA (`c / (1 + luma)` before, inverse after); DLSS and FSR 2 take HDR plus an exposure
value. Moving our TAA before the tonemap is a contained change (composite flag) if it is
ever needed.

## 7. Presets and settings

| preset | aa | render scale | sharpen |
|---|---|---|---|
| Competitive | SMAA | 1.0 | 0 |
| Balanced (default) | TAA | 1.0 | 0.5 |
| Performance | TAA | 0.67 | 0.5 |

- `RenderSettings` resource: `aa`, `render_scale`, `sharpen` (reflected: MCP
  `set_resource "RenderSettings"`, editor View > Anti-aliasing with preset buttons and
  sliders).
- Client: F4 next preset, F5 next AA mode, F6 next render scale (100/83/67/50%); saved to
  `client_settings.json` in the user config folder (`LIGHTGO_CLIENT_SETTINGS` moves it).
  `LIGHTGO_QUALITY`, `LIGHTGO_AA`, `LIGHTGO_RENDER_SCALE`, `LIGHTGO_SHARPEN` override for
  one run without being saved.

## 8. Where DLSS / FSR would plug in

`post::Upscaler` (crate-internal trait) is the boundary; the built-in TAA implements it.
`UpscaleInputs` carries what every vendor upscaler takes: the jittered color at render
resolution, depth, unjittered motion vectors, the jitter offset, exposure, a reset flag,
and the output image. A DLSS or FSR 2/3 plugin would:

1. Enable its Vulkan instance/device extensions when the device is created.
2. Use its own recommended jitter phase count and LOD bias (same formulas as ours).
3. Take HDR color (a composite flag that skips the tonemap) and convert depth
   (ours is linear view depth; they want hardware depth, derivable from the projection).
4. Implement `Upscaler::record`, writing the output image; sharpening and the blit stay as
   they are.

No SDK is integrated: that needs the vendors' binaries and licenses.

## 9. Measurements

Release build, **1920x1080 output**, mailbox (uncapped), RTX 4060 Laptop, GPU ms per frame
from the labeled timestamp scopes (`GPU ms:` in the client's log line), averaged over ~7 s
after a 3 s warm-up, no sharpening unless noted. "denoise" = temporal + variance +
à-trous + composite. The matrix was run twice; for each row the run with the higher
frame rate is kept, because KWin sometimes paces the window at ~90-100 FPS and the GPU
then clocks down, which inflates *every* pass time (rows marked * stayed paced in both
runs: read their trace/denoise numbers as upper bounds).

| scene, AA, scale (render size) | trace | denoise | AA / upscale passes | post total | GPU total |
|---|---|---|---|---|---|
| default, Off, 1.0 | 1.39 | 2.86 | - | 0.00 | 4.25 |
| default, FXAA, 1.0 | 1.14 | 2.29 | fxaa 0.19 | 0.19 | 3.63 |
| default, SMAA, 1.0 | 1.37 | 2.48 | edges 0.08, weights 0.14, blend 0.10 | 0.32 | 4.17 |
| default, TAA, 1.0 | 1.37 | 2.52 | taa 0.50 | 0.50 | 4.39 |
| default, Off, 0.67 (1286x724) * | 0.70 | 1.59 | upscale 0.26 | 0.26 | 2.55 |
| default, FXAA, 0.67 | 0.54 | 0.99 | fxaa 0.10, upscale 0.17 | 0.27 | 1.81 |
| default, SMAA, 0.67 | 0.48 | 1.04 | smaa 0.16, upscale 0.18 | 0.34 | 1.86 |
| default, TAAU, 0.67 | 0.49 | 1.19 | taa 0.51 | 0.51 | 2.19 |
| default, TAAU, 0.67 + CAS 0.5 (Performance) | 0.50 | 1.19 | taa 0.44, cas 0.15 | 0.59 | 2.27 |
| default, Off, 0.5 (960x540) * | 0.41 | 1.02 | upscale 0.28 | 0.28 | 1.72 |
| default, FXAA, 0.5 | 0.25 | 0.47 | fxaa 0.05, upscale 0.16 | 0.21 | 0.93 |
| default, SMAA, 0.5 | 0.25 | 0.48 | smaa 0.09, upscale 0.16 | 0.25 | 0.98 |
| default, TAAU, 0.5 | 0.29 | 0.53 | taa 0.41 | 0.41 | 1.23 |
| lights_demo, Off, 1.0 | 2.34 | 2.40 | - | 0.00 | 4.74 |
| lights_demo, FXAA, 1.0 | 2.19 | 2.38 | fxaa 0.15 | 0.15 | 4.73 |
| lights_demo, SMAA, 1.0 | 2.26 | 2.34 | smaa 0.23 | 0.23 | 4.83 |
| lights_demo, TAA, 1.0 | 2.39 | 2.45 | taa 0.49 | 0.49 | 5.33 |
| lights_demo, Off, 0.67 | 0.87 | 1.00 | upscale 0.18 | 0.18 | 2.05 |
| lights_demo, FXAA, 0.67 | 0.88 | 1.06 | fxaa 0.07, upscale 0.17 | 0.25 | 2.19 |
| lights_demo, SMAA, 0.67 | 0.90 | 1.06 | smaa 0.11, upscale 0.18 | 0.29 | 2.24 |
| lights_demo, TAAU, 0.67 | 0.91 | 1.13 | taa 0.42 | 0.42 | 2.46 |
| lights_demo, Off, 0.5 | 0.47 | 0.46 | upscale 0.17 | 0.17 | 1.10 |
| lights_demo, FXAA, 0.5 | 0.46 | 0.47 | fxaa 0.04, upscale 0.16 | 0.20 | 1.14 |
| lights_demo, SMAA, 0.5 * | 0.86 | 0.93 | smaa 0.11, upscale 0.26 | 0.36 | 2.16 |
| lights_demo, TAAU, 0.5 | 0.52 | 0.53 | taa 0.40 | 0.40 | 1.46 |

What it says:

- At 1080p the trace and the denoiser dominate (3.5-4.8 ms); AA is 0.15 (FXAA), ~0.25-0.3
  (SMAA, three passes) or ~0.5 ms (TAA). The trace and the denoiser scale with the pixel
  count: 0.67 costs ~40% of native, 0.5 ~20-25%.
- The **Performance preset** (TAAU 0.67 + CAS) costs 2.3 ms against 4.4 ms for native TAA:
  roughly half the GPU time, for an image close to native (screenshots below).
- TAA's cost depends on the *output* size, not the render size (0.40-0.51 ms at every
  scale): 9 color loads, 9 depth loads and 9 bilinear history fetches per output pixel. It
  is the most expensive post pass; a gather of the depth (or a half-resolution depth) and
  the 5-tap Catmull-Rom approximation are the obvious savings if it ever matters.
- CAS costs ~0.15 ms at 1080p; the bicubic upscale ~0.17 ms.

Screenshots (`target/screenshots/aa/`, `LIGHTGO_SCREENSHOT`; crops 4x nearest-neighbor):
`compare_stairs_off_fxaa_smaa_taa.png` (the four modes on the stair edges and the brick
wall), `compare_stairs_taa_native_067_050_vs_bicubic050.png` (TAAU against a bicubic
upscale at half resolution), `crop_strafe_off_vs_taa.png` and `crop_bots_off_vs_taa.png`
(motion), `compare_cas_off_vs_060.png`, `compare_pillar_sky_off_fxaa_smaa_taa.png` (a
slanted pillar silhouette in the editor), `editor_viewport_taau050.png` (the editor
viewport at render scale 0.5).

## 10. Limitations and next steps

- **TAAU at 0.5** is visibly softer than native and leaves small dotted artifacts on
  thin high-contrast edges (the top stair edge): each output pixel gets a sample near
  its center only every ~4 frames, and the 3x3 render neighborhood (6x6 output pixels)
  makes the clip box loose. 0.67 holds up much better.
- **Shadows moving over static surfaces** lag (the denoiser's limit, see 14); TAA does not
  make that worse, but it cannot fix it either.
- No **reactive mask**: particles, rocket trails and other unkeyed moving things rely on
  the clip box alone (they have no motion vectors).
- Every post image is allocated at swapchain size (~48 bytes/pixel on top of the
  denoiser's 140), even at render scale 0.5: simplicity over memory.
- Non-TAA modes at scale < 1 use FXAA/SMAA at render resolution, then bicubic: edges stay
  visibly stair-stepped at 0.5; that combination is mainly for comparison.
- DLSS / FSR are not integrated (section 8).

## Further reading

- Lottes, "FXAA" whitepaper, NVIDIA 2011.
- Jimenez et al., "SMAA: Enhanced Subpixel Morphological Antialiasing", Eurographics
  2012; reference code: github.com/iryoku/smaa.
- Karis, "High Quality Temporal Supersampling", SIGGRAPH 2014 Advances course.
- Salvi, "An Excursion in Temporal Supersampling", GDC 2016 (variance clipping).
- Pedersen, "Temporal Reprojection Anti-Aliasing in INSIDE", GDC 2016 (clipping toward
  the center).
- Yang, Liu, Salvi, "A Survey of Temporal Antialiasing Techniques", EG 2020 STAR.
- Pettineo, "Bicubic filtering in fewer taps" (the 9-tap Catmull-Rom).
- AMD GPUOpen: FidelityFX CAS and FSR 2 documentation (mip bias, jitter phase count).
