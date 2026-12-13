# 03: Ray tracing basics (Milestone 2: one ray traced triangle)

Milestone 2 replaces the clear color with a triangle drawn by **ray tracing**. For every
pixel a compute shader shoots a ray from the camera and asks the GPU's ray tracing
hardware what it hits. Hits are colored by their barycentric coordinates, misses get a sky
gradient. The triangle spins, so the *top-level acceleration structure* is rebuilt every
frame.

Read `01-vulkan-basics.md` first: this page builds on the instance, device, swapchain,
frames in flight and barriers explained there.

> **Milestone 3 update:** the triangle is gone. `shaders/rt_triangle.comp` became
> `shaders/rt_scene.comp`, the renderer draws a glTF scene with sun shadows, and the camera
> comes from the caller (`FrameParams`). Everything on this page still applies; the
> additions are explained in `05-scenes-and-shadows.md`.

Code map:

| File | What it does |
|---|---|
| `crates/lg_render/src/vulkan/memory.rs` | `GpuAllocator`, `Buffer`, `Image`, `one_time_submit`, `align_up` |
| `crates/lg_render/src/vulkan/accel.rs` | `build_blas`, `instance`, `FrameTlas::record_build`, `ScratchBuffer` |
| `crates/lg_render/build.rs` | compiles `shaders/*.comp` to SPIR-V with `glslc` |
| `crates/lg_render/src/vulkan/shader.rs` | embeds the SPIR-V, `create_module` |
| `shaders/rt_triangle.comp` | the ray query compute shader |
| `crates/lg_render/src/trace_pass.rs` | descriptor set layout, compute pipeline, push constants |
| `crates/lg_render/src/renderer.rs` | `render_frame`: TLAS build, dispatch, blit, present |
| `crates/lg_render/src/screenshot.rs` | RGBA16F to sRGB PNG for `LIGHTGO_SCREENSHOT` |

## Rasterization vs ray tracing, in one paragraph

Rasterization (what GPUs have done since the 90s) takes each triangle and asks "which
pixels does it cover?". Ray tracing flips the question: for each pixel (or shadow, or
reflection) it asks "which triangle does this ray hit first?". That makes shadows,
reflections and global illumination natural, but naively each ray would test every
triangle in the scene. Real-time ray tracing is only possible because the GPU searches a
prebuilt tree of boxes instead, and has dedicated hardware (RT cores) to walk it.

## GPU memory first (`memory.rs`)

Ray tracing is the first thing in LightGo that needs our own GPU buffers, so this
milestone adds a memory layer.

- A Vulkan buffer or image starts with **no memory**. You query its requirements, allocate
  `VkDeviceMemory` and bind it. Drivers allow only a few thousand allocations in total, so
  we use the `gpu-allocator` crate, which carves our buffers out of big 256 MiB blocks.
- `MemoryLocation` picks *where* memory lives: `GpuOnly` (VRAM, fastest, CPU cannot see
  it), `CpuToGpu` (CPU writes, GPU reads: the per-frame TLAS instance list), `GpuToCpu`
  (GPU writes, CPU reads: screenshots).
- `Buffer::new_with_data` fills a `GpuOnly` buffer by writing into a temporary
  **staging** buffer and letting the GPU copy it over (`one_time_submit` records the copy,
  submits it and waits on a fence).
- `Buffer` and `Image` free their memory in `Drop` (RAII), and the `Renderer` declares the
  allocator after every resource and before the device, so destruction order is right.

### Device addresses
Acceleration structure builds do not take buffer *handles*; they take raw GPU
**device addresses** (`u64` pointers into GPU virtual memory). For that a buffer needs:

1. the `bufferDeviceAddress` device feature (enabled since Milestone 1, `device.rs`),
2. `SHADER_DEVICE_ADDRESS` in its usage flags,
3. memory allocated with the device-address flag (`buffer_device_address: true` in
   `GpuAllocator::new`).

`Buffer::new` then calls `vkGetBufferDeviceAddress` and stores the result in
`Buffer::device_address`.

## Acceleration structures (`accel.rs`)

An **acceleration structure** (AS) is a BVH (bounding volume hierarchy): a tree of boxes,
each containing smaller boxes, down to triangles. A ray only descends into boxes it
actually passes through, so it visits a handful of triangles instead of millions. The
layout of the tree is driver-specific and opaque: we only say what goes in, and where to
store it.

Vulkan splits this in two levels:

### BLAS: bottom level, one per mesh
A **BLAS** holds the triangles of one mesh, in the mesh's *local* space. Building one is
expensive (the driver sorts and clusters all triangles), so it is done once at load time.
See `build_blas`:

- Input: a `TriangleMesh` (vertex buffer + `u32` index buffer, by device address).
  The positions are 3 x `f32` at the start of each vertex; `vertex_stride` skips any other
  per-vertex data. The function is not tied to our one triangle: Milestone 3 will call it
  once per mesh in the scene.
- `GeometryFlagsKHR::OPAQUE`: no alpha testing, so the hardware can accept hits
  immediately (much faster).
