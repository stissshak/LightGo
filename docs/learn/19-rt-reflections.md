# 19: Ray traced reflections

Until now a shiny surface reflected only the **sky**: the specular ambient of
`13-pbr-materials.md` looks up the sky gradient in the mirror direction and weights it
with the split-sum environment BRDF. That is cheap and noise-free, but it knows nothing
about geometry: a chrome sphere indoors shows blue sky where the wall should be, and the
glossy floor never shows the pillars standing on it. Milestone 7c replaces that lookup
with a **reflection ray** for surfaces that are smooth enough to show a recognizable
reflection.

It is a setting, **off by default** (see "Status" at the end):
`RenderSettings.reflections` (bool) and `RenderSettings.reflection_cutoff` (roughness,
default 0.6). Editor: View > Anti-aliasing > "Ray traced reflections" + cutoff slider.
Client: `LIGHTGO_REFLECTIONS=on|off` or a number (`LIGHTGO_REFLECTIONS=0.4` = on with
that cutoff). Tools: `set_resource "RenderSettings" {"reflections": true}`. Debug view:
`Reflections` (`LIGHTGO_DEBUG_VIEW=reflections`): the specular signal alone, and
`ReflectionHistory` (`reflection_history`): how many frames the specular history averages.
Neighbor ray reuse: `RenderSettings.reflection_reuse` (0-16 neighbor rays per pixel,
default 4, 0 = off), editor slider "Reflection ray reuse", client
`LIGHTGO_REFLECTION_REUSE=n`, tools `set_resource "RenderSettings" {"reflection_reuse": 8}`.
Lamp highlights on the things seen in a reflection: `RenderSettings.reflected_highlights`
(default **off**), editor checkbox "Highlights inside reflections", client
`LIGHTGO_REFLECTED_HIGHLIGHTS=on|off`; why: "Highlights inside reflections" in section 6.

Read `13` (GGX, split sum), `14` (the denoiser's specular path) and `18` (the shared
shading code) first.

Code map:

| What | Where |
|------|-------|
| VNDF sampling, the reflection ray, hit shading | `shaders/scene_shading.glsl`: `sample_ggx_vndf`, `trace_reflection`, `reflection_blend`, the "Ray traced reflection" block in `main()` |
| CPU copies + tests (pdf normalizes, sample mean, blend) | `crates/lg_render/src/pbr.rs` |
| The cutoff in the push constants (offset 236) | `trace_pass.rs` `TracePushConstants::reflection_cutoff` |
| Settings | `lg_engine::RenderSettings`, `lg_render::PostSettings::reflection_cutoff()` |
| Temporal accumulation of the reflection | `shaders/denoise_temporal.comp` (the specular history) |
| Neighbor ray reuse (ratio estimator) | `shaders/denoise_reflect.comp`; samples in `refl_sample`/`refl_weight` (bindings 12/13) |
| Blur width, curvature, spatial filter | `denoise_common.glsl` `reflection_blur_px`/`surface_curvature`, `denoise_composite.comp` `filtered_specular`; CPU copies + tests in `denoise/math.rs` |
| History blur, outlier limit, change test ("Flickering highlights") | `denoise_temporal.comp`; CPU copies + tests in `denoise/math.rs` |
| Highlights of lamps on reflected objects | `scene_shading.glsl` `reflected_highlight_alpha`; CPU copy + test in `pbr.rs` |
| Scripted camera + captures for measuring | `crates/lg_client/src/camera_path.rs` (`LIGHTGO_CAMERA_PATH`, `LIGHTGO_CAPTURE*`) |

## 1. What a glossy surface reflects

The specular part of the rendering equation at a point, toward the viewer `v`:

    L_spec(v) = ∫ f_spec(v, l) L_in(l) (n·l) dl

`f_spec` is the GGX microfacet BRDF (D·G·F / 4(n·v)(n·l)). A mirror (roughness 0) has a
lobe that is a single direction: the integral collapses to `F · L_in(reflect(-v, n))`,
one ray. A rough surface's lobe spans a wide cone of directions, and `L_in` varies over
it (wall here, sky there): the integral is a *blurred* image of the surroundings.

The split-sum approximation (Karis 2013) separates the two factors:

    L_spec ≈ (∫ f_spec (n·l) dl) · (average of L_in over the lobe)
           =  env_brdf(F0, roughness, n·v) · L_lobe

The first factor is what `env_brdf_approx` already computes (no rays). The second is what
we now estimate with a ray: before, it was "the sky in the mirror direction, blurred
toward the hemisphere average as roughness grows". Keeping the same `env_brdf` weight
means the ray only changes *what* is reflected, never *how much*: switching reflections on
cannot make a surface brighter or darker on average, only correct.

## 2. Choosing the ray: GGX importance sampling with the VNDF

To estimate "the average of `L_in` over the lobe" with one ray, we must pick the ray's
direction *in proportion to the lobe*: directions where the BRDF is large must be picked
more often (importance sampling). With GGX this is done through the **microfacet
normal** `h`: pick an `h`, reflect the view direction about it.

Naively one samples `h` from `D(h)`, the distribution of all microfacet normals. Two
problems: some of those microfacets face *away* from the viewer (the ray then goes into
the surface: wasted), and at grazing angles the few visible ones get huge weights
(fireflies). Heitz 2018 ("Sampling the GGX Distribution of Visible Normals") samples
instead from the **visible normal distribution**

    D_v(h) = G1(v) · max(0, v·h) · D(h) / (n·v)

the normals the viewer actually sees, weighted by how much of the pixel each covers. The
trick (`sample_ggx_vndf`): GGX with roughness α is a hemisphere *stretched* by α in x and
y. Un-stretch the view direction, and the visible normals of a hemisphere are simply a
uniformly sampled disk facing the viewer (half of it folded, because the viewer sees only
the front). Sample that disk, lift the point onto the hemisphere, stretch back. Every
sample is a visible normal, and the remaining weight per sample is `F · G2/G1`, close to
`F`, which is why we can use `env_brdf` as the weight instead of a per-sample ratio.

The tests in `pbr.rs` check that `D_v` integrates to 1 (it is a proper pdf), that the
mean of many samples matches the mean under the pdf (the sampler draws *from* that pdf),
and that a near-mirror sample is `h = n`.

Random numbers: spatiotemporal blue noise (`stbn_sample`, `blue_noise.rs`), with the first
number scaled by `1 - reflection_bias` (a "sample bias" toward the mirror direction). Both
came with M7f; why is in "Round 2" (section 6). Before that the reflection used the soft
shadows' interleaved gradient noise + golden ratio per frame (`shadow_base_sample`), which
turned out to be what made the reflections boil.

## 3. Why one ray per pixel is noisy at mid roughness

The estimator is `L_in` of *one* direction from the lobe. Its error depends on how much
`L_in` varies inside the lobe:

- **Near-mirror (roughness < ~0.15):** the lobe is a few degrees wide; every sample hits
  (almost) the same thing. One ray is nearly exact. Sharp, clean reflections.
- **Mid roughness (~0.3-0.6):** the lobe is tens of degrees wide and often straddles an
  edge (wall top and sky, a pillar and the wall behind it). One pixel's ray hits the
  bright sky, its neighbor's the dark wall: speckle. This is where the denoiser has to
  work, and where the column of mid-roughness spheres in `pbr_demo` looks grainy.
- **Rough (> cutoff):** the lobe is so wide that the result is close to the hemisphere
  average anyway, which the cheap approximation already gives. Tracing would add noise
  and cost for almost no visible difference: that is the **roughness cutoff**.

## 4. Roughness cutoff and the blend

Pixels with roughness below `reflection_cutoff` trace; the others keep the sky
approximation. A hard switch would draw a visible seam on a surface whose roughness
texture crosses the cutoff, so over the last 0.1 below it the two are blended linearly
(`reflection_blend`, CPU copy tested in `pbr.rs`):

    blend = clamp((cutoff - roughness) / 0.1, 0, 1)
    specular ambient = env_brdf · (blend · L_ray + (1 - blend) · L_sky_approx)

