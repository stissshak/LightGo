# LightGo MCP guide: operating a game world as an LLM

Served by `lightgo-mcp` as `lightgo://guide`. Companion resources:
`lightgo://level-conventions` (the numbers and rules in one page) and `lightgo://catalog`
(every component and resource type with its JSON Schema, a minimal example and its full
default value, plus the mesh names). Read this once before building or fixing a level.

## 1. Mental model

- **World** = entities + resources. An **entity** is an id with a set of typed
  **components** (plain data: `Transform`, `StaticMesh`, ...). A **resource** is a
  world-wide singleton (`MoveConfig`: player movement tuning).
- **Addressing entities:** every entity has a stable numeric **id** (kept in scene files)
  and may have a **unique name** (`"wall_north"`). Wherever a tool takes `entity`, pass
  either the id (number) or the name (string). Prefer names: give every piece you create
  one. The player entity has no name: find it with
  `list_entities {"filter": {"with": ["Player"]}}`.
- **Tools are commands.** Each edit tool (`spawn`, `set_field`, `add_component`, ...) is
  validated (types, ranges, read-only fields) and all-or-nothing: if it fails, nothing
  changed. `batch` runs several commands as one all-or-nothing step.
- **Undo:** every change (including a whole `batch` or `load_scene`) is one `undo` step;
  `redo` re-applies. In a live app the history is shared with everyone editing that app.
- **Two modes** (call `status` first; it tells you which):
  - **live**: connected to a running LightGo app (the game client started with `--remote`,
    the editor, or the headless demo host). Edits appear in the app immediately;
    `screenshot`, `get_logs`, `pause`, `play`, `step` work. In an **online** client
    (connected to a server) the world is **read-only**: queries, screenshots, status and
    logs only.
  - **the editor** (`cargo run -p editor`, live by default) has a play mode: `play` enters
    it (the game runs in a *copy* of the scene), `pause` / `step` control it, and `stop`
    leaves it, like the Stop button: the scene is back to how it was before `play` and
    edits made while playing are gone. `status` says `"is_playing"`. A human edits the
    same scene with the same undo history.
  - **offline**: no app; the tools edit an in-memory world that starts **empty** (not the
    test level). Build, then `save_scene` to a file. App tools answer `no_live_app`.
- **Value shapes:** vectors are `[x, y, z]` (or `{"x":..,"y":..,"z":..}`), colors
  `[r, g, b, a]`, rotations `{"yaw_pitch_roll_deg": [yaw, pitch, roll]}` (or a quaternion
  `[x, y, z, w]`). Partial objects are fine where a type is marked partial: missing fields
  take their defaults, and `set_component` changes only the fields you give. Ask
  `describe_type {"component": "Transform"}` or read `lightgo://catalog` when unsure.

## 2. World conventions

All numbers are `MoveConfig` defaults, measured with the real movement code (64 ticks/s).

- Meters; **+Y up**; the floor's top surface is **y = 0**.
- **Yaw 0 looks toward -Z**, positive yaw turns left (counter-clockwise from above), so at
  yaw 0 +X is to the right. Describe directions as -Z = north/forward, +X = east.
- **Player:** box 0.8 x 1.8 x 0.8 m (half width 0.4), position = feet (bottom center);
  crouched 1.2 m tall. **Eye 1.65 m above the feet** (1.66 m above the floor, since the
  feet hover 0.01 m above it); crouched 1.05 m.
- **Movement:** run 7 m/s, gravity 20 m/s², jump take-off 6.32 m/s, **jump apex 1.0 m**,
  air time of a flat jump 0.625 s.
- **Reach:** steps up to **0.45 m** are walked up automatically (0.46 m blocks); a running
  jump climbs ledges up to **1.0 m** and crosses gaps up to **5.2 m** edge to edge. Design
  margins: 0.3 m steps, ledges at most 0.9 m, gaps at most 4 m.
- **Headroom:** a standing player needs **1.81 m** between floor top and ceiling bottom
  (crouched 1.21 m); use 2.2 m doors and 3 m rooms. Corridors at least 1.2 m wide.
- **Collision is axis-aligned boxes only** (`BoxCollider`, in the entity's local space,
  moved and scaled by its `Transform`). No slopes, no mesh collision, no physics for
  objects: boxes never fall, an unsupported box just floats.
- **Lighting:** one sun with ray traced shadows (no editable lights). A roof puts
  everything under it in shadow, so leave rooms open-topped or partly roofed.

## 3. Level-building rules

A level piece is one entity with `Transform`, `StaticMesh`, `BoxCollider` and a unique
name; optionally `MaterialOverride` for its color.

