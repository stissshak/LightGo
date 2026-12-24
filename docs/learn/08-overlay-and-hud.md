# 08: Overlay and HUD (the engine's first rasterizer)

Everything LightGo drew so far came out of one compute shader shooting rays. A HUD
(crosshair, health, ammo, kill feed) is a different kind of picture: flat shapes and text
in screen pixels, drawn *on top* of the 3D frame. Rays would be silly for that. This is
exactly the job GPUs were built for: **rasterization**.

Code map:

| File | What it does |
|---|---|
| `crates/lg_render/src/overlay.rs` | Public CPU API: `Overlay`, `Color`, `Anchor`, `text_size` |
| `crates/lg_render/src/font.rs` | The built-in 8x8 bitmap font and its atlas texture |
| `crates/lg_render/src/overlay_pass.rs` | Graphics pipeline, atlas upload, sampler, vertex buffers, draw |
| `shaders/overlay.vert`, `shaders/overlay.frag` | The two shaders |
| `crates/lg_render/src/renderer.rs` | Where the pass sits in the frame (`ImageState`, `record_transition`) |
| `crates/lg_client/src/hud.rs` | The game's HUD built with the API (`HudState`, `build_overlay`) |

## 1. Immediate-mode UI

Each frame the caller builds a fresh `Overlay` and passes it in `FrameParams::overlay`:

```rust
let mut o = Overlay::new(width, height);           // renderer.surface_size()
o.rect(Vec2::new(10.0, 10.0), Vec2::new(100.0, 20.0), Color::BLACK.with_alpha(0.5));
o.text(Vec2::new(14.0, 16.0), "Hello", 1, Color::WHITE);
let pos = o.anchored(Anchor::BottomRight, text_size("23 / 90", 3), Vec2::splat(16.0));
o.text_shadowed(pos, "23 / 90", 3, Color::WHITE);
renderer.render_frame(&FrameParams { overlay: Some(&o), ..FrameParams::new(cam, fov) })?;
```

Nothing persists between frames: no widget objects, no "remove label" calls. To hide
something, don't add it. This is called **immediate mode** (Dear ImGui made it famous);
the opposite, **retained mode**, is the DOM or Qt widget trees. For a HUD that changes
every frame anyway, immediate mode is the simplest thing that works, and the whole HUD is
a pure function of game data, easy to unit test (`hud.rs` tests check positions without
a GPU).

Coordinates are pixels, origin top-left, +y down. `Anchor::place` computes the top-left
corner of a box attached to a corner/edge/center, moved inward by a margin, and **rounds
to whole pixels**: see section 4 for why that matters.

Primitives: `rect`, `rect_outline` (drawn inside the box), `line` (any angle, with
thickness), `text` / `text_shadowed` / `text_anchored`. They are drawn in the order added
(later shapes on top). That is the **painter's algorithm**: no depth buffer needed.

## 2. Everything is a textured quad

The overlay pass knows only one thing: triangles with a position, a texture coordinate
and a color (`OverlayVertex`, 32 bytes). A glyph is a quad whose texture coordinates cover
its cell of the font atlas. A rectangle or a line is a quad whose texture coordinates all
point at a fully inked cell (`font::solid_uv`). The fragment shader does

```glsl
float coverage = texture(u_atlas, v_uv).r;      // 1 = ink, 0 = none
out_color = vec4(v_color.rgb, v_color.a * coverage);
```

so text and shapes go through the same pipeline in one draw call. A quad is two
triangles, six vertices (no index buffer: 6 x 32 bytes per quad is nothing).

## 3. Rasterization and the graphics pipeline

Ray tracing asks "for each pixel, which triangle?"; rasterization asks "for each triangle,
which pixels?" The hardware answers that second question incredibly fast; we only supply
two programs:

```
vertex buffer -> [vertex shader] -> triangle assembly -> rasterizer -> [fragment shader] -> blending -> image
                  per vertex         (fixed)              (fixed)        per pixel            (fixed)
```

- **Vertex shader** (`overlay.vert`): pixels to *normalized device coordinates* (NDC),
  `ndc = pos / screen_size * 2 - 1`. Vulkan's NDC has (-1, -1) at the **top-left** with
  +y **down**, the same as screen pixels, so no flip. (OpenGL's NDC has +y up; ported
  code often flips here, and in Vulkan that draws the HUD upside down.)
