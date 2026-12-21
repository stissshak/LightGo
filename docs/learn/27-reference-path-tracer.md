# 27. A reference path tracer

The real-time renderer is a pile of approximations, each tuned to look right: DDGI probes
for bounce light (docs/learn/20), a hemisphere ambient outside them, a split-sum guess for
reflections the rays skip (docs/learn/13, 19), a denoiser that blurs 1-2 samples per
pixel into a clean image (docs/learn/14). "Looks right" needs something to compare with.
This milestone adds that something: a **reference path tracer**, an unbiased (up to a
bounce limit) Monte Carlo solution of the same scene, at the same camera, with the same
materials, lights, sky, exposure and tone mapping. Flip between the two and every
difference is the real-time path's error: light leaking through a wall, a missing contact
shadow, bounce light too bright or too dark.

It is a viewer feature, not a game feature: the image starts noisy and converges while the
camera stands still (about 120 samples per pixel per second at 720p on an RTX 4060 Laptop
with vsync; `LIGHTGO_PRESENT_MODE=mailbox` removes that cap).

The theory is the course's lectures 12 ("Интеграл освещённости. Трассировка путей") and
13 ("Продвинутые методы трассировки путей"); the formulas below use their notation. A
glossary of their Russian terms is at the end.

## 1. Using it

| where | how |
|---|---|
| client | **F7** real-time <-> reference (same camera); **F8** "diffuse indirect only" on/off in either mode. The top-right corner says `REFERENCE n spp`. |
| editor | *View > Reference path tracer*; *View > Reference settings* (max bounces, sample cap, diffuse indirect only). The label is in the viewport's top-right corner. |
| env (client) | `LIGHTGO_RENDER_MODE=reference`, `LIGHTGO_REFERENCE_DEPTH=8` (bounces, 1..64), `LIGHTGO_REFERENCE_SPP=1024` (stop there; 0 = never); with `LIGHTGO_DEBUG_VIEW=gi` it starts in the GI-only view. The editor reads `LIGHTGO_RENDER_MODE`. |
| tools (MCP) | `set_resource "RenderSettings"` with `render_mode` (`RealTime`, `Reference`), `reference_max_depth`, `reference_max_samples`. |
| code | `Renderer::set_reference_settings(&ReferenceSettings)`, `Renderer::reference_samples()` |

None of it is saved in the client's settings file: it is a comparison tool.

**Diffuse indirect only** (F8) compares global illumination alone. In real-time mode it
is the existing *GI irradiance* debug view: what the DDGI probes give each pixel, as a
white surface would show it. In reference mode the first surface the camera sees becomes
white Lambertian (`f = 1/π`) and takes neither its own emission nor direct light from the
lights; everything after the first bounce is the full path. That is exactly the quantity
the probes approximate: light arriving after at least one bounce, plus the sky dome, plus
emissive surfaces (probe rays see all three, but never the lights directly).

What restarts the average: any camera move (beyond 1e-5 in a matrix element, so a still
camera recomputed every frame does not count), a resize, max bounces, the diffuse-only
switch, and any change of the scene: instance transforms, material overrides, lights, sky
colors, a new level or mesh. What does *not*: exposure (applied after accumulation;
with Auto exposure the EV is frozen at the real-time value while the reference shows,
docs/learn/30),
the sample cap, flipping to the real-time image and back at the same spot (the
accumulation image is untouched meanwhile, so the samples are still there).

## 2. The pipeline

```text
reference_pt.comp    one path per pixel: QMC numbers -> primary ray -> bounces (NEE + MIS
                     + Russian roulette) -> radiance L; mean += (L - mean) / (n + 1) in
                     an RGBA32F accumulation image; the mean into lit_base
denoise_composite    denoiser off: tonemap_aces(lit_base * exposure), as real-time
post                 AA off, native scale, no sharpening; blit
```

The pass binds the trace pass's descriptor sets 0-2 (TLAS, mesh table with materials by
address, per-instance overrides, lights; the bindless textures; the G-buffer images) and
includes `scene_shading.glsl` for the shared code: vertex fetch, alpha tests, texture
LOD, the BRDF (`brdf_split`), `sample_ggx_vndf`, the sky. Only the push constant block
differs (`#define REFERENCE_PUSH`). Set 3 is its own accumulation image, RGBA32F: a
16-bit float (10 bits of mantissa) would round away the 1000th sample's 1/1000 share.

