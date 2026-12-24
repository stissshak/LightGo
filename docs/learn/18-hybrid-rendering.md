# 18: Hybrid rendering (raster primary visibility, ray traced shadows)

Until now every pixel started with a **primary ray**: one ray query from the camera
through the pixel into the TLAS, closest hit, then shading. Milestone 7b stage 2 adds the
other way to answer "what does this pixel see?": the GPU's **rasterizer**. Shading stays
exactly as it was, including its **ray-query shadows**; only the very first step changes.
That split, raster for what the camera sees directly and rays for everything that is not
a regular camera grid (shadows now, reflections and GI later), is what "hybrid renderer"
means in practice (Battlefield V, Metro Exodus, most RT games ship this way).

It is a setting: `RenderSettings.primary` = `Raster` (the default) or `RayTraced`. Editor:
View > Anti-aliasing > Primary visibility. Client: `LIGHTGO_PRIMARY=raster|rt`. Tools:
`set_resource "RenderSettings" {"primary": "Raster"}`.

Read `03-ray-tracing-basics.md` (rays from pixels), `13-pbr-materials.md` (ray cones),
`14-denoising.md` (the G-buffer interface) and `15-anti-aliasing-and-upscaling.md`
(jitter) first.

Code map:

| File | What it does |
|---|---|
| `shaders/scene_shading.glsl` | the whole scene shader, shared by both paths (`#ifdef RASTER_PRIMARY` picks the visibility source) |
| `shaders/rt_scene.comp` | `#version` + include: the ray traced primary path |
| `shaders/hybrid_shade.comp` | `#define RASTER_PRIMARY` + include: the raster path's shading pass |
| `shaders/raster_shade.comp` | the same without any ray, for GPUs without ray tracing (`32-without-ray-tracing.md`) |
| `shaders/gbuffer_raster.vert/.frag` (+ `_common.glsl`) | the raster visibility pass |
| `crates/lg_render/src/raster_pass.rs` | pipeline (dynamic rendering), draws, barriers; reversed-Z and position reconstruction math with tests |
| `crates/lg_render/src/denoise/pass.rs` | the visibility + depth images (binding 11 of the G-buffer set) |
| `crates/lg_render/src/renderer.rs` | `render_frame`: raster pass before the gradient and shading passes |

## 1. Why rasterize primary visibility?

Primary rays are the *easiest* rays there are: they all start at one point and go through
a regular grid. That is exactly the problem a rasterizer solves in fixed-function hardware:
it walks each triangle once, finds the pixels it covers, and throws away hidden fragments
with a depth test that early-outs before the fragment shader runs. Ray tracing the same
grid walks the BVH once per pixel instead: more memory traffic, divergent per-pixel
traversal, and no coherence between neighbors beyond what the cache happens to keep.

Rays win wherever the grid is not regular: shadow rays toward points on an area light,
reflection rays from bumpy surfaces, GI bounces. So hybrid renderers keep rays for those
and let the rasterizer do the one job it is perfect at.

**What it buys here (measured, section 7): not much yet.** The levels are a few hundred
boxes, so the RTX 4060 traverses the BVH for primary rays very fast; the frame's cost is
in shadow rays and the denoiser. The win grows with scene complexity (millions of
triangles, many instances) and resolution, and it unlocks raster-only tricks later
(hardware derivatives, mesh LOD, GPU-driven culling).

## 2. Visibility buffer instead of a fat G-buffer

The classic deferred renderer writes a **fat G-buffer** from the fragment shader: depth,
normal, albedo, roughness/metallic, emission, motion... 30 to 50 bytes per pixel, written
once by the raster pass and read once by lighting. At 1080p that is ~100 MB of traffic
per frame before any lighting happens.

We write a **visibility buffer** (Burns & Hunt 2013) instead: per pixel only *which*
triangle is visible, `(instance id + 1, triangle index)` in an `R32G32_UINT` image: 8
bytes. The shading pass then *reconstructs* everything from the scene data the ray tracer
reads anyway:

1. instance id -> the TLAS instance array (its 3x4 matrix and mesh index; its address is
   a push constant, `TracePushConstants::instances_address`);
2. mesh + triangle -> the three vertices (buffer addresses, as for ray hits);
3. the camera ray through the pixel center (same jittered `inv_proj` as the RT path),
   intersected with that triangle (Möller-Trumbore) -> `t` and the barycentrics;
4. from here on **the same code** as a ray hit: interpolated normal/UV/tangent, material
   and textures, lights with ray-query shadows, ambient, and the G-buffer outputs
   (`gbuffer.glsl`: depth, normal, object id, motion, albedo/roughness, split lighting).

Why this design here:

- **Equivalence by construction.** Same ray, same triangle, same shading code: the two
  modes differ only where the rasterizer and the ray tracer disagree on *which* triangle
  covers a pixel center (edges, sub-pixel triangles) and in float rounding. Section 6.
