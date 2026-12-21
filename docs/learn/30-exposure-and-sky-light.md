# 30. Exposure and sky light

Two questions every renderer has to answer before the image reaches the screen:

1. **Where does the light in a dark room come from?** A closed room has no sky. Light
   gets in through the openings it has, bounces, and that is all. An engine that adds a
   constant "ambient" everywhere lights the room with a sky it cannot see.
2. **How bright should the screen be?** The renderer's numbers are physical (linear):
   noon sun on a white wall is hundreds of times brighter than the same wall in a room
   lit by one window. A screen shows 0..1. Something has to pick the scale: the
   **exposure**.

This page covers both: the `Environment.sky_light` switch (milestone "ambient fix") and
automatic exposure (eye adaptation, `Environment.exposure_mode = Auto`, plus
`ExposureZone`s). Read `12` (lights, tone mapping), `20` (GI probes) and `27` (the
reference path tracer, which is how everything here was measured) first.

Code map:

| What | Where |
|------|-------|
| Settings (`Environment` fields), `ExposureZone`, zone blending, CPU-side resolve | `crates/lg_engine/src/exposure.rs`, `lights.rs` |
| Renderer API (`AutoExposure`, `set_auto_exposure`, `exposure_readout`) | `crates/lg_render/src/exposure/mod.rs`, `renderer.rs` |
| CPU copies of the GPU math + tests | `crates/lg_render/src/exposure/math.rs` |
| State buffer, adapt pipeline, readbacks | `crates/lg_render/src/exposure/pass.rs` |
| Histogram constants and helpers | `shaders/exposure_common.glsl` |
| Metering (per-pixel histogram) | `shaders/denoise_composite.comp` |
| Percentiles, EV, adaptation | `shaders/exposure_adapt.comp` |
| Sky light strength (`env_horizon.w`) | `crates/lg_render/src/lights.rs` `sky_light_strength` |
| Editor: Create > Exposure Zone, icon, boxes | `crates/lg_editor/src/volumes.rs` |

## 1. Why closed rooms are physically dark

Outdoors, a surface in shadow still sees half the sky: a huge, dim light source. That is
what the old hemisphere ambient (`12-lights.md`) imitates: a sky color from above, a
ground color from below, everywhere, no rays.