The traced part is noisy, so it is written into `lit_specular` (the denoiser accumulates
it over frames); the noise-free sky part stays in `lit_base`.

A sampled microfacet can still reflect the ray *below* the geometric surface (grazing
view, wide lobe). We then fall back to the mirror direction instead of tracing into the
floor.

## 5. Shading the hit: a simplified material

What the reflection ray hits has to be lit, but it is seen blurred, small and through
the denoiser, so it gets a cheaper treatment than a primary hit (`trace_reflection`):

- **Material:** base color and emissive textures at a **coarse LOD**: the ray cone keeps
  the footprint it had at the reflecting point and widens by the pixel spread *plus the
  lobe's width* (≈ α radians) along the reflected path (`13`, ray cones), plus one extra
  mip. No normal map, no metallic-roughness texture (the factors only), roughness at
  least 0.15 (a pin-sharp highlight on a reflected object is just a firefly source; this
  was 0.3 until "Flickering highlights", section 6).
- **Direct light:** the same `direct_light` as primary hits, with **one shadow ray per
  light** (`g_reflection_hit`). Unshadowed reflected light would make the inside of the
  corridor glow in the floor's reflection. By default only its *diffuse* part is used: see
  "Highlights inside reflections" in section 6.
- **Ambient:** the hemisphere ambient for both lobes, *without* the sky term: a metal seen
  in a reflection would otherwise bring the sky back indoors.
- **No second bounce:** a mirror seen in a mirror shows that approximation.
- **Miss:** the sky (`sky_background`), exactly what the approximation shows for a
  mirror, so traced and approximated pixels agree where nothing is in the way.
- **Firefly clamp:** a sample's luminance is clamped to 16 (linear, before exposure). One
  lucky ray into an emitter or a sun-lit highlight would otherwise stay visible for many
  frames in the temporal average.

## 6. Denoising the reflection

(In the order it was built. The newest rules, which change some numbers of the older parts,
are in the last two, "Flickering highlights" and "Highlights inside reflections".)

The base (the first version): the reflection rides in the existing
**specular history** (`14`, "Why specular is only filtered over time"): temporal
accumulation reprojected with the *surface's* motion vector, a **roughness-scaled
history weight** (glossy: alpha 0.5, i.e. ~2 frames; rough: the normal temporal alpha;
since the pillar fix below, the glossy weight applies only while the reflection slides
over the surface) and a **neighborhood clamp** (3x3 mean ± kσ, k from 1 for glossy to 3
for rough). This works because:

- near-mirror reflections are almost noise-free (one ray is nearly exact), so they need
  little history, and the short history + tight clamp keep them from smearing when the
  camera moves;
- mid-roughness reflections get a longer history and a looser clamp, which averages most
  of the speckle away for a still or slowly moving camera.

### Virtual motion (implemented)

A reflection does not move with the surface. Looking at a reflection in the floor, the
reflected object appears to lie *behind* the floor: its **virtual image**, the mirror
image of the object. Stand in front of a real mirror and step sideways: your reflection
moves like a person standing behind the glass, not like a sticker on it. When the camera
moves, the reflected image moves like an object at that virtual position, not like the
floor, so fetching the history with the floor's motion vector grabs the wrong part of
the reflection (the clamp then throws most of it away and the noise comes back).

How it is done here:

1. `scene_shading.glsl` writes the reflection ray's **hit distance** into
   `lit_specular.a` (0 = no traced reflection, 1000 m for a sky miss: far enough to act
   like a direction).
2. `denoise_temporal.comp` rebuilds the pixel's view ray from the unjittered
   `inv_view_proj` and `camera_position` (new in `DenoisePush`), turns the G-buffer's
   *linear* depth into the distance along that ray, and places the virtual point at
   `camera + view_dir · (surface_distance + hit_distance)`: the same ray, continued
   *through* the mirror by the hit distance. For a flat mirror that is exactly the
   object's mirror image (test: `virtual_point_reprojects_mirror_reflection`).
3. That point goes through last frame's `prev_view_proj` to a pixel, and the specular
   history is fetched there (bilinear, each tap checked for "same object, same facing";
   the depth test does not apply, the tap is another spot of the mirror).
4. The surface-motion and virtual-motion histories are blended by roughness
   (`specular_virtual_weight`: 1 below roughness 0.1, 0 above 0.6). A rough surface's
   reflection is an average over a wide lobe of directions with very different hit
   distances, so there is no single virtual point; it sticks to the surface much like
   diffuse light does.
5. The neighborhood clamp stays: virtual motion is exact only for flat mirrors (curved
   surfaces bend the virtual image) and ignores moving objects, so wrong history must
   still be rejected.

Push constants grew from 64 to 208 bytes for the two matrices and the camera position.
Vulkan only guarantees 128, but the trace pass already uses 220 and every GPU we target
(RTX 20+) offers 256.

### Spatial filter (implemented)

The composite pass applies a small **roughness-aware bilateral blur** to the accumulated
specular before adding it: radius 0 below roughness 0.08 (a mirror must stay sharp),
3x3 up to 0.2, 5x5 above (the 5x5 used to start at 0.3; see the next section). Taps are weighted by a Gaussian of distance, the same normal
and depth edge stops as the à-trous filter, and a roughness similarity term (a rough
neighbor must not blur a glossy pixel). It runs *at read time*, so the blurred result is
never written back into the history: blurring the history itself would blur a little
more every frame. The à-trous filter is still not used on specular: its luminance
edge-stop is tuned for diffuse lighting and would smear sharp reflections.

### Noise on glossy metal (the pillar bug)

Symptom: with TAA (Balanced), the blue metal pillars of the test level (metallic 1,
roughness **0.25**) showed a fine, crawling grain even with the camera standing still.

Finding it, one variable at a time (pillar crop, 30 frames, still camera; number = mean
per-pixel standard deviation of luminance over time, in 8-bit levels; 0 = rock steady):

| Setting | grain |
|---------|-------|
| Balanced (TAA + CAS 0.5) | 1.77 |
| reflections off | 0.01 |
| sharpen 0 | 1.51 |
| AA off / SMAA (no sharpen) | 2.59 / 2.61 |
| denoiser off, AA off | 16.1 |
| primary ray traced instead of raster | 1.78 |
| reflection cutoff 0.2 (pillar no longer traced) | 0.01 |
| specular clamp removed (test build) | 1.67 |
| glossy history alpha 0.5 -> 0.1 (test build) | 0.84 |

So all of it is the reflection; it is already there *before* TAA (AA off is the
noisiest); TAA averages some of it away and CAS sharpens the rest back up a bit (+17%).
The neighborhood clamp is innocent. The culprit is the **history length**: at roughness
0.25 the specular history weight was 0.42 (`smoothstep(0.15, 0.5, r)` puts 0.25 almost at
the glossy end), i.e. ~4 frames, even with a still camera. An exponential average with
weight a leaves `sqrt(a / (2 - a))` of the noise: 52% at 0.42, 23% at 0.1. Roughness 0.25
is exactly where one ray is noisy (section 3: the lobe is wide enough to straddle the
other pillars, the wall top and the sky), so half the noise stayed.

Why was the glossy history short at all? Because a glossy reflection *slides over its
surface* when the camera moves sideways (it moves like the virtual image behind the
mirror), so last frame's value at this spot of the surface is stale. But that only
happens when the camera *moves*. Standing still, or only turning (the surface point and
its virtual point lie on one view ray, which turns as a whole), the old history is exactly
right, whatever the roughness.