- **No duplicated material code.** A fat G-buffer needs the whole material evaluation in
  a fragment shader; we would maintain it twice and they would drift.
- **Less bandwidth.** 8 bytes written + read per pixel, plus a depth buffer that never
  leaves the chip (`store_op = DONT_CARE`).
- **The denoiser cannot tell.** The shading pass writes the very same `gbuffer.glsl`
  images; motion vectors still use the per-instance previous transforms
  (`InstanceData.motion`), unjittered (section 4).

The cost: the shading pass re-fetches three vertices per pixel (as the RT path always
did). Texture LOD stays the **ray cone** (`13-pbr-materials.md`), not hardware
derivatives: a compute shader has no 2x2 quads. Section 5.

## 3. Depth: reversed-Z, no prepass

**Reversed-Z.** A perspective projection stores depth ~ 1/distance, so half of the [0, 1]
range is spent on the first meter or two in front of the near plane. Floats are densest
near 0. A standard depth buffer puts *far* at 1.0, where floats are sparse: distant walls
z-fight. Reversed-Z maps near to 1 and far to 0, so the dense floats meet the flat part of
the 1/z curve and the two non-linearities roughly cancel: 32-bit float depth gets nearly
uniform relative precision. The change is tiny: `raster_pass::reverse_z` replaces clip z
with w - z (x, y, w untouched, so pixels land exactly where the RT path's rays go), the
depth test is `GREATER`, and depth is cleared to 0. Tested in `raster_pass.rs`.

**No depth prepass.** A prepass draws everything twice: depth only, then again with
`EQUAL` so expensive fragment shaders run once per pixel. Our fragment shader writes 8
bytes and does nothing else (except an alpha test for MASK materials), so overdraw is
cheap and a second geometry pass would cost more than it saves. The expensive part, the
shading, already runs exactly once per pixel in compute: the visibility buffer *is* the
deferred step a prepass tries to emulate.

**Vertex pulling.** No vertex buffers, no index buffer: the pipeline draws `index_count`
vertices and the vertex shader reads its index, position and UV through the mesh's buffer
addresses (the ones the ray tracer uses). One draw per instance, its matrix and addresses
in push constants. The triangle index is `gl_VertexIndex / 3`, passed as a `flat` varying
(reading `gl_PrimitiveID` in a fragment shader would need the `geometryShader` feature).

**No culling.** The ray tracer sees both faces of every triangle (instance flag), so the
rasterizer must too, or the modes would differ.

## 4. Jitter and motion: the same rules as before

The raster pass uses the *jittered* projection (`post::math::jittered_projection`), the
same matrix whose inverse builds the RT path's rays, so the raster samples each pixel at
`pixel + 0.5 + jitter` too. The shading pass rebuilds the camera ray through that same
point. Motion vectors are computed by the shared code: the hit moved back by its
instance's motion matrix, projected with last frame's *unjittered* view-projection, minus
`pixel + 0.5 + jitter`: the scene's motion only (`15-anti-aliasing-and-upscaling.md`).

## 5. Texture LOD: hardware derivatives vs ray cones

A fragment shader runs in 2x2 quads, so `texture()` gets `dUV/dx`, `dUV/dy` for free and
picks the mip level from them: exact, anisotropy-aware. The raster pass uses that for its
one texture read: the alpha test of MASK materials (base color alpha vs cutoff, with the
TAA LOD bias). `discard` compiles to *demote to helper invocation* (Vulkan 1.3 feature
`shaderDemoteToHelperInvocation`): the pixel stops writing but keeps computing for its
quad, so derivatives in the rest of the quad stay valid.

The shading pass is compute, so it keeps the ray cone LOD. Both paths therefore sample the
same mips, which is why the images match so closely. A fat G-buffer path would instead
resolve materials in the fragment shader with hardware derivatives: sharper at grazing
angles (anisotropic filtering), slightly different mips than ray cones. If we ever want
that here, the visibility buffer approach can compute analytic derivatives from the
triangle and the neighbor pixels' rays (as in "Visibility buffer rendering" engines).

## 6. Shading from the visibility buffer

`hybrid_shade.comp` is `scene_shading.glsl` with `RASTER_PRIMARY` defined. `main()` reads
`gb_visibility` at the pixel: 0 means nothing was drawn (the sky branch, unchanged);
otherwise `raster_primary()` fetches the instance, transforms the triangle to world space
and intersects the pixel's camera ray with it. **World position from depth** is the
textbook alternative: unproject `(ndc.x, ndc.y, depth)` with the inverse view-projection,
or scale the camera ray by the linear view depth (`raster_pass::world_from_device_depth`
and `world_from_view_depth`, both tested). Intersecting the actual triangle is more
precise than either (no depth quantization, no reprojection error at grazing angles), and
we need the barycentrics anyway.

The **A-SVGF gradient pass** (`14-denoising.md` 9b) runs the same shader in gradient mode
in both paths. What changes in raster mode: it runs *after* the raster pass (it needs this
frame's visibility buffer) and still before the shading (it compares with last frame's
`lit_diffuse`). It re-shades with last frame's jitter offset by building the ray through
`pixel + 0.5 + last jitter` and intersecting *this frame's* visible triangle at the pixel,
instead of tracing that ray. For a still camera that is the same surface point except at
silhouettes, where the ray may miss the triangle by a sub-pixel distance and extrapolate
the barycentrics slightly: the gradient there is computed on a point just off the edge.
Those strata are rare and the gradient filter smooths them; the debug view `gradient`
shows the same picture in both modes.

## 7. Measurements (RTX 4060 Laptop, 1920x1080, TAA, render scale 1)

Equivalence, RT vs raster, same view, final image after denoise + TAA (screenshots under
`target/screenshots/hybrid/`, HUD line excluded):

| Scene | RMSE (0..255) | mean abs | pixels off by > 8 |
|---|---|---|---|
| default level | 0.72 | 0.19 | 0.04% |
| lights_demo | 0.35 | 0.07 | 0.00% |
| pbr_demo (with the sample models) | 1.22 | 0.26 | 0.28% (> 32: 0.015%) |

The amplified diff images (`*_diff_x8.png`, `pbr2_diff_x8.png`) show the residue along
tile grout and brick edges and silhouettes: texture-detail edges where a different float
rounding of the hit point moves a sample across a texel, plus the noise of the denoiser's
history (the runs are separate processes; temporal accumulation never converges to
identical bits). The largest differences are the alpha-tested cards of
AlphaBlendModeTest: there the raster pass decides coverage with hardware-derivative LOD
and the ray tracer with the ray cone LOD, so the cutout edges differ by a texel or so
(expected, section 5). Debug views on arena_demo with 4 moving bots: motion vectors
RMSE 0.04, depth 0.73, normals 1.78 (silhouette pixels); the A-SVGF `gradient` view of a
static scene is the same in both modes (mean 6.1 vs 6.2, same count of hot pixels); with
moving bots both light up at the moving shadows, raster slightly more at their edges
(section 6).

GPU time per pass (ms, timestamp queries, release build, mailbox present, averaged over
2 runs x 3 s after warm-up, modes interleaved; "trace" in RT mode is primary ray +
shading, "raster" + "shade" in raster mode):

| Scene | RT: trace | Raster: raster + shade | gradient + denoise + TAA (RT / raster) |
|---|---|---|---|
| default level | 1.02 | 0.07 + 0.84 = 0.91 | 2.79 / 2.69 |
| lights_demo | 1.97 | 0.07 + 1.91 = 1.98 | 2.79 / 2.85 |
| pbr_demo, sample models missing (= default level + lights) | 1.01 | 0.07 + 0.90 = 0.97 | 2.80 / 2.78 |
| pbr_demo with the sample models (helmets, spheres, alpha cards) | 2.23 (2.0-2.6) | 0.33 + 1.36 = 1.69 | ~2.8 / ~2.8 |

Honest reading: on the box levels the raster path is 4-11% cheaper (default level) or the
same (lights_demo, where many lights with soft shadows make the shading, i.e. shadow rays,
dominate). The raster pass costs 0.07 ms there; the primary ray it replaces was cheap too
(~0.1-0.15 ms). With real meshes (pbr_demo with the downloaded sample models: tens of
thousands of triangles, alpha-tested geometry that makes primary rays run the any-hit
style candidate loop) primary visibility gets expensive for rays and the raster path is
~25% cheaper (1.69 vs 2.23 ms, 6 samples each from interleaved runs). The laptop GPU's clocks vary by up to ±20%
between runs at this load (an earlier single run measured 0.70 vs 0.81 ms on the default
level, the other way round), so treat differences under ~5% as noise. The real wins need
heavier scenes (many triangles and instances, where BVH traversal per pixel gets
expensive) and are what makes raster-only techniques possible later. Because the images
match and raster is never slower here, `Raster` is the default; `RayTraced` stays one
click away for comparisons and debugging (switching costs nothing at run time: both
pipelines exist, no rebuild).

## Further reading

- C. Burns, W. Hunt, "The Visibility Buffer: A Cache-Friendly Approach to Deferred
  Shading", JCGT 2013.
- N. Reed, "Depth Precision Visualized", 2015 (reversed-Z).
- T. Möller, B. Trumbore, "Fast, Minimum Storage Ray/Triangle Intersection", 1997.
- W. Engel, "The filtered and culled visibility buffer", GDC 2016.
