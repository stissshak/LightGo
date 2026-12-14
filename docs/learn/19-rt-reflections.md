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
`Reflections` (`LIGHTGO_DEBUG_VIEW=reflections`): the specular signal alone.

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

Random numbers: the same per-pixel interleaved gradient noise + golden-ratio-per-frame
sequence as the soft shadows (`shadow_base_sample`, at a "light index" no light uses), so
neighboring pixels and successive frames get well-spread samples (`14`, `12`).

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
  least 0.3 (a sharp highlight on a reflected object is just a firefly source).
- **Direct light:** the same `direct_light` as primary hits, with **one shadow ray per
  light** (`g_reflection_hit`). Unshadowed reflected light would make the inside of the
  corridor glow in the floor's reflection.
- **Ambient:** the hemisphere ambient for both lobes, *without* the sky term: a metal seen
  in a reflection would otherwise bring the sky back indoors.
- **No second bounce:** a mirror seen in a mirror shows that approximation.
- **Miss:** the sky (`sky_background`), exactly what the approximation shows for a
  mirror, so traced and approximated pixels agree where nothing is in the way.
- **Firefly clamp:** a sample's luminance is clamped to 16 (linear, before exposure). One
  lucky ray into an emitter or a sun-lit highlight would otherwise stay visible for many
  frames in the temporal average.

## 6. Denoising the reflection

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

## Status

Reflections are **on by default for the Balanced preset** (`QualityPreset::reflections`)
and off for Competitive (nothing temporal, lowest latency to a readable image) and
Performance (frame rate first). Virtual motion keeps the mid-roughness spheres' history
valid while the camera moves, and the spatial filter removes most of the remaining grain;
mirror-smooth surfaces stay sharp.

What is still left: moving reflectors/reflected objects (virtual motion assumes a static
scene; the clamp catches the error), curved mirrors (the virtual image is only exact for
flat ones), reflections in the A-SVGF gradients, and a second bounce.

## Further reading

- E. Heitz, "Sampling the GGX Distribution of Visible Normals", JCGT 2018.
- B. Karis, "Real Shading in Unreal Engine 4", SIGGRAPH 2013 (split sum).
- T. Stachowiak, "Stochastic Screen-Space Reflections", SIGGRAPH 2015 (ray reuse, VNDF).
- D. Zhdan, "ReBLUR: A Hierarchical Recurrent Denoiser", Ray Tracing Gems II, ch. 49
  (virtual motion, hit-distance-aware reprojection).
- T. Akenine-Möller et al., "Texture Level of Detail Strategies for Real-Time Ray
  Tracing", Ray Tracing Gems, ch. 20 (ray cones).
