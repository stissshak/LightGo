# 14: Denoising ray traced lighting (SVGF)

Milestone 12 gave lights a size, so shadows have soft edges (penumbras). The renderer
finds out how much of a light a pixel sees by shooting a few random shadow rays toward
the light's disk. With few rays the answer is noisy: a penumbra pixel that is 30% lit
comes out as 0%, 50% or 100%, a different value every frame. Milestone 13 hid some of
that with 4 rays and blue-noise patterns. This milestone (M7 stage A) adds a real-time
**denoiser**: 1-2 rays per light per pixel, then filter. The result is cleaner than 4 raw
rays and costs about 1 ms at 1280x720 on an RTX 4060 Laptop.

The algorithm is **SVGF**, "Spatiotemporal Variance-Guided Filtering" (Schied et al.,
HPG 2017), the basis of most real-time RT denoisers (NVIDIA's ReLAX is a descendant).
Read `05-scenes-and-shadows.md`, `12-lights.md` and `13-pbr-materials.md` first.

Code map:

| File | What it does |
|---|---|
| `shaders/gbuffer.glsl` | the G-buffer interface: every image the denoiser reads/writes, one descriptor set |
| `shaders/rt_scene.comp` | traces, shades, writes the G-buffer + *split* lighting (no tonemap any more) |
| `shaders/denoise_common.glsl` | push constants and the edge-stopping functions shared by the passes |
| `shaders/denoise_temporal.comp` | pass 1: reprojection, history validation, accumulation, moments |
| `shaders/denoise_variance.comp` | pass 2: noise estimate (spatial fallback for young history) |
| `shaders/denoise_atrous.comp` | pass 3 (x5): edge-avoiding à-trous wavelet filter |
| `shaders/denoise_composite.comp` | pass 4: remodulate albedo, add sky/emissive, tonemap, debug views |
| `crates/lg_render/src/denoise/math.rs` | CPU copies of all the math above, with tests |
| `crates/lg_render/src/denoise/history.rs` | when history is thrown away; per-instance previous transforms |
| `crates/lg_render/src/denoise/pass.rs` | images, descriptor set, pipelines, barriers |
| `crates/lg_render/src/renderer.rs` | `record_denoise`: the pass order, ping-pong indices, timer scopes |
| `crates/lg_engine/src/render_settings.rs` | `RenderSettings` resource (editor View menu, MCP `set_resource`) |

## 1. Why ray traced lighting is noisy

A shadow ray answers yes/no: "is the light visible from here, toward this point on it?"
The real answer for an area light is a *fraction*, the integral of visibility over the
light's disk. Monte Carlo integration estimates it with N random samples; the error
shrinks like 1/sqrt(N). Going from 1 to 4 rays only halves the noise and costs 4x. Film
renderers use hundreds of samples. A 120 FPS shooter can afford 1 or 2.

The trick: neighbouring pixels, and the same pixel in the previous frames, have almost
the same true answer. Averaging them gives many samples for the price of one. The art is
averaging only what *should* be the same, without smearing a shadow over a wall it does
not touch, or dragging last frame's image behind a moving object.

## 2. Filter lighting, not textures: demodulation

If we blurred the final color, brick texture and tile grout would blur too. So the trace
shader splits what it computes (`brdf_split` in `rt_scene.comp`, CPU copy in `pbr.rs`):

- **diffuse lighting** *without* the surface's albedo (base color x (1 - metallic)):
  irradiance x shadow visibility x the Fresnel terms. This is smooth across a textured
  wall: only the lighting varies. This is what the full SVGF pipeline filters.
- **albedo**, stored separately in the G-buffer (`gb_albedo`), noise-free.
- **specular**: direct GGX highlights x visibility.
- **base**: ambient + emissive + sky. Noise-free (no rays), never filtered.

The composite pass multiplies the filtered diffuse by the albedo again ("remodulation"),
adds specular and base, then applies exposure and the ACES tonemap. The textures come
back pixel-sharp because they were never blurred. (`lights_crop_raw1_denoised1_raw4.png`:
the brick and tile grout are as sharp after denoising as before.)

### Why specular is only filtered over time

Specular is accumulated temporally with a *roughness-aware clamp* and gets no spatial
blur:

- Its only noise source is the shadow ray (the highlight itself is evaluated
  analytically), so it is much less noisy than the diffuse term where it matters.
- A highlight moves with the *viewer*, not with the surface. Motion vectors follow
  surfaces, so on a glossy floor the reprojected history is in the wrong place. A spatial
  filter would smear a sharp highlight; a long temporal average would drag it.
- So: glossy surfaces use a short history (alpha 0.5, `SPECULAR_GLOSSY_ALPHA`) *while
  the reflection slides over them* by a good part of its own blur width (camera moving
  sideways; how far it slid is the "parallax", see `19`, "Noise on glossy metal" and
  "Noise while moving"), rough ones and every surface under a
  still camera the normal temporal alpha (`specular_alpha`). The history is clamped to the
  current neighbourhood's mean ± k·σ (3x3 pixels; 5x5 for blurry reflections with lamp
  highlights, `19`), with k growing from 1 (glossy) to 3 (rough) (`specular_clamp_sigma`). Out-of-range history (a highlight that moved) is pulled
  toward what this frame sees instead of ghosting.