1. **Meshes:** only these (the default mesh library; all are unit cubes -0.5..0.5 with
   their own color): `floor_cube/0` grey, `wall_cube/0` sand, `pillar_cube/0` blue,
   `stairs_cube/0` orange, `platform_cube/0` yellow, `ledge_cube/0` red, `crate_cube/0`
   brown, `corridor_cube/0` green (floor, walls, crates and platform are textured: tiles,
   bricks, planks, mapped in world units so any scale keeps the texture size; pillars
   are polished metal). Live, `status` lists what the app loaded. A scene may add glTF
   *mesh libraries* (`"mesh_libraries": [...]` in the scene file): their meshes are named
   `<file stem>/<mesh>/<primitive>`, are any shape (size their `BoxCollider` yourself),
   and `status.mesh_libraries` says which loaded. Any other name is rejected (`rejected`,
   with the valid list).
2. **Placing a box** with corners `min`..`max`: `translation = (min + max) / 2`,
   `scale = max - min`, rotation identity, `BoxCollider {}`. The default collider (center
   0, half extents 0.5) is the unit cube, so it **matches the visual** at any scale. Never
   give a visible piece a different collider (invisible walls, or sinking into it), and
   never leave a solid-looking piece without one (the player walks through it).
3. **Floor top at y = 0**, covering the play area, 0.5 m thick: translation
   `[0, -0.25, 0]`, scale `[size_x, 0.5, size_z]`.
4. **Keep within x, z -20..20** and below ~10 m.
5. **Spawn area:** keep x, z within 5 m of the origin free of anything solid from y = 0 to
   2 m, with floor under it. The offline client spawns the player at the origin facing -Z;
   online spawns use a ring of radius 1.25 to 4.5 m around it.
6. **Walls around the edge**: there is no kill plane; walking off the floor means falling
   forever.
7. **Reachability:** every raised area needs stairs (rise at most 0.45 m per step, use
   0.3 m) or a jump of at most 1.0 m (use 0.9 m). Stairs are solid boxes from y = 0, each
   one step higher than the last (step `i` is `0.3 * i` m tall).
8. **Rotations:** avoid them; only multiples of 90° about Y keep collision exact.

## 4. Recipes

Each block lists tool calls in order, one JSON object per call:
`{"name": <tool>, "arguments": {...}}` (exactly what goes into an MCP `tools/call`). They
work offline as written, and live on an empty area of a level. Replies are shown after
`->` where useful.

### 4.1 Start: where am I?

```json recipe=start
{"name": "status", "arguments": {}}
```

-> offline: `{"mode": "offline", "entities": 0, "meshes": ["floor_cube/0", ...], ...}`;
live: `{"mode": "live", "app": "client", "status": {"mode": "offline", "read_only": false,
"paused": false, "tick": 1234, "fps": 144.0, "level": "...", "meshes": [...]}}`.
`status.status.mode` is the *game's* network mode: `"online"` means read-only.

To build in a running game, the human starts `cargo run --release -p client -- --remote`;
the MCP server connects when it starts, or call `connect` (`{}` = default port 27016).

### 4.2 Build a room (floor + 4 walls)

A 24 x 24 m room (x, z -12..12), walls 3 m high and 0.5 m thick. One `batch` = one undo.

```json recipe=build_room
{"name": "batch", "arguments": {"commands": [
  {"op": "spawn", "name": "floor", "components": {
    "Transform": {"translation": [0, -0.25, 0], "scale": [24, 0.5, 24]},
    "StaticMesh": {"mesh": "floor_cube/0"}, "BoxCollider": {}}},
  {"op": "spawn", "name": "wall_north", "components": {
    "Transform": {"translation": [0, 1.5, -11.75], "scale": [24, 3, 0.5]},
    "StaticMesh": {"mesh": "wall_cube/0"}, "BoxCollider": {}}},
  {"op": "spawn", "name": "wall_south", "components": {
    "Transform": {"translation": [0, 1.5, 11.75], "scale": [24, 3, 0.5]},
    "StaticMesh": {"mesh": "wall_cube/0"}, "BoxCollider": {}}},
  {"op": "spawn", "name": "wall_west", "components": {
    "Transform": {"translation": [-11.75, 1.5, 0], "scale": [0.5, 3, 23]},
    "StaticMesh": {"mesh": "wall_cube/0"}, "BoxCollider": {}}},
  {"op": "spawn", "name": "wall_east", "components": {
    "Transform": {"translation": [11.75, 1.5, 0], "scale": [0.5, 3, 23]},
    "StaticMesh": {"mesh": "wall_cube/0"}, "BoxCollider": {}}}
]}}
```

-> `{"result": "batch", "results": [{"result": "spawned", "id": 1, "name": "floor"}, ...]}`

### 4.3 A platform reachable by stairs (0.3 m steps)

Platform x 6..10, y 0..1.5, z -10..-6 (far from the spawn area). Five solid steps of
0.3 m rise and 0.5 m depth climb from x = 3.5 to the platform edge at x = 6 (the top step
is level with the platform), 2.5 m wide (z -10..-7.5). Step `i` spans
x `3.5 + 0.5 (i - 1)` .. `+0.5`, y `0` .. `0.3 i`.