Indoors the same surface sees walls. The only light in the room is what came in through
the openings (a window, the hole in `gi_demo`'s ceiling) and its bounces. Every bounce
keeps only the albedo's share (0.7 for light grey), so a room lit by a 2 x 2 m patch of
sun is *much* darker than the street outside: typically 3 to 6 stops (8 to 64 times).
Your eyes hide this; a camera at a fixed exposure does not.

## 2. Sky light: no ambient where the probes see

### The double counting

With GI on (`20`), each DDGI probe traces rays in all directions. A ray that leaves the
level returns the sky. So *inside the probe volume* the sky light is already in the
probes, exactly as much as the probes can see of it, shadowed by the walls. Adding the
hemisphere ambient on top would count the sky twice. That is why `indirect_light`
(`scene_shading.glsl`) uses

    diffuse = mix(hemisphere_ambient(n), probes(n), w)

where `w = gi_edge_weight(p)` is **1 everywhere inside the probe box** and fades to 0
over half a probe spacing *outside* it (`gi_sample.glsl`; CPU copy `gi/math.rs
edge_weight`, test `edge_weight_fades_outside_the_box`). The fallback is only used:

- outside the volume (open maps whose volume does not cover everything);
- where no probe is usable (all 8 around a point are fresh after a reset, or buried in
  walls);
- with GI off.

The rough-specular term follows the same rule: `env` (the sky gradient in the mirror
direction, blended toward the hemisphere ambient by roughness) is replaced by the probes'
irradiance along the reflection direction with the same weight `w`.

Nothing in the probe box therefore needs padding: an editor-placed volume that is exactly
the room (gi_demo's is: interior x -4..4, y 0..4, z -8..5) has `w = 1` on every wall,
floor and ceiling. Padding the grid outward would only move the outer probes *into* or
*through* the walls, which is a probe-placement (leak) question, not an ambient one.

### Measured: the hemisphere ambient is not what makes gi_demo too bright

The real-time GI view of gi_demo is brighter than the converged reference (numbers in
section 5). Forcing `hemisphere_ambient` to zero in the shader changed the real-time
image by 1-3% (far wall 0.054 -> 0.053, side walls 0.033 -> 0.032). What is left of the
fallback inside the room comes in through the bounce chain: probe rays that hit surfaces
*outside* the box (e.g. the top of the ceiling, seen by a boundary probe that relocation
pushed up through the 0.3 m slab) are shaded with the fallback there. The rest of the
excess is probe interpolation (smearing across walls and corners) and leaks, which are
DDGI topics (`20`), not ambient ones.

### The switch: `Environment.sky_light`

Godot has the same switch on its GI (SDFGI "Read Sky Light", off for interiors); Unreal
levels without a Sky Light actor get no sky lighting at all. Ours:

- `sky_light: true` (default, every existing level): as before.
- `sky_light: false`: **the sky lights nothing.** No hemisphere ambient anywhere, and
  every *secondary* ray that leaves the level sees black instead of the sky: GI probe
  rays, reflection rays, rough reflections of the sky, and the reference path tracer's
  bounces (so the two stay comparable). Camera rays still draw the sky: windows and the
  ceiling hole show it.

Implementation: one number. Every shader term in which the sky *lights* something is
multiplied by `env_horizon.w` (the ambient intensity); the CPU writes 0 there when the
sky light is off (`lights.rs` `sky_light_strength`, test
`sky_light_off_zeroes_the_sky_light_strength_only`). No shader branch.

What it means for a level: a closed indoor map (corridors, bunkers) sets it off and gets
exactly the light its lights and openings let in; a map with open courtyards keeps it on.
It is a scene setting (`Environment` is saved in scene files): editor Environment window,
`set_resource "Environment" {"sky_light": false}`, client `LIGHTGO_SKY_LIGHT=0`.

## 3. Exposure, EV and the eye

**Exposure** is the multiplier applied to the linear HDR image before the tone mapping
curve (ACES, `12`). Photographers count it in **stops** or **EV** (exposure value): +1 EV
= twice as much light. A camera has three knobs for it (aperture, shutter time, ISO);
we have one number.

**The eye adapts.** Walk from a sunny street into a dim hall: for a moment it is black,
then details appear. The pupil reacts in a second; the retina's chemistry takes much
longer, and adapting to darkness is slower than adapting to light. Cameras do the same
with **auto exposure**: they *meter* the scene (measure its average brightness) and pick
the exposure that maps that average to mid grey.

What a meter does, and why it needs care:

- **Average of what?** A plain average is dragged up by the sun disk or a lamp (one
  very bright pixel outweighs thousands of dark ones). Averages of *log* luminance
  (geometric means) are more robust, and a **histogram** lets us drop the extremes:
  ignore the darkest X% and the brightest Y% of the pixels.
- **Which pixels?** **Center-weighted** metering trusts the middle of the frame more;
  in a shooter that is where the crosshair and the enemy are.
- **How fast?** Adapting every frame to every pixel change flickers. Adaptation is
  smoothed over time, separately for brightening and darkening.
- **How far?** Unlimited adaptation makes every room equally bright, which looks flat
  (nothing is "dark" any more) and, in a shooter, is unfair: a player inside a dark room
  adapts so far that the bright doorway, where the enemy stands, blows out to white. So
  the exposure is clamped to a **min/max EV** range. A level maker can lock it (min =
  max), or change the limits per area (zones, below).

### Our definitions

```text
metered EV = log2(mean luminance / CALIBRATION_LUMINANCE)
target EV  = clamp(metered EV, min_ev, max_ev)
EV         = EV + (target - EV) (1 - exp(-dt speed))      speed_up when target > EV
multiplier = Environment.exposure * 2^(compensation - EV)
```

- `CALIBRATION_LUMINANCE` = 0.6 (linear, before exposure): measured so that the default
  daylight test level meters about EV 0 from its spawn (+0.04 looking along -Z, -0.18
  turned around). So at EV 0 Auto gives exactly the manual exposure: switching a
  daylight level to Auto keeps its look, and `min_ev`/`max_ev` read as "how many stops
  darker/brighter than daylight we correct". Other scenes from their spawns: arena_demo
  about -3.0 EV, lights_demo (night) -2.5, pbr_demo 0, gi_demo -4.3 (room) to -5.3.
- `Environment.exposure` keeps its meaning: the exposure in Manual mode, and in Auto the
  baseline at EV 0 (so old scenes in Manual look identical, and an Auto level can still
  be made brighter or darker as a whole with one number or `exposure_compensation`).
- EV goes *up* for brighter scenes (photographers' "scene EV"), and the multiplier goes
  down: a scene metering -2 EV is shown 4x brighter.

### Defaults

| Setting | Default | Why |
|---|---|---|
| `exposure_mode` | `Manual` | Old levels unchanged; many competitive shooters keep a fixed exposure. gi_demo uses `Auto`. |
| `exposure_min_ev` | -2 | Dark scenes are brightened by at most 4x: rooms still read as darker than outdoors, and doorways do not blow out. |
| `exposure_max_ev` | +1 | Bright scenes are darkened by at most 2x. |
| `exposure_compensation` | 0 | |
| `exposure_speed_up` / `speed_down` | 3 / 1 per second | Light adaptation in ~1/3 s, dark adaptation in ~1 s (Unity HDRP's and Unreal's classic values; eyes adapt to dark more slowly). |
| `exposure_metering` | `CenterWeighted` | |
| `exposure_low_percent` / `high_percent` | 50 / 90 | Meter the brighter half, without the top 10% (sun, lamps): rooms are exposed for their lit parts. |

## 4. How it runs on the GPU

```text
denoise_composite.comp   tone map with last frame's exposure (Auto), and add every pixel's
                         HDR luminance (before exposure) to a 64-bin log2 histogram
exposure_adapt.comp      one workgroup: percentile mean -> metered EV -> clamp ->
                         adaptation -> exposure; clear the histogram
copy (16 bytes)          state -> this frame slot's readback buffer (overlay, logs)
```

- **Histogram.** 64 bins of 0.375 EV from 2^-16 to 2^8 (`exposure_common.glsl`). Log2
  bins because exposure is about ratios: every stop gets the same resolution. Counts are
  `uint` atomics (there are no portable float atomics), so the metering weight is fixed
  point: 64 units = weight 1, center-weighted `0.25 + 0.75 exp(-2 r^2)` with `r` in half
  screen heights (1 in the middle, ~0.35 at the top edge, ~0.25 in the corners).
- **Shared memory first.** The composite's workgroups are 8x8 = 64 pixels, one bin per
  invocation: pixels `atomicAdd` into a shared-memory histogram, then each invocation
  adds its one bin to the global buffer if it is not empty. A global atomic per pixel
  would make every pixel of a uniform wall fight over the same bin. The barriers are in
  uniform control flow (the "meter" flag is a push constant), as GLSL requires.
- **No CPU round trip.** The adapted exposure stays in a GPU buffer (`ExposureState`,
  G-buffer set binding 14) that the next frame's composite reads. One frame of latency,
  invisible at adaptation speeds of a second. The CPU only *reads* a copy, two frames
  later, after the fence it waits for anyway: no stall (`exposure/pass.rs`).
- **Frame-rate independence.** `1 - exp(-dt speed)` composes: two steps of `dt` move
  exactly as far as one step of `2 dt` (`adaptation_is_frame_rate_independent` runs 30,
  60 and 144 FPS to the same point). `dt` is the wall clock between frames (render code,
  allowed), clamped to 0.25 s so a hitch does not jump the exposure.
- **Reset.** The first Auto frame and a new level jump straight to the target instead of
  fading in from a stale value; until the first metered frame the composite applies the
  manual exposure.
- **What is metered.** The final HDR image (sky included); in the GI-only debug view,
  that image. Other debug views meter nothing, and the exposure holds.

### Reference mode: frozen

The reference path tracer's image starts as noise and converges. Metering it would make
the exposure wander while you compare. So when F7 switches to the reference, the adapt
pass runs with `FLAG_FROZEN`: the EV stays where the real-time image had it, only the
manual exposure and the compensation still apply. Real-time and reference at the same
pose therefore use the **identical** multiplier (F3 shows `EV ... frozen`). An app
*started* in reference mode (`LIGHTGO_RENDER_MODE=reference`) has no real-time EV to
freeze; it starts at EV 0 clamped to the range (the reference's first frames are almost
black and would meter about EV -15), so for scripted comparisons lock the EV with
`LIGHTGO_EXPOSURE_EV` (both runs then use exactly that). The accumulation never restarts
for exposure changes: the exposure is not part of the scene digest (test
`exposure_and_frame_counter_do_not_change_the_scene_digest` in `reference/mod.rs`).

### Exposure zones

`ExposureZone` (component; Transform = center; `half_extents`, `blend_distance`,
`priority`, `min_ev`, `max_ev`, `compensation`, `enabled`): while the **camera** is in
the box, its limits replace the `Environment`'s, fading linearly over `blend_distance`
meters outside it; overlapping zones apply in increasing priority
(`resolve_exposure`, tests `zones_blend_by_camera_position_and_priority`). Only Auto
uses them. Examples: lock a dark corridor at one EV so a sniper lane always looks the
same, or let a cave adapt further than the rest of the map. Editor: Create > Exposure
Zone (orange icon; when selected, its box and, dimmed, where the blend ends).

### Using it

| where | how |
|---|---|
| level | `Environment` fields (editor: Create > Environment...; MCP `set_resource "Environment"`), `ExposureZone` entities |
| client | `LIGHTGO_EXPOSURE=auto\|manual`, `LIGHTGO_EXPOSURE_EV=-1.5` (Auto locked at that EV), `LIGHTGO_SKY_LIGHT=0\|1`; F3 detailed overlay: `exposure auto EV <now> -> <target> (x<multiplier>)`; the once-a-second log line adds `meter <EV>` (the unclamped reading: what to base min/max EV on) |
| editor | View > Performance shows the same line |
| code | `Renderer::set_auto_exposure(Option<&AutoExposure>)`, `exposure_readout()`, `exposure_description()`; `lg_engine::world_exposure(world, camera)` |

## 5. Measurements

Method: `LIGHTGO_CAMERA_PATH` still poses, `LIGHTGO_CAPTURE` + `LIGHTGO_CAPTURE_HOLD`
(real-time after 300 frames, reference after 3000 frames), 1280x720, Manual exposure
(4.0 for the GI-only view `LIGHTGO_DEBUG_VIEW=gi`, 1.0 for the final image; the default
level with `LIGHTGO_EXPOSURE_EV` locks). Each PNG is turned back into linear luminance
(sRGB -> linear, inverse ACES, / exposure) and averaged over screen rectangles. Values
are linear scene luminance; what matters is real-time (RT) vs reference (Ref) in the
same row.

gi_demo, pose A `pos=0,1.7,4.6 yaw=0 pitch=8` (from the spawn, toward the sun patch):

| view, sky light | mode | far wall | ceiling | floor | left (red) wall | right wall |
|---|---|---|---|---|---|---|
| GI only, on (before) | RT | 0.0535 | 0.0268 | 0.0269 | 0.0326 | 0.0296 |
| | Ref | 0.0371 | 0.0221 | 0.0188 | 0.0254 | 0.0189 |
| GI only, off (after) | RT | 0.0496 | 0.0242 | 0.0221 | 0.0291 | 0.0262 |
| | Ref | 0.0347 | 0.0205 | 0.0150 | 0.0229 | 0.0165 |
| final, on (before) | RT | 0.0378 | 0.0191 | 0.0193 | 0.0087 | 0.0210 |
| | Ref | 0.0241 | 0.0140 | 0.0109 | 0.0057 | 0.0122 |
| final, off (after) | RT | 0.0350 | 0.0173 | 0.0159 | 0.0080 | 0.0186 |
| | Ref | 0.0225 | 0.0131 | 0.0087 | 0.0054 | 0.0107 |

Pose B `pos=0,1.7,-7.5 yaw=180 pitch=8` (back of the room, looking toward the spawn;
"far wall" is the south wall, the ceiling region includes the lit hole edge):

| view, sky light | mode | far wall | ceiling | floor | left wall | right (red) wall |
|---|---|---|---|---|---|---|
| GI only, on | RT | 0.0233 | 0.1443 | 0.0435 | 0.0460 | 0.0920 |
| | Ref | 0.0110 | 0.1307 | 0.0275 | 0.0296 | 0.0640 |
| GI only, off | RT | 0.0211 | 0.1378 | 0.0343 | 0.0404 | 0.0861 |
| | Ref | 0.0098 | 0.1251 | 0.0215 | 0.0259 | 0.0601 |

Reading it:

- Sky light is 6-20% of the light in this room *in the reference too* (the sky through
  the hole lights it physically). Turning it off removes it from both, by about the same
  share, so the RT/Ref ratio does not change (pose A far wall 1.44 -> 1.43, floor 1.43 ->
  1.47). Nothing became darker than the reference: every RT value is still above its Ref.
- What remains (RT 30-120% above Ref on the walls of pose B) is DDGI's own error: probe
  smearing across the thin walls and corners and boundary leaks. Separate work, `20`.
- The default level and lights_demo keep `sky_light: true`: their shading is bit-for-bit
  the old code path (same `env_horizon.w`). Measured RT vs Ref there (GI view; top =
  sky): default level center 0.379 / 0.431, left 0.395 / 0.494; lights_demo center 0.053
  / 0.064, bottom 0.047 / 0.069. In these open scenes the real-time GI is *darker* than
  the reference (it was before this change, too: DDGI's limited bounces and probe
  visibility, not the ambient).

Auto exposure on gi_demo from the spawn: metered EV -4.5, clamped to the default
minimum -2, multiplier 0.6 x 4 = 2.4: the room is shown four times brighter than the
manual 0.6, still clearly darker than daylight. Pressing F7 there shows the reference
with `EV -2.00 frozen (x2.40)`.

## 6. What other engines do

**Unreal Engine.** *Auto Exposure* (a.k.a. eye adaptation) in the Post Process Volume:
metering mode *Auto Exposure Histogram* (a log2 luminance histogram, *Low/High Percent*
cut the extremes), *Basic*, or *Manual*; *Min/Max EV100* clamp it, *Speed Up/Speed Down*
time it, *Exposure Compensation* (plus a compensation curve) biases it, and a *metering
mask* texture weights the screen. Post-process volumes with priorities and blend radii
are how levels change it by area: our `ExposureZone` is a minimal version of exactly
that. UE5 adds *Local Exposure*: different exposure for dark and bright *regions of one
frame* (a bilateral grid of luminance), which keeps both the room and the window
readable, at the price of halos around high-contrast edges when pushed. For GI, Lumen
has *Skylight Leaking*: a deliberate fraction of the sky light added everywhere so
interiors are never pitch black, an artistic cheat level makers turn on when realism
makes a room too dark; a level without a *Sky Light* actor gets no sky lighting at all.

**Godot 4.** Auto exposure lives in `CameraAttributes`: *auto exposure* on/off, *scale*
(compensation), *speed*, and min/max sensitivity (practical) or min/max EV100 (physical
camera). For GI, SDFGI and VoxelGI expose *Energy* (scale), *Bounce Feedback* (how much
light survives each bounce; above 1 it diverges) and **Read Sky Light**: "should be off
for interiors", the switch `sky_light` copies. The Environment's ambient light source can
also be *Disabled*.

**Unity HDRP.** The *Exposure* volume override: modes *Fixed*, *Automatic*, *Automatic
Histogram* (with a percentile range, default 40-90%), *Curve Mapping* and *Physical
Camera*; metering *Average*, *Spot*, *Center Weighted*, *Mask Weighted*; *Limit Min/Max*
in EV100; *Compensation*; adaptation *Progressive* with separate speeds dark->light
(default 3) and light->dark (default 1). Volumes blend by priority and distance, like
Unreal's. (URP has no built-in auto exposure.)

Common to all three: a histogram with percentile cuts, a clamped EV range, asymmetric
exponential adaptation, and per-area overrides. We have all of that. Not done here: a
metering mask texture, local exposure, and a "sky light leaking" knob (if a level wants
some sky in a closed room, it can leave `sky_light` on and lower `ambient_intensity`).

## 7. Tests

`cargo test -p lg_render exposure` (bins, center weighting, percentile mean, frame-rate
independent adaptation, clamping and the EV 0 = manual identity, push constant layout,
the state buffer vs `gbuffer.glsl`, composite flag bits, the overlay text);
`cargo test -p lg_render lights` (sky light strength); `cargo test -p lg_engine exposure`
(zone weights and blending, sanitizing, reflection of the settings, old scenes read as
Manual); `cargo test -p lg_client exposure` (engine and renderer constants agree);
`cargo test -p lg_editor volumes` (Create > Exposure Zone).