Reflections (M7c-M7e, `19`) add the *virtual* motion of the reflected image, a reflection
resolve pass that reuses neighbors' rays (`denoise_reflect.comp`) and a spatial filter
sized by the reflection's blur (hit distance). Blurry reflections also keep
about 27 frames of history instead of 10, blur that history a little every frame, limit
outliers and forget faster when the reflected light changed (`19`, "Flickering
highlights" and "Highlights inside reflections"). Direct highlights alone skip all of those.

## 3. The G-buffer interface

"G-buffer" (geometry buffer) = per-pixel images describing *what surface the pixel
sees*: depth, normal, object id, albedo, roughness, motion. `shaders/gbuffer.glsl`
declares them as **one descriptor set**. The ray tracer binds it as set 2, the denoiser
passes as set 0. The hybrid renderer (M7b stage 2, `18-hybrid-rendering.md`) fills the
same images from a raster visibility pass and the denoiser does not notice (binding 11,
`gb_visibility`, is that pass's output). Layout and formats:

| binding | image | format | content |
|---|---|---|---|
| 0 | `gb_depth_normal[2]` | RG32UI | linear view depth (float bits) + octahedral normal (2x snorm16) |
| 1 | `gb_object[2]` | R32UI | mesh index + 1 (0 = sky) |
| 2 | `gb_motion` | RGBA16F | xy: pixel offset to last frame, z: last frame's depth, w: depth slope |
| 3 | `gb_albedo` | RGBA8 | diffuse albedo + roughness |
| 4-6 | `lit_diffuse`, `lit_specular`, `lit_base` | RGBA16F | this frame's raw lighting |
| 7 | `hist_moments[2]` | RG32F | temporal 1st and 2nd moment of luminance |
| 8 | `filter_img[4]` | RGBA16F | diffuse history x2, ping, pong (rgb + variance in a) |
| 9 | `hist_specular[2]` | RGBA16F | specular history, history length in a |
| 10 | `final_output` | RGBA16F | the tonemapped image the renderer blits to the swapchain |
| 11 | `gb_visibility` | RG32UI | raster path only: instance id + 1, triangle index (docs/learn/18) |
| 12, 13 | `refl_sample`, `refl_weight` | RGBA16F | each pixel's raw reflection ray: radiance, weight, direction (docs/learn/19, "Noise while moving") |

The `[2]` arrays are double-buffered: this frame writes index `parity`, reads last
frame's `1 - parity`. Indexing an image array with a push constant needs the device
feature `shaderStorageImageArrayDynamicIndexing` (checked when picking the GPU).

**Octahedral normals**: a unit normal is folded onto an octahedron, then flattened into
a square, 2 numbers instead of 3 at < 0.05° error with 16 bits each (`oct_encode` and
test in `math.rs`).

Memory: about 140 bytes per pixel, ~130 MB at 720p. Every image stays in the `GENERAL`
layout for its whole life (transitioned and cleared once at creation), so passes only
need *memory* barriers, not layout transitions.

## 4. Reprojection with motion vectors

To reuse last frame's result, each pixel must find *where its surface was* last frame.
That is a **motion vector**. The trace shader computes it exactly from the hit point:

1. Hit point P in world space (this frame).
2. Where was P last frame? For a static object: the same place. For a moving one:
   `prev_model * inverse(current_model) * P`. Each instance carries that matrix
   (`GpuInstanceData.motion`, 3 rows, 112-byte struct).
3. Project with last frame's view-projection matrix (in the push constants): pixel
   position last frame, and its clip `w` = the depth it had (`gb_motion.z`).

Moving objects are matched to last frame **by a stable key**, not by index (indices
change when things spawn or despawn): level pieces use their ECS entity
(`LevelInstance::key`), players and bots a per-player id (`DynamicInstance::key`).
`MotionTracker` (`history.rs`) stores the previous transform per key; no previous entry
means "treat as static". Sky pixels get a rotation-only vector (the sky is infinitely far).

## 5. History validation and disocclusion

The reprojected position lands between 4 pixel centers. For each of the 4 we check that
it really is the same surface (`tap_consistent` in `math.rs`):

- **same object id**,
- **depth**: the stored depth must match the depth P had last frame, within
  2% + 2 x the local depth slope (a floor seen at a grazing angle changes depth fast per
  pixel, so a fixed tolerance would reject it),
- **normal**: dot ≥ 0.8.

The bilinear weights of the accepted taps are renormalized. If all 4 fail, a 3x3 search
tries once more (thin objects at an angle). If that fails too, the pixel is a
**disocclusion**: a surface that was hidden last frame (behind the crate you just
strafed past, the edge of the screen). Its history restarts at length 1.

Then the new value is blended in: `out = mix(history, current, alpha)` with
`alpha = max(temporal_alpha, 1 / history_length)`. A young history averages equally
(1/2, 1/3, ...); once older than 1/alpha it becomes an exponential moving average
(default `temporal_alpha` 0.1 = roughly the last 10 frames). History length is capped
at 32.

All history is thrown away (`ResetReason` in `history.rs`) on the first frame, a
resize, a camera jump of more than 2.5 m in one frame (respawn, teleport), when the
denoiser is switched back on, and when the app asks (`FrameParams::reset_history`: the
editor's focus/reset camera and play/stop). Loading a scene also invalidates it.

## 6. Variance estimation

How much to blur depends on how noisy a pixel *is*. SVGF tracks, per pixel, the
temporal moving averages of the luminance and of luminance² (`hist_moments`). Then
`variance = E[l²] - E[l]²` (`variance_from_moments`). Bright stable pixels get a small
variance, penumbra pixels a large one.

With fewer than 4 frames of history that estimate is meaningless, so the variance pass
falls back to a **spatial** estimate: the moments of a 7x7 neighbourhood (weighted by the
normal and depth edge-stopping functions below), multiplied by 4 / history length. So disoccluded
areas are blurred harder in space while they have no time samples.

## 7. The à-trous wavelet filter

A big blur (60 px wide) with edge awareness would need thousands of taps per pixel. The
*à-trous* ("with holes", Dammertz et al. 2010) trick: run a tiny kernel several times,
doubling the distance between its taps each time: steps 1, 2, 4, 8, 16. Five passes of
a 3x3 kernel cover 63 pixels with 45 taps.

SVGF uses a 5x5 B3-spline kernel. We measured that at 1.3-1.5 ms for 4 iterations at
720p, more than our whole budget. A 3x3 `[1 2 1]/4` kernel with one more iteration
gives a similar result for 0.63 ms (see section 10), so that is what LightGo uses
(`ATROUS_KERNEL`). Further savings: the depth slope is computed once (temporal pass,
`gb_motion.w`), the variance is pre-blurred 3x3 only in the first iteration, and the
loop uses precomputed reciprocals and `x^64` by six squarings instead of `pow`.

The output of **iteration 0** is also written back as next frame's history (SVGF's
choice: history that is slightly filtered converges faster and more stably than raw).

## 8. Edge-stopping functions

Each tap's kernel weight is multiplied by three factors (`edge_weight` in `math.rs`),
which drop to ~0 across an edge so the blur stays on one surface and keeps real
lighting detail:

- **normal**: `max(0, n_p · n_q)^64`. The two faces of a box corner do not mix.
- **depth**: `exp(-|z_p - z_q| / (phi_depth · slope · distance))`. A depth difference is
  only an edge if it is larger than the surface's own slope predicts; a grazing floor is
  not cut into stripes.
- **luminance**: `exp(-|l_p - l_q| / (4 · σ_p))` where σ is the filtered standard
  deviation. Where the pixel is noisy (big σ) bright and dark neighbours blend; where it
  has converged (small σ), a real shadow edge stops the blur. This is the
  "variance-guided" in SVGF.

The variance is filtered along with the color using squared weights (the variance of a
weighted sum), so each wider iteration sees a smaller σ and blurs more carefully.

## 9. Ghosting vs noise, and the settings

Every denoiser trades **noise** (too little averaging) against **ghosting and blur**
(averaging things that changed). The knobs, in `RenderSettings`:

- `temporal_alpha` (default 0.1): smaller = smoother but lighting changes lag; 1 = no
  temporal reuse at all.
- `atrous_iterations` (0..5, default 5): fewer = sharper but noisier.
- `denoiser`: off shows the raw image (also `LIGHTGO_DENOISE=0` in the client).
- `temporal_gradients` (default on): A-SVGF, section 9b. Client:
  `LIGHTGO_TEMPORAL_GRADIENTS=0` turns it off.
- `debug_view`: `Final`, `Noisy` (raw), `Lighting` (filtered lighting, no albedo),
  `MotionVectors`, `HistoryLength` (red = new, green = 32 frames), `Variance`,
  `Normals`, `Depth`, `Gradient` (A-SVGF λ: black = unchanged, red/yellow = changed).
  Editor: View > Debug view. Client: `LIGHTGO_DEBUG_VIEW=history`.

Known ghosting cases (classic SVGF limits):

- **Moving shadows on static surfaces**: the floor under a running player is static, so
  its history passes every check, but the shadow on it moved. Without help it lags by a
  few frames (softened trail). Fixed by A-SVGF's *temporal gradients*, section 9b (on by
  default; `temporal_gradients` turns them off for comparison).
- **Unkeyed dynamic objects** (rocket effects) count as static: their history is
  rejected by the id/depth checks, so they look noisier, not smeared.
- **Glossy highlights** under fast camera motion are slightly soft (short clamped history).
- **Lights switched on/off or moved** fade in over ~10 frames.

Because the variance and history drive the blur, a disoccluded strip is blurrier for a
few frames. At 100+ FPS this is hardly visible.

## 9b. Temporal gradients (A-SVGF)

**The problem.** SVGF decides "may I reuse last frame's value here?" by looking at the
*surface*: same object, similar depth, similar normal. That catches disocclusions, but not
a *lighting* change on an unchanged surface. A player walks between a lamp and a wall: the
wall did not move, every history test passes, and the wall keeps blending the old (lit)
value into the new (shadowed) one for ~1/alpha = 10 frames. The shadow trails behind the
player like a smear.

**Why not just compare this frame with last frame's value?** Because both are *noisy*
(one or two shadow rays per pixel): a penumbra pixel flips between lit and unlit every
frame by chance. A plain difference would be "changed" everywhere there is noise, and we
would throw away exactly the history the denoiser needs.

**The trick (Schied et al. 2018).** Make the noise identical on purpose. Our random
numbers are a deterministic function of (pixel, light, frame counter): `shadow_base_sample`
in `rt_scene.comp`. If we shade *the same surface point* with *the same random numbers* as
last frame, the shadow rays go to exactly the same points on the light. Any difference in
the result can then only come from the scene: an occluder moved, a light moved or changed.
That difference is the **temporal gradient**.

How we do it (`gradient_pass()` in `rt_scene.comp`, CPU copies in `denoise/math.rs`):

1. **Strata.** Re-shading every pixel would double the lighting cost. The image is cut into
   3x3 tiles (*strata*), and one pixel per tile is re-shaded: 1/9 of the cost. Which pixel
   rotates every frame (`gradient_pixel`: per-tile phase from an integer hash + frame
   counter), so within 9 frames every pixel of the tile has been tested, and neighboring
   tiles do not all pick the same position (that would show as a grid).
2. **Same sample.** The pass runs as its own dispatch of the trace shader (`gradient_mode`
   push constant), one invocation per stratum, *before* the normal trace, because it needs
   last frame's noisy lighting (`lit_diffuse`), which the trace then overwrites. It shoots
   the primary ray through *last frame's* jittered position of that pixel
   (`gradient_offset` = last jitter - this jitter: with TAA every frame's ray goes through
   a different sub-pixel point, and a sub-pixel move alone changes normal-mapped shading
   enough to look like "changed" everywhere; we measured exactly that before adding the
   offset). Then it follows the motion vector back to the pixel `pp` that saw this point
   last frame, checks it saw the same object, and shades with `pp`'s random numbers
   (`g_frame_back = 1`).
   The paper *forward*-projects last frame's sample (same barycentrics on the moved
   triangle); our backward version is simpler and exact for a still camera, a sub-pixel
   approximation for a moving one.
