# 13: PBR materials (textures, GGX, ray cones, bindless)

Until now a surface was one number: a base color, lit with Lambert's diffuse law. This
milestone gives LightGo the material model of glTF 2.0, *metal/rough PBR*: textures for
color, metalness, roughness, normals, occlusion and emission, a physically based BRDF
(Cook–Torrance with GGX), texture filtering for ray tracing (mip maps + ray cones), a
bindless texture array, alpha-tested geometry, and glTF files as extra *mesh libraries*
(sample models). It is the first step of the "visuals" phase; the next one (milestone 7)
is the hybrid renderer with denoising and global illumination, so the data paths below
were chosen with that in mind.

Read `05-scenes-and-shadows.md` (how a hit finds its triangle through buffer addresses)
and `12-lights.md` (lights, shadow rays) first.

Code map:

| File | What it does |
|---|---|
| `crates/lg_assets/src/material.rs` | `MaterialAsset`: factors, texture slots, alpha mode, `lightgo_world_uv` extra |
| `crates/lg_assets/src/image.rs` | `ImageAsset`: images kept *encoded*; `decode()` only with feature `decode` |
| `crates/lg_assets/src/tangents.rs` | MikkTSpace tangents (the `mikktspace` crate) when a file has none |
| `crates/lg_render/src/textures.rs` | the bindless texture array, mip generation by blits, default textures |
| `crates/lg_render/src/scene.rs` | vertex streams, `GpuMaterial`, material tables by address, parallel decoding |
| `crates/lg_render/src/pbr.rs` | CPU copies of the BRDF and ray cone math, with tests |
| `shaders/rt_scene.comp` | everything per pixel: alpha test, LOD, normal mapping, BRDF, ambient |
| `apps/levelgen/src/textures.rs` | procedural tile/brick/plank texture sets for the test level |
| `crates/lg_game/src/level.rs` | `mesh_libraries`: extra glTF files, prefixed mesh names |
| `crates/lg_editor/src/lib.rs` | Assets > "Import glTF…" at run time (`import_library`) |
| `scripts/fetch_sample_assets.{sh,ps1}` | downloads Khronos sample models (see `assets/external/LICENSES.md`) |
| `scenes/pbr_demo.json` | test level + DamagedHelmet, MetalRoughSpheres, AlphaBlendModeTest, FlightHelmet |

## 1. The metal/rough model in one page

Light hitting a surface does one of two things:

- it **reflects off the surface** right at the interface (a mirror-like bounce, blurred
  by microscopic roughness): the *specular* part. Its color is the light's color for
  plastics, wood, stone (dielectrics), and *tinted* for metals (gold reflects yellow);
- it **enters** the material, scatters around below the surface and comes back out in a
  random direction: the *diffuse* part, colored by the material. Metals have none: in a
  metal the entering light is absorbed by free electrons.

So two numbers already describe most real materials: **metallic** (0 = dielectric, 1 =
metal; real materials are one or the other, in-betweens are for blending, e.g. rust on
steel) and **roughness** (0 = mirror, 1 = matte). The **base color** means "diffuse
color" for a dielectric and "reflection tint" (F0, see below) for a metal. That is glTF's
`pbrMetallicRoughness`; every texture multiplies its factor:

| glTF slot | channels we read | sRGB? |
|---|---|---|
| `baseColorTexture` × `baseColorFactor` | RGBA | yes |
| `metallicRoughnessTexture` × factors | metal = **B**, roughness = **G** | no |
| `normalTexture` (× `scale` on X/Y) | RGB = tangent-space normal | no |
| `occlusionTexture` (`strength`) | **R** | no |
| `emissiveTexture` × `emissiveFactor` (× `KHR_materials_emissive_strength`) | RGB | yes |

Occlusion, roughness and metalness are often packed in one image ("ORM": R, G, B) so one
texture serves two slots; our generated level textures do exactly that.

## 2. The BRDF: Cook–Torrance with GGX, Smith and Schlick

A BRDF `f(v, l)` says how much of the light arriving from direction `l` leaves toward the
viewer `v`. The reflected light is `radiance × f × (n·l)` summed over the lights. Ours
(`brdf()` in the shader, `pbr::brdf` on the CPU):

