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

What is done (the "simpler, documented" path): the reflection rides in the existing
**specular history** (`14`, "Why specular is only filtered over time"): temporal
accumulation reprojected with the *surface's* motion vector, a **roughness-scaled
history weight** (glossy: alpha 0.5, i.e. ~2 frames; rough: the normal temporal alpha)
and a **neighborhood clamp** (3x3 mean ± kσ, k from 1 for glossy to 3 for rough). This
works because:

- near-mirror reflections are almost noise-free (one ray is nearly exact), so they need
  little history, and the short history + tight clamp keep them from smearing when the
  camera moves;
- mid-roughness reflections get a longer history and a looser clamp, which averages most
  of the speckle away for a still or slowly moving camera.

What is wrong with it, and what the proper fix is: a reflection does not move with the
surface. Looking at a reflection in the floor, the reflected object appears to lie
*behind* the floor, at the hit distance along the reflected ray: its **virtual image**.
When the camera moves, the reflected image moves like an object at that virtual position,
not like the floor. Proper reflection denoisers (SVGF-style, ReBLUR, "virtual motion")
store the hit distance, reproject a smooth reflection with the virtual point
`hit + reflect_dir · hit_distance` through last frame's camera, and blend between surface
motion (rough: the lobe is so wide the reflection sticks to the surface) and virtual
motion (smooth) by roughness. The surface-motion reprojection we use is right for a
static camera, and the clamp rejects most wrong history in motion, at the price of some
reflection noise reappearing while moving.

Also left out: a small roughness-aware **spatial** filter (a few-tap blur whose radius
grows with roughness and the hit distance, with the usual depth/normal edge stops). The
à-trous filter is not used on specular: its luminance edge-stop is tuned for diffuse
lighting and would smear sharp reflections.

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

At the Balanced preset's render scale 0.83 (1594x896): default +0.17 ms (0.49 -> 0.66),
pbr_demo +0.69 ms (0.85 -> 1.54). Within the 1.5 ms budget; pbr_demo is the worst case
(dozens of smooth spheres and the glossy floor all in view).

The cost scales with the number of pixels below the cutoff (a scene of rough concrete
costs almost nothing) and with the render scale. Lowering the cutoff (0.4) skips the
noisy mid-roughness range where tracing helps least.

## Status

Reflections are a working, off-by-default feature: correct on smooth metals and glossy
floors, within budget, but without virtual-motion reprojection or a spatial filter, so
mid-roughness surfaces stay somewhat grainy, especially in motion. Making them default for
the Balanced/Quality presets waits for that denoising work.

## Further reading

- E. Heitz, "Sampling the GGX Distribution of Visible Normals", JCGT 2018.
- B. Karis, "Real Shading in Unreal Engine 4", SIGGRAPH 2013 (split sum).
- T. Stachowiak, "Stochastic Screen-Space Reflections", SIGGRAPH 2015 (ray reuse, VNDF).
- D. Zhdan, "ReBLUR: A Hierarchical Recurrent Denoiser", Ray Tracing Gems II, ch. 49
  (virtual motion, hit-distance-aware reprojection).
- T. Akenine-Möller et al., "Texture Level of Detail Strategies for Real-Time Ray
  Tracing", Ray Tracing Gems, ch. 20 (ray cones).
