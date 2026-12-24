# 11 — The editor (egui on Vulkan, one undo stack for humans and LLMs)

Pages 09 and 10 made every change to a level a **command** (JSON, undoable), and let an LLM
send commands to a running app. This page adds the tool for humans: `apps/editor`, a
separate binary with panels, a ray-traced viewport, a gizmo and play mode. It runs the
*same* commands, and it hosts the same remote endpoint, so a person and an LLM can edit one
scene at the same time, with one undo history.

```text
                     ┌──────────────── apps/editor ────────────────┐
  mouse/keyboard ──> │ egui UI (immediate mode)                    │
                     │   inspector / hierarchy / gizmo / menus     │
                     │          │ Command                          │
                     │          ▼                                  │
  lightgo-mcp ─TCP─> │ lg_remote ──Command──> History ──> World    │──> lg_render
  (LLM tools)        │                 (one, shared)  (edit / play)│    (trace + egui)
                     └─────────────────────────────────────────────┘
```

Run it:

```sh
cargo run --release -p editor                          # the test level
cargo run --release -p editor -- scenes/my_level.json  # a scene file
```

Controls: hold the right mouse button + WASD/QE to fly (wheel = speed), left click to
select, W / E / R for the move / rotate / scale gizmo, X for world/local space, drag a
handle (Ctrl snaps, Esc cancels), F to focus, Ctrl+Z / Ctrl+Y, Ctrl+S, Ctrl+D, Del, Ctrl+P
to play. Help > Controls lists them all. While playing, the game's keys apply, with the
player's key bindings (docs/learn/33).

## 1. Why a separate binary

The game client should be small and fast to start, and it must not ship editor code (a
cheater does not need a gizmo). The editor needs things the game never does: a GUI toolkit,
file dialogs, picking. So it is its own app that **shares every engine crate**: the same
renderer draws the level from the same ECS entities (`StaticMesh` + `Transform`), the same
reflection describes components, the same `lg_command` changes them. Nothing is
duplicated, and anything the editor can do, a remote tool can do too.

## 2. Immediate-mode GUI (egui)

There are two families of GUI toolkits:

- **Retained mode** (Qt, the browser DOM, Unity's UI Toolkit): you build a tree of widget
  objects once, keep it, and update it when your data changes. Every change needs wiring
  ("the transform changed, refresh the inspector") and the tree and your data can drift
  apart.
- **Immediate mode** (Dear ImGui, egui): you describe the whole UI *every frame*, straight
  from your data, and handle input in the same line:

  ```rust
  if ui.button("Delete").clicked() {
      doc.execute(&Command::Despawn { entity })?;
  }
  ui.add(egui::DragValue::new(&mut x).speed(0.05));
  ```

  There are no widget objects to keep in sync: the inspector reads the World every frame,
  so it is **always current, whoever changed it**: the user, undo, or an LLM through MCP.
  That is the requirement "the UI refreshes on any change regardless of source", for free.

egui still remembers a little between frames (which header is open, scroll positions,
which text field has focus), keyed by widget ids. Our own between-frame state is equally
small: `InspectorState`, `HierarchyState`, the selection, the gizmo drag.

The cost: the UI is rebuilt 60+ times a second. For an editor that is a fraction of a
millisecond. (egui only *tessellates* to triangles; drawing them is our job, section 3.)

## 3. Drawing egui with our own Vulkan painter

egui does not draw anything itself. Every frame it hands back:

1. **Textures delta**: images to create or update (the font atlas, color-picker
   gradients) and textures to free. Updates can be *partial* (new glyphs are patched into
   a corner of the font atlas).
2. **Clipped primitives**: triangle meshes (position in points, UV, color), each with a
   **clip rectangle** (a scroll area must not draw outside itself).

`lg_render` (feature `egui`) turns these into Vulkan work, in `egui_pass.rs` and the pure,
unit-tested logic in `egui_textures.rs`:

- **Textures**: one `R8G8B8A8_UNORM` image per egui texture, plus a descriptor set
  (image + sampler). Uploads are copied into a staging buffer and recorded at the start of
  the next frame's command buffer: barrier to `TRANSFER_DST`, copy (only the patched
  region), barrier to `SHADER_READ_ONLY`.