```json recipe=platform_with_stairs
{"name": "batch", "arguments": {"commands": [
  {"op": "spawn", "name": "platform", "components": {
    "Transform": {"translation": [8, 0.75, -8], "scale": [4, 1.5, 4]},
    "StaticMesh": {"mesh": "platform_cube/0"}, "BoxCollider": {}}},
  {"op": "spawn", "name": "step_1", "components": {
    "Transform": {"translation": [3.75, 0.15, -8.75], "scale": [0.5, 0.3, 2.5]},
    "StaticMesh": {"mesh": "stairs_cube/0"}, "BoxCollider": {}}},
  {"op": "spawn", "name": "step_2", "components": {
    "Transform": {"translation": [4.25, 0.3, -8.75], "scale": [0.5, 0.6, 2.5]},
    "StaticMesh": {"mesh": "stairs_cube/0"}, "BoxCollider": {}}},
  {"op": "spawn", "name": "step_3", "components": {
    "Transform": {"translation": [4.75, 0.45, -8.75], "scale": [0.5, 0.9, 2.5]},
    "StaticMesh": {"mesh": "stairs_cube/0"}, "BoxCollider": {}}},
  {"op": "spawn", "name": "step_4", "components": {
    "Transform": {"translation": [5.25, 0.6, -8.75], "scale": [0.5, 1.2, 2.5]},
    "StaticMesh": {"mesh": "stairs_cube/0"}, "BoxCollider": {}}},
  {"op": "spawn", "name": "step_5", "components": {
    "Transform": {"translation": [5.75, 0.75, -8.75], "scale": [0.5, 1.5, 2.5]},
    "StaticMesh": {"mesh": "stairs_cube/0"}, "BoxCollider": {}}}
]}}
```

Moving a finished piece later: change only `translation` (and keep its collider default),
e.g. `{"name": "set_field", "arguments": {"entity": "platform", "component": "Transform",
"path": "translation.y", "value": 0.75}}`. Remember that moving a platform does not move
its stairs: move the group in one `batch`.

### 4.4 Recolor

`MaterialOverride` replaces one entity's color (linear RGBA; alpha = how much it replaces
the material's color, 1 = fully, 0 = not at all; a texture still multiplies it). Optional
`roughness` (0 mirror .. 1 matte), `metallic` (0 or 1) and `emissive` (linear RGB glow)
override the material too (`null` = keep). Add it the first time, then change it with
`set_field`; `remove_component` restores the mesh material.

```json recipe=recolor
{"name": "add_component", "arguments": {"entity": "platform", "component": "MaterialOverride", "value": {"base_color": [0.1, 0.5, 0.9, 1]}}}
{"name": "set_field", "arguments": {"entity": "platform", "component": "MaterialOverride", "path": "base_color", "value": [0.9, 0.2, 0.2, 1]}}
```

`add_component` on an entity that already has one fails with `component_exists`: use
`set_field` (one field) or `set_component` (partial object) instead.

### 4.5 Crates, then duplicate a group with `batch`

The short way is the `duplicate` tool (section 4.14): copies with free names, moved by an
offset, one undo step. The long way below spells every copy out: read the originals, then
spawn copies with new names and shifted translations in one `batch`.

```json recipe=duplicate_group
{"name": "batch", "arguments": {"commands": [
  {"op": "spawn", "name": "crate_1", "components": {
    "Transform": {"translation": [-5.5, 0.5, 6.5], "scale": [1, 1, 1]},
    "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {}}},
  {"op": "spawn", "name": "crate_2", "components": {
    "Transform": {"translation": [-4.3, 0.4, 6.4], "scale": [0.8, 0.8, 0.8]},
    "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {}}}
]}}
{"name": "list_entities", "arguments": {"filter": {"name_contains": "crate_"}, "include_values": true}}
{"name": "batch", "arguments": {"commands": [
  {"op": "spawn", "name": "crate_1_copy", "components": {
    "Transform": {"translation": [-5.5, 0.5, 9.5], "scale": [1, 1, 1]},
    "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {}}},
  {"op": "spawn", "name": "crate_2_copy", "components": {
    "Transform": {"translation": [-4.3, 0.4, 9.4], "scale": [0.8, 0.8, 0.8]},
    "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {}}}
]}}
```

The copies are the `list_entities` values with `translation.z + 3` and a `_copy` suffix.
Alternative for big groups: `export_scene {"filter": {...}}`, rename the entities in the
returned document, then `import_scene {"scene": ..., "keep_ids": false}` (one undo step;
names must still be unique).

### 4.6 Verify

```json recipe=verify
{"name": "list_entities", "arguments": {"filter": {"with": ["StaticMesh"], "without": ["BoxCollider"]}}}
{"name": "list_entities", "arguments": {"filter": {"where": [{"component": "Transform", "path": "translation.y", "op": "gt", "value": 5}]}}}
{"name": "get_entity", "arguments": {"entity": "platform"}}
```

The first two should return `"count": 0` (no walk-through pieces, nothing floating high).
Live, also look and read the log:

```json
{"name": "screenshot", "arguments": {}}
{"name": "get_logs", "arguments": {"level": "warn", "lines": 50}}
{"name": "status", "arguments": {}}
```

