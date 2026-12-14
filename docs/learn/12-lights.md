# 12: Lights (entities, units, ray traced soft shadows)

Until now the renderer had one hard-coded sun, a hard-coded sky and a fixed exposure.
This milestone turns lighting into data: lights are ECS entities that tools edit like
any level piece, the sky and exposure are an `Environment` resource, and the ray tracing
shader loops over up to 256 lights, tracing one shadow ray per light per pixel.

Read `05-scenes-and-shadows.md` first (shadow rays, TLAS, the compute pass) and
`09-reflection-and-commands.md` (how components become editable).

Code map:

| File | What it does |
|---|---|
| `crates/lg_engine/src/lights.rs` | `DirectionalLight`, `PointLight`, `SpotLight`, `Environment`; `gather_lights` (World -> world-space list, cap) |
| `crates/lg_engine/src/reflect.rs` | registers them; `Environment` as a *scene resource* |
| `crates/lg_command/src/scene.rs` | scene files carry scene resources (`"resources": {"Environment": ...}`) |
| `crates/lg_game/src/level.rs` | `ensure_default_lighting` / `add_default_sun`: levels without a sun get one |
| `crates/lg_render/src/lights.rs` | `Light`, `Environment`, the GPU buffer layout (binding 5) |
| `crates/lg_render/src/gpu_timer.rs` | timestamp queries: GPU time of the trace dispatch |
| `shaders/rt_scene.comp` | `direct_light`: range/cone culling, falloff, soft shadow rays |
| `crates/lg_client/src/lib.rs`, `crates/lg_editor/src/lib.rs` | `LightGather`: World -> `Renderer::set_lighting` every frame |
| `crates/lg_editor/src/lights.rs` | Create menu, light icons, icon picking, range/cone wireframes |
| `scenes/lights_demo.json` | the test level at dusk with 16 point lights and 4 spot lights |

## 1. Lights are entities

A light is `(Name, Transform, <light component>)`:

- **position** = `Transform::translation` (point and spot lights);
- **direction** = `Transform::rotation` applied to **-Z**, the direction the light
  *travels* (the same "forward" as cameras: an identity rotation shines toward -Z,
  horizontally; pitch -90 degrees shines straight down). Scale is ignored.

Why entities and not a "lights list" somewhere? Everything that works on entities then
works on lights with no new code: the inspector shows them (generated from reflection),
the gizmo moves and rotates them, undo/redo, MCP `spawn`/`set_field`, scene files. The
renderer reads the *current* values every frame (`gather_lights`), exactly like it reads
`StaticMesh` entities.

A level without any `DirectionalLight` (every level made before this milestone) gets a
"Sun" entity on load whose values reproduce the old hard-coded sun, so old levels look
the same; the sun is then just an entity you can edit or delete.