- **Frees are deferred.** egui says "free texture 3" while a previous frame that samples it
  may still be on the GPU. Destroying it now would be a use-after-free on the GPU (the
  validation layer reports it). So the image goes into a **retire queue** for its frame
  slot, and is destroyed after that slot's fence has signaled (two frames later): the same
  rule as every other per-frame resource (page 01). Old staging buffers retire the same way.
- **Meshes**: all vertices and indices of the frame go into one vertex and one index buffer
  per frame slot (CPU-writable, grown when needed). One `vkCmdDrawIndexed` per egui mesh,
  each with its own **scissor** (the clip rect, converted from points to pixels and
  clamped to the screen) and its own texture.
- **The pass** runs after the ray tracing and the HUD overlay, onto the swapchain image
  with dynamic rendering, and blends with `ONE, ONE_MINUS_SRC_ALPHA`.

### Colors: premultiplied, gamma space, onto an sRGB target

Page 08 explained that our swapchain is `B8G8R8A8_SRGB`: the hardware encodes linear
values to sRGB on write and blends in linear light. egui's colors are different in two
ways:

- **Premultiplied alpha**: a 50% transparent white is stored as `(0.5, 0.5, 0.5, 0.5)`, not
  `(1, 1, 1, 0.5)`. Hence the blend `src * 1 + dst * (1 - src_alpha)`. With the usual
  `SRC_ALPHA` factor the color would be multiplied by alpha twice: dark fringes around
  text.
- **Gamma space**: egui picks its colors as sRGB values (`#1b1b1b` is a dark grey in an
  image editor). Written raw into an sRGB image they would be "encoded" a second time and
  come out too bright. So the fragment shader converts the color to linear
  (`output_linear` push constant, set because the target is `_SRGB`). The hardware then
  encodes it back, and the panel looks exactly like egui intends. (Blending happens in
  linear light, so translucent egui windows look a little different from egui on a
  gamma-space target: a known, accepted difference.)

### Input: who owns the mouse?

`lg_platform` passes every raw winit event to the app (`App::raw_window_event`), and the
editor feeds them to `egui-winit` (`EguiInput`), which translates them to egui input
(and handles clipboard and cursor icons). Both egui and our own `InputState` see every
event. The editor decides who acts on them:

- Keyboard shortcuts and fly-camera keys only work when
  `ctx.egui_wants_keyboard_input()` is false (no text field is focused): typing "wasd"
  into the name field must not fly the camera, and Ctrl+Z in a text field undoes typing.
- The viewport is an egui widget too (`allocate_rect` with `Sense::click_and_drag`). A
  click is a viewport click only if egui says the viewport got it, so clicks on a popup
  menu over the view never select an entity behind it.

## 4. The viewport: rendering into a rectangle

The 3D view is the central panel, not the whole window. `FrameParams::viewport` tells the
renderer which pixel rectangle it is. The ray tracing compute shader traces only that many
pixels (`render_size` push constant), the blit copies them into that rectangle of the
swapchain image, the rest is cleared, and egui draws the panels around it. The camera's
aspect ratio is the rectangle's, so nothing is stretched.

### Picking: a ray from the mouse

To select what you click, turn the mouse position into a ray, the same way the shader
makes one ray per pixel:

```text
 mouse (points) ──> NDC (-1..1) ──> camera space: (x * tan(fov/2) * aspect, -y * tan(fov/2), -1)
                                ──> rotate by the camera: world-space direction
```

Then test it against every entity's box. The **slab test** clips the ray against the
three pairs of parallel planes of an axis-aligned box. It hits if the intervals overlap.
Entities use their `BoxCollider` (in world space), or the mesh's bounds if they have no
collider. The nearest hit wins. This is a CPU test with no GPU readback, enough for
hundreds of entities. (A large scene would use the TLAS or a BVH.)

### The gizmo: move, rotate, scale

Handles drawn by egui's painter over the image (X red, Y green, Z blue), always on top:
a gizmo hidden behind the thing it moves would be useless. To keep them the same size on
screen however far the object is, their world size is `distance * 0.18`. W / E / R (or
the toolbar) switch between **move** (arrows), **rotate** (rings) and **scale** (lines
with cube tips, plus a center square). The math is pure functions in `gizmo.rs`, tested
with the real camera projection.

**Move.** Dragging an arrow moves the entity **along that axis only**. Each frame we have
the mouse ray and the axis line through the object. The new position is the **closest
point on the axis to the mouse ray** (closest points between two lines, a 2x2 linear
solve). We remember where on the axis the drag started (`grab_t`), so the object does not
jump to the cursor: it moves by the difference. If the axis points straight at the camera
the solve is ill-conditioned, so the drag stops following until it is usable again.

