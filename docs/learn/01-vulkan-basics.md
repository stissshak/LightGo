# 01: Vulkan basics (Milestone 1: clearing the window)

> **Since Milestone 2** the frame no longer clears with dynamic rendering: it is ray traced
> in a compute shader and blitted to the swapchain (`record_clear` is gone). Everything
> below about instances, devices, swapchains, sync and frames in flight still holds; the
> new frame flow is described in `03-ray-tracing-basics.md`.

Milestone 1 draws nothing but a color, yet it builds almost every Vulkan object the
engine will ever need. This page explains what each one is and why it exists, pointing at
the code that creates it.

Code map:

| File | What it does |
|---|---|
| `crates/lg_platform/src/runner.rs` | winit event loop, calls `App::init` / `resized` / `frame` |
| `crates/lg_render/src/vulkan/instance.rs` | `Instance::new`: instance, validation layer, debug messenger |
| `crates/lg_render/src/vulkan/surface.rs` | `Surface::new`: Vulkan handle to the window |
| `crates/lg_render/src/vulkan/device.rs` | `pick_physical_device`, `evaluate`, `Device::new` |
| `crates/lg_render/src/vulkan/swapchain.rs` | `Swapchain::new`: images we draw into and present |
| `crates/lg_render/src/vulkan/frame.rs` | `Frame::new`: command pool/buffer, fence, semaphore per frame in flight |
| `crates/lg_render/src/renderer.rs` | `Renderer::render_frame`, `record_clear`, `recreate_swapchain` |
| `crates/lg_client/src/lib.rs` | main loop: fixed 64 Hz clock + one `render_frame` per frame |

## Why Vulkan feels so verbose

OpenGL hid the GPU behind a driver that guessed what you meant. Vulkan makes *you* say
everything: which GPU, which features, when memory is reused, when one piece of work must
wait for another. More code, but no hidden stalls and full control, which a ray-traced
shooter needs. The price: mistakes are *undefined behaviour*, not errors. That is why we
always run with the **validation layer** in debug builds; it checks every call and its
messages show up in our log under the `vulkan` target.

## The objects, in creation order

### Instance (`instance.rs`)
The connection from our program to the Vulkan *loader* (`libvulkan.so`), which finds the
installed drivers. When creating it we say:
- which Vulkan version we target (1.3),
- which **instance extensions** we need (surface support for Wayland/X11/Windows),
- which **layers** to load (validation, debug builds only).

The **debug messenger** (`debug_callback`) is how the validation layer talks to us. We map
its severities onto `log` levels, so a validation error is a `log::error!`.

### Surface (`surface.rs`)
Vulkan knows nothing about windows. A `VkSurfaceKHR` wraps "the drawable area of this OS
window" (made by `ash_window::create_surface` from winit's raw handles). It must exist
before choosing a GPU, because not every GPU can present to every window.

### Physical device (`device.rs`, `pick_physical_device`)
A GPU as Vulkan sees it. We can only *query* it: name, type (discrete/integrated), Vulkan
version, extensions, features, queue families. We reject GPUs that lack something the renderer
cannot do without, then prefer discrete GPUs, then GPUs with ray tracing (optional, see
`32-without-ray-tracing.md`). The choice itself is a pure function in `select.rs`. Every
candidate and the reason is logged:

```
GPU candidate 'Intel(R) Graphics (ADL GT2)' (INTEGRATED_GPU, Vulkan 1.4): usable, no ray tracing (missing extension(s): VK_KHR_acceleration_structure, ...)
GPU candidate 'NVIDIA GeForce RTX 4060 Laptop GPU' (DISCRETE_GPU, Vulkan 1.4): usable, has ray tracing
Selected GPU: NVIDIA GeForce RTX 4060 Laptop GPU (ray tracing on)
```

### Logical device and queues (`device.rs`, `Device::new`)
The **logical device** (`VkDevice`) is our opened session with the chosen GPU. Features
are *opt-in*: even if the GPU supports ray tracing, it is off unless we enable it here.
We enable dynamic rendering, synchronization2 and buffer device address, and, where the GPU has
them, acceleration structures, ray query and ray tracing pipelines.

A **queue** is where we submit work. Queues belong to **families** with different
abilities (graphics, compute, transfer, present). We need one that can do graphics and one
that can present to our surface; usually it is the same family, but the code handles two.

### Swapchain (`swapchain.rs`)
A small ring of images (3 here) owned by the presentation engine (the compositor). Each
frame we *acquire* one, draw into it, and *present* it. Choices made here:
- **format** `B8G8R8A8_SRGB`: we write linear colors, the hardware encodes them to sRGB.
- **present mode** FIFO (vsync, always supported); MAILBOX optional via `RendererOptions`
  (the client: `LIGHTGO_PRESENT_MODE=mailbox`). See "Who sets the frame rate" below.
- **extent** (size): follows the window. When the window is resized, or Vulkan says the
  swapchain is `OUT_OF_DATE`/`SUBOPTIMAL`, we rebuild it (`Renderer::recreate_swapchain`).
  At 0x0 (minimized) we skip rendering entirely.

Each swapchain image also gets an **image view** (how to interpret the image) and a
`render_finished` semaphore (explained below).

### Who sets the frame rate (FIFO, compositors, throttling)
With FIFO the CPU runs ahead until it has to wait, and *what* it waits on sets the frame
rate. The client's FPS log line prints the average per-frame wait (`Renderer::take_wait_stats`):
- `gpu` (the fence): the GPU is still busy with an older frame, so rendering is the limit.
- `acquire`: no free swapchain image yet, because the compositor still holds them. On
  Wayland, FIFO blocks here (the driver uses the `wp_fifo_v1` protocol: each commit waits
  until the compositor has latched the previous one).