The screenshot is what the player sees (HUD included). To look elsewhere, move the player:
`pause`, then `set_field` on the player's `MoveState` (`position` = feet, `yaw` in
radians), `step {"ticks": 1}` so the camera follows, `screenshot`, and `play` (or `undo`
the move). `Transform` of the player is overwritten from `MoveState` every tick.

### 4.7 Save, and how a human plays it

```json recipe=save
{"name": "save_scene", "arguments": {"path": "scenes/llm_test.json"}}
```

-> `{"saved": "scenes/llm_test.json", "entities": 15}`. Paths are project-relative `.json`
files inside `scenes/` or `assets/`. Then tell the human:

```sh
LIGHTGO_LEVEL=scenes/llm_test.json cargo run --release -p client
# add `-- --remote` to keep editing it live
```

Scene levels also work online if the server runs with the same `LIGHTGO_LEVEL`. Loading skips saved
`Player` entities and checks every mesh name first. `load_scene {"path": ...}` adds a
file's entities to the current world (one undo step; `keep_ids: false` if its ids are
taken); offline, `"replace": true` starts over from the file.

### 4.8 Tune movement (resource)

```json
{"name": "set_resource", "arguments": {"resource": "MoveConfig", "path": "jump_height", "value": 1.4}}
```

Live it takes effect on the next tick; `undo` restores it. `MoveConfig` is not saved in
scene files, and the limits in section 2 assume the defaults.

### 4.9 Lights and the sky

Lights are entities: `Transform` + one of `DirectionalLight` (sun; `illuminance`, default
8.17), `PointLight` (`intensity`, `range` in m, `radius`) or `SpotLight` (adds
`inner_angle_deg` / `outer_angle_deg`, half angles). Directional and spot lights shine
along the entity's -Z: aim them with `rotation` (pitch -90 = straight down). `color` is
linear RGB `[r, g, b]` (a tint; brightness is the intensity). A point light of intensity
I lights a surface d meters away like I / d² (8 at 1 m = full sunlight; 20-60 for a lamp
lighting a room). Every level has a "Sun" (added on load if it has no directional light).

```json
{"name": "spawn", "arguments": {"name": "Lamp", "components": {"Transform": {"translation": [0, 2.5, -4]}, "PointLight": {"color": [1, 0.8, 0.6], "intensity": 30, "range": 8}}}}
{"name": "spawn", "arguments": {"name": "Spot", "components": {"Transform": {"translation": [3, 5, 0], "rotation": {"yaw_pitch_roll_deg": [0, -90, 0]}}, "SpotLight": {"intensity": 80}}}}
{"name": "set_field", "arguments": {"entity": "Sun", "component": "DirectionalLight", "path": "illuminance", "value": 2}}
{"name": "set_resource", "arguments": {"resource": "Environment", "path": "exposure", "value": 1.0}}
```

The `Environment` resource holds the sky colors (`zenith_color`, `horizon_color`,
`ground_color`), the ambient light (`ambient_sky_color`, `ambient_ground_color`,
`ambient_intensity`), `exposure` (linear; x2 = one stop brighter) and `shadow_samples`
(1..8 shadow rays per light per pixel: smoother soft shadows, slower). Unlike `MoveConfig`
it is saved in scene files. For a night scene: lower the sun's `illuminance`, darken the
sky and ambient colors, and add point lights.

Sky light and exposure (docs/learn/30): `sky_light` (bool, default true) says whether the
sky *lights* the level (the flat ambient outside the GI volume, and the sky that GI probe
rays and reflection rays see when they leave the level). Set it `false` for a closed
indoor level: then only lights, the sun through openings and emissive surfaces light it,
and no sky light leaks in (the sky is still drawn behind windows). `exposure_mode` is
`Manual` (the default: `exposure` always) or `Auto` (eye adaptation: the renderer meters
the image and adapts). Auto settings, all `Environment` fields: `exposure_compensation`
(EV, +1 = twice as bright), `exposure_min_ev` / `exposure_max_ev` (-16..16: how dark /
bright a scene may be and still be corrected; EV 0 = as bright as the default daylight
level, -2 = four times darker; equal = locked; defaults -2 and 1, deliberately modest so
a player in a dark room still sees an enemy in a bright doorway), `exposure_speed_up` /
`exposure_speed_down` (1/s, defaults 3 and 1), `exposure_metering` (`CenterWeighted`,
`Average`), `exposure_low_percent` / `exposure_high_percent` (the histogram window,
defaults 50 and 90). In Auto, `exposure` is the exposure at EV 0. An `ExposureZone`
component (entity `Transform` = center; `half_extents`, `blend_distance` m, `priority`,
`min_ev`, `max_ev`, `compensation`, `enabled`) replaces those three values while the
camera is inside its box, fading over `blend_distance` outside it.

```json
{"name": "set_resource", "arguments": {"resource": "Environment", "value": {"sky_light": false, "exposure_mode": "Auto", "exposure_min_ev": -3.0}}}
{"name": "spawn", "arguments": {"name": "Dark corridor", "components": {"Transform": {"translation": [0, 2, -6]}, "ExposureZone": {"half_extents": [2, 2, 4], "min_ev": -1, "max_ev": -1}}}}
```