**Rotate: the angle between two screen vectors.** Each axis has a ring, the circle around
the object in the plane perpendicular to that axis, projected to the screen. Grab a ring
and move the mouse *around* the object's projected center `c`. Two vectors from `c`: to
where the drag started (`a`) and to the cursor now (`b`). The angle between them:

```text
angle = atan2(a.x b.y - a.y b.x,  a.x b.x + a.y b.y)
              (2D cross: ~ sin)   (dot: ~ cos)
```

`atan2(sin-ish, cos-ish)` gives a *signed* angle in (-180°, 180°], unlike `acos(dot)`,
which forgets the direction. The editor adds up the small angle of each frame, so you can
spin more than one full turn. Then the sign: screen y points down, so a positive angle is
clockwise on screen. Look at an axis from its tip and a positive (right-handed) rotation
about it goes *counter*-clockwise; look from behind and it goes clockwise. So the angle
is negated when the axis points towards the camera. The new rotation is
`Quat::from_axis_angle(axis, angle) * start`.

The far half of each ring is drawn faint and cannot be grabbed, so where two rings cross
on screen you get the one in front. A tilted ring is an ellipse on screen, and the angle
swept on an ellipse is not exactly the 3D angle (a full turn is still a full turn); for
exact values hold Ctrl (15° steps) or type into the inspector. A ring seen exactly edge-on
is a line through the center: rotate it from another viewpoint.

**Scale: along a local axis.** A `Transform` scales first, in the object's own frame
(`world = T * R * S * local`), so `scale.x` always stretches along the object's *own* X
axis, wherever rotation turned it. That is why the scale handles always follow the local
axes. Dragging a cube reuses the move math on that local axis line: grabbed at distance
`t0` from the center, now at `t`, the scale becomes `start * t / t0` (drag the tip twice
as far out: twice the size). It stops at 0.01: through the center it would turn negative
and mirror the object. The center square scales all three axes by `2^(pixels right-and-up
/ 120)`; exponential, so a given mouse move feels the same at any size and never reaches
zero.

Because `BoxCollider` is in local space too (`center`, `half_extents` before the
Transform), scaling an entity scales its collision box with it; there is nothing to
update. Rotation is different: the collision world only has axis-aligned boxes, so a
rotated collider becomes the axis-aligned box *around* the rotated box (exact for 90°
turns, too fat in between). The selection outline shows exactly that box; the component's
docs (inspector tooltip) say so too.