Files: `shaders/reference_pt.comp`, `crates/lg_render/src/reference/` (`mod.rs`:
settings, `Accumulator` and the scene digest; `math.rs`: CPU copies of the sampling math
with tests; `pass.rs`: pipeline, image, push constants).

## 3. The estimator

The rendering equation (Kajiya 1986, lecture 12):

    L_o(p, ω_o) = L_e(p, ω_o) + ∫_Ω f(p, ω_i, ω_o) L_i(p, ω_i) cos θ_i dω_i

Monte Carlo with one direction per vertex turns it into a *path*: the estimate of `L_o`
is `L_e + f L_i cos θ / p(ω_i)`, where `L_i` is again estimated at the next surface. The
product of the factors along the path is the **path weight** ("вес пути")
`β = Π f_k cos θ_k / p_k`. A sample's radiance is the sum of what every vertex emits or
receives directly, each times the `β` that leads to it.

One path, as `trace_path` writes it (`max_depth` = bounces; vertex `k` is reached after
`k` bounces):

```text
vertex k:  L += β · L_e(vertex)                            emission
           stop if k == max_depth
           L += β · NEE(vertex)                            direct light, MIS-weighted
           sample ω_i ~ p_bsdf;  β *= f cos θ / p_bsdf
           trace the ray: L += β · (lights it hits, MIS-weighted)
                          miss: L += β · sky_background,  stop
           k + 1 >= 3: continue with q = min(max β, 0.95), β /= q   (Russian roulette)
```

So `max_depth = 1` is direct light only, `2` adds one bounce of indirect light, and so on.

### 3.1 Materials: exactly the real-time model

Every vertex uses the real-time primary hit's full material: base color (factor x texture
x tint, or the entity's override), metallic-roughness texture, normal map, emission,
roughness clamped to `MIN_ROUGHNESS`. The BRDF is `brdf_split`: Lambert for the part
Fresnel did not reflect, `(1 - F(n·l))(1 - F(n·v)) ρ/π`, plus Cook-Torrance GGX with
height-correlated Smith visibility and Schlick Fresnel (lecture 11: `f = D F G / (4
cos θ_i cos θ_o)`). The real-time *secondary* rays use a simplified material (no normal
map, roughness at least 0.3); the reference does not.

Deliberately left out: the occlusion texture (a baked approximation of exactly the
shadowing the path tracer computes) and the hemisphere ambient (the sky dome is sampled
for real instead).

### 3.2 BSDF sampling (выборка по BRDF)