The `RenderSettings` resource is a viewer setting (not saved in scenes): `denoiser`
(filter the ray traced lighting; on by default), `atrous_iterations` (0..5 spatial
passes), `temporal_alpha` (0.02..1: weight of the newest frame), `temporal_gradients`
(A-SVGF: moving shadows do not lag; on by default) and `debug_view`
(`Final`, `Noisy`, `Lighting`, `MotionVectors`, `HistoryLength`, `Variance`, `Normals`,
`Depth`, `Gradient`). Use it to check lighting for noise: `set_resource` `debug_view` to `"Noisy"`,
take a `screenshot`, set it back to `"Final"`. It also holds the player's graphics
options: `aa` (`Off`, `Fxaa`, `Smaa`, `Taa`; default `Taa`), `render_scale` (0.5..1:
fraction of the view traced, upscaled by the TAA or a bicubic filter) and `sharpen`
(0..1, CAS sharpening). Example: `set_resource` `RenderSettings` with
`{"aa": "Smaa", "render_scale": 1.0, "sharpen": 0}` (the "Competitive" preset). The game
client saves these three when they change (its `client_settings.json`). `primary`
(`Raster`, the default, or `RayTraced`) picks how each pixel's visible surface is found:
a raster pass or a primary ray. The image is the same (shadows are ray traced in both);
only the GPU cost differs.

Reflections (docs/learn/19): `RenderSettings.reflections` (bool, on in Balanced),
`reflection_cutoff` (0.05..1: surfaces smoother than this trace a reflection ray) and
`reflection_reuse` (0..16, default 4: how many neighbors' reflection rays each pixel also
uses; less grain on mid-rough metals, especially while moving; 0 = off) and
`reflection_bias` (0..0.95, default 0.5: pulls reflection rays toward the mirror
direction; less noise, slightly sharper reflections; 0 = the exact GGX lobe).
`reflected_highlights` (bool, default false) adds the lamps' highlights on metal that is seen
in a reflection: closer to the reference, but noisy.
`debug_view` `"Reflections"` shows the specular signal alone, `"ReflectionHistory"` how
many frames the reflection history averages (red = few, green = many).

Global illumination (bounce light, docs/learn/20): `RenderSettings.gi` (`Ddgi`, the
default, or `Off`), `gi_rays_per_probe` (16..256) and `gi_probes` (true draws the probes
as spheres). `debug_view` `"GiIrradiance"` shows the bounce light alone. Where the probes
go is a `GiVolume` component on an entity (its `Transform` is the center; `half_extents`
in meters, `probe_spacing` 0.25..50 m, at most 8192 probes; `intensity` scales the bounce
on screen). Without any `GiVolume` the renderer fits one around the whole level (2 m
spacing). Add one for a small or indoor level with a denser spacing (1 m), e.g.
`spawn` `{"name": "GI Volume", "components": {"Transform": {"translation": [0, 2, -1.5]},
"GiVolume": {"half_extents": [4, 2, 6.5], "probe_spacing": 1.0}}}`; to check light
leaks, take a screenshot with `debug_view` `"GiIrradiance"`.

### 4.10 Jump pads and teleporters