- **Fragment shader** (`overlay.frag`): one invocation per covered pixel, returns a color.

Everything between them is **fixed-function state** baked into the pipeline object at
creation (`create_pipeline` in `overlay_pass.rs`): vertex layout (3 attributes at offsets
0, 8, 16, stride 32), triangle list, no culling (a line drawn right-to-left flips its
winding), one sample per pixel, the blend equation, the attachment format. Creating a
pipeline compiles all of it into GPU code, so it happens once. Two pieces are **dynamic
state** instead, set while recording: the viewport and scissor, so a window resize does
not need a new pipeline.

### Push constants

The vertex shader needs the screen size. That's 8 bytes that change only on resize: a
perfect fit for **push constants**, a tiny block of data (Vulkan guarantees 128 bytes)
written straight into the command buffer with `vkCmdPushConstants`. No buffer, no
descriptor. Both stages declare the same block (`screen_size`, `encode_srgb`), so the
single push constant range is visible to `VERTEX | FRAGMENT`.

### Dynamic rendering

Old-style Vulkan needs a `VkRenderPass` and a `VkFramebuffer` per swapchain image before
it can draw anything. Vulkan 1.3's **dynamic rendering** (`vkCmdBeginRendering`) replaces
both: at record time you say "draw into this image view, load its contents, store the
result". The pipeline only needs the attachment *format* up front
(`PipelineRenderingCreateInfo`). The overlay uses `loadOp = LOAD` (keep the ray traced
frame underneath; `CLEAR` would erase it) and `storeOp = STORE` (keep our result).

If a new swapchain ever had a different format, `OverlayPass::set_color_format` rebuilds
the pipeline (only during swapchain recreation, while the device is idle).

### Blending

With blending on, the hardware combines our fragment (`src`) with the pixel already in
the image (`dst`):

```
rgb = src.rgb * src.a + dst.rgb * (1 - src.a)      // "over": SRC_ALPHA, ONE_MINUS_SRC_ALPHA
a   = dst.a                                        // ZERO, ONE: keep it (window is opaque)
```

Blending *reads* the attachment, which matters for synchronization (section 6).

## 4. The font, and why it is crisp

`font.rs` embeds `font8x8_basic` by Daniel Hepper (public domain, derived from the IBM PC
BIOS font): 95 printable ASCII characters (32-126), 8 bytes each, one byte per row, bit 0
= leftmost pixel. At startup they are unpacked into a 128 x 48 **atlas** (16 x 6 cells of
8 x 8), uploaded once as an `R8_UNORM` texture (one byte per texel: 255 ink, 0 none).
Anything outside ASCII 32-126 (accents, the em dash, tabs) draws as `?`.

A texture is read through a **sampler**, which says *how*: we use `NEAREST` filtering
(take the single closest texel). `LINEAR` would blend neighbouring texels and blur the
font. Text stays perfectly sharp when

- its scale is an **integer** (each font pixel becomes a 2x2, 3x3... block), and
- its position is on **whole pixels** (`Overlay::text` rounds it),

because then every screen pixel's center falls in exactly one texel. The HUD's UI scale is
an integer too (`ui_scale`: 1 below 1080p, 2 at 1080p, 4 at 4K).

The atlas is uploaded with a staging buffer and two barriers: `UNDEFINED ->
TRANSFER_DST` before the copy, then `TRANSFER_DST -> SHADER_READ_ONLY_OPTIMAL` with
`dst = FRAGMENT_SHADER / SHADER_SAMPLED_READ`. That second barrier also covers every
later frame's draw: a barrier orders all commands submitted *later on the same queue*,
not just those in its own command buffer.

## 5. Colors: sRGB in, sRGB out