- `PREFER_FAST_TRACE`: spend more build time for a better tree, since static meshes are
  traced far more often than they are built.

### TLAS: top level, the scene
A **TLAS** holds **instances**. An instance (`VkAccelerationStructureInstanceKHR`, made by
`accel::instance`) says "this BLAS, with this transform", plus a mask and a custom index
the shader can read (e.g. to find the material). A forest of 1000 identical trees is one
tree BLAS and 1000 instances.

Shaders only see the TLAS. The hardware walks TLAS -> instance (transforms the ray into the
mesh's local space) -> BLAS -> triangle.

Things move every frame but meshes rarely change shape, so the split pays off: BLASes are
built once, the TLAS (a few hundred instances at most, very cheap) is rebuilt every frame
with new transforms. That is exactly what `FrameTlas::record_build` does for our spinning
triangle. (A cheaper "refit" of an existing TLAS, `mode = UPDATE`, is a later
optimization.)

Note the instance transform is a 3x4 **row-major** matrix while glam is column-major, so
`accel::instance` transposes it first.

### Building: sizes, storage, scratch
Every build follows the same recipe:

1. Describe the geometry (`AccelerationStructureBuildGeometryInfoKHR`) and ask the driver
   for sizes: `vkGetAccelerationStructureBuildSizesKHR` (`build_sizes`).
2. Create a buffer of `acceleration_structure_size` with
   `ACCELERATION_STRUCTURE_STORAGE_KHR` usage and create the AS inside it
   (`AccelerationStructure::new`). An AS is not bound to memory like an image: it simply
   lives in a range of a buffer.
3. Allocate a **scratch** buffer of `build_scratch_size`: temporary working memory the
   driver needs *during* the build. For a BLAS we free it right after; the per-frame TLAS
   keeps its scratch because it rebuilds every frame.
4. Record `vkCmdBuildAccelerationStructuresKHR` with the AS as destination and the scratch
   address.

The scratch address must be a multiple of `minAccelerationStructureScratchOffsetAlignment`
(128 on NVIDIA, queried in `Device::new`). The allocator does not know that rule, so
`ScratchBuffer::new` allocates `size + alignment` bytes and rounds the address up with
`align_up`: the aligned range always fits.

### Synchronizing builds
AS builds run on the GPU like any other command, so barriers are needed (sync2 stage +
access pairs):

- **Before** a TLAS build (`record_build`): this frame slot's TLAS and scratch were last
  written by a build and read by the shader two frames ago. A barrier from
  `ACCELERATION_STRUCTURE_BUILD | COMPUTE_SHADER` to `ACCELERATION_STRUCTURE_BUILD`
  orders the new writes after those.
- **After** a TLAS build: `ACCELERATION_STRUCTURE_BUILD_KHR` / `ACCELERATION_STRUCTURE_WRITE`
  -> `COMPUTE_SHADER` / `ACCELERATION_STRUCTURE_READ`. Without it the ray queries could
  read a half-built tree.
- **BLAS**: the build reads vertex/index buffers filled by a copy (`TRANSFER_WRITE` ->
  `ACCELERATION_STRUCTURE_BUILD` / `SHADER_READ`, the access type the spec uses for build
  inputs), and later TLAS builds read the BLAS (`ACCELERATION_STRUCTURE_WRITE` ->
  `ACCELERATION_STRUCTURE_READ`).

### Why one TLAS per frame in flight
With 2 frames in flight, the GPU may still trace rays against frame N's TLAS while the CPU
writes frame N+1's instance list. Writing memory the GPU is reading is a race, so each
frame slot has its own `FrameTlas` (instance buffer + TLAS + scratch), protected by that
slot's fence, and its own descriptor set pointing at its TLAS.

## Ray queries vs ray tracing pipelines

Vulkan offers two ways to trace rays; the device enables both (`device.rs`):

| | Ray query (`VK_KHR_ray_query`) | RT pipeline (`VK_KHR_ray_tracing_pipeline`) |
|---|---|---|
| Where | inside *any* shader (compute, fragment...) | dedicated stages: raygen, closest-hit, any-hit, miss |
| Control flow | a loop you write: `rayQueryInitializeEXT`, `rayQueryProceedEXT`, read the result | the driver calls your hit/miss shaders |
| Extra setup | none beyond a descriptor for the TLAS | a **shader binding table** (SBT) mapping instances to hit shaders |
| Good for | shadows, AO, simple reflections, one-material-at-a-time passes | many different materials, recursive effects, full path tracing |

LightGo is a **hybrid renderer**: later milestones rasterize the visible surfaces into a
G-buffer (fast, perfect for primary visibility) and then use rays for what rasterization is
bad at: shadows, ambient occlusion, reflections. Those are a ray or two per pixel from a
known surface point, answered by "did it hit, and where", which is exactly what ray
queries do, from an ordinary compute shader that also has the G-buffer at hand. No SBT,
no extra pipeline type to manage. The RT pipeline stays available for effects that need
per-material hit shaders.

### The shader (`shaders/rt_triangle.comp`)
One invocation per pixel (workgroups of 8x8):

1. Pixel center -> NDC (-1..1). Unproject with the **inverse projection** and **inverse
   view** matrices (push constants) into a world-space ray origin and direction.
2. `rayQueryInitializeEXT(query, u_tlas, gl_RayFlagsOpaqueEXT, 0xFF, origin, tmin, dir, tmax)`.
3. `while (rayQueryProceedEXT(query)) {}`: traversal stops in the loop only for hits
   that need a decision (non-opaque geometry). Ours is all opaque, so the body is empty.
4. `rayQueryGetIntersectionTypeEXT(query, true)` is the *committed* (closest accepted) hit.
   On a triangle hit, `rayQueryGetIntersectionBarycentricsEXT` gives `(b1, b2)`; the three
   weights `(1-b1-b2, b1, b2)` become RGB, so each corner is pure red, green or blue.
5. `imageStore` the color into the storage image.

## The compute pipeline (`trace_pass.rs`)

- **Descriptor set layout**: binding 0 = `ACCELERATION_STRUCTURE_KHR`, binding 1 =
  `STORAGE_IMAGE`. It must match the `layout(set = 0, binding = N)` lines in the shader.
- **Push constants**: `inv_view`, `inv_proj` (two `mat4`) and `time`, 132 bytes. Vulkan
  only guarantees 128 bytes, but every RT-capable GPU offers 256; `TracePass::new` checks.
- **Descriptor sets**: one per frame in flight, each pointing at that frame's TLAS. They
  are rewritten (`write_set`) only when the device is idle (startup, resize).
- **Storage image format**: `R16G16B16A16_SFLOAT`. We compute *linear* light; 8-bit linear
  bands visibly in the dark, and later HDR work needs values above 1.0. Swapchain formats
  (`B8G8R8A8_SRGB`) usually do not support storage writes, which is why we render into our
  own image and copy it over.
- **Camera**: `camera_push_constants` in `renderer.rs` uses glam's
  `camera::rh::proj::vulkan::perspective`, which already accounts for Vulkan's NDC (+y down,
  depth 0..1). An OpenGL-style matrix would make the image upside down.