The fix (`denoise_temporal.comp`, CPU copies + tests `specular_alpha`,
`reflection_parallax` in `denoise/math.rs`): measure the **parallax**, how many pixels
the reflection slid relative to the surface since last frame (where last frame's camera
saw the virtual point minus where it saw the surface point; we compute the virtual point
for virtual motion anyway), and apply the short glossy history in proportion to it:
0 px -> the long history of rough surfaces, 2 px or more (`SPECULAR_PARALLAX_PX`) -> the old
glossy rule. Plus the spatial filter's 5x5 now starts at roughness 0.2 instead of 0.3, so
the 0.2-0.3 band gets the bigger footprint it needs.

Result (same crop): Balanced 1.77 -> **0.61**, TAA without sharpening 1.51 -> 0.50, AA off
2.59 -> 0.76. The grain is gone at normal viewing; with the contrast turned up 4x a faint
fine pattern remains, and CAS still adds about 20% on top of what it sharpens. In
pbr_demo the mid-roughness spheres lose their blotches the same way (AA off 0.53 ->
0.28). While strafing, the parallax is above 2 px, so the pillar falls back to the short
history as before (only the wider spatial filter helps there); TAA's motion blur hides
most of it, and a longer history while moving would need a better reprojection than
one hit distance per pixel.

Cost (RTX 4060 Laptop, 1920x1080 TAA native, uncapped, GPU ms averaged over 10 log
lines; before = one run, after = mean of two): looking at the pillar, composite 0.60 ->
0.74 (the pillar fills a fifth of the screen and now gets 25 taps instead of 9),
temporal 0.76 -> 0.77 (the parallax reuses the virtual-point math); pbr_demo and
lights_demo spawn views unchanged within run-to-run noise (composite 0.62 -> 0.61 and
0.52 -> 0.53, temporal 0.71 -> 0.72 and 0.62 -> 0.63).

Things this does *not* cover: an object moving in a reflection while the camera stands
still gets the long history (the clamp is what rejects its trail, as for rough
surfaces), and if reflections at some roughness cannot be made clean, lowering
`reflection_cutoff` drops that band back to the noise-free sky approximation.

**A-SVGF gradients:** the gradient pass (`14`, "Temporal gradients") re-shades *direct*
lighting only; reflections are excluded from it (the specular history reuses the diffuse
λ). A light switched on is therefore picked up immediately in the floor's direct
highlight, but its reflection follows at the speed of the specular history (a few frames
for glossy surfaces).

### Noise while moving (M7e)

Symptom (owner report): client, Balanced preset, the pillars of the test level are clean
with the camera standing still (after the fix above) but **grainy while strafing or
walking**.

**Measuring motion.** A grain metric over 30 frames needs a camera that does the same
thing in every run, so the client got a debug hook: `LIGHTGO_CAMERA_PATH="strafe
pos=-3.5,1.65,-1.5 yaw=45 speed=5 amp=1.5"` moves the camera as a pure function of the
*rendered frame number* (`crates/lg_client/src/camera_path.rs`; kinds `still`, `strafe`,
`walk`), and `LIGHTGO_CAPTURE=dir LIGHTGO_CAPTURE_FRAMES=128:30` saves those frames
(without the HUD) and exits. With `LIGHTGO_CAPTURE_HOLD=48` the same run holds each
captured pose for 48 frames first: a *converged reference* of exactly the poses the
moving run saw. The moving frame minus its reference is what motion adds. It is split
into a high-frequency part (the difference minus its 7x7 box blur: **grain**) and the
low-frequency rest (**lag/bias**: the reflection is late or slightly displaced). Numbers
are RMS in 8-bit levels over the pillar (pixels with a clearly blue color, eroded by
3 px), strafing at 5 m/s past the pillar from 3.5 m.

**Finding the cause** (one change at a time, test builds, strafe):

| Change | RMSE | grain | lag |
|--------|------|-------|-----|
| before (M7d) | 3.02 | 1.23 | 2.73 |
| reflections off (the floor of the metric: TAA, shadows) | 0.64 | 0.43 | 0.56 |
| AA off (TAA averages half of it away) | 3.99 | 2.54 | 3.00 |
| no short glossy history while sliding | 2.77 | **0.87** | 2.63 |
| no neighborhood clamp | 2.93 | 1.22 | 2.63 |
| surface motion only / virtual motion only | 3.27 / 3.24 | 1.28 / 1.32 | 2.98 / 2.90 |
| wider spatial filter (radius 4) | 2.97 | 0.70 | 2.87 |

So:

1. **The history was cut short while moving** (the main cause). The pillar fix gave
   glossy surfaces the short history (alpha 0.5, ~2 frames) whenever the reflection slid
   2 px or more relative to the surface. Strafing at 5 m/s slides it ~5 px per frame,
   so the pillar fell back to ~2 frames of history, and two frames of one ray per pixel
   is the grain. But the pillar's reflection is *blurry*: its lobe (roughness 0.25,
   ~12 degrees wide) smears the far wall over ~60-100 px on screen. Sliding 5 px over a
   60 px blur changes almost nothing; a fixed 2 px threshold is only right for mirrors.
2. **The hit distance of one ray is as noisy as its color.** It drives the virtual-motion
   reprojection and the parallax. Inside a wide lobe neighboring rays hit the sky
   (1000 m) or the wall (10 m) at random, so neighboring pixels got very different
   parallaxes, history lengths and reprojection points: noise in the *history* itself.
   That is why "virtual motion only" was worse than the roughness blend.
3. **The spatial filter was too small** for how blurry the reflection really is (5x5
   against a 60 px blur), and **one ray per pixel** is simply a lot of noise to start from.
4. Not the cause: the neighborhood clamp (removing it changes little) and TAA (it halves
   the grain; it cannot remove what the denoiser passes on).

**The fix, in three parts.**

*Reflection blur width* (`reflection_blur_px`, `denoise_common.glsl`, CPU copy + tests in
`denoise/math.rs`). Everything below is sized by one number: how wide (in pixels) the
lobe blurs the reflection on screen. 75% of a GGX lobe's energy lies within
`2 atan(sqrt(3) alpha)` of the mirror direction (alpha = roughness^2); the reflected
point is seen through the mirror at its virtual position `hit_distance` behind the
surface, so from the camera the blur covers `angle * hit / (distance + hit)` radians.
Contact reflections (short hit) are sharp, far ones (sky) blurry: the same reasoning
NVIDIA's ReBLUR uses to size its filters. That is the width for a *flat* mirror. On a
curved one (pbr_demo's metal spheres) the reflected direction turns twice as fast as
the normal, so the lobe's angle covers only `angle / (2 x curvature)` pixels, where the
curvature (radians per pixel) is the largest normal change to a direct neighbor on the
same surface (`surface_curvature`). The smaller of the two widths is used. Without it the
spheres were blurred as if they were flat walls: visibly too soft, and the sparse taps
printed a checker pattern on their highlights.

*Neighbor ray reuse with a ratio estimator* (new pass `denoise_reflect.comp`, between
the trace and the temporal pass; Stachowiak 2015 / Frostbite SSSR). Each pixel keeps
its reflection ray apart (`refl_sample`: radiance; `refl_weight`: the split-sum weight it
got, its direction octahedral-encoded in the two alphas; the length is
`lit_specular.a`). The resolve pass then estimates every pixel's reflection from its own
ray plus K neighbors' rays (K = `reflection_reuse`, default 4) taken from a Vogel
(golden-angle) disk of radius half the blur width (at most 16 px), rotated per pixel and
per frame. A neighbor's ray was drawn from *its* lobe, so it gets the weight

    w = f_p(v_p, l) (n_p . l) / pdf_q(l_q)

`l` = from *our* surface point to the neighbor's hit point, `f_p` = our GGX BRDF (D times
the Smith visibility; Fresnel left out, it cancels), `pdf_q` = the density with which
the neighbor's VNDF sampling picked its direction (`G1(v) D(h) / (4 n.v)`, recomputed
from the neighbor's G-buffer). The estimate is the *ratio* `sum(w L) / sum(w)` (Heitz et
al. 2018): dividing by the weights, not the count, cancels everything both share and
keeps the result inside the samples' range. For our own ray w = G2/G1 (~1); a neighbor
whose hit lies outside our lobe gets ~0, so a sharp reflection stays sharp. Neighbors on
another surface (normal, plane distance, roughness) are skipped; a weight is capped at 4
(a direction in the tail of the neighbor's lobe has a tiny pdf). The test
`ratio_estimator_resolves_our_lobe_from_a_neighbors_rays` draws rays from a *tilted*
neighbor's lobe and checks that, re-weighted, they estimate our lobe's average (a plain
average of them does not). The same weights average the hit distance, as the fraction
`t / (d + t)` (so one sky hit cannot swamp a wall at 5 m), which the temporal pass then
uses for virtual motion and parallax instead of one ray's noisy hit distance.

*History and filter sized by the blur.* The temporal pass applies the short glossy
history in proportion to `parallax / max(2 px, 0.5 x blur width)` instead of
`parallax / 2 px` (`specular_parallax_threshold`): a mirror still drops its history the
moment it slides, the pillar keeps it. The neighborhood clamp keeps using the *raw*
one-ray specular: the resolved values are smooth in space (neighbors share rays) yet
still change from frame to frame, so a box built from them is too tight, clamps a good
history and lets noise through (tried: the still-camera grain doubled, 0.47 -> 0.88).
The composite's spatial filter takes 12 taps of a Vogel disk (rotated per pixel only: a
per-frame rotation would flicker on screen, this result is not accumulated) of radius
0.15 x the blur width with a long history, up to 0.35 x with a 1-frame history (the
temporal pass writes the effective specular history, 1/alpha, into `lit_diffuse.a`),
capped at 8 px (`specular_filter_radius`): a mid-rough metal reflecting the far wall
gets the full 8 px. The old fixed kernel stays as the floor (none below roughness 0.08,
3x3 below 0.2, 5x5 above: one ray per pixel is grainy even where the reflection is
sharp), and up to a radius of 2.9 px the filter takes every pixel of the square instead
of the sparse disk (12 sparse taps over a 5x5 print a dither pattern on small
highlights).