The API takes colors the way designers write them: **sRGB-encoded** (`Color::rgb(0.5,
0.5, 0.5)` is `#808080`). The swapchain format is `B8G8R8A8_SRGB`, which means the
hardware applies the linear -> sRGB curve **on every write**, and also **blends in linear
space** (it decodes `dst`, blends, re-encodes). So the GPU must be handed **linear**
values. `Color::to_linear` decodes rgb on the CPU (`srgb_to_linear`, the exact inverse
of the hardware's curve; the test round-trips all 256 byte values). Alpha is a mixing
weight, not a brightness, so it is not decoded.

Result: an opaque color shows up as exactly the byte value asked for. Checked in the
screenshot: the health bar asks for sRGB (0.56, 0.85, 0.20) and the PNG pixel is
(143, 217, 51) = (0.56, 0.85, 0.20) x 255.

Two consequences worth knowing:

- **Translucent colors blend in linear light.** A 50% black panel over a white wall gives
  linear 0.5, which displays as sRGB ~0.73 (lighter than the 0.5 grey an image editor
  that blends in sRGB space would show). It is physically correct but makes dark
  overlays look weaker than in Photoshop; pick a higher alpha if a panel looks washed out.
- **The overlay is drawn after tonemapping**, straight into the swapchain image. Its
  colors don't go through exposure or ACES, so white is white. (Drawing it into the
  RGBA16F storage image before the blit would have tonemapped the HUD too.)

If the surface had no sRGB format (the swapchain code warns), the hardware would not
encode, so the fragment shader encodes itself (`encode_srgb` push constant).

## 6. Where the pass sits in the frame, and its barriers

```
TLAS build -> compute trace -> storage image
blit storage -> swapchain            (swapchain image: UNDEFINED -> TRANSFER_DST)
barrier: TRANSFER_DST -> COLOR_ATTACHMENT_OPTIMAL
         src BLIT / TRANSFER_WRITE  ->  dst COLOR_ATTACHMENT_OUTPUT / COLOR_ATTACHMENT_READ|WRITE
overlay: vkCmdBeginRendering (LOAD/STORE), draw N vertices, vkCmdEndRendering
[screenshot: COLOR_ATTACHMENT -> TRANSFER_SRC, copy swapchain image -> host buffer]
barrier: -> PRESENT_SRC_KHR
```

The renderer tracks the swapchain image's state (`ImageState`: layout + last stage +
last access) and `record_transition` turns "from state A to state B" into one barrier,
because the chain now has optional steps (overlay only if non-empty, screenshot only when
requested). Rules it encodes:

- The dst access includes `COLOR_ATTACHMENT_READ`: blending reads the blit's pixels, a
  read-after-write that needs the blit's writes made visible.
- Only *writes* go in the src access mask. After a read (the screenshot copy), the next
  layout transition just needs an execution dependency (write-after-read).
- The swapchain image becomes `COLOR_ATTACHMENT` usage again (it has always been created
  with it; the overlay is its first user).

The sync validation layer (`VK_KHRONOS_VALIDATION_VALIDATE_SYNC=true`) checks exactly
these. Experiment: in `record_transition`, set `src_access` to `NONE` and run the client:
it reports `SYNC-HAZARD-WRITE-AFTER-WRITE` on the swapchain image right away.

### Per-frame vertex buffers

The CPU writes frame N+1's vertices while the GPU may still be drawing frame N, so each
frame in flight has its own host-visible (`CpuToGpu`) vertex buffer, written right after
that slot's fence wait (`OverlayPass::prepare`), like the TLAS instances. It starts at
6144 vertices (1024 quads) and grows to the next power of two when an overlay needs more;
replacing it is safe at that moment for the same reason.

## 7. Screenshots now show what you see

`LIGHTGO_SCREENSHOT` used to copy the RGBA16F storage image: no HUD. It now copies the
**final swapchain image** after the overlay, i.e. exactly what is presented. That needs
`TRANSFER_SRC` usage on the swapchain, which almost every surface allows; if one does
not, the renderer falls back to the storage image (no overlay) and logs a warning. The
swapchain bytes are already 8-bit sRGB, so `screenshot::swapchain_to_rgba8` only swaps
BGRA to RGBA and forces alpha to 255.

## 8. The HUD (`crates/lg_client/src/hud.rs`)

`HudState` is plain data (health, ammo, weapon, alive/respawn, hit marker age, kill feed,
net status, FPS, F3 toggle); `build_overlay(&HudState, size)` turns it into an
`Overlay`: crosshair with a dark outline (bars drawn as whole-pixel rects around the
center), a fading X hit marker, health bar + number bottom-left, ammo bottom-right, last 5
kills top-right, a dimmed "You died / Respawn in N" screen, and the FPS/net line
top-left. Gameplay will fill `HudState` from the simulation; today the client shows the
crosshair and status line.