## One frame (`Renderer::render_frame`)

```
wait fence[f], acquire image i
record:
  write instances (CPU, mapped) -> barrier -> build TLAS[f] -> barrier (AS write -> AS read)
  storage image UNDEFINED -> GENERAL
  dispatch rt_triangle.comp (ceil(w/8) x ceil(h/8) groups)
  storage GENERAL -> TRANSFER_SRC, swapchain image UNDEFINED -> TRANSFER_DST
  blit storage -> swapchain (RGBA16F linear -> 8-bit sRGB, converted by the hardware)
  [screenshot: copy storage -> host buffer, barrier COPY -> HOST]
  swapchain image TRANSFER_DST -> PRESENT_SRC
submit: wait image_available at the BLIT stage, signal render_finished[i] + fence[f]
present
```

The submission waits for the swapchain image only at the `BLIT` stage, so the TLAS build
and the ray tracing dispatch can run while the image is still on screen.

A blit (not a copy) is used because the formats differ; a copy requires compatible formats
and would not apply the sRGB encoding. The swapchain is created with `TRANSFER_DST` usage
for this, after checking the surface supports it (`swapchain.rs`).

The storage image is shared by both frames in flight: all work runs in order on one queue
and the `UNDEFINED -> GENERAL` barrier waits for the previous frame's transfer reads. On
resize, `recreate_swapchain` recreates it at the new size and repoints the descriptor sets.

## Shaders at build time (`build.rs`, `shader.rs`)

Vulkan only accepts **SPIR-V**, a binary format, not GLSL. `crates/lg_render/build.rs`
runs `glslc --target-env=vulkan1.3` on every shader in `shaders/` into Cargo's `OUT_DIR`
and prints `cargo:rerun-if-changed` for each file, so editing a shader rebuilds it. A
missing `glslc` fails the build with install instructions (`GLSLC=/path/to/glslc`
overrides the binary). `shader.rs` embeds the result with `include_bytes!` and converts
it with `ash::util::read_spv`, because Vulkan needs 4-byte-aligned `u32` words and
`include_bytes!` guarantees only byte alignment.

## Checking your work
Everything from `01-vulkan-basics.md` still applies, plus:

- `LIGHTGO_SCREENSHOT=/tmp/shot.png cargo run -p client`: about one second in, saves the
  frame as a PNG (`Renderer::request_screenshot`). Since the overlay (`08-overlay-and-hud.md`)
  it copies the final swapchain image, HUD included; the old path (RGBA16F storage image
  converted to sRGB on the CPU in `screenshot.rs`) remains as a fallback.
- On KDE Wayland the compositor may ignore the smoke test's resize request. Run with
  `env -u WAYLAND_DISPLAY` (X11 through XWayland) to exercise swapchain recreation.
- "Built BLAS 'triangle BLAS': 1 triangle(s) ..." in the log confirms the BLAS build.