A gameplay volume is an entity with a `TriggerVolume` (`center`, `half_extents`: a box in
the entity's local space, scaled by its `Transform` like a `BoxCollider`) that players
*overlap* instead of collide with, plus what it does: `JumpPad` (`launch_velocity`, m/s,
replaces the player's velocity) or `Teleporter` (`destination`: the **name** of the exit
entity; `keep_velocity`, `exit_speed`). A visible pad is a flat level piece with the
trigger on top: scale (2, 0.2, 2), trigger `center` (0, 0.75, 0) so it sits just above
the top face.

```json
{"name": "spawn", "arguments": {"name": "Pad", "components": {"Transform": {"translation": [0, 0.1, 0], "scale": [2, 0.2, 2]}, "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {}, "MaterialOverride": {"base_color": [0.1, 0.8, 0.25, 1], "emissive": [0.2, 1.6, 0.5]}, "TriggerVolume": {"center": [0, 0.75, 0], "half_extents": [0.5, 0.5, 0.5]}, "JumpPad": {"launch_velocity": [10.54, 12.65, 0]}}}}
```

`launch_velocity` for "land on a point `target`, peaking `h` m above the pad": with
`g = MoveConfig.gravity` (20 by default), `vy = sqrt(2*g*h)`, flight time
`T = vy/g + sqrt(2*(apex - target_y)/g)` (apex = pad height + h, at least `target_y`),
horizontal velocity = horizontal distance / `T` (per axis). The example above flies from
the origin to (10, 3, 0) with h = 4: vy = 12.65, T = 0.632 + 0.316 = 0.949 s, vx = 10.54.
Straight up `[0, vy, 0]` needs only the first formula (default 12 = about 3.6 m high).

A teleporter pair: two pads, each sending to an exit marker (an entity with just a
`Transform`) next to the *other* pad. The player lands with their feet on the exit's
position facing its **-Z** (aim it with `yaw_pitch_roll_deg`). Put every exit *outside*
all trigger volumes, or the player bounces straight back.

```json
{"name": "batch", "arguments": {"commands": [
  {"op": "spawn", "name": "TeleA", "components": {"Transform": {"translation": [-10, 0.1, 0], "scale": [2, 0.2, 2]}, "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {}, "MaterialOverride": {"base_color": [0.5, 0.15, 0.9, 1], "emissive": [1, 0.3, 1.8]}, "TriggerVolume": {"center": [0, 0.75, 0], "half_extents": [0.5, 0.5, 0.5]}, "Teleporter": {"destination": "TeleB_exit"}}},
  {"op": "spawn", "name": "TeleB", "components": {"Transform": {"translation": [10, 0.1, 0], "scale": [2, 0.2, 2]}, "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {}, "MaterialOverride": {"base_color": [0.5, 0.15, 0.9, 1], "emissive": [1, 0.3, 1.8]}, "TriggerVolume": {"center": [0, 0.75, 0], "half_extents": [0.5, 0.5, 0.5]}, "Teleporter": {"destination": "TeleA_exit"}}},
  {"op": "spawn", "name": "TeleA_exit", "components": {"Transform": {"translation": [-10, 0, 3], "rotation": {"yaw_pitch_roll_deg": [180, 0, 0]}}}},
  {"op": "spawn", "name": "TeleB_exit", "components": {"Transform": {"translation": [10, 0, 3], "rotation": {"yaw_pitch_roll_deg": [180, 0, 0]}}}}
]}}
```

(Exits 3 m beside their pads, facing +Z, away from the pad.) A teleporter whose
`destination` names no entity does nothing (a warning in `get_logs`). Volumes act on the
next tick in play mode. Online, the server and every client build the same volumes from
the same scene file, so pad launches and teleports are predicted without corrections;
change them in the scene file, not on one machine. In the editor: Create > Jump Pad /
Teleporter / Trigger Volume.

### 4.11 Item pickups (health, armor, ammo, weapons)

An item spawner is an entity with a `Transform` and a `Pickup`. The item floats at the
entity's position (put it **0.5 m above the floor**); a player whose box comes within
`radius` m (default 0.6) of it takes it, and it comes back `respawn_secs` later. It needs
no mesh: the game client draws every item itself (a small spinning, bobbing cube tinted
by kind) and hides taken ones. `kind` is one of:

| `kind` | effect |
|---|---|
| `{"Health": {"amount": 25, "overheal": false}}` | +amount health, capped at 100 |
| `{"Health": {"amount": 100, "overheal": true}}` | "mega health": cap 200, excess decays 1/s |
| `{"Armor": {"amount": 50}}` | +amount armor, cap 100; armor absorbs 2/3 of damage |
| `{"Ammo": {"weapon": 0, "amount": 60}}` | reserve rounds: weapon 0 = rifle (max 180), 1 = rocket launcher (max 20) |
| `{"Weapon": {"slot": 1}}` | the rocket launcher (players spawn with the rifle only); ammo if already owned |

An item is not taken by a player it would not help (full health, full armor, full
reserve). At most 64 pickups per level (extra ones are ignored).

```json
{"name": "batch", "arguments": {"commands": [
  {"op": "spawn", "name": "health_west", "components": {"Transform": {"translation": [-9, 0.5, 0]}, "Pickup": {"kind": {"Health": {"amount": 25, "overheal": false}}, "respawn_secs": 20, "radius": 0.6}}},
  {"op": "spawn", "name": "armor_mid", "components": {"Transform": {"translation": [0, 0.5, -8]}, "Pickup": {"kind": {"Armor": {"amount": 50}}, "respawn_secs": 25}}},
  {"op": "spawn", "name": "rocket_launcher", "components": {"Transform": {"translation": [4, 0.5, 15]}, "Pickup": {"kind": {"Weapon": {"slot": 1}}, "respawn_secs": 15}}},
  {"op": "spawn", "name": "rockets", "components": {"Transform": {"translation": [15, 0.5, 15]}, "Pickup": {"kind": {"Ammo": {"weapon": 1, "amount": 5}}, "respawn_secs": 30}}}
]}}
```

Pickup rules run on the dedicated server only (online play); offline play and the
editor's play mode show the items but do not run them. The server and every client
number the items in entity order from the same scene file, so edit the scene file, not
one machine. In the editor: Create > Pickup > (Health, Mega Health, Armor, Rocket
Launcher, Rifle Ammo, Rockets).

### 4.12 Repeated pieces: prefabs (build once, place 8 times, edit once)

A **prefab** is a file (`prefabs/<name>.prefab.json`) holding a small group of entities.
An **instance** places that group in the scene; its entities exist in the world like any
other (ids, names `"<instance>/<member>"`, collision) and are edited the same way. The
scene file stores only *prefab path + placement + overrides* (what differs from the
prefab), so editing the prefab updates every instance and keeps each instance's own
changes. Use one for anything that repeats: pillars, crate stacks, doorways, lamp posts.

- `create_prefab_from_entities`: the **first** entity is the root (prefab space = its
  position and rotation); the entities are replaced by an instance named like the root.
- `instantiate_prefab`: `transform` is the root's world placement.
- Move/rotate an instance by setting the **root's** `Transform`: members follow.
- Change one instance: edit its member entities (`set_field`, `add_component`, ...).
  Those changes are **overrides**; `get_instance` lists them, `revert_override` removes.
- Change **every** instance: edit one, then `apply_overrides_to_prefab` on it.
- `unpack_prefab` turns an instance into plain entities.

Eight pillars along the south wall (x -9..9, z 9), one recolored, then made taller once:

```json recipe=prefab_pillars
{"name": "batch", "arguments": {"commands": [
  {"op": "spawn", "name": "pillar", "components": {
    "Transform": {"translation": [-9, 0.1, 9], "scale": [1, 0.2, 1]},
    "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {}}},
  {"op": "spawn", "name": "shaft", "components": {
    "Transform": {"translation": [-9, 1.5, 9], "scale": [0.5, 2.6, 0.5]},
    "StaticMesh": {"mesh": "wall_cube/0"}, "BoxCollider": {}}}
]}}
{"name": "create_prefab_from_entities", "arguments": {"entities": ["pillar", "shaft"], "path": "prefabs/pillar.prefab.json"}}
{"name": "batch", "arguments": {"commands": [
  {"op": "instantiate_prefab", "prefab": "prefabs/pillar.prefab.json", "name": "pillar_2", "transform": {"translation": [-6.5, 0.1, 9]}},
  {"op": "instantiate_prefab", "prefab": "prefabs/pillar.prefab.json", "name": "pillar_3", "transform": {"translation": [-4, 0.1, 9]}},
  {"op": "instantiate_prefab", "prefab": "prefabs/pillar.prefab.json", "name": "pillar_4", "transform": {"translation": [-1.5, 0.1, 9]}},
  {"op": "instantiate_prefab", "prefab": "prefabs/pillar.prefab.json", "name": "pillar_5", "transform": {"translation": [1.5, 0.1, 9]}},
  {"op": "instantiate_prefab", "prefab": "prefabs/pillar.prefab.json", "name": "pillar_6", "transform": {"translation": [4, 0.1, 9]}},
  {"op": "instantiate_prefab", "prefab": "prefabs/pillar.prefab.json", "name": "pillar_7", "transform": {"translation": [6.5, 0.1, 9]}},
  {"op": "instantiate_prefab", "prefab": "prefabs/pillar.prefab.json", "name": "pillar_8", "transform": {"translation": [9, 0.1, 9]}}
]}}
{"name": "add_component", "arguments": {"entity": "pillar_4/shaft", "component": "MaterialOverride", "value": {"base_color": [0.8, 0.2, 0.2, 1]}}}
{"name": "batch", "arguments": {"commands": [
  {"op": "set_field", "entity": "pillar/shaft", "component": "Transform", "path": "scale.y", "value": 3.4},
  {"op": "set_field", "entity": "pillar/shaft", "component": "Transform", "path": "translation.y", "value": 1.9}
]}}
{"name": "apply_overrides_to_prefab", "arguments": {"entity": "pillar"}}
{"name": "get_instance", "arguments": {"entity": "pillar_4"}}
{"name": "save_scene", "arguments": {"path": "scenes/llm_prefabs.json"}}
```

-> every shaft is now 3.4 m tall; `get_instance` on `pillar_4` still lists its
`MaterialOverride` (an added component). The saved scene holds 8 `instances` entries, not
16 entities. Tools always show and take **world** values (`set_field` above moved the
shaft to world y 1.9); the prefab file stores them relative to the root. Prefabs can
contain instances of other prefabs (a "gate" made of two pillars); a prefab cannot contain itself.

### 4.13 Package the game for players

Packaging builds the game in release (minutes), so it is a background job: start it, then
poll. It works offline (no live app needed) on the project folder the server runs in
(`LIGHTGO_PROJECT_ROOT`).

```json
{"name": "package_game", "arguments": {"server": true, "archive": "zip"}}
{"name": "package_status", "arguments": {"job": 1, "wait_secs": 30}}
```

-> `package_game` answers `{"job": 1, "state": "running"}` at once. Repeat
`package_status` until `state` is `"done"` (`folder`, `files`, `bytes`, `archive`,
`warnings`) or `"failed"` (`error`, `log_tail`). Each warning names a scene file and a
file it references that does not exist: fix it and package again. Only files the scenes
reference ship; `all_assets: true` ships everything. One job at a time; `out` (default
`dist`) must be inside the project. Background: `docs/learn/26-packaging.md`.

### 4.14 Several entities at once: duplicate, move as a group, show the user

`duplicate` copies any number of entities in one undo step (names become `crate_1_2`,
...; prefab instances stay instances, overrides included) and returns the new ids.
`transform_entities` moves / rotates / scales a group around a pivot exactly like the
editor's gizmo on a multi-selection (one undo step; instance roots carry their members).
In the live editor, `select_entities` highlights what you changed so the human sees it,
and `get_selection` tells you what *they* selected ("make these taller").

```json
{"name": "duplicate", "arguments": {"entities": ["crate_1", "crate_2"], "offset": [0, 0, 3]}}
{"name": "transform_entities", "arguments": {"entities": ["crate_1_2", "crate_2_2"],
  "rotate": {"yaw_pitch_roll_deg": [45, 0, 0]}, "pivot": "center"}}
{"name": "transform_entities", "arguments": {"entities": ["crate_1_2", "crate_2_2"],
  "translate": [0, 0, 1], "scale": [1, 1.5, 1], "pivot": "individual"}}
{"name": "select_entities", "arguments": {"ids": [<the ids duplicate returned>]}}
{"name": "get_selection", "arguments": {}}
```

`pivot`: `"center"` (middle of the group's origins, default), `"first"` (the first entity
listed), `"individual"` (each entity around itself) or a point `[x, y, z]`. Order inside
one call: scale, rotate, translate.

Editing a prefab file directly (live editor): `open_prefab {"path":
"prefabs/pillar.prefab.json"}` swaps the editor to the prefab's own entities (prefab space,
root first, own undo history); every command now edits the prefab. `close_prefab {"save":
true}` writes the file and rebuilds every instance in the scene (one scene undo step);
`save: false` drops the edits. `status` shows `prefab_open` while one is open.