3. **Normalize.** Output per stratum: `delta = |new - old|` and `max(new, old)` in
   luminance. λ = delta / max (`gradient_lambda`): 0 = same lighting, 1 = changed
   completely (lit -> black). Relative, so a dim corner and a bright floor are judged alike.
4. **Reconstruct.** One sample per tile, and some tiles have none (sky, disocclusion): three
   à-trous passes at tile resolution (steps 1, 2, 4 tiles; `denoise_gradient.comp`) blur
   numerator and denominator *separately* (a ratio of sums is much less noisy than a sum of
   ratios: one dark sample with a tiny denominator would otherwise dominate). Holes are
   filled by their neighbors (validity is filtered along).
5. **Use it.** The temporal pass reads λ at its pixel's tile: the new frame's weight
   becomes `(1 - λ)·alpha + λ` and the history length shrinks to `len·(1 - λ)`
   (`gradient_temporal`). The shorter history also makes the variance estimate and the
   `1/len` minimum alpha react for the next few frames, and the spatial filter blurs more
   there, hiding the extra noise of the fresh pixels.

**Where the images live.** No new memory: the raw gradient goes into the `PONG` scratch
image (free until the variance pass), the à-trous chain is PONG -> PING -> PONG ->
`history[cur]` (this frame's diffuse history is only written later, by the first à-trous
pass of the main filter), and the temporal pass reads it from there.