## 9. The pause menu and the mouse (`crates/lg_client/src/menu.rs`)

Escape opens the pause menu, drawn into the same overlay on top of the HUD. It can be
used with the keyboard (arrows / WASD, Enter, Escape) or the mouse, and both move **one
shared selection**: hovering a row highlights it, the arrow keys move on from there.

**Two kinds of mouse movement.** `lg_platform::InputState` reports the mouse twice:

- `mouse_delta()`: raw relative motion (`DeviceEvent::MouseMotion`). No OS pointer
  acceleration, and it keeps arriving while the cursor is locked. Aiming uses only this:
  the same hand movement must always turn the camera by the same angle.
- `cursor_position()`: the absolute cursor position in physical pixels
  (`WindowEvent::CursorMoved`), `None` outside the window. A menu needs this: "which row is
  under the arrow?" is a question about a pixel, and adding up raw deltas would drift away
  from where the OS draws the cursor. The overlay is in the same physical pixels (the
  swapchain size), so no conversion is needed.

Plus `was_button_released()` (a click is press + release) and `scroll()` (wheel lines).

**Grab and release.** Opening the menu releases the grab and shows the cursor; closing it
(Resume, Escape) grabs and hides it again. The frame that re-grabs is not gameplay: its
input, including the raw mouse delta that piled up while you moved the free cursor around
the menu, is dropped, so the camera does not jump. Keys and buttons still held when the menu
closes do nothing until they are released (`lg_engine::HeldInputs`, docs/learn/33): Space on
Resume does not jump, a click does not shoot.

**One layout for drawing and clicking.** `layout(page, screen)` returns a `MenuLayout`:
the panel, each row's rectangle and, on value rows, the `<` arrow, the `>` arrow and the
value area between them (a slider's track). `Menu::draw` draws those rectangles and
`MenuLayout::hit(p)` tests the cursor against the very same ones, so they cannot disagree.
Every size is a multiple of the integer UI scale (`screen height / 540`, like the HUD), so
at 4K the targets are twice as large as at 1080p.

**The mouse as a small state machine** (`MenuInput::Hover / Press / Release / Scroll`):

| input | does |
|---|---|
| cursor moves onto a row | selects it (a *resting* cursor does not steal the selection back from the keys; the first position after opening is only remembered, so Resume stays selected) |
| press + release on the same button row | activates it (slide off before releasing = cancelled, like desktop buttons) |
| press on `<` / `>` | one step down / up at once |
| press on a slider track, then move | sets the value from the x position while held (volumes, sharpen, sensitivity, FOV) |
| click on a list value | next entry (preset, AA, render scale, perf overlay mode) |
| wheel over a value row | one step per line (touchpad fractions add up) |
| wheel on the key bindings page | scrolls the list, if the window is too low for all of it |
| click on a key binding | waits for the new key or button (docs/learn/33) |

`Menu::frame` runs one frame of keys and mouse. Tests drive it without a window:
`mouse_events(MouseFrame)` turns one frame of plain
mouse data into the ordered events, and `menu.rs` tests hit-testing at several UI scales,
hover/click, arrows, dragging and the wheel. For a screenshot with a hovered row,
`LIGHTGO_MENU_OPEN=settings LIGHTGO_MENU_HOVER=4` puts a pretend cursor on row 4's `>`
arrow (an automated run cannot move the real mouse).

## Checking your work

- `LIGHTGO_HUD_DEMO=1 LIGHTGO_SCREENSHOT=/tmp/hud.png cargo run -p client`: every HUD
  element with demo values. `LIGHTGO_HUD_DEMO=dead` shows the death screen. F3 toggles the
  status line.
- Zoom into the PNG: text has only its color, its shadow and the background (no blurry
  in-between pixels); the crosshair bars are symmetric around pixel (640, 360) at 720p.
- `VK_KHRONOS_VALIDATION_VALIDATE_SYNC=true LIGHTGO_SMOKE_TEST_SECS=5 env -u WAYLAND_DISPLAY
  cargo run -p client`: no validation output, including the resize and shutdown.
- `cargo test -p lg_render`: font coverage and atlas layout, text width math, vertex
  generation, sRGB conversion, push constant and vertex layouts.