New debug view **Reflection history** (`LIGHTGO_DEBUG_VIEW=reflection_history`, editor
View menu, `debug_view: "ReflectionHistory"`): how many frames the specular history
averages, red = 1, green = 1/temporal_alpha (10 frames by default) or more.
Strafing past the pillar it shows the pillar yellow (about half the history kept, as
intended: the reflection does slide), the floor green, and red only where the screen edge
or a pillar uncovers new floor (disocclusion).

**Results** (Balanced, 1920x1080, same scripted paths and metric as above; "still" is the
per-pixel standard deviation over 30 frames of a standing camera, "strafe"/"walk" the
RMSE against the held reference, split into grain and lag):

| Scene | still before -> after | moving before -> after: RMSE (grain / lag) |
|-------|-----------------------|---------------------------------------------|
| test level pillar, strafe | 0.47 -> 0.46 | 3.02 (1.23 / 2.73) -> **2.23 (0.94 / 2.04)** |
| test level pillar, walk | | 2.79 (1.20 / 2.49) -> **1.69 (1.01 / 1.39)** |
| lights_demo pillar, strafe | 1.84 -> 1.43 | 6.41 (3.23 / 5.35) -> **3.83 (2.16 / 3.11)** |
| pbr_demo spheres, strafe | 0.43 -> 0.44 | 7.11 (6.28 / 2.87) -> 7.14 (6.33 / 2.84) |

(Default `reflection_reuse` 4.) Strafing past the pillar, grain drops by a quarter and the
lag by a quarter; walking, the error drops by 40%. The remaining grain is not far from
what the converged image itself has in motion (TAA and shadows: 0.43 with reflections
off). With `reflection_reuse` 8 the pillar strafe is 2.09 (0.80 / 1.95), with 0 (no
reuse, only the blur-sized history and filter) 2.73 (1.63 / 2.20): the ratio estimator
takes the grain, the blur-sized history and filter take the lag. On lights_demo the
bright green fireflies the old 1-ray history showed on the pillar while strafing are
gone. pbr_demo is unchanged: its spheres are small and curved, so the curvature limit
brings every radius back to the old kernel (their reflections really are only a few
pixels wide), and its whole-image number is dominated by TAA on the sphere silhouettes.
A first version without the curvature limit was *worse* there (still 0.43 -> 0.54,
checker pattern on the highlights), which is how the limit came about.

*Ghosting.* Strafing past the lights_demo pillar with the bright spot light reflection on
its side face: no trail behind the highlight, it stays where the reference has it. The
longer history is not a ghosting risk here because the clamp box still comes from the raw
one-ray samples and the history shortens with the parallax relative to the blur width;
a *mirror* still drops its history after 2 px of sliding as before.

*The DDGI blend near the cutoff* is unchanged: traced and probe-approximated specular
cross-fade linearly over the last 0.1 of roughness below the cutoff. The resolve output
is `own + W (resolved - own)` with W containing the blend factor, and the filter only
touches traced pixels, so everything the new passes add fades out with the blend; no seam
is visible on pbr_demo's roughness columns.

*Half-resolution tracing* (Frostbite's other half) was left out: the resolve already
reads full-res samples, and at 1080p the trace costs less than the denoise passes
(section 7), so halving it saves little while adding an upsample and a checkerboard-
dependent ratio estimator. It is the next step if 4K or a cheaper GPU needs it.

Presets: Balanced keeps reflections on with `reflection_reuse` 4 (8 and 16 are a little
cleaner and cost ~0.08 ms per extra ray; see "Cost of the motion fix"); Competitive and Performance keep reflections
off, so the new passes do not run at all (the resolve is skipped when the cutoff is 0).

### Round 2: what other engines do about moving noise (M7f)

**Symptom** (owner report after M7e, debug client, Balanced = TAA + CAS 0.5 at 1080p,
reflections on, reuse 4): the pillars' reflection "breaks into flickering patches", soft
blotches 30-60 px wide that change shape from frame to frame. M7e's numbers had improved,
but the image had not visibly changed.

**What the person sees, measured.** M7e's metric (RMS of the error against a held
reference, split into grain and lag) does not capture patches that *change over time*, so
two more numbers were added (scratch scripts, same captures):

- **boil (still)**: the camera stands still for 30 frames; the image is blurred with a
  15x15 box (only patches survive, fine grain is averaged away) and we take the per-pixel
  standard deviation over time. 0 = perfectly stable patches.
- **boil (moving)**: the same idea on a moving camera: how much the 15x15-blurred error
  against the reference changes from one frame to the next.

Plus frame strips: 8 consecutive frames of the pillar, contrast x4, and for a still camera
"frame minus the 30-frame mean, x8", which shows only what flickers
(`target/screenshots/reflections_motion2/`, `*_dev_x8.png`, GIFs).

The owner's screen recording (VP9, so its blocks are compression) was mostly a nearly still
camera close to a pillar, so the scenes were: `close` (1.6 m from the pillar's face,
strafing at 4 m/s, and `closestill`), `graze` (a face seen at a grazing angle, like the
editor screenshot with blotchy side pillars), M7e's `strafe`/`walk`, lights_demo and
pbr_demo. The debug build behaves like release here: the shaders are the same SPIR-V, and
the debug client ran at the 120 Hz vsync cap on the dev machine, so the camera moves the
same distance per frame.

**Attribution** (close strafe, pillar; boil / RMSE / grain / lag in 8-bit levels; each a
separate build or setting, reference re-rendered with the same setting):