## 5. Troubleshooting

Tool failures come back as `error (<kind>): <message>`; the message says what would be
valid. Nothing changed when a call fails.

| kind | cause | fix |
|---|---|---|
| `entity_not_found` | wrong id or name | use the suggested name ("did you mean"), or `list_entities` |
| `name_taken` | names are unique | pick another name, or `rename` the old entity |
| `missing_component` | the entity lacks that component | `add_component` |
| `component_exists` | `add_component` on an existing one | `set_field` / `set_component` |
| `unknown_component` | not a registered type | names in `list_component_types` / catalog (`Name` is not a component: use the `name` argument or `rename`) |
| `invalid_value` | wrong type, out of range, read-only field, unknown field | follow the message; `describe_type` shows the schema |
| `rejected` | the app refused the result, e.g. `StaticMesh` names an unknown mesh | use a listed mesh name; the edit was rolled back |
| `batch_failed` | command `index` of the batch failed | fix that command; the whole batch was rolled back |
| `read_only` | the live client is online (server-authoritative) | inspect only; edit with an offline client |
| `no_live_app`, `not_connected` | `screenshot`/`pause`/... need a running app | human runs `cargo run --release -p client -- --remote`; then `connect` |
| `connection_lost` | the app quit | now offline; `connect` again once it runs |
| `path_not_allowed` | scene path outside `scenes/`/`assets/` or not `.json` | e.g. `scenes/my_level.json` |
| `id_taken` / "already exists" on `load_scene` | the file's ids are in use | `keep_ids: false`, or offline `replace: true` |
| `not_paused` | `step` while running | `pause` first |
| "is part of a prefab instance" | `create_prefab_from_entities` on an instance's members | pass the instance root (it nests the prefab), or `unpack_prefab` first |
| "prefab cycle" | a prefab would contain itself | nest a different prefab |
| `nothing_to_undo` | history empty (after `replace` loads too) | nothing to revert |
| screenshot timeout | the game window is minimized (nothing renders) | ask the human to restore the window |