**What it costs and what it fixes** (1920x1137, lights_demo with 4 bots, TAA, RTX 4060
Laptop; the GPU clocks vary a lot at a capped frame rate, so ranges): gradient re-shade
0.08-0.19 ms, gradient filter 0.02-0.04 ms, ~0.1-0.23 ms in total. Screenshots:
`target/screenshots/asvgf/` (`compare_crops_noisy_lighting_history.png`: raw lighting,
filtered lighting off/on, history length off/on around a walking bot's shadow;
`debug_view_gradient.png`). With gradients the shadow's leading and trailing edges stay
close to where the raw image has them, and the history view shows the history being cut
exactly along the moving shadow; static areas keep their full history (black in the
gradient view).

**Limits.** λ is per tile and blurred, so a fresh pixel's neighbors also lose some history
(slightly noisier right around moving shadows: the intended trade). Only the *diffuse*
lighting is compared; specular reuses the diffuse λ. The gradient à-trous has no
edge-stopping (the paper uses SVGF's weights there too); "changed" bleeds a few pixels
across geometric edges. Camera motion makes the backward projection approximate, which
can read as a small gradient on normal-mapped surfaces while turning.

## 10. Measurements

Release build, 1280x720, mailbox (uncapped), RTX 4060 Laptop, GPU ms per pass averaged
over ~6 s (`GPU ms:` in the client's once-a-second log line, from labeled
`gpu_timer` scopes):

| scene | trace | temporal | variance | à-trous x5 | composite | total |
|---|---|---|---|---|---|---|
| default level, raw | 0.64 | - | - | - | 0.06 | 0.69 |
| default level, denoised | 0.64 | 0.20 | 0.05 | 0.65 | 0.07 | 1.61 |
| lights_demo 1 spp, raw | 0.67 | - | - | - | 0.04 | 0.72 |
| lights_demo 1 spp, denoised | 0.94 | 0.34 | 0.04 | 0.62 | 0.07 | 2.01 |
| lights_demo 2 spp, denoised | 1.21 | 0.19 | 0.04 | 0.63 | 0.07 | 2.15 |
| lights_demo 4 spp, raw | 1.10 | - | - | - | 0.04 | 1.14 |
| lights_demo 4 spp, denoised | 1.45 | 0.19 | 0.04 | 0.63 | 0.07 | 2.39 |
| pbr_demo, raw | 0.61 | - | - | - | 0.05 | 0.66 |
| pbr_demo, denoised | 0.62 | 0.20 | 0.05 | 0.64 | 0.07 | 1.58 |

The denoiser itself costs ~0.9-1.0 ms. Trace times vary ±0.2 ms between runs (GPU clocks);
at 1 spp the trace/temporal boundary is blurred by the timestamps, so compare their sum:
1.30 / 1.40 / 1.67 ms at 1 / 2 / 4 spp.

Screenshots: `target/screenshots/denoise/` (`LIGHTGO_SCREENSHOT=...`):
`lights_crop_raw1_denoised1_raw4.png` (top: 1 ray raw, dithered penumbras; middle: 1 ray
denoised, smooth; bottom: 4 rays raw, still visibly dithered) and the mid-strafe set
`strafe_*.png` (`LIGHTGO_AUTO_STRAFE=3`).

Because denoised 1 spp already looks better than raw 4 spp, the `Environment` default
`shadow_samples` went from 4 to **2**: the second ray halves the noise the denoiser has to
remove, so less history is needed (less lag when shadows move), for ~0.1 ms.

## 11. Why TAA and upscaling come later

TAA (temporal anti-aliasing) also reprojects history with motion vectors, but it
resolves *geometric* aliasing (jagged edges) by jittering the camera sub-pixel every
frame. Done before the denoiser, the jitter would show up as noise in the G-buffer and
break history validation; done after, it needs the same motion vectors and history
validation we just built. The usual order is: trace → denoise lighting → composite →
TAA/upscaler (DLSS/FSR/TSR) on the final color. The G-buffer interface and motion
vectors of this milestone are exactly the inputs a TAA or upscaling pass needs; that is
why they were designed as their own module.

That came next: `15-anti-aliasing-and-upscaling.md`. One refinement on the way: the
motion vectors are stored *unjittered* (the scene's motion only), so the jitter never
makes this denoiser resample its history (section 3 there).

## Further reading

- Schied et al., "Spatiotemporal Variance-Guided Filtering: Real-Time Reconstruction for
  Path-Traced Global Illumination", HPG 2017.
- Schied et al., "Gradient Estimation for Real-Time Adaptive Temporal Filtering"
  (A-SVGF), HPG 2018 (section 9b).
- Wellons, "Prospecting for Hash Functions" (the `lowbias32` integer hash).
- Dammertz et al., "Edge-Avoiding À-Trous Wavelet Transform for fast Global Illumination
  Filtering", HPG 2010.
- Cigolle et al., "A Survey of Efficient Representations for Independent Unit Vectors"
  (octahedral normals), JCGT 2014.