| change | boil | RMSE | grain | lag |
|---|---|---|---|---|
| M7e (before) | 1.03 | 2.37 | 1.23 | 2.03 |
| reflections off | 0.36 | 0.94 | 0.79 | 0.62 |
| GI off | 1.05 | 2.41 | 1.19 | 2.09 |
| AA off | 1.18 | 3.42 | 2.75 | 2.03 |
| CAS off | 1.03 | 2.20 | 0.83 | 2.03 |
| A-SVGF gradients off | 1.02 | 2.35 | 1.22 | 2.02 |
| reuse 0 | 0.99 | 2.71 | 1.64 | 2.16 |
| no specular neighborhood clamp | 0.98 | 3.04 | 1.25 | 2.78 |
| no spatial specular filter | 0.97 | 3.47 | 2.65 | 2.23 |
| clamp box from the resolved specular | 1.25 | 2.36 | 1.22 | 2.02 |

So the patches are the **reflection signal itself**, not GI (DDGI), not TAA (it halves the
grain), not the A-SVGF gradients, not CAS (it sharpens grain, not patches), and no single
denoiser stage makes them: removing the clamp, the filter or the reuse changes the boil by
a few percent. With a still camera the M7e build boils at 0.216 on the pillar, more than
the reflections-off image (0.145, its shadows and TAA), and the `_dev_x8` strip shows dark
bands 50-100 px wide crawling across the upper half of the pillar from frame to frame.

**Why.** The denoiser averages each pixel over ~10 frames; whatever error is left is the
part of the per-frame noise that the running average and the small spatial filters cannot
remove: its *low* frequencies, in space and in time. The reflection's random numbers came
from interleaved gradient noise shifted by the golden ratio each frame (the soft shadows'
`shadow_base_sample`). IGN is well spread between neighbors, but the per-frame shift is the
*same for every pixel*: frame to frame, whole regions move through the [0, 1) range
together, so their errors are correlated over many pixels and many frames. That is a
low-frequency error that a 10-frame average leaves over and that changes slowly: patches
that boil.

**What other engines do, and what each did here.** (Pillar numbers; "still" = grain / boil
with the still camera.)

1. **Spatiotemporal blue noise** (Wolfe et al. 2022, "Spatiotemporal Blue Noise Masks",
   NVIDIA). A stack of blue noise textures that is blue in space (every neighborhood holds
   well-spread numbers) *and* along time at every pixel (a pixel's numbers in consecutive
   frames are well spread too), designed for exactly our case: random numbers whose result
   is filtered spatially and accumulated with an exponential moving average.
   `blue_noise.rs` generates our own 64 x 64 x 32 texture of 2D values (NVIDIA's textures
   are under a non-commercial license): Georgiev & Fajardo's swap optimization with
   Wolfe's split spatial + temporal energy, every frame exactly stratified. The shader reads
   it from a storage buffer (`stbn_sample`, trace set binding 13).
   Result: still boil **0.216 -> 0.082**, grain 0.47 -> 0.42; close strafe boil
   1.03 -> 0.71, lag 2.03 -> 1.68. The single biggest fix, and free (one buffer load).
2. **Sample bias toward the mirror direction** (Stachowiak 2015, Frostbite SSSR, "BRDF
   bias"). In VNDF sampling the first random number is the squared radius on the disk of
   visible normals (0 = the mirror direction); scaling it by `1 - bias` samples only the
   inner `1 - bias` of the disk: the lobe's core. The rare tail directions (one ray
   reaches the bright floor while its neighbors see the dark wall) are most of the
   variance and little of the look. The density of the biased samples is the VNDF's times
   `1 / (1 - bias)` (`biased_pdf_scale`; the resolve pass uses it, the test
   `biased_sampling_has_the_scaled_pdf` checks it with the importance sampling identity,
   `bias_narrows_the_lobe_and_cuts_the_variance` that it helps). Setting
   `RenderSettings.reflection_bias` (0..0.95, default **0.5**; editor slider, MCP,
   `LIGHTGO_REFLECTION_BIAS`). The cost is bias in the literal sense: the reflection is a
   little sharper (the horizon line and the staircase in the pillar are more defined).
   With IGN: bias 0.5 / 0.7 = boil 0.85 / 0.80. With STBN: 0.5 -> close strafe boil 0.67,
   RMSE 1.96 (grain 1.31, lag 1.49), still 0.28 / 0.074; 0.7 -> 0.68, 1.90, not worth the
   extra sharpening. *Bounded VNDF sampling* (Tokuyoshi & Eto 2024, GPUOpen) is the
   unbiased cousin: it stops sampling microfacets whose reflection would go below the
   surface. It only matters at grazing angles on rough surfaces, where our rays fall back
   to the mirror direction anyway; not done.
3. **ReBLUR ideas** (Zhdan, NVIDIA NRD, GTC 2020 / Ray Tracing Gems II ch. 49):
   - *History fix*: where the history is short (disocclusion, fast sliding), reconstruct
     from a wider neighborhood. Our composite filter now goes up to 16 px with 24 taps on a
     1-frame history (8 px, 12 taps from 8 frames on; `FILTER_SHORT_MAX_RADIUS`,
     `specular_filter_taps`). Close strafe RMSE 1.96 -> 1.91, graze 1.95 -> 1.88, boil
     unchanged. **Kept** (small, measurable, ~0.05-0.1 ms).
   - *Hit distance from history*: averaging the hit distance over time too (stored in the
     fraction part of `hist_specular.a`) made the pillar *worse* while moving (close strafe
     boil 0.67 -> 0.88, graze RMSE 1.95 -> 2.26): the averaged distance lags behind when
     the camera moves, and it drives the virtual reprojection. **Not kept**; the resolve
     pass's spatial average is enough.
   - *Anti-firefly*: clamping the new sample's luminance to mean + 2.5 sigma of its 3x3
     neighborhood changed nothing measurable (0.68 / 1.96): the resolve pass's weight cap
     and the ray's own 16x luminance clamp already do it. **Not kept** (then: this pillar
     reflects no lamps. Reflected highlights do need it, see "Flickering highlights").
   - *Virtual motion while strafing* (Mara et al. 2017, "An Efficient Denoising
     Algorithm for Global Illumination"; ReBLUR): checked with the Reflection history view
     and by trusting it more: keeping a longer history whenever the virtual reprojection
     succeeded did not lower the boil (0.71 vs 0.67) and raised the lag on the grazing
     face: the blur-sized parallax rule from M7e stays.
4. **TAA**: a looser variance clip (gamma 1.25 -> 2.0) made things worse while moving
   (0.72 / 2.07), and the still boil equal: TAA does not re-introduce the flicker, it
   removes about half of it. Unchanged.
5. **2 spp at half resolution**: not needed after 1 and 2.

**Results** (M7e -> M7f, pillar mask; moving = boil / RMSE (grain / lag), still = grain /
boil):

| scene | M7e | M7f |
|---|---|---|
| close, still | 0.47 / 0.216 | **0.28 / 0.074** |
| graze, still | 0.46 / 0.222 | **0.27 / 0.059** |
| close strafe | 1.03 / 2.37 (1.23 / 2.03) | **0.67 / 1.91 (1.27 / 1.46)** |
| graze strafe | 0.85 / 1.91 (0.97 / 1.66) | **0.59 / 1.88 (1.02 / 1.60)** |
| M7e strafe (3.5 m) | 0.77 / 1.99 (0.93 / 1.77) | 0.49 / 2.03 (0.94 / 1.81) |
| M7e walk | 0.40 / 1.54 (1.09 / 1.14) | 0.17 / 1.58 (1.11 / 1.18) |
| lights_demo strafe | 1.19 / 2.46 (1.24 / 2.02) | 1.11 / 2.30 (1.17 / 1.87) |
| pbr_demo strafe (whole image) | 0.19 / 2.24 (2.14 / 0.64) | 0.18 / 2.24 (2.14 / 0.64) |
| pbr_demo still | 0.50 / 0.141 | 0.50 / 0.139 |

(The M7e numbers in "Noise while moving" used a slightly different pillar mask: compare
rows within this table only.) Still, the boiling is now *below* the reflections-off image
(0.145) and the `_dev_x8` strips show only fine, even grain where the bands crawled.
Moving, the low-frequency flicker drops by a third to a half on the pillars; what remains
is mostly lag (the reflection arriving a frame or two late while it slides), which reads
as softness, not as patches. On M7e's 3.5 m strafe the RMSE is flat (+0.04, within the
change of look the bias brings) while the boil drops 0.77 -> 0.49. pbr_demo is unchanged
(its small curved spheres use the old kernels). lights_demo: the bright spot reflection
on the pillar's side follows the reference like before, with no trail behind it
(`lights_strafe_*_strip.png`); its error even drops a little.