**World vs local space** (X, or the toolbar button). World: the handles are the world
axes. Local: the object's rotated axes, `rotation * X` and so on. For moving, only the
line changes. For rotating, one formula serves both: rotating about a *world* axis `a` is
`q' = R(a, θ) q`; about the object's *local* axis `e` it is `q' = q R(e, θ)`, and because
`q R(e, θ) q⁻¹ = R(q e, θ)` (a rotation seen from a rotated frame is a rotation about the
rotated axis), that is `R(q e, θ) q`: the same pre-multiplication, with the local axis as
it points in the world. Scale ignores the toggle (always local, see above).

**Snapping** (hold Ctrl): world-space moves round the coordinate to the grid; local-space
moves round the *distance* moved (a rotated object has no grid of its own); rotation
rounds the angle turned; scale rounds the scale value (cube) or the multiplier (center).
The steps (0.5 m, 15°, 0.1 by default) are set in View > Snapping and saved to
`editor_settings.json` in the user's config folder (`%APPDATA%\LightGo` on Windows,
`~/.config/lightgo` on Linux): a personal preference, not part of a level.

**Escape cancels a drag.** A drag is one merged undo step (next section). Cancelling must
leave *no* trace, so it is not an undo (that would put the drag on the redo stack):
`History::cancel_merge` applies the open step's revert command and drops the step. While
dragging, the cursor position used for the math is clamped to the viewport, so dragging
off the window or over a panel cannot throw the object kilometers away; the cursor shows
a grab hand over handles and while dragging.

## 5. Every edit is a command, and a drag is one undo step

The inspector never writes into the World. It returns *actions* (`SetField { component,
path, value }`, `AddComponent`, `RemoveComponent`, `Rename`), and the editor turns each
into a `Command` and runs it through the `History`. One code path, the same validation as
remote commands (a `StaticMesh` must name a loaded mesh, or the change is rolled back),
and undo for everything.

One problem: dragging a number from 1.0 to 3.0 produces ~60 `set_field` commands. Undo
should revert the drag, not one sixtieth of it. `History::execute_merge` solves it:

- the first merged command pushes an **open** step;
- the next merged command for the **same target** (same entity, component and field)
  updates the open step's "op" but keeps its original "revert" (the value before the
  drag);
- the step is **closed** by `end_merge()` (the editor calls it when no mouse button is
  down), or by any other command, undo or redo.

The gizmo, every DragValue and the color pickers use it. Text fields commit once, on Enter
or when they lose focus.

### One history for the human and the LLM

The editor hosts the remote endpoint (port 27016, on by default) and calls
`endpoint.pump_with_history(world, &mut history, hooks)` with **its own** `History`. So
there is one undo stack:

- the LLM moves a crate (`set_field` via MCP); the inspector shows the new value on the
  next frame (immediate mode); Ctrl+Z moves it back;
- the human drags a crate; the LLM's `undo` tool moves it back.

The editor listens to the history's change events, whoever caused them. If the selected
entity was despawned it drops the selection, and any change marks the scene dirty (`*` in
the title).

## 6. Play mode

Play runs the actual game (the same `lg_engine` App, level collision, `MovementPlugin`,
the same input mapping as the client) on the level being edited. Stop must put
everything back **exactly**.

The simple way would be to save the scene, let the game run in the edit world, then wipe
and reload on Stop. Anything not round-tripped by the save would be lost or would leak.
We do the reverse: **the game never touches the edit world.** Play builds a *new* World
from the edit world's scene export (minus any saved `Player`), copies the reflected
resources (e.g. a tuned `MoveConfig`), spawns a player, and runs there. Stop drops that
World. The edit world is restored exactly by construction, and a test checks it anyway
(the export before and after a play session that walks, despawns and edits must be
identical).

While playing:

- the toolbar is tinted and says that edits are discarded;
- the inspector and MCP edit the *play* world (useful to tweak and watch), through a
  **fresh** history. The edit history is stashed and comes back on Stop, so Ctrl+Z after
  Stop never tries to undo something that happened in the discarded world;
- click the view to control the player (the mouse is captured; Esc releases it);
- MCP `pause` / `step` / `play` control the simulation. `play` while editing enters play
  mode, `stop` leaves it (the same code path as the Stop button; `status` reports
  `is_playing`). `stop` is a `RemoteHost` hook with an "unsupported" default, so the game
  client, which has no edit world to go back to, simply refuses it.

## 7. Files

File > New / Open / Save / Save As use scene files (page 09), with the same folder rules
as the MCP tools (`ScenePaths`: only `scenes/` and `assets/` under the project root, no
`..`). Open and New are **undoable**: they run as one batch command (despawn everything +
import the scene with its ids), so Ctrl+Z after an accidental Open brings your work back.

## 8. Testing an editor without clicking

Most of the editor is pure functions that tests call directly: the inspector's
value-to-command mapping, merge/undo, ray picking, the gizmo math (move/rotate/scale,
snapping, local/world, one undo step per drag, Escape cancel), the egui
texture-delta planning, and play/stop restore. The rest is checked by running the real
binary with environment variables:

```sh
LIGHTGO_SMOKE_TEST_SECS=6 LIGHTGO_EDITOR_SELECT=crate_a \
LIGHTGO_SCREENSHOT=target/screenshots/editor.png cargo run -p editor
```

`LIGHTGO_EDITOR_PLAY=1` starts play mode; `LIGHTGO_EDITOR_GIZMO=rotate` (or `scale`,
`translate`) and `LIGHTGO_EDITOR_SPACE=local` pick the gizmo for a screenshot. And a script can drive `lightgo-mcp` over stdio
while the editor runs: that is how the "LLM edits, inspector updates" screenshot was made.

## 9. Not done yet

Multi-selection, an entity hierarchy with parents, a real file
dialog, adding *new* meshes at runtime (only meshes loaded at startup can be used), and
undo of play-mode edits after Stop (by design they are gone).

## Later: multi-select, asset browser, prefab isolation, plugins

Milestone C1 added multi-selection, the asset browser, editing prefabs in isolation,
editor plugins and saved layouts: see `docs/learn/25-editor-for-makers.md`.