Level symptoms:

- **Player falls through a piece:** it has no `BoxCollider`, or the collider was changed.
  `list_entities {"filter": {"with": ["StaticMesh"], "without": ["BoxCollider"]}}`.
- **Invisible wall:** an entity with `BoxCollider` but no `StaticMesh`, or a collider
  larger than its mesh.
- **Stuck or falling at start:** something solid within 5 m of the origin, or no floor
  with its top at y = 0 under the origin.
- **Cannot climb:** a step higher than 0.45 m or a ledge higher than 1.0 m; insert steps.
- **Dark area:** it is under a roof (only the sun lights the level).
- **Piece in the wrong place:** remember translation is the box *center*; a 3 m wall on
  the floor has `translation.y = 1.5`.
- **Changes vanished after restart:** offline edits live in memory until `save_scene`;
  live edits live in the running game until `save_scene`.

## 6. Limits

- Only the preloaded meshes (section 3); no new meshes, textures or materials beyond the
  per-entity color.
- Collision: axis-aligned boxes for player movement; no physics for objects, no slopes.
- Online clients are read-only; editing the server's level is not supported.
- Scene files hold entities only (no resources); online, server and client must load the same scene file.
- No lights, sky or camera tools; the camera is the player's eyes.
- `pause`/`step` freeze the whole simulation, the player included.