Two lobes, so a mixture: with probability `P_spec` (the Fresnel reflectance at the viewing
angle against the remaining diffuse albedo, kept in [0.1, 0.9]; 1 for metals) a GGX
*visible normal* is sampled (Heitz 2018, VNDF) and the view reflected on it, otherwise a
cosine-weighted direction (Malley's method: a uniform point in the disk, lifted). The
density used is the whole mixture:

    p_bsdf(ω_i) = P_spec · G1(ω_o) D(h) / (4 cos θ_o) + (1 - P_spec) · cos θ_i / π

The first term is the VNDF density `G1 (ω_o·h) D(h) / cos θ_o` times the reflection
Jacobian `1 / (4 ω_o·h)` (lecture 11, "dh = dω_o / (4|ω_o·h|)"). Weighting by the full
mixture density is itself a one-sample MIS over the lobes, unbiased whichever lobe
produced the direction. A direction below the surface ends the path (`f cos θ = 0`
there: still unbiased); one below the *geometric* surface (a normal map tilted the lobe
past it) ends it too, the usual choice.

The test `bsdf_sampling_density_matches_the_samples` checks the density against the
samples: the directional albedo `∫ f cos dω` estimated by importance sampling must equal
the one from plain uniform hemisphere sampling (and stay ≤ 1: the white furnace test of
lecture 11).

### 3.3 Next event estimation (явная выборка источников)

At every vertex, one shadow ray per light toward a sampled point ("NEE", lecture 12). The
engine's lights become proper emitters:

- **Sphere lights** (point/spot with a radius, the vertex outside the sphere): directions
  uniform in the cone the sphere covers, `cos θmax = sqrt(1 - R²/d²)`, density
  `p = 1 / (2π (1 - cos θmax))` (lecture 12, "Сферу лучше выбирать по телесному углу").
  Radiance `L = I / (π R²)` with `I` = the light's color x intensity x range window x spot
  cone at the shading point. Why that `L`: a sphere of radiance `L` gives a facing surface
  `π L sin² θmax = π L R²/d²`, so with this `L` the irradiance is exactly `I / d²`, the
  engine's inverse-square law, at every distance, and `I / R²` touching the sphere: the
  real-time clamp `1 / max(d², R²)` falls out by itself
  (`sphere_lights_follow_the_inverse_square_law`).
- **The sun** (a directional light whose `radiance.w` is the tangent of its angular
  radius): the same cone sampling around its direction, `L = E / (π sin² θmax)` so a
  facing surface receives exactly the light's irradiance `E`
  (`the_sun_disk_delivers_the_lights_irradiance`). `1 - cos θmax` is computed as
  `sin² / (1 + cos)`: for half a degree, `1 - 0.99996` in f32 would keep one digit.
- **Point lights** (radius 0, or the vertex inside the sphere) and a zero-size sun are
  delta lights: one direction, `I / max(d², max(R, 1 cm)²)` as in real time.

Range and spot cone are evaluated at the shading point, as the real-time `direct_light`
does. The real-time path's "representative point" trick (widening the GGX lobe by the
light's angular size) is what this integral replaces.

All lights are visited at every vertex (no light selection): lights out of range cost
nothing (the range window makes them exactly 0, so skipping them is exact).

### 3.4 Multiple importance sampling (многократная выборка по значимости)

Sphere lights and the sun disk can be reached two ways: by NEE, and by a BSDF ray that
happens to hit them. A smooth metal reflecting a small bulb is terrible for NEE (almost
every point on the bulb is outside the narrow lobe) and fine for BSDF sampling; a rough
wall lit by the same bulb is the opposite. MIS (Veach and Guibas 1995, lecture 13) counts
both, weighted with the **power heuristic** (β = 2):

    w_light = p_light² / (p_light² + p_bsdf²),   w_bsdf = p_bsdf² / (p_bsdf² + p_light²)

NEE adds `f L cos θ / p_light · w_light`; after sampling the BSDF, `emitters_along`
intersects the ray with every sphere light (closer than the next surface) and with the
sun disk (when the ray left the scene) and adds `β L · w_bsdf`. Lights are not geometry in
the TLAS, so the camera does not see them directly (as in real time); a mirror shows them
as spheres, which is right.

Where MIS does not apply: delta lights (no BSDF ray can hit a point: weight 1); lights
with shadows off (unoccluded by definition, so a BSDF ray could not consistently "hit"
them through a wall: NEE alone); the sky gradient and emissive triangles, which are only
reached by BSDF rays (there is no light list of emissive triangles yet). Each of those
choices keeps the sum unbiased: every light path is counted by exactly one strategy, or
by two with weights that sum to 1 (`mis_weights_sum_to_one`).

### 3.5 Russian roulette (русская рулетка)

From the third bounce on, a path continues with probability `q = min(max(β_r, β_g, β_b),
0.95)` and its weight is divided by `q` when it does (lecture 12): `E = q · X/q + (1 - q)
· 0 = X`, unbiased, while dim paths stop early (`russian_roulette_keeps_the_expected_value`).
The `max_depth` limit (default 8, at most 64) cuts the rest; with roulette the paths it
cuts are rare and dim, and it is the only bias left.

### 3.6 Quasi-Monte Carlo numbers (квази-Монте-Карло, стратификация)

Random numbers come from the 2D Sobol sequence (van der Corput + Sobol's second
dimension, a (0,2)-sequence: every aligned block of `2^m` points has one point in each
cell of every `2^a x 2^b` grid with `a + b = m`), **Owen scrambled** with Burley's
hash-based scramble (JCGT 2020). Lecture 13: "стратифицируют каждую пару измерений
отдельно и случайно переставляют точки разных пар". That is literally what `qmc2(index,
dim)` does: each pair of dimensions (the sub-pixel position; at each bounce the BSDF
direction, the lobe choice and roulette number, a point on each light) gets the same
Sobol points, scrambled with its own seed (pixels and pairs do not repeat each other) and
visited in its own shuffled order. Shuffling the index keeps aligned blocks together, so
the first 1, 2, 4, 8... samples of every pair are stratified, at any sample count
(`owen_scrambled_sobol_is_stratified_for_every_power_of_two`).

The sub-pixel position is random per sample (a box filter over the pixel), so the
converged image is anti-aliased without TAA.

### 3.7 Small things

- A NaN or infinite sample is dropped (set to 0) rather than poisoning the average
  forever. No firefly clamp: a reference must not darken.
- Texture mip levels follow the real-time ray cones (the pixel's cone at the first hit,
  widened by roughness at each bounce): textures look the same in both modes.
- Primary misses show `sky(dir)` exactly as real time (gradient + the drawn sun disk);
  secondary misses see the gradient `sky_background · ambient intensity` (what the
  reflection and GI probe rays see), and the sun as the light it is.

## 4. Cost

At 1280x720 on an RTX 4060 Laptop the pass takes about 2 ms per sample on the test level
(debug build; GPU time is the same in release). With vsync the client gives ~120 samples
per second; `LIGHTGO_PRESENT_MODE=mailbox` renders uncapped. The accumulation image is
16 bytes per pixel, created on the first reference frame. The DDGI probes keep updating
underneath, so switching back shows current probes at once.

## 5. Tests

`cargo test -p lg_render reference`: stratification of the scrambled Sobol points,
decorrelation of pixels and dimension pairs, MIS weights, Russian roulette expectation,
sphere/sun light irradiance, Lambert path weights, the BSDF density vs. its samples, lobe
probabilities, accumulation reset rules (`Accumulator`), the scene digest ignoring
exposure and the frame counter, the push constant layout. `cargo test -p lg_engine
render_settings`: the reflected settings and their ranges.

## 6. Related work

Embark's kajiya (Rust + Vulkan, MIT/Apache-2.0) has a reference path-tracing mode that
accumulates while the camera stands still, next to its real-time GI; the idea is the
same, no code was taken from it. Further reading: Pharr, Jakob, Humphreys, *Physically
Based Rendering* (4th ed.), chapters 2, 13 (path tracing) and 8 (sampling); Veach's
thesis (MIS); Burley 2020, "Practical Hash-based Owen Scrambling"; Heitz 2018, "Sampling
the GGX Distribution of Visible Normals".

## Glossary (the lectures' Russian terms)

| Russian | English | here |
|---|---|---|
| уравнение рендеринга | rendering equation | section 3 |
| яркость (L) | radiance | `L`, `radiance` |
| освещённость (E) | irradiance | sun `E`, `I / d²` |
| сила света (I) | (radiant) intensity | point/spot light `I` |
| телесный угол | solid angle | the light cones' `2π (1 - cos θmax)` |
| метод Монте-Карло | Monte Carlo method | the whole pass |
| несмещённая оценка / смещение | unbiased estimator / bias | everything except `max_depth` |
| дисперсия | variance | noise |
| выборка по значимости | importance sampling | BSDF and light sampling |
| плотность (p) | probability density (pdf) | `p_bsdf`, `p_light` |
| метод обратной функции | inverse transform sampling | cone, cosine sampling |
| трассировка путей | path tracing | `trace_path` |
| вес пути (β) | path throughput | `beta` |
| явная выборка источников (NEE) | next event estimation | `next_event` |
| теневой луч | shadow ray | `unoccluded` |
| многократная выборка по значимости (MIS) | multiple importance sampling | `power_heuristic` |
| эвристика баланса / эвристика степени | balance / power heuristic | 3.4 |
| русская рулетка | Russian roulette | 3.5 |
| стратификация | stratification (jittered sampling) | 3.6 |
| квази-Монте-Карло, последовательность с низким расхождением | quasi-Monte Carlo, low-discrepancy sequence | Sobol, 3.6 |
| перемешивание Оуэна | Owen scrambling | `nested_uniform_scramble` |
| синий шум | blue noise | (real-time path: `stbn_sample`) |
| микрограни | microfacets | GGX lobe |
| распределение нормалей (D) | normal distribution function | `ggx_d` |
| функция маскирования Смита (G1) | Smith masking function | `ggx_g1` |
| коэффициент Френеля | Fresnel reflectance | `fresnel_schlick` |
| альбедо | albedo | `∫ f cos dω` |
| тест «белой печи» | white furnace test | 3.2 |
| ламбертова поверхность | Lambertian surface | the white surface of 3.1 / section 1 |
| светлячки (fireflies) | fireflies | rare very bright samples; not clamped |