```text
f = diffuse + specular
specular = D(h) · V(v, l) · F(v·h)                  h = normalize(v + l), the "half vector"
diffuse  = (1 − F(n·l)) (1 − F(n·v)) (1 − metallic) · base_color / π
```

**Microfacets.** A rough surface is modeled as countless tiny perfect mirrors with
random orientations. A mirror only sends light from `l` to `v` if its normal is exactly
the half vector `h`. So the specular term is "how many microfacets face along `h`" (D),
"how many of those are neither hidden from the light nor from the eye by their
neighbors" (V, folded with the Cook–Torrance denominator `4 (n·l)(n·v)`), and "how much
does each one reflect at this angle" (F).

- **D: GGX / Trowbridge–Reitz.** `D = α² / (π ((n·h)² (α² − 1) + 1)²)` with
  `α = roughness²` (squaring makes the roughness slider feel linear, Burley 2012). Small
  α: a tall narrow peak (sharp, bright highlight); large α: wide and flat. GGX has a
  long "tail": highlights fade out softly with a glow around them, which is what real
  materials look like (older Blinn-Phong highlights end too abruptly). D is a density:
  `∫ D (n·h) dω = 1` for any roughness, so a rougher highlight is *wider and dimmer*, never
  brighter in total (test `ggx_distribution_is_normalized`).
- **V: Smith, height-correlated** (Heitz 2014). Microfacets shadow (from the light) and
  mask (from the eye) each other, more so at grazing angles and on rough surfaces. The
  "height-correlated" form accounts for the fact that a facet high up is likely both
  visible and lit; the simpler "separable" form multiplies two independent terms and
  darkens too much.
- **F: Fresnel, Schlick's approximation.** `F = F0 + (1 − F0)(1 − cos θ)⁵`. Any surface
  becomes a mirror at grazing angles (look along a table top, a lake at sunset). `F0`,
  the head-on reflectance, is about 4% for dielectrics (index of refraction 1.5) and the
  base color for metals: `F0 = mix(0.04, base_color, metallic)`. Test
  `fresnel_is_f0_head_on_and_one_at_grazing`.