What is left: the moving lag; a faint fine grain at 4x contrast (0.28 vs 0.20 with
reflections off, still camera); the sharper look of the bias (set
`reflection_bias` to 0 for the exact lobe, at the price of more grain).

### Flickering highlights (December 2026)

**Symptom** (owner report, `lights_demo`, GI off, camera standing still): the green glow on
a metal pillar "seems like a cloud of points that changes every second". The blue highlight
next to it, which is direct light, is perfectly calm.

**What the glow is.** A green lamp hangs 60 cm in front of *another* metal pillar, 9 m
away. The lamp makes a highlight on that pillar, and our pillar reflects it. So the glow is
a reflection of a highlight: tiny and very bright. Our pillar's lobe is ~24 degrees wide and
the other pillar only ~5, so few reflection rays find it: most pixels get "nothing" this
frame, a few get "very bright". That is the worst case for one ray per pixel.

**Finding the cause**, one switch at a time. Numbers: how much a pixel changes over time
(standard deviation in 8-bit levels, averaged over the glow; camera still, captures 70
frames apart):

| switch | noise |
|---|---|
| as it was | 2.61 |
| reflections off | 0.03 |
| **no specular light at the reflected hit** | **0.37** |
| no diffuse light at the reflected hit | 2.61 |
| denoiser, TAA and CAS off (the raw rays) | 17.8 |
| TAA and CAS off | 4.00 |
| CAS off, TAA on | 1.33 |
| temporal gradients off | 2.87 |
| no neighborhood clamp | 3.96 |
| no spatial filter in the composite | 6.72 |
| spatial filter with 32 taps instead of 12 | 1.75 |

- The noise is all in the reflected *highlight* (third row).
- **CAS (sharpening) doubles it.** It makes differences between direct neighbors stronger,
  and that is what is left: blue noise gives neighbors deliberately *different* random
  numbers, and the 12 filter taps are turned differently in each pixel. This is the
  checkerboard look. The fix is less noise before it, not less sharpening.
- The temporal gradients do not cut the history here (lambda is 0 on the pillar).
- The history averaged only 10 frames (alpha 0.1), although nothing moved.

**It was also too bright.** With the clamp off, the glow was much brighter than in the
reference path tracer (`27`); the clamp hid part of that by cutting real light away. Two
shortcuts at the reflected hit were to blame. The roughness floor of 0.3 widened the
pillar's own 0.25. And `direct_light` widens a highlight by `alpha + size / 2` to imitate a
lamp with a size, which close to a lamp (alpha 0.06 -> 0.15) makes the *skirt* of the
highlight 2-4 times too bright; our pillar sees just that skirt.

**The fix, in five parts** (`scene_shading.glsl`, `denoise_temporal.comp`; CPU copies and
tests in `pbr.rs` and `denoise/math.rs`). "Noise" is after adding this part to the ones
above it:

| part | why | noise |
|---|---|---|
| 1. Right highlight at the hit: `alpha'^2 = alpha^2 + size^2 / 8` (`reflected_highlight_alpha`), roughness floor 0.15 | blurring a blur adds squared widths, not widths; the skirt is now 1.2-1.7 times the exact value | 1.69 |
| 2. A small blur of the history every frame (`blurred_history`, 8 taps) | neighbors traced other rays of nearly the same lobe; blurring the *stored* history lets them spread frame after frame (ReBLUR's "recurrent blur") | 1.13 |
| 3. Outlier limit: the new value may be at most mean + 2 sigma of its neighborhood | a lucky pixel would flash, then fade slowly | 0.81 |
| 4. Longer history: alpha 0.1 -> 0.037, ~27 frames (`reflection_temporal_alpha`), and a 5x5 instead of 3x3 clamp box | nothing moved, so more frames are free; in 9 pixels there was often no lucky ray at all, and the box then cut the right history down | ~0.5 |
| 5. Forget faster when the light changed (`change_alpha`) | see below | 0.8-0.9 |

The size of the blur in part 2 matters, because it adds up (like a random walk: after n
frames about sqrt(n) steps). The radius is 6% of the blur the reflection has anyway, so a
reflection gets less than 4% wider in total (test
`history_blur_stays_a_small_part_of_the_reflections_own_blur`), and a mirror none.

Parts 2-5 apply only where the reflection is blurrier than 8 px (`BLURRY_REFLECTION_PX`).
They all compare a pixel with the 5x5 pixels around it and treat differences as noise. In a
mirror the neighbors differ because the reflected *picture* has detail: without this rule the
mirror balls of `pbr_demo` flickered more than before (worst block 2.62 -> 3.07); with it they
are unchanged. For the same reason the 5x5 box skips pixels that face another way: next to a
pillar's edge, the white-hot highlight on the *other* face is not "my neighborhood".

**Why part 5.** Parts 1-4 alone were calmer, but when the lamp was switched off, the glow
needed 22 frames to fade (before: 2). The clamp cannot tell an old history from a noisy one:
one ray's spread is wide, so the outdated value still fits in the box. The *average* of the
25 pixels is known five times better than one ray (standard error = sigma / sqrt(25)). If
the history is more than 1 to 2.5 standard errors away from it, the reflected light probably
changed, and alpha goes up to 0.3. The price is some noise: a false alarm now and then.

**Results** (Balanced, 1280x720; the noisiest 20x20 pixel block on the reflecting surface):

| place | GI off: before -> after | DDGI: before -> after |
|---|---|---|
| the glow (blue-lit pillar) | 2.54 -> **0.71** | 2.48 -> **0.70** |
| second pillar (magenta-lit) | 5.68 -> **1.93** | 5.52 -> **1.85** |
| glossy floor | 1.94 -> **0.83** | 1.95 -> **0.82** |
| default level, whole image | 2.37 -> **0.83** | 1.79 -> **0.86** |

Against the reference (direct light + one bounce, on the pillar face around the glow): the
error of the blurred image drops from 6.5 to 2.1 levels, the brightness from +8% to +2.5%.
Around the second pillar's glow, with DDGI, against the full reference: error 13.1 -> 3.0,
brightness +53% -> +1%. With GI off that place is now 18% too *dark* (it was 33% too bright):
the light that bounces more than once is missing there, and the too bright highlight hid it.

Moving past the pillar at 4 m/s, against the same poses held still (`camera_path.rs`), RMSE
(grain / lag): strafing 5.22 (2.70 / 4.40) -> **3.75 (1.20 / 3.55)**, walking 2.79
(1.96 / 1.95) -> **1.79 (0.90 / 1.52)**. No trail behind the glow.

Things that change in the reflection: a box that suddenly disappears is gone from the pillar
as fast as before (12% left after 8 frames, was 15%), and from the floor equally fast. The
glow itself is slower: 90% gone 12 frames after its lamp goes off (was 2), 90% back after 13
(was 9). At 60 FPS that is about 0.2 s.

**What was tried and left out.**
- *Blurring the highlight at the hit by the size of our lobe* ("filtered importance
  sampling", Krivanek & Colbert 2008): made the glow brighter, not calmer, because it
  spreads the highlight toward the place our pillar sees.
- *Shifting the blue noise texture after each 32-frame cycle*: no measurable gain.
- *Only the outlier limit* (ignore light that few rays saw): 1.69 -> 1.30 on its own. It
  helps, but this light is real and seen by many pixels, so a limit cannot do the job alone.
- *More taps in the final spatial filter* (32): works (1.75), but costs more than part 2.

**What is left.** A faint shimmer in the brightest part of the second pillar's glow (1.9).
The one-pixel line where that pillar's two faces meet, next to the lamp's direct highlight,
still sparkles a little: half as much on average as before (7.3 -> 3.6), but its worst pixel is
as bad as it was (27). The cause was not the reflection itself but TAA, which let the
reflection's invisible color noise pull dark pixels toward the white face next to them (`15`,
"Neighborhood clamping").
The direct highlights (the blue one) are still wider than the reference: they use the same
`alpha + size / 2` rule, which this fix changes only for reflected hits. And the sun's soft
shadow edge on the pillar flickers by itself, also with reflections off.

### Highlights inside reflections (off by default)

**What it is.** Look at a metal pillar. The blue shine on it is a *highlight*: light goes
lamp -> pillar -> eye. Now a lamp shines on *another* pillar, and you see that shine mirrored
in the first one: lamp -> other pillar -> our pillar -> eye. That is a highlight inside a
reflection. We trace only one reflection ray, but where it lands, `direct_light` computes the
lamps' light, and its `specular` part is this second reflection.

**Why it is noisy.** A highlight on metal is tiny and very bright. Each pixel sends one ray per
frame somewhere into its lobe, so most rays miss the highlight ("dark") and a few hit it ("very
bright"). The average is right, but it needs many rays to settle. The *diffuse* light at the
hit has no such problem: a lit wall sends about the same light to every ray. The filters of
"Flickering highlights" made this 3-4 times calmer, but the owner still saw it move.

**Why it is off.** Without that term there is nothing left to find by luck. In `trace_reflection`
the specular light at the hit is dropped (`TracePushConstants.reflected_highlights`, offset
252). A pure metal has no diffuse light, so for it the lamps and their shadow rays are skipped
completely. Treating the hit as fully rough instead was tried and is worse: more flicker, and
too bright.

**What is lost.** Metal seen *in a reflection* no longer shines: it shows only the ambient and
bounce light around it, so it looks darker and flatter than the metal itself. In `lights_demo`
the green glow on the pillar is gone. The sun's shine on a reflected metal is gone too. Not
affected: highlights you see directly, lit walls and floors in the reflection, glowing
(emissive) things, GI (its rays never had this term) and the reference path tracer.

lights_demo, Balanced with DDGI, 1280x720, still camera. Flicker = standard deviation over 21
captures 40 frames apart, in 8-bit levels; brightness against the reference path tracer:

| place | flicker on -> off | brightness on -> off |
|---|---|---|
| the green glow | 0.35 -> **0.14** | +1% -> -2% |
| sun/shadow edge in the reflection | 0.84 -> **0.53** | -10% -> -19% |
| the whole reflecting face | 0.27 -> **0.20** | -6% -> -9% |
| glossy floor | 0.17 -> **0.11** | -7% -> -8% |
| whole image | 0.125 -> **0.113** | -2.1% -> -2.4% |

(The edge loses most because the lower part of the glow lies on it.)

**Can the filters be cheaper now?** They were made for this highlight, so each one was switched
off alone, with highlights off. "Face" and "edge" = flicker as above; "strafe" and "walk" =
error (RMSE) of the reflecting pixels at 4 m/s against the same poses held still; "lamp" =
frames until 90% of a switched-off lamp's light is gone from the reflection; "ms" = GPU time
saved at 1920x1080 (empty = not measured):

| switched off | face | edge | strafe | walk | lamp | ms |
|---|---|---|---|---|---|---|
| nothing | 0.19 | 0.55 | 5.12 | 4.27 | 13 | |
| **5x5 box (3x3 instead)** | 0.20 | 0.53 | 5.12 | 4.42 | 13 | **0.15** |
| history blur | **0.35** | **0.86** | | | | 0.2-0.3 |
| outlier limit | 0.19 | 0.56 | | | | 0 |
| 27-frame history (10 instead) | 0.21 | 0.58 | | | | |
| "light changed" test | 0.15 | 0.35 | **6.46** | 4.50 | **33** | 0.1 |

- **Only the 5x5 box goes** (`FLAG_REFLECTED_HIGHLIGHTS` in `denoise_temporal.comp`). It was
  there because nine pixels often held no lucky ray; without highlights no light is that rare.
  The noise grows by a few percent (`pbr_demo`'s noisiest 1% of pixels: 1.11 -> 1.26), which is
  far below one level and cannot be seen.
- The history blur still does most of the work.
- The "light changed" test is a trade. It is what makes the shadow edge shimmer (0.55 with it,
  0.35 without): there half of the rays see sun and half see shade, so it often suspects a
  change that is not one. But without it the reflection drags behind the camera and behind
  lamps, so it stays.
- The outlier limit costs nothing measurable, and the longer history is only another number
  in the same formula, so there is nothing to win.

## 7. Cost

Measured on the RTX 4060 Laptop, 1920x1080 at native render scale (TAA), spawn view,
`shade` pass GPU ms (the only pass that changes noticeably; the specular history pass
already ran before):

| Scene | reflections off | on (cutoff 0.6) | extra |
|-------|-----------------|-----------------|-------|
| default level | 0.88 | 1.28 | +0.40 |
| lights_demo | 1.94 | 2.51 | +0.57 |
| pbr_demo (with the sample models) | 1.42 | 2.41 | +0.99 |

At render scale 0.83 (1594x896): default +0.17 ms (0.49 -> 0.66),
pbr_demo +0.69 ms (0.85 -> 1.54). Within the 1.5 ms budget; pbr_demo is the worst case
(dozens of smooth spheres and the glossy floor all in view).

The cost scales with the number of pixels below the cutoff (a scene of rough concrete
costs almost nothing) and with the render scale. Lowering the cutoff (0.4) skips the
noisy mid-roughness range where tracing helps least.

### Cost of the denoising work

Same GPU, pbr_demo spawn view, 1920x1080 native with TAA (the Balanced preset), GPU ms
averaged over 6 log lines, two runs each:

| | shade | temporal | composite | all denoise passes |
|-|-------|----------|-----------|--------------------|
| reflections off | 1.25 | 0.51 | 0.26 | 2.42 |
| on, before this work | 2.02 | 0.62 | 0.35 | 2.69 |
| on, with virtual motion + spatial filter | 2.09 | 0.65 | 0.57 | 3.01 |

The virtual-motion reprojection costs ~0.03 ms (a few extra loads per pixel), the spatial
filter ~0.22 ms (up to 25 taps of three images on every reflecting pixel). In all,
reflections add about 1.4 ms here (shade +0.85, denoise +0.6), the worst case among the
test scenes. With reflections off the new code costs nothing (the filter skips pixels
without a traced reflection).

### Cost of the motion fix (M7e)

Same GPU, 1920x1080 Balanced, GPU ms averaged over 10 log lines, two interleaved runs per
build (the laptop GPU clocked lower that day: every pass, including untouched ones,
reads ~1.3x the table above, and the untouched à-trous pass moved by up to 0.1 ms
between runs, which is the noise level):

| Scene | build | shade | reflect | temporal | composite | added |
|-------|-------|-------|---------|----------|-----------|-------|
| test level pillar, strafing | before | 2.63 | - | 0.63 | 0.58 | |
| | reuse 4 (default) | 2.81 | 0.48 | 0.81 | 0.81 | **+1.07** |
| | reuse 8 | 2.93 | 0.81 | 0.86 | 0.84 | +1.60 |
| pbr_demo | before | 3.17 | - | 0.58 | 0.55 | |
| | reuse 4 (default) | 3.28 | 0.44 | 0.76 | 0.77 | **+0.95** |
| | reuse 8 | 3.33 | 0.70 | 0.78 | 0.78 | +1.29 |

The resolve costs ~0.17 ms plus ~0.08 ms per borrowed ray (16 rays: ~1.4 ms): five
scattered image loads per tap make it memory-bound. The rest is spread out: the shading
pass writes two more images (+0.1-0.2), the temporal pass computes the blur width and
writes the history length (+0.2), the composite filter is wider and reads the curvature
(+0.2). That is more than the 0.5 ms the work was meant to stay within; reuse 4 is the
default because it keeps most of the quality (pillar strafe RMSE 2.24 against 2.09 with 8
and 3.02 before) for 0.3-0.5 ms less. Ways to get it down later: trace and resolve at half
resolution (the resolve would then also do the upsampling), skip the resolve on pixels
whose blur width is under a pixel (already done) and on rough pixels above the DDGI blend,
store the curvature once instead of computing it in three passes. With reflections off
(Competitive, Performance) none of this runs.

### Cost of round 2 (M7f)

Same GPU, 1920x1080 Balanced, uncapped (mailbox), GPU ms averaged over 9-14 log lines, two
interleaved runs per build (close strafe path; pbr_demo spawn-like still view):

| Scene | build | shade | reflect | temporal | composite | sum |
|-------|-------|-------|---------|----------|-----------|-----|
| test level pillar, close strafe | M7e | 3.51 | 0.69 | 0.98 | 1.00 | 6.17 |
| | M7f | 3.16 | 0.67 | 0.97 | 1.09 | **5.87** |
| pbr_demo | M7e | 2.48 | 0.38 | 0.72 | 0.68 | 4.26 |
| | M7f | 2.19 | 0.35 | 0.68 | 0.66 | **3.87** |

The blue noise costs one buffer load per reflection ray; the history fix up to 12 extra
filter taps on pixels with a short history (composite +0.05-0.1 ms while strafing). The
shading pass got *faster* (-0.3 ms): with the bias, neighboring reflection rays go in more
similar directions and most likely walk the same parts of the BVH (ray coherence; not
profiled further). In all, round 2
costs less than M7e did. (The laptop GPU's clocks move by ~0.1-0.2 ms between runs.)

### Cost of the calm highlights (December 2026)

Same GPU, Balanced with DDGI, still camera, GPU ms, two interleaved runs per build (average):

| Scene, size | build | temporal | composite | whole frame |
|---|---|---|---|---|
| lights_demo, 1280x720 | before | 0.36 | 0.36 | 4.38 |
| | after | 0.50 | 0.45 | **4.62** |
| lights_demo, 1920x1080 | before | 0.83 | 0.70 | 9.73 |
| | after | 1.23 | 0.91 | **10.54** |
| pbr_demo, 1280x720 | before | 0.49 | 0.46 | 5.13 |
| | after | 0.67 | 0.56 | **5.48** |
| pbr_demo, 1920x1080 | before | 1.07 | 0.99 | 11.29 |
| | after | 1.57 | 1.22 | **12.07** |

So 0.2-0.4 ms at 720p and about 0.8 ms at 1080p (whole frames differ by up to 0.4 ms between
runs of the same build; single passes by up to 0.1).

- The temporal pass pays for the history blur (8 taps of 3 images) and the 5x5 box. The box
  read 25 normals per pixel at first, to stay on its own surface. Now it reads the 4 corners,
  and the rest only if a corner faces another way: 0.15-0.2 ms less at 1080p, same picture.
- The composite did not change, yet it is slower. Where part 5 suspects a change (also by false
  alarm), the history counts as short, and the composite then takes 24 instead of 12 taps.
  Without part 5 its extra cost disappears in lights_demo and halves in pbr_demo.

### Cost without highlights inside reflections

Same GPU, Balanced with DDGI, still camera, GPU ms, interleaved runs (5 per build in
lights_demo, 3 in pbr_demo), median:

| Scene, size | highlights | shade | temporal | composite | whole frame |
|---|---|---|---|---|---|
| lights_demo, 1280x720 | on | 1.80 | 0.51 | 0.44 | 4.66 |
| | off (default) | 1.73 | **0.42** | 0.43 | **4.50** |
| lights_demo, 1920x1080 | on | 4.20* | 1.15 | 0.96 | 10.32* |
| | off (default) | 4.00* | **1.00** | 0.96 | **9.89*** |
| pbr_demo, 1280x720 | on | 1.08 | 0.51 | 0.47 | 3.81 |
| | off (default) | 1.07 | **0.43** | 0.49 | **3.77** |
| pbr_demo, 1920x1080 | on | 2.55 | 1.16 | 1.08 | 8.89 |
| | off (default) | 2.53 | **1.02** | 1.11 | **8.54** |

\* The fastest run: the GPU's clock jumped between two speeds here (shade 4.0-4.2 or 4.6-4.7 ms
for the same work), so the medians say nothing. The temporal pass is the reliable number: 0.08
ms less at 720p, 0.15 ms less at 1080p. The shading pass wins only where much metal is seen in
reflections (skipped lamps). Most of the 0.8 ms of "calm highlights" stays.

## Status

Reflections are **on by default for the Balanced preset** (`QualityPreset::reflections`)
and off for Competitive (nothing temporal, lowest latency to a readable image) and
Performance (frame rate first). Virtual motion keeps the mid-roughness spheres' history
valid while the camera moves, and the spatial filter removes most of the remaining grain;
mirror-smooth surfaces stay sharp.

Since M7e the pillars also stay clean while the camera moves (neighbor ray reuse,
history and filter sized by the reflection's blur width; "Noise while moving"), and since
M7f they no longer boil (spatiotemporal blue noise, sample bias, history fix; "Round 2").

Since December 2026 reflected *highlights* (a lamp's shine on another metal) are calmer
("Flickering highlights"), and off by default ("Highlights inside reflections").

What is still left: half-resolution tracing, filtering in a view-facing plane (ReBLUR),
moving reflectors/reflected objects (virtual motion assumes a static
scene; the clamp catches the error), curved mirrors (the virtual image is only exact for
flat ones), reflections in the A-SVGF gradients, and a second bounce.

## Further reading

- E. Heitz, "Sampling the GGX Distribution of Visible Normals", JCGT 2018.
- B. Karis, "Real Shading in Unreal Engine 4", SIGGRAPH 2013 (split sum).
- T. Stachowiak, "Stochastic Screen-Space Reflections", SIGGRAPH 2015 (ray reuse, VNDF).
- D. Zhdan, "ReBLUR: A Hierarchical Recurrent Denoiser", Ray Tracing Gems II, ch. 49
  (virtual motion, hit-distance-aware reprojection).
- T. Stachowiak, "Stochastic Screen-Space Reflections", SIGGRAPH 2015 Advances (Frostbite:
  BRDF sample bias, ray reuse with the ratio estimator).
- Y. Tokuyoshi, K. Eto, "Bounded VNDF Sampling for Smith-GGX Reflections", SIGGRAPH Asia
  2023 / GPUOpen 2024.
- A. Wolfe, N. Morrical, T. Akenine-Möller, R. Ramamoorthi, "Spatiotemporal Blue Noise
  Masks", EGSR 2022 (NVIDIA).
- I. Georgiev, M. Fajardo, "Blue-noise Dithered Sampling", SIGGRAPH 2016 Talks (the swap
  optimization our generator uses).
- D. Zhdan, "Fast Denoising with Self-Stabilizing Recurrent Blurs" (ReBLUR), GTC 2020.
- M. Mara, M. McGuire, B. Bitterli, W. Jarosz, "An Efficient Denoising Algorithm for Global
  Illumination", HPG 2017 (virtual motion / reflection reprojection).
- T. Akenine-Möller et al., "Texture Level of Detail Strategies for Real-Time Ray
  Tracing", Ray Tracing Gems, ch. 20 (ray cones).