`Environment` is a **resource** (one per world): sky colors, ambient light, exposure. It
is registered with `register_scene_resource`, which means scene files save and load it
(a level's sky belongs to the level), unlike `MoveConfig` (game tuning, not level data).

## 2. Units: physically shaped, engine-scaled

Real photometric units are famous for their huge range: direct sunlight is about
100 000 lux, a living room 100 lux. A real camera handles that with exposure; a renderer
using real units needs an exposure around 1e-5. We keep the *formulas* physical (so
light behaves right: inverse square, cosine, energy conservation) but scale the numbers
so exposure stays near 1:

| field | meaning | default |
|---|---|---|
| `DirectionalLight::illuminance` | "lux-like": light arriving on a surface **facing** the light | 8.17 (= 2.6 pi, the old sun) |
| `PointLight::intensity`, `SpotLight::intensity` | "candela-like": light per unit solid angle; a surface facing the light at d meters receives `intensity / d²` | 20 / 60 |
| `color` | linear RGB tint, keep the brightest channel near 1 | warm white |
| `Environment::exposure` | linear multiplier before tonemapping; x2 = one stop (+1 EV) | 0.6 |

So a point light of intensity 8.17 lights a surface 1 m away exactly as brightly as the
default sun; at 3 m it gives 8.17 / 9 = 0.9. A point light's total emitted power
("lumen-like") is `4 pi * intensity`, because it shines into the full sphere of 4 pi
steradians. Want real units later? Multiply all intensities by the same factor and divide
the exposure by it: the image does not change.

Why is the color separate from the intensity? So the color picker (0..1 per channel)
stays a color and the brightness is one number you can drag over a big range.

## 3. Shading one point: Lambert, per light

For a diffuse (Lambert) surface with color `albedo`, the light it reflects toward the
camera is

```
outgoing = albedo / pi * ( sum over lights: radiance_i * attenuation_i * cos(theta_i) * visible_i )
         + albedo * ambient
```

- `cos(theta)` = `dot(normal, to_light)`: light hitting a surface at a slant spreads over
  more area (Lambert's cosine law). Negative = the light is behind the surface: skipped.
- `/ pi`: a white Lambert surface sends the energy it receives out into a hemisphere;
  integrating the cosine over the hemisphere gives pi, so dividing by pi conserves energy.
  The old sun constant had the 1/pi folded in; now the shader divides, which is why the
  default illuminance is 2.6 * pi.
- `visible` = 0 or 1 from the shadow ray (section 5).
- `ambient` = the old hemisphere term (sky color from above, ground color from below),
  now taken from `Environment` and scaled by `ambient_intensity`. It stands in for all the
  light that bounces around a scene, which we do not trace yet (global illumination is a
  later milestone).

## 4. Falloff: inverse square, then a window

**Inverse square law.** A point light's energy spreads over a sphere of area `4 pi d²`,
so the light per square meter falls as `1 / d²`: twice as far, a quarter as bright.
Directional lights are "infinitely far" (parallel rays): no falloff at all.

Two practical problems, two fixes:

1. **Up close** `1 / d²` explodes (d -> 0). The shader uses `1 / max(d², r²)` with the
   light's `radius` r (at least 1 cm): inside the glowing sphere it stops growing.
2. **Far away** `1 / d²` never reaches zero, so every light would touch every pixel and
   cost a loop iteration (or a shadow ray) everywhere. We want a hard `range` beyond which
   a light can be skipped, without a visible edge where it is cut off. The **range
   window** (from Brian Karis's UE4 shading notes, SIGGRAPH 2013) does that:

   ```
   window = clamp(1 - (d / range)^4, 0, 1)^2
   ```

   It is ~1 close to the light (so the physical falloff is untouched there), and slides
   smoothly to exactly 0 at `range`. The power 4 keeps it flat for longer; the outer
   square makes its slope zero at `range`, so there is no crease.

**Range culling.** Because the window is exactly 0 beyond `range`, the shader's first
test per light is `if (dist² >= range²) continue;`: no square root, no cosine, no shadow
ray. Most local lights are far from most pixels, so most iterations end right there.
That is why 16 point lights cost far less than 16 times one light (section 8).

**Spot cones** reuse the point light and multiply by a cone factor: 1 inside
`inner_angle_deg`, 0 outside `outer_angle_deg`, a squared ramp in between. The shader
compares cosines (`dot(light_dir, -to_light)` against `cos(outer)`), precomputed on the
CPU, so there is no `acos` per pixel.

## 5. One shadow ray per light

For each light that survives culling and faces the surface, the shader asks the TLAS
"is there anything between this point and the light?" with a ray query flagged
`TerminateOnFirstHit` (any hit answers the question; no need for the closest). For a
directional light the ray goes to infinity (10 km); for a point or spot light it stops
1 mm short of the light, so geometry *behind* the light cannot shadow it.

Cost: one ray per light per pixel, for the lights that reach the pixel. With N lights
reaching a pixel, N rays. That is the main reason for range culling, for the light cap
(256, chosen by `gather_lights`: directional lights first, then local lights whose range
sphere is nearest to the camera; a warning is logged once when lights are dropped), and
for `cast_shadows: false` on small fill lights. Smarter schemes pick a few lights per
pixel by importance (ReSTIR, section 7).

## 6. Soft shadows from the light's size

A perfect point light casts razor-sharp shadows. Real lights have a size: from a point in
the **penumbra** part of the light is hidden behind the edge of the occluder and part is
not, so the shadow edge is a gradient whose width grows with the light's size and with
the distance from occluder to receiver.

Ray tracing gets this almost for free: instead of aiming the shadow ray at the light's
center, aim it at a **random point on the light**. Averaged over many rays, the fraction
that get through is exactly the visible fraction of the light: the correct penumbra.

- Point/spot light of `radius` r: a random point on a disk of radius r around the light,
  facing the shaded point (a sphere seen from afar looks like a disk).
- Directional light of angular radius alpha: a random direction inside a cone, built as a
  disk of radius `tan(alpha)` one meter away. The real sun has alpha = 0.27 degrees, so
  sun shadows get a slightly soft edge (about 1 cm per meter of occluder height).

The random numbers come from a **hash** of (pixel x, pixel y, frame counter), advanced
per light (`pcg_hash`, from Jarzynski and Olano, "Hash Functions for GPU Rendering",
2020): no state, no noise textures, different for every pixel and every frame.
`sample_disk` uses `sqrt(u)` for the radius so the points are uniform over the disk area.

## 7. Why it is noisy, and what fixes it later

We take **one** sample per light per pixel per frame. In a penumbra each pixel's single
ray either gets through or not, so the gradient shows up as speckle that changes every
frame. The *average* is right; a single frame is not. Options, all later milestones:

- **More rays**: N rays reduce the noise by sqrt(N): expensive.
- **Temporal accumulation**: average this frame with the previous ones (reprojected with
  motion vectors). Static scenes converge to a clean image in a few frames.
- **Denoising** (milestone 7): spatio-temporal filters (SVGF, NVIDIA's NRD) blur the
  noise using depth/normal edges, so penumbrae become smooth without blurring geometry.
- **ReSTIR** (reservoir-based spatio-temporal importance resampling): with hundreds of
  lights, picks for each pixel the few lights that matter most, reusing choices from
  neighbors and previous frames, so the cost stops growing with the light count.

Large `radius` / `angular_radius_deg` values make wide, very noisy penumbrae: keep them
small until denoising exists (the default sun's 0.27 degrees is barely noticeable).

## 8. The GPU side

`Renderer::set_lighting(&[Light], &Environment)` copies the list; every frame, right
after waiting for the frame slot's fence, the renderer writes it into that slot's
**host-visible storage buffer** (binding 5). One buffer per frame in flight, for the same
reason as the TLAS instance data: the GPU may still read the previous frame's copy while
the CPU writes the next one. The buffer always has room for 256 lights (16 KB), so it is
never reallocated; the count is in the header.

```text
offset 0    header, six vec4: zenith.rgb + exposure, horizon.rgb + ambient intensity,
            ground.rgb, ambient_sky.rgb, ambient_ground.rgb,
            uvec4(light count, frame counter, sun index, 0)
offset 96   Light[256], four vec4 each (64 bytes):
            position.xyz + kind | direction.xyz + range | radiance.rgb + radius |
            cos(outer), 1 / (cos(inner) - cos(outer)), cast_shadows, unused
```

Only `vec4`s: std430 aligns a `vec3` to 16 bytes anyway, and packing one scalar into each
`w` keeps the Rust `#[repr(C)]` struct byte-identical to the GLSL one (a test checks the
sizes). `radiance` is `color * intensity`, premultiplied on the CPU. The sun disk in the
sky is drawn for the first directional light. The push constants shrank to the camera,
the viewport size and the time (140 bytes).

The renderer does not know about entities: the apps (`LightGather` in the client and the
editor) call `lg_engine::gather_lights` and copy the result into `lg_render::Light`
field by field, because `lg_render` must not depend on `lg_engine` (nor the reverse).

**Measured** (RTX 4060 Laptop, release, 1280x720, the client's spawn view, GPU time of
the trace dispatch from timestamp queries, `trace ... ms GPU` in the client's FPS line):

| scene | trace GPU time per frame |
|---|---|
| test level, default sun only | 0.25 - 0.34 ms |
| `scenes/lights_demo.json`: sun + 16 point + 4 spot lights, all casting soft shadows | 0.41 - 0.53 ms |

Twenty more shadowed lights cost about 0.15-0.2 ms here, thanks to range culling (most
pixels are reached by two or three lights). The GPU is mostly idle at these loads (and
may clock down), so treat the numbers as an order of magnitude.

## 9. In the editor

- **Create** menu: Directional / Point / Spot Light, placed above the point where the
  view meets the ground, selected, undoable.
- Lights have no triangles, so the viewport draws a **2D icon** per light (egui painter;
  sun rays for directional lights, a bar under spot lights) and clicking an icon selects
  the light. Icon picking happens in **screen space**: the light's position is projected
  to the viewport, and the click hits if it is within 11 points; overlapping icons go to
  the one nearest the camera. (A 3D sphere would be tiny far away and huge up close; an
  icon is always the same size, so screen space matches what you see.) Icons are tested
  before meshes because they are drawn on top.
- The selected light shows its reach: a point light's range sphere (three circles), a
  spot light's cone (cap circle at `range`, radius `range * tan(outer angle)`), a
  directional light's arrow.
- Colors: the inspector shows a color picker for any `Vec3` or `Vec4` field whose name
  contains `color` (`inspector::is_color_field`); name new color fields that way.
- **Create > Environment...** opens the `Environment` resource in the same reflected
  widgets; edits are `set_resource` commands, so they are undoable and an LLM sees the
  same values through MCP `get_resource` / `set_resource`.

## Limitations

- Diffuse only (no specular highlights): the material model is still one base color.
- No light from emissive surfaces, no bounced light (the ambient term fakes it).
- One shadow sample per light: noisy penumbrae until denoising (milestone 7).
- The light cap keeps the nearest lights by range sphere, not the brightest on screen.
- glTF `KHR_lights_punctual` lights are not imported yet (add the lights in the editor
  or a scene file).
- Lights are visual only: the dedicated server never sees them.