**Energy.** A white surface in a uniformly white environment (the *white furnace*) must
not glow brighter than its surroundings: `∫ f (n·l) dω ≤ 1`. The unit test
`white_furnace_never_creates_energy` integrates our BRDF numerically and checks it for
several roughness values, viewing angles and metalness. It caught a real bug in the
first version: weighting the diffuse part by `(1 − F(v·h))` (a popular shortcut)
created up to 2.6% energy at 60°. The diffuse weight is now `(1 − F(n·l))(1 − F(n·v))`:
light must *enter* the material (losing the reflected part at the light's angle) and
*leave* it again (losing it at the viewer's angle). The other direction of error is
real too: single-scattering GGX loses energy on rough surfaces, because light bouncing
between several microfacets is not modeled (a white metal at roughness 1 keeps only
1 − ln 2 ≈ 31% head-on). Kulla–Conty "multiple scattering compensation" would fix it;
for now rough metals look somewhat dark (limitation below).

**Sphere lights.** Our lights have a size (radius). A point light seen in a mirror would
be a one-pixel dot; a real bulb is a disk. We widen the lobe by the light's angular size,
`α' = α + ½ · radius / distance`, in the spirit of Karis 2013 (UE4): smooth surfaces show
a highlight the size of the bulb, and D stays normalized, so the energy is unchanged.

**Roughness floor.** Perceptual roughness is clamped to 0.03: GGX at α → 0 is a delta
function that a single light sample turns into fireflies.

## 3. Normal maps and tangent space

A normal map stores, per texel, a direction *relative to the surface*: X along the
direction in which the texture's `u` grows, Y along growing `v`, Z out of the surface.
To use it the shader needs those directions at the hit: the **tangent** T (dP/du),
**bitangent** B (dP/dv) and the normal N. Then

```glsl
vec3 tn = texel.xyz * 2 - 1;  tn.xy *= normal_scale;
n = normalize(T * tn.x + B * tn.y + N * tn.z);
```

Where T and B come from:

1. **From the file.** glTF stores `TANGENT` as a vec4: `xyz` = T, `w` = ±1, and
   `B = cross(N, T) × w`. The sign handles *mirrored UVs*: an artist often maps the left
   half of a face onto the same texture as the right half, flipped, and there B points the
   other way.
2. **Generated with MikkTSpace** when a normal-mapped mesh has no tangents (the glTF spec
   asks for exactly that). Why not "any tangent"? Baking tools (Blender, Substance...)
   compute the normal map *against* MikkTSpace's tangent frame; a different frame makes
   the baked detail come out subtly wrong, with visible seams. MikkTSpace works per
   triangle corner, so `tangents.rs` unwelds the mesh, runs it, and re-welds identical
   vertices. Tests: tangent follows `u`, bitangent follows `v`, mirrored UVs flip `w`.
3. **Per triangle in the shader**, from how positions change with UVs (solve
   `e1 = du1·T + dv1·B`, `e2 = du2·T + dv2·B`): for meshes without tangents and for the
   level's world-space UVs (next section).

Back faces: we see both sides of every triangle; when we hit a back face the whole frame
(N, T, B) is flipped toward the viewer, like glTF's double-sided rule. Mirrored instance
transforms (negative scale) are not handled (none exist yet).

**Our convention for generated maps:** stored `y` = −dh/dv where `v` grows *down* the
image (glTF's UV origin is the top-left). Some tools call this "DirectX style"; glTF's
`B = cross(N, T) × w` makes it consistent with every glTF model.

## 4. World-space UVs for the box level

The test level is one unit cube per material, placed with a non-uniform scale per box
(the floor is that cube × 40 × 0.5 × 40). Mesh UVs would stretch one texture over 40 m.
So levelgen marks its textured materials with a LightGo extension in the material's
`extras`: `{"lightgo_world_uv": 0.25}` = "ignore the mesh UVs, project the *scaled*
object-space position onto the two axes of the face, 0.25 texture repeats per meter".
The shader (`world_uv`, `corner_uvs`) does that for the three corners, so everything
else (LOD, tangent frame) works unchanged. A crate scaled in the editor keeps its plank
size. Real models keep their own UVs.

## 5. sRGB vs linear textures

Lighting math must run on *linear* values (twice the number = twice the light). Images,
however, are stored *sRGB-encoded*: a non-linear curve that spends more of the 256 levels
on dark tones, where eyes are sensitive (linear 0.21 is stored as 128, "mid grey"). So:

- **color** textures (base color, emissive) get a `R8G8B8A8_SRGB` image: the sampler
  decodes each texel to linear *before* filtering (filtering encoded values would darken
  edges between bright and dark texels);
- **data** textures (normal, ORM) get `R8G8B8A8_UNORM`: the numbers are used as stored.
  Decoding a normal map as sRGB would bend every normal.

If one image is used both ways, we create two GPU textures (scene.rs keys uploads by
`(image, color space)`). Factors in glTF are already linear.

## 6. Mip maps, and why ray tracing needs an explicit LOD

A distant floor covers many texels per pixel. Sampling one texel per pixel picks a
random one each frame: moiré and shimmering (*aliasing*), and terrible cache behavior.
**Mip maps** are pre-filtered copies at half, quarter... resolution: level `L` averages
`2^L × 2^L` texels. Ours are made at upload by **blits**: level 0 is copied from a staging
buffer, each next level is a linear-filtered blit (a 2×2 box average) of the previous one.
`mip_count(w, h) = floor(log2(max(w, h))) + 1` (tested; a 2048² texture has 12 levels).
The sampler blends the two nearest levels (trilinear), so the level can change smoothly.

**Which level?** A rasterizer computes it for free: pixels are shaded in 2×2 quads, and
the hardware takes the UV difference between neighbors (`dFdx/dFdy`) as the footprint.
A compute shader tracing rays has no quads, and a reflected or shadow ray has no
neighbors at all, so `texture()` cannot choose: **we must call `textureLod` with a level we
compute**. Level 0 everywhere would alias exactly like no mip maps.

**Ray cones** (Akenine-Möller et al. 2019, *Ray Tracing Gems* ch. 20) model each primary
ray as a cone with the angular size of one pixel, `spread = atan(2 tan(fov/2) / height)`
(push constant `pixel_spread`). At the hit distance `t` the cone is `W = spread × t`
meters wide. Then

```text
LOD = ½ log2(uv_area / world_area)     how many UV units one m² of this triangle has
    + log2(W / |cos θ|)                 the footprint in meters (wider at grazing angles)
    + ½ log2(tex_width × tex_height)    UV units -> texels, per texture
```

(`cone_lod_base` + `sample_texture` in the shader; `pbr::ray_cone_lod` with tests:
twice the distance = one level coarser, twice the resolution = one level finer, the LOD
is 0 where a texel covers a pixel.) Why cones rather than a plain "distance-based LOD"?
Distance alone ignores the texture density of the mesh (a tiny UV island on a huge
triangle) and the viewing angle; the triangle term fixes the first, `cos θ` the second,
for the cost of a cross product. And cones extend to reflections later: a cone keeps
spreading (and the surface curvature widens it) after each bounce, which is what M7's
reflection rays will need.

The weakness: a cone is round, but a pixel's footprint on a floor seen at a grazing angle
is a long thin ellipse. One LOD for that ellipse is either too sharp along it or too
blurry across it; we clamp `|cos θ| ≥ 0.15` so distant floors do not turn to mush.
Anisotropic filtering needs gradients (`textureGrad` with ray differentials, or
"anisotropic ray cones", Ray Tracing Gems II ch. 7): a good next step.

Alpha-tested hits use the same LOD (a primary ray's width at that distance; shadow rays
the width at the shaded point).

## 7. Bindless textures (descriptor indexing)

A ray can hit any material, so the shader must reach *every* texture at once and pick
one by a number stored in the material. Vulkan's descriptor indexing (core 1.2) gives
exactly that: set 1 holds one sampler and an array `texture2D u_textures[]` with up to
4096 slots (`textures.rs`), sampled as
`textureLod(sampler2D(u_textures[nonuniformEXT(slot)], u_sampler), uv, lod)`.

| feature / flag | why |
|---|---|
| `runtimeDescriptorArray` + variable descriptor count | the shader array has no fixed size |
| `shaderSampledImageArrayNonUniformIndexing` + `nonuniformEXT` | neighboring pixels of one GPU wave index different slots |
| `PARTIALLY_BOUND` | unused (or freed) slots may stay empty or stale, as long as nothing reads them |
| `UPDATE_AFTER_BIND` (+ pool/layout flags) | new slots can be written while frames using the set are in flight: the editor's run-time import does not stall rendering for that |

Slot 0 is a 1×1 white texture, slot 1 a flat normal (0.5, 0.5, 1). A material without a
texture points at them, so the shader never branches on "has a texture?": white × factor
= factor, a flat normal changes nothing.

## 8. The GPU data layout

```text
ray query hit
  -> instanceCustomIndex -> mesh_infos[mesh]    (set 0, binding 2; 32 bytes)
       uvec2 position_address  -> float p[3 * vertex]      positions only (BLAS input too)
       uvec2 attribute_address -> float a[9 * vertex]      normal xyz, uv, tangent xyzw
       uvec2 index_address     -> uint  i[3 * primitive + k]
       uvec2 material_address  -> Material (96 bytes):
             vec4 base_color; vec4 emissive; vec4 params (metal, rough, normal scale, occlusion)
             vec4 params2 (alpha cutoff or 0, world UV scale or 0)
             uvec4 textures (base, metal-rough, normal, occlusion); uvec4 textures2 (emissive)
                -> u_textures[slot]   (set 1, binding 1)
  -> instanceId -> instance_data[id]             (set 0, binding 4; 64 bytes, per frame)
       tint, color override (rgb, blend weight a), roughness/metallic override, emissive override
```

Choices made with milestone 7 (hybrid raster + RT) in mind: **two vertex streams**
(positions alone are what a depth/visibility pass and the BLAS build read; attributes
are only fetched for the visible hit), and **materials by address** (a G-buffer or
visibility-buffer pass can go mesh -> material exactly like the ray tracer does). Each
uploaded file (level, every library) has its own material table that is never rebuilt,
so appending a library does not move existing materials.

**Alpha mask.** A BLAS built with the `OPAQUE` flag lets the hardware accept hits on its
own (fast). Meshes whose material is `MASK` (or `BLEND`, see limitations) are built
without it: their hits come back to the shader as *candidates* inside the
`rayQueryProceedEXT` loop, where `alpha_test` samples the base color alpha and calls
`rayQueryConfirmIntersectionEXT` only for solid texels. This is the ray-query version of
an any-hit shader, used for primary *and* shadow rays (leaves cast leaf-shaped shadows).
Ray flags no longer force `Opaque`, so the BLAS flag decides per mesh.

## 9. Ambient light: a rough approximation

No rays are traced for indirect light yet (that is M7's GI). The ambient term is:

- **diffuse:** the hemisphere light from milestone 12 (`ambient_sky_color` /
  `ambient_ground_color` by the normal's direction), times `(1 − metallic)` and what the
  specular part below does not take (`1 − environment BRDF`);
- **specular:** the *sky gradient* in the mirror direction `reflect(−v, n)`, blended
  toward the hemisphere average as roughness grows (a cheap "blurred environment"),
  weighted by Karis' analytic **environment BRDF** (2014, the split-sum fit: how much of
  its surroundings a surface of this F0/roughness reflects at this angle);
- both × the **occlusion** texture.

What this gets wrong: reflections show only the sky, never geometry, and the sky is not
occluded, so glossy floors inside the half-roofed corridor still reflect a sky they
cannot see, and dielectrics at grazing angles look a bit bright. Metal pillars look
plausible outdoors. Reflection rays (with ray cones) fix both in M7.

**Emission** adds `emissive × texture` after lighting (it is not a light: it does not
illuminate neighbors; an emissive panel needs a point light next to it for that).

## 10. Less noisy soft shadows: N stratified, well-spread samples

Milestone 12 traced one shadow ray per light per pixel toward a random point of the
light's disk, with white noise (a hash). Two cheap improvements, before M7's denoiser:

1. **`Environment.shadow_samples`** (1–8, default 4; 2 since the M7 denoiser, see
   `14-denoising.md`): N rays per light per pixel, the
   lit fraction is the visibility. Only where it helps: a light of radius 0 casts a hard
   shadow (all N rays would be the same ray), and a light whose contribution at this
   pixel is tiny (luminance × exposure < 0.01) gets one ray.
2. **Low-discrepancy sampling** instead of white noise:
   - *interleaved gradient noise* (Jimenez 2014) gives each pixel a value such that
     neighbors differ in a well-spread way (close to blue noise, one multiply-add);
     white noise clumps, which reads as grain;
   - the N samples of a pixel walk the **R2 sequence** (Roberts 2018: the 2D golden
     ratio) from that value, so they are *stratified*: they cover the disk evenly
     instead of bunching up by chance;
   - a **golden-ratio offset per frame** shifts everything, so successive frames see
     different, evenly spread samples (what a temporal denoiser wants).

Why a field of `Environment` and not a renderer setting? It is a property of the
scene's look (a dusk scene with large soft lights needs more samples than a noon scene
with a tiny sun), it is reflected, so the editor's Environment window, the MCP
`set_resource` tool and scene files can all change it with no new plumbing, and it
travels to the GPU in a spare slot of the lighting header (`light_info.w`). A per-machine
quality preset (low/high) can later scale it in the client.

Screenshot: `target/screenshots/lights_demo_shadow_samples_1_vs_4.png` (crop, 2× zoom):
with 4 samples the sun's penumbra on the wall is a smooth gradient; with 1 it is a
visible dither pattern.

## 11. Mesh libraries and sample models

A scene file may list extra glTF files:

```json
"mesh_libraries": ["assets/external/DamagedHelmet/glTF-Binary/DamagedHelmet.glb"]
```

Paths go through the same allowlist as scene files (`ScenePaths::resolve_gltf`: project
relative, no `..`, `assets/` or `scenes/`, `.glb`/`.gltf`). Their meshes are appended
after the level's, with names prefixed by the file stem:
`"DamagedHelmet/mesh_helmet_LP_13930damagedHelmet/0"`. A library's *nodes* are not used:
entities place its meshes, each in the mesh's own space (so an entity has to apply what
a node transform did, e.g. the helmet's +90° about X). A library that is missing (sample
assets not downloaded) is a warning, not an error: its entities load, are kept and saved
again, but are not drawn; `status` (MCP) lists it as `"loaded": false`.

The editor's Assets tab has **Import glTF…** (type a path or pick one of the `.glb`/`.gltf`
files found in the allowed folders): it loads and decodes the file, uploads meshes,
BLASes and textures with `Renderer::append_library` *without restarting*, and the scene
remembers it. Opening a scene that needs libraries imports them first.

`scripts/fetch_sample_assets.sh` (Linux/macOS) / `.ps1` (Windows) download four Khronos
sample models into the git-ignored `assets/external/`; licenses are in
`assets/external/LICENSES.md` (FlightHelmet CC0; MetalRoughSpheres and AlphaBlendModeTest
CC BY 4.0; DamagedHelmet CC BY 4.0 derived from a CC BY-NC original: fine for local tests,
not for shipping). `scenes/pbr_demo.json` places them in the test level.

**Headless.** The dedicated server loads the same level files. Images stay encoded in
`lg_assets` unless its `decode` feature is on (only `lg_render` turns it on), so the server
neither links nor runs an image decoder; `apps/server/tests/headless_deps.rs` checks the
real `cargo tree`.

## 12. Measurements

RTX 4060 Laptop, 1280×720, release, `LIGHTGO_PRESENT_MODE=mailbox`, GPU time of the trace
dispatch (timestamp queries), median of ~10 one-second averages from the spawn point, two
runs each (where they differ, both are shown: laptop GPU clocks are not perfectly steady):

| scene | before (milestone 12) | now |
|---|---|---|
| default test level (sun) | 0.25 ms | 0.46 ms |
| `pbr_demo` (4 sample models, 35 textures, 29 meshes) | – | 0.69 ms |
| `lights_demo` (21 lights), 1 shadow sample | 0.41 ms | 0.51 / 0.71 ms |
| `lights_demo`, 4 samples (default) | – | 0.90 / 1.01 ms |
| `lights_demo`, 8 samples | – | 1.48 ms |

The jump from "before" to "now, 1 sample" is the material: up to 5 texture fetches with
explicit LOD, normal mapping and the GGX BRDF per light. Extra shadow samples cost
~0.1–0.15 ms each in `lights_demo` (most lights only reach a few pixels, and faint ones
stay at one sample).

## Limitations

- `BLEND` is drawn as `MASK` with the default cutoff (no transparency yet).
- Only `TEXCOORD_0`; glTF sampler wrap/filter modes and `KHR_texture_transform` are
  ignored (everything repeats, trilinear).
- Isotropic texture LOD (ray cones): floors at grazing angles are a bit blurry.
- Single-scattering GGX: rough metals lose energy (look darker than they should).
- The glTF default material (no material on a primitive) is drawn as a light grey
  dielectric, not the spec's white rough metal (kept from earlier milestones).
- Ambient specular is the sky gradient only, unoccluded (no reflections of geometry).
- Library node transforms are not applied (entities place meshes in mesh space).
- Textures are not compressed (BCn) and every decoded texture is uploaded in full: a big
  model costs its full RGBA8 size in VRAM. Uploads block (one submission per texture).
- Mirrored instance transforms (negative scale) do not flip the tangent frame.

## Exercises

1. Set the floor's `MaterialOverride` to `{"base_color": [1,1,1,0], "roughness": 0.05}`
   (alpha 0 keeps the tile color) and look at the sun's highlight sliding over the tiles.
2. In `pbr.rs`, make a test that measures how much energy a rough white metal loses at
   several roughness values; compare with Kulla–Conty's plots.
3. Replace `textureLod` by `textureGrad` with gradients from ray differentials for primary
   rays, and compare the floor at a grazing angle (anisotropic filtering on).