- `present`: on X11 the driver blocks inside `vkQueuePresentKHR` instead.

The compositor only paces a window at the display refresh rate while the window is
*visible*. KWin releases a hidden window's frames at a slow fallback rate, measured at one
every ~50 ms (19.7 FPS), for example under the lock screen. That is power saving, not an
engine problem, and MAILBOX on the same locked session runs at ~1270 FPS. So a low
number with a high `acquire` wait means "nobody is looking at the window". The FPS line
says so (`throttled by the compositor`).

### Command pool and command buffer (`frame.rs`)
The GPU does not execute calls immediately. We *record* commands into a **command buffer**
(barrier, clear, barrier), then *submit* the whole buffer to a queue. Command buffers come
from a **command pool**; we reset the whole pool each frame, which is cheap.

### Fence and semaphore (`frame.rs`, `swapchain.rs`)
Both are "done" signals, for different listeners:
- **Fence**: GPU -> **CPU**. `wait_for_fences` blocks the CPU until the GPU has finished a
  submission. We use it to know a frame slot's command buffer is free to re-record.
- **Semaphore**: GPU -> **GPU**, between queue operations. The CPU never waits on it.
  - `image_available` (per frame): acquire signals it, our submission waits on it.
  - `render_finished` (per swapchain *image*): our submission signals it, present waits
    on it. Per image because presentation gives us no fence; the only proof that the
    present of image *i* finished with its semaphore is that image *i* gets acquired
    again. Per-frame reuse is flagged by the validation layer.

### Frames in flight
With `FRAMES_IN_FLIGHT = 2` the CPU records frame N+1 while the GPU runs frame N. So
everything the GPU reads during a frame (command buffer now, uniform buffers later) exists
twice, and each copy is guarded by its own fence.

### Image layouts and barriers (`renderer.rs`, `record_clear`)
An image's **layout** is how its pixels are arranged in memory, tuned for one use:
`COLOR_ATTACHMENT_OPTIMAL` for rendering, `PRESENT_SRC_KHR` for showing on screen, etc.
We must change layouts explicitly with a **pipeline barrier**, which also says *which
earlier work must finish* (src stage/access) *before which later work may start* (dst
stage/access). Two barriers per frame:

1. `UNDEFINED -> COLOR_ATTACHMENT_OPTIMAL` before clearing ("UNDEFINED" = discard old
   contents, cheapest). Its src stage is `COLOR_ATTACHMENT_OUTPUT`, the same stage at which
   the submission waits for `image_available`, which chains "image is free" -> "transition"
   -> "clear".
2. `COLOR_ATTACHMENT_OPTIMAL -> PRESENT_SRC_KHR` after clearing, so the image can be shown.

We use **synchronization2** (`vkCmdPipelineBarrier2`, `vkQueueSubmit2`): stage and access
masks live together in each barrier, which is easier to read than the original API.

### Dynamic rendering
`vkCmdBeginRendering` takes the attachments directly (image view, `load_op = CLEAR`,
`store_op = STORE`, clear color). Older Vulkan needed `VkRenderPass` and `VkFramebuffer`
objects created up front; Vulkan 1.3 makes them optional and we never use them.

## One frame, step by step (`Renderer::render_frame`)

```
 CPU                                   GPU (graphics queue)              Presentation engine
 ───                                   ────────────────────              ───────────────────
 wait_for_fences(in_flight[f]) ◄─────── (frame f from 2 frames ago done)
 acquire_next_image ─────────────────────────────────────────────────►  picks image i, signals
   returns index i                                                       image_available[f] when free
 reset_fences(in_flight[f])
 reset_command_pool, record:
   barrier UNDEFINED -> COLOR_ATTACHMENT
   begin_rendering (CLEAR to color)
   end_rendering
   barrier COLOR_ATTACHMENT -> PRESENT_SRC
 queue_submit2 ─────────────────────►  waits image_available[f]
                                       runs the commands
                                       signals render_finished[i] ──┐
                                       signals in_flight[f] (fence) │
 queue_present(i) ─────────────────────────────────────────────────►│ waits render_finished[i]
                                                                       shows image i on screen
 f = (f + 1) % 2
```

If acquire or present reports `OUT_OF_DATE` / `SUBOPTIMAL`, the renderer sets
`needs_recreate` and rebuilds the swapchain at the start of the next frame.

## Destruction order
Vulkan objects must be destroyed child-first, after the GPU has stopped using them.
`Renderer` implements `Drop` to call `device_wait_idle`, then Rust drops its fields top to
bottom: frames, swapchain, device, surface, instance. Each of those types destroys its own
Vulkan objects in its own `Drop` impl (RAII). The surface also holds a clone of the
`lg_platform::Window`, so the OS window can never disappear before the surface.

## Checking your work
- `RUST_LOG=info cargo run -p client`: GPU selection, swapchain info, FPS once per second.
- `RUST_LOG=info,vulkan=debug`: also the validation layer's informational chatter.
- `VK_KHRONOS_VALIDATION_VALIDATE_SYNC=true`: enables stricter *synchronization*
  validation (missing barriers, semaphore misuse).
- `LIGHTGO_SMOKE_TEST_SECS=4`: run 4 s, request a resize halfway, exit cleanly. Any
  `WARN`/`ERROR` line from the `vulkan` target is a bug to fix.
