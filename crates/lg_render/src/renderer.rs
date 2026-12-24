//! The public renderer: owns every Vulkan object and draws one frame per call.
//!
//! Milestone 3 ray traces a loaded scene ([`Renderer::load_scene`]): a compute shader
//! shoots one camera ray per pixel at a top-level acceleration structure (TLAS) holding
//! one instance per scene node, shades hits with the lights given to
//! [`Renderer::set_lighting`] (one shadow ray each) plus a sky ambient term, and
//! tonemaps (see `lights.rs` and `docs/learn/12-lights.md`). The caller supplies the camera every frame
//! ([`FrameParams`]), plus any moving objects ([`FrameParams::instances`], meshes
//! registered with [`Renderer::add_mesh`]; see `dynamic.rs`). See `docs/learn/03-ray-tracing-basics.md` and
//! `docs/learn/05-scenes-and-shadows.md`.
//!
//! One frame, in order (see `docs/learn/01-vulkan-basics.md` for the basic picture):
//! 1. wait for this frame slot's fence (the GPU finished using it 2 frames ago);
//! 2. acquire a swapchain image (GPU signals `image_available` when it is really free);
//! 3. record a command buffer:
//!    a. write this frame's TLAS instance list (the scene's instances, then the dynamic
//!    ones) and per-instance data, rebuild the TLAS, then barrier: AS build writes ->
//!    compute shader AS reads;
//!    b. dispatch the ray query compute shader at the *render* resolution (the output
//!    rectangle times the render scale; primary rays jittered by a sub-pixel offset when
//!    TAA is on): it writes the G-buffer and the lighting split in three (`denoise/`);
//!    then the denoiser passes (temporal, variance, à-trous x N, each after a compute ->
//!    compute barrier) and the composite pass, which tonemaps into the post chain's
//!    scene image; see `docs/learn/14-denoising.md`;
//!    b'. anti-aliasing (FXAA, SMAA or TAA), upscaling to the output resolution and
//!    sharpening (`post/`, `docs/learn/15-anti-aliasing-and-upscaling.md`);
//!    c. swapchain image -> TRANSFER_DST, blit the final post image (converts RGBA16F
//!    linear to the swapchain's sRGB format);
//!    d. if there is an overlay (HUD): swapchain image -> COLOR_ATTACHMENT, draw the
//!    overlay's triangles on top with the raster pipeline (`overlay_pass.rs`);
//!    e. optionally copy the swapchain image (or, if the surface does not allow reading
//!    it, the storage image) to a screenshot buffer, then swapchain image -> PRESENT_SRC;
//! 4. submit: wait `image_available` (only at the blit stage, so the ray tracing work can
//!    start before the image is free), signal `render_finished[image]` and the fence;
//! 5. present: wait `render_finished[image]`, then show the image.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ash::vk;
use lg_assets::{MeshAsset, SceneAsset};
use lg_math::{Mat4, Transform, Vec2, Vec4};
use raw_window_handle::HasDisplayHandle;

use crate::denoise::history::{
    FrameState, History, KeySpace, MotionTracker, ResetReason, affine_rows,
};
use crate::denoise::pass::{
    DEPTH_NORMAL_FORMAT, DenoiseImages, DenoisePush, Denoiser, FLAG_AUTO_EXPOSURE, FLAG_GRADIENT,
    FLAG_METER, FLAG_METER_CENTER, FLAG_REFLECTED_HIGHLIGHTS, FLAG_RESET, FLAG_RESOLVED,
    MOTION_FORMAT, PING, PONG, Pass, record_compute_barrier,
};
use crate::denoise::{DenoiseSettings, MAX_HISTORY, MOMENTS_ALPHA, math as dmath};
use crate::dynamic::{
    DynamicInstance, DynamicMeshes, FrameInstances, GpuInstanceData, MaterialDesc, MeshHandle,
    grown_capacity,
};
use crate::exposure::pass::{ExposurePass, ExposurePush};
use crate::exposure::{AutoExposure, ExposureReadout, Metering};
use crate::features::Features;
use crate::gi::GiSettings;
use crate::gi::pass::{GiResources, GiState};
use crate::gpu_timer::{GpuPassTime, GpuTimer, PassAccumulator};
use crate::lights::{Environment, FrameLights, GpuLight, Light, LightingState};
use crate::overlay::Overlay;
use crate::overlay_pass::OverlayPass;
use crate::post::pass::{Jitter, PostFrame, PostImages, PostProcessor, record_post};
use crate::post::{AntiAliasing, PostSettings, PrimaryVisibility, UpscaleImage, math as pmath};
use crate::reference::pass::{
    FLAG_DIFFUSE_INDIRECT_ONLY, FLAG_RESOLVE_ONLY, ReferencePass, ReferencePush,
};
use crate::reference::{AccumulationKey, Accumulator, ReferenceSettings, SceneHasher};
use crate::scene::{GpuMesh, GpuScene, ShadingTables};
use crate::screenshot;
use crate::textures::{FIRST_FREE_SLOT, TextureArray};
use crate::trace_pass::{
    FrameBindings, GiPass, STORAGE_FORMAT, TracePass, TracePushConstants, TraceResources,
};
use crate::vulkan::accel;
use crate::vulkan::device::Device;
use crate::vulkan::frame::{FRAMES_IN_FLIGHT, Frame};
use crate::vulkan::instance::Instance;
use crate::vulkan::memory::{Buffer, GpuAllocator, Image, MemoryLocation};
use crate::vulkan::surface::Surface;
use crate::vulkan::swapchain::{PresentMode, Swapchain, color_subresource_range};

/// Which present mode to ask for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PresentModePreference {
    /// FIFO: vsync, no tearing, capped at the display refresh rate. Always available.
    #[default]
    Vsync,
    /// MAILBOX: uncapped rendering without tearing; falls back to FIFO when unsupported.
    Mailbox,
}

/// Renderer settings.
#[derive(Debug, Clone, Default)]
pub struct RendererOptions {
    pub present_mode: PresentModePreference,
}

/// How long [`Renderer::render_frame`] spent *blocked* (CPU waiting, not working), summed
/// over the frames since the last [`Renderer::take_wait_stats`] call.
///
/// Why measure this: with FIFO (vsync) the frame rate is set by whoever we wait for. A long
/// `fence` wait means the GPU is the bottleneck (our ray tracing is too slow). A long
/// `acquire` wait means the *presentation engine* is holding the swapchain images: normal
/// vsync pacing, or the compositor throttling a window nobody can see (on Wayland, a hidden
/// window or a locked screen gets a slow fallback rate, about 20 Hz on KWin). A long
/// `present` wait is the same story on platforms that block in present instead (X11).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WaitStats {
    /// Frames rendered (acquired and presented) in this period.
    pub frames: u32,
    /// Waiting for the GPU to finish the frame slot (`vkWaitForFences`).
    pub fence: Duration,
    /// Waiting for a free swapchain image (`vkAcquireNextImageKHR`).
    pub acquire: Duration,
    /// Inside `vkQueuePresentKHR`.
    pub present: Duration,
    /// GPU time of the ray tracing dispatch (timestamp queries), summed over
    /// `traced` frames. Unlike the waits, this is how long the GPU *worked*: the number
    /// to compare when measuring shading cost (vsync or a compositor cannot hide it).
    pub trace_gpu: Duration,
    /// GPU time of the denoiser passes and the composite, summed over `traced` frames.
    /// [`Renderer::take_gpu_pass_times`] has the per-pass breakdown.
    pub denoise_gpu: Duration,
    /// GPU time of anti-aliasing, upscaling and sharpening, summed over `traced` frames.
    pub post_gpu: Duration,
    /// GPU time of the DDGI probe passes (trace, update, probe state), summed over
    /// `traced` frames (0 with GI off). The lookups are part of `trace_gpu`.
    pub gi_gpu: Duration,
    /// Frames whose `trace_gpu` was measured (0 if the GPU has no timestamps).
    pub traced: u32,
}

/// What to draw this frame: where the camera is, how wide it sees, and where the moving
/// objects are.
///
/// Conventions (shared with `lg_engine`): meters, +Y up, the camera looks down its local
/// -Z axis (so a yaw of 0 looks toward -Z), +X is to its right.
///
/// The lifetime `'a` is that of the borrowed `instances` slice and `overlay`: the renderer
/// copies what it needs during [`Renderer::render_frame`], so the caller can rebuild them
/// every frame in reused buffers (no allocation per frame).
///
/// [`FrameParams::new`] fills in the optional parts (no moving objects, no overlay).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameParams<'a> {
    /// World-space camera position and orientation. Scale is ignored.
    pub camera_transform: Transform,
    /// Vertical field of view in radians.
    pub fov_y: f32,
    /// Seconds since start. Only for visual effects, never gameplay.
    pub time: f32,
    /// Moving objects to draw this frame, in addition to the level. `&[]` for none.
    pub instances: &'a [DynamicInstance],
    /// 2D shapes and text drawn on top of the frame (HUD), in screen pixels. `None` for
    /// none. Drawn after tonemapping, straight into the swapchain image, so its colors
    /// are exactly the sRGB values asked for.
    pub overlay: Option<&'a Overlay>,
    /// Draw the 3D scene only into this rectangle of the window (pixels), e.g. the
    /// central viewport of the editor, between its panels. The camera's aspect ratio is
    /// the rectangle's, and only its pixels are traced. The rest of the window is cleared
    /// to dark grey (GUI panels are drawn over it). `None` = the whole window.
    pub viewport: Option<Viewport>,
    /// The camera *cut* this frame (respawn, teleport, editor focus, play/stop): the
    /// denoiser throws its history away instead of blending in the old place's lighting.
    /// The renderer also detects big camera jumps by itself
    /// (`denoise::history::CAMERA_CUT_DISTANCE`), resizes and the first frame.
    pub reset_history: bool,
}

/// A rectangle of the window in physical pixels, top-left origin. See
/// [`FrameParams::viewport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Viewport {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Viewport {
    /// This rectangle clipped to an image of `extent`, at least 1x1 so there is always
    /// something to trace (a zero-size dispatch or blit is invalid).
    #[must_use]
    pub fn clamped(self, width: u32, height: u32) -> Self {
        let x = self.x.min(width.saturating_sub(1));
        let y = self.y.min(height.saturating_sub(1));
        Self {
            x,
            y,
            width: self.width.clamp(1, (width - x).max(1)),
            height: self.height.clamp(1, (height - y).max(1)),
        }
    }
}

impl<'a> FrameParams<'a> {
    /// The camera alone: time 0, no moving objects, no overlay. Set the other fields with
    /// struct update syntax, e.g. `FrameParams { overlay: Some(&hud), ..FrameParams::new(cam, fov) }`.
    #[must_use]
    pub fn new(camera_transform: Transform, fov_y: f32) -> Self {
        Self {
            camera_transform,
            fov_y,
            time: 0.0,
            instances: &[],
            overlay: None,
            viewport: None,
            reset_history: false,
        }
    }
}

/// Initial TLAS capacity; `render_frame` grows a frame's TLAS when it needs more.
const INITIAL_MAX_INSTANCES: u32 = 16;

/// The Vulkan renderer.
pub struct Renderer {
    // DROP ORDER MATTERS: Rust drops fields top to bottom, after `Drop::drop` (which waits
    // for the GPU to go idle). Children must go before their parents: everything holding
    // GPU memory -> allocator -> device -> surface -> instance. TLASes reference the
    // scene's BLASes by address, so they go first.
    /// The reference path tracer (docs/learn/27): pipeline and accumulation image. Its
    /// pipeline layout uses the trace pass's and denoiser's set layouts: dropped first.
    /// `None` without ray tracing.
    reference: Option<ReferencePass>,
    trace_pass: TracePass,
    /// The hybrid renderer's raster visibility pass (`PrimaryVisibility::Raster`).
    raster_pass: crate::raster_pass::RasterPass,
    /// Anti-aliasing / upscaling / sharpening pipelines, set and lookup textures (before
    /// `denoiser`: its pipeline layout uses the denoiser's set layout too).
    post: PostProcessor,
    /// Auto exposure: state buffer, adapt pipeline, readbacks (docs/learn/30). Before
    /// `denoiser`: its pipeline layout uses the denoiser's set layout, whose binding 14
    /// points at its buffer.
    exposure: ExposurePass,
    /// The denoiser's pipelines and descriptor set (after `trace_pass`, whose pipeline
    /// layout uses its set layout).
    denoiser: Denoiser,
    /// Timestamp queries around each pass (`None`: not supported).
    gpu_timer: Option<GpuTimer>,
    /// Per-pass GPU times since the last [`Renderer::take_gpu_pass_times`].
    pass_times: PassAccumulator,
    /// The newest frame's GPU pass times, for the profiler ([`Renderer::last_gpu_frame`]).
    last_gpu_frame: Option<lg_profile::GpuFrame>,
    /// The 2D overlay's raster pipeline, font atlas and per-frame vertex buffers.
    overlay_pass: OverlayPass,
    /// The egui painter: textures, pipeline, per-frame geometry (feature `egui`).
    #[cfg(feature = "egui")]
    egui_pass: crate::egui_pass::EguiPass,
    /// The composite's output and the post-processing images (AA, upscaling, sharpening,
    /// TAA history), same size as the swapchain. `None` until the first swapchain.
    ///
    /// One set (not one per frame in flight) is enough: all GPU work runs in order on one
    /// queue and the barriers in `render_frame` order "blit of frame N" before "compute of
    /// frame N+1", so the frames never touch them at the same time.
    post_images: Option<PostImages>,
    /// Anti-aliasing, render scale, sharpening ([`Renderer::set_post_settings`]).
    post_settings: PostSettings,
    /// Sub-pixel camera jitter of the TAA (Halton sequence position, last frame's offset).
    jitter: Jitter,
    /// Render and output size of the last rendered frame.
    resolution: Option<((u32, u32), (u32, u32))>,
    /// The G-buffer and the denoiser's history images, same size as the swapchain (only
    /// the viewport's top-left part is used). `None` until the first swapchain.
    denoise_images: Option<DenoiseImages>,
    /// What the denoiser does ([`Renderer::set_denoise_settings`]).
    denoise_settings: DenoiseSettings,
    /// Last frame's camera, parity of the double-buffered images, reset decisions.
    history: History,
    /// Previous transforms of keyed instances (per-object motion vectors).
    motion: MotionTracker,
    /// Reference mode on/off and its knobs ([`Renderer::set_reference_settings`]).
    reference_settings: ReferenceSettings,
    /// What the reference accumulation image holds (and when to restart it).
    accumulator: Accumulator,
    /// Auto exposure settings ([`Renderer::set_auto_exposure`]); `None` = Manual.
    auto_exposure: Option<AutoExposure>,
    /// The next adapt pass jumps to its target (first Auto frame, new level).
    exposure_reset: bool,
    /// The GPU's exposure state has been computed from a metered frame at least once:
    /// the composite may apply it (until then it applies the manual exposure).
    exposure_valid: bool,
    /// When the last adapt pass was recorded (its `dt`; render time, wall clock).
    exposure_last: Option<Instant>,
    /// The newest state the GPU copied out ([`Renderer::exposure_readout`]).
    exposure_readout: Option<ExposureReadout>,
    /// Bumped whenever meshes, materials or textures change (`load_scene`,
    /// `append_library`, `add_mesh`): part of the reference image's key.
    scene_generation: u64,
    /// Stable keys of the level instances ([`LevelInstance::key`]), same order as
    /// `scene.instances` (empty = all unkeyed, e.g. right after `load_scene`).
    level_keys: Vec<(u64, Mat4)>,
    /// One TLAS + instance-data buffer per frame in flight, indexed by `frame_index` (see
    /// `dynamic::FrameInstances`). Each grows on its own when a frame needs more room.
    frame_instances: Vec<FrameInstances>,
    /// One lighting buffer per frame in flight (binding 5), fixed size (`MAX_LIGHTS`).
    frame_lights: Vec<FrameLights>,
    /// The lights and environment of the next frames ([`Renderer::set_lighting`]).
    lighting: LightingState,
    /// Reused per-frame encoding of `lighting`.
    gpu_lights: Vec<GpuLight>,
    /// Frames rendered so far: seeds the per-frame noise of soft shadows.
    frame_counter: u32,
    /// DDGI (docs/learn/20): the settings and per-frame decisions ([`Renderer::set_gi`]).
    gi: GiState,
    /// The probe atlases, buffers and per-frame parameters (bound in the trace pass's
    /// set 0, bindings 6-12).
    gi_resources: GiResources,
    /// The spatiotemporal blue noise of the reflection rays (`blue_noise.rs`; trace pass
    /// set 0, binding 13). Never changes.
    blue_noise: Buffer,
    /// Mesh-info + material tables for the shader: scene meshes, then dynamic meshes.
    tables: ShadingTables,
    /// The loaded scene (empty until [`Renderer::load_scene`]).
    scene: GpuScene,
    /// Meshes registered with [`Renderer::add_mesh`]. After `scene`: neither references
    /// the other, but both must outlive the TLASes and tables above.
    dynamic: DynamicMeshes,
    /// Every material texture, bindless (descriptor set 1 of the trace pass).
    textures: TextureArray,
    /// This frame's TLAS instances and instance data, rebuilt every frame. Kept here only
    /// to reuse the allocations.
    instance_list: Vec<vk::AccelerationStructureInstanceKHR>,
    instance_data: Vec<GpuInstanceData>,
    /// This frame's raster draws (one per TLAS instance, same order), raster path only.
    raster_draws: Vec<crate::raster_pass::RasterDraw>,
    frames: Vec<Frame>,
    swapchain: Option<Swapchain>,
    allocator: GpuAllocator,
    device: Device,
    surface: Surface,
    instance: Instance,

    options: RendererOptions,
    /// What this GPU can draw: limits the settings given to the `set_*` methods.
    features: Features,
    window_size: (u32, u32),
    /// Which of the `FRAMES_IN_FLIGHT` slots we record next.
    frame_index: usize,
    /// Set when the swapchain no longer matches the window (resize, out of date...).
    needs_recreate: bool,
    /// Screenshots of the next rendered frame: files to write and callbacks to call.
    /// All requests pending at that frame share one GPU readback.
    screenshot_requests: Vec<ScreenshotTarget>,
    /// Blocking time since the last `take_wait_stats` (diagnostics only).
    wait_stats: WaitStats,
}

impl Renderer {
    /// Create a renderer for `window` with default options (vsync).
    ///
    /// # Errors
    /// Fails if Vulkan 1.3 is unavailable, if no suitable GPU can present to the window (see
    /// [`crate::NoSuitableGpuError`]; ray tracing is not required, see
    /// [`Renderer::supports_ray_tracing`]), or if any Vulkan object creation fails.
    pub fn new(window: &lg_platform::Window) -> Result<Self> {
        Self::with_options(window, RendererOptions::default())
    }

    /// Like [`Renderer::new`], with explicit options.
    ///
    /// # Errors
    /// See [`Renderer::new`].
    pub fn with_options(window: &lg_platform::Window, options: RendererOptions) -> Result<Self> {
        let instance = Instance::new(window.display_handle()?.as_raw())?;
        let surface = Surface::new(&instance, window)?;
        let device = Device::new(&instance, &surface)?;
        let features = Features {
            ray_tracing: device.ray_tracing.is_some(),
        };
        if !features.ray_tracing {
            // Once, here: the limits themselves apply every frame (`set_post_settings`...).
            log::info!(
                "Raster-only renderer (no ray tracing): no shadows, ray traced reflections, \
                 global illumination or reference path tracer. Settings that ask for them \
                 have no effect here; saved settings are not changed"
            );
        }
        check_storage_format(&instance, &device)?;
        let allocator = GpuAllocator::new(&instance, &device)?;
        let frames = (0..FRAMES_IN_FLIGHT)
            .map(|_| Frame::new(&device))
            .collect::<Result<Vec<_>>>()
            .context("failed to create per-frame resources")?;

        let scene = GpuScene::empty();
        let dynamic = DynamicMeshes::new();
        let tables = ShadingTables::new(&device, &allocator, &scene, &dynamic)?;
        let frame_instances = (0..FRAMES_IN_FLIGHT)
            .map(|i| create_frame_instances(&device, &allocator, i, INITIAL_MAX_INSTANCES))
            .collect::<Result<Vec<_>>>()?;
        let frame_lights = (0..FRAMES_IN_FLIGHT)
            .map(|i| FrameLights::new(&device, &allocator, i))
            .collect::<Result<Vec<_>>>()?;
        let textures = TextureArray::new(&instance, &device, &allocator)?;
        let gi_resources =
            GiResources::new(&instance.instance, &device, &allocator, FRAMES_IN_FLIGHT)?;
        let blue_noise = Buffer::new_with_data(
            &device,
            &allocator,
            "stbn",
            &crate::blue_noise::packed_words(crate::blue_noise::STBN_VEC2),
            vk::BufferUsageFlags::STORAGE_BUFFER,
        )?;
        let denoiser = Denoiser::new(&device)?;
        let exposure =
            ExposurePass::new(&device, &allocator, denoiser.set_layout, FRAMES_IN_FLIGHT)?;
        denoiser.write_exposure_buffer(exposure.state.buffer);
        let post = PostProcessor::new(&device, &allocator, denoiser.set_layout)?;
        let trace_pass = TracePass::new(
            &device,
            FRAMES_IN_FLIGHT,
            textures.set_layout,
            denoiser.set_layout,
        )?;
        let raster_pass = crate::raster_pass::RasterPass::new(&device, textures.set_layout)?;
        let reference = if features.ray_tracing {
            Some(ReferencePass::new(
                &device,
                trace_pass.set_layout(),
                textures.set_layout,
                denoiser.set_layout,
            )?)
        } else {
            None
        };
        let gpu_timer = GpuTimer::new(&device, &instance.instance, FRAMES_IN_FLIGHT)?;
        // Built for the usual swapchain format; `recreate_swapchain` rebuilds its pipeline
        // if the surface gives us another one.
        let overlay_pass = OverlayPass::new(
            &device,
            &allocator,
            FRAMES_IN_FLIGHT,
            vk::Format::B8G8R8A8_SRGB,
        )?;
        #[cfg(feature = "egui")]
        let egui_pass = crate::egui_pass::EguiPass::new(
            &device,
            &allocator,
            FRAMES_IN_FLIGHT,
            vk::Format::B8G8R8A8_SRGB,
        )?;

        let mut renderer = Self {
            reference,
            trace_pass,
            raster_pass,
            post,
            exposure,
            denoiser,
            gpu_timer,
            pass_times: PassAccumulator::default(),
            last_gpu_frame: None,
            overlay_pass,
            #[cfg(feature = "egui")]
            egui_pass,
            post_images: None,
            post_settings: features.limit_post(PostSettings::default()),
            jitter: Jitter::default(),
            resolution: None,
            denoise_images: None,
            denoise_settings: features.limit_denoise(DenoiseSettings::default()),
            history: History::default(),
            motion: MotionTracker::default(),
            reference_settings: ReferenceSettings::default(),
            accumulator: Accumulator::default(),
            auto_exposure: None,
            exposure_reset: true,
            exposure_valid: false,
            exposure_last: None,
            exposure_readout: None,
            scene_generation: 0,
            level_keys: Vec::new(),
            frame_instances,
            frame_lights,
            lighting: LightingState::new(),
            gpu_lights: Vec::new(),
            frame_counter: 0,
            gi: GiState::default(),
            gi_resources,
            blue_noise,
            tables,
            scene,
            dynamic,
            textures,
            instance_list: Vec::new(),
            raster_draws: Vec::new(),
            instance_data: Vec::new(),
            frames,
            swapchain: None,
            allocator,
            device,
            surface,
            instance,
            options,
            features,
            window_size: window.inner_size(),
            frame_index: 0,
            needs_recreate: true,
            screenshot_requests: Vec::new(),
            wait_stats: WaitStats::default(),
        };
        renderer.recreate_swapchain()?;
        Ok(renderer)
    }

    /// Name of the GPU in use.
    #[must_use]
    pub fn gpu_name(&self) -> &str {
        &self.device.name
    }

    /// Does this renderer trace rays? `false`: the GPU has no hardware ray tracing (or
    /// `LIGHTGO_RT=off`), and the raster-only path draws the picture (docs/learn/32). Ray
    /// traced shadows and reflections, global illumination ([`Renderer::set_gi`]), ray
    /// traced primary visibility and the reference path tracer are then unavailable:
    /// settings that ask for them are accepted and ignored, and the getters return what is
    /// really in use. Menus can use this to grey those options out. Never changes during
    /// the life of the renderer.
    #[must_use]
    pub fn supports_ray_tracing(&self) -> bool {
        self.features.ray_tracing
    }

    /// Size in pixels of the images we render into (the swapchain's), or of the window
    /// before the first swapchain exists. Lay out [`Overlay`]s for this size.
    #[must_use]
    pub fn surface_size(&self) -> (u32, u32) {
        if self.needs_recreate {
            // A resize is pending: the next frame will use the new window size.
            return self.window_size;
        }
        self.swapchain
            .as_ref()
            .map_or(self.window_size, |s| (s.extent.width, s.extent.height))
    }

    /// Tell the renderer the window's drawable size changed. `(0, 0)` (minimized) pauses
    /// rendering until the size becomes non-zero again.
    pub fn resize(&mut self, width: u32, height: u32) {
        if (width, height) != self.window_size {
            self.window_size = (width, height);
            self.needs_recreate = true;
        }
    }

    /// Save the next rendered frame as a PNG at `path`. The file is written (blocking
    /// briefly for the GPU) at the end of that [`Renderer::render_frame`] call.
    ///
    /// The picture is the final swapchain image, overlay included, i.e. exactly what was
    /// presented. On the rare surface that does not allow reading swapchain images it is
    /// the ray traced image alone (a warning is logged).
    pub fn request_screenshot(&mut self, path: impl Into<PathBuf>) {
        self.screenshot_requests
            .push(ScreenshotTarget::File(path.into()));
    }

    /// Capture the next rendered frame as an in-memory PNG and pass it to `deliver`.
    ///
    /// Why a callback and not a return value: the picture does not exist yet. It is
    /// rendered by the *next* [`Renderer::render_frame`], copied by the GPU into a
    /// CPU-readable buffer, and only then encoded; `deliver` runs at the end of that call
    /// (on the calling thread). The remote-control endpoint uses this to answer a
    /// `screenshot` request a frame after it arrived (it moves the request's reply handle
    /// into the closure).
    ///
    /// While the window is minimized no frame is rendered, so `deliver` waits. If the
    /// renderer is dropped first, `deliver` is dropped without being called (a remote
    /// reply handle then answers "dropped" by itself).
    pub fn request_screenshot_png(
        &mut self,
        deliver: impl FnOnce(Result<Screenshot, String>) + Send + 'static,
    ) {
        self.screenshot_requests
            .push(ScreenshotTarget::Callback(Box::new(deliver)));
    }

    /// Number of meshes of the loaded scene: valid [`LevelInstance::mesh`] values are
    /// `0..scene_mesh_count()` (the order of `SceneAsset::meshes`).
    #[must_use]
    pub fn scene_mesh_count(&self) -> usize {
        self.scene.meshes.len()
    }

    /// Replace the level's instances: from now on the level is drawn as `instances`
    /// instead of the node list `load_scene` built. Call it every frame (or whenever the
    /// level changes) to make the level follow game data, e.g. ECS entities that tools
    /// move, recolor, spawn and delete.
    ///
    /// Cheap: it only rebuilds a CPU list (64 bytes per instance); the TLAS is rebuilt
    /// every frame anyway, and the meshes' BLASes are reused as they are. That is why only
    /// meshes uploaded by `load_scene` can be used: a new mesh would need a BLAS build.
    ///
    /// # Errors
    /// If an instance names a mesh index the scene does not have (nothing is changed).
    pub fn set_level_instances(&mut self, instances: &[LevelInstance]) -> Result<()> {
        let count = self.scene.meshes.len();
        if let Some(bad) = instances.iter().find(|i| i.mesh as usize >= count) {
            anyhow::bail!(
                "level instance uses mesh {} but the loaded scene has {count} mesh(es)",
                bad.mesh
            );
        }
        self.scene.instances.clear();
        self.scene.instance_data.clear();
        self.level_keys.clear();
        for inst in instances {
            self.level_keys.push((inst.key, inst.transform.to_matrix()));
            let mesh = &self.scene.meshes[inst.mesh as usize];
            // Scene meshes come first in the mesh-info table: table index = mesh index.
            self.scene.instances.push(accel::instance(
                mesh.blas.as_ref(),
                inst.transform.to_matrix(),
                inst.mesh,
            ));
            self.scene
                .instance_data
                .push(GpuInstanceData::with_overrides(
                    inst.color_override,
                    inst.roughness,
                    inst.metallic,
                    inst.emissive,
                ));
        }
        Ok(())
    }

    /// Set the lights and environment drawn from now on (until the next call). Call it
    /// every frame, or whenever they may have changed: it only copies the list (the GPU
    /// buffer is written at the start of each frame).
    ///
    /// Until the first call the renderer draws a default sun ([`Light::default_sun`]) and
    /// [`Environment::default`]. An empty list means no direct light at all (only the
    /// ambient term). At most [`crate::MAX_LIGHTS`] are drawn (a warning is logged once
    /// if more are given).
    pub fn set_lighting(&mut self, lights: &[Light], environment: &Environment) {
        self.lighting.set(lights, environment);
    }

    /// Manual exposure (`None`: `Environment::exposure`, as always) or automatic exposure
    /// ("eye adaptation", docs/learn/30) with these settings, from the next frame on.
    /// Cheap: call it every frame. Auto meters every frame on the GPU and adapts over time;
    /// switching it on starts at the metered value (no fade-in). In reference mode
    /// (docs/learn/27) the EV is frozen at the real-time value, so both images of a spot
    /// use the same exposure.
    pub fn set_auto_exposure(&mut self, settings: Option<&AutoExposure>) {
        if settings.is_some() && self.auto_exposure.is_none() {
            self.exposure_reset = true;
            self.exposure_valid = false;
            self.exposure_last = None;
        }
        if settings.is_none() {
            self.exposure_readout = None;
        }
        self.auto_exposure = settings.copied();
    }

    /// What the auto exposure did a couple of frames ago (multiplier, EV, target), `None`
    /// in manual mode or before the first readback.
    #[must_use]
    pub fn exposure_readout(&self) -> Option<ExposureReadout> {
        self.auto_exposure.and(self.exposure_readout)
    }

    /// [`Renderer::exposure_readout`] in words, for overlays (manual: the multiplier).
    #[must_use]
    pub fn exposure_description(&self) -> String {
        crate::exposure::describe(
            self.auto_exposure.is_some(),
            self.lighting.exposure(),
            self.exposure_readout().as_ref(),
        )
    }

    /// Set the global illumination (DDGI probes, docs/learn/20) drawn from now on. Cheap:
    /// call it every frame. Changing the probe grid (position, spacing, counts) throws the
    /// probes away and they relight over the next ~half second; tuning values (biases,
    /// hysteresis, intensity, rays) apply immediately. Off by default.
    pub fn set_gi(&mut self, settings: &GiSettings) {
        self.gi.set(&self.features.limit_gi(*settings));
    }

    /// The GI settings in use.
    #[must_use]
    pub fn gi_settings(&self) -> GiSettings {
        self.gi.settings()
    }

    /// The world-space box around every level instance (the loaded scene's meshes as
    /// placed by `load_scene` / [`Renderer::set_level_instances`]; dynamic instances do
    /// not count), or `None` without level geometry. Apps fit the automatic GI volume
    /// around it (`lg_engine::gi::auto_fit`).
    #[must_use]
    pub fn level_bounds(&self) -> Option<(lg_math::Vec3, lg_math::Vec3)> {
        let mut out: Option<(lg_math::Vec3, lg_math::Vec3)> = None;
        for inst in &self.scene.instances {
            let mesh = inst.instance_custom_index_and_mask.low_24() as usize;
            let Some(gpu) = self.scene.meshes.get(mesh) else {
                continue;
            };
            if gpu.local_aabb.is_empty() {
                continue;
            }
            // The instance's 3x4 row-major matrix -> a glam (column-major) Mat4.
            let m = inst.transform.matrix;
            let matrix = Mat4::from_cols_array(&[
                m[0], m[4], m[8], 0.0, m[1], m[5], m[9], 0.0, m[2], m[6], m[10], 0.0, m[3], m[7],
                m[11], 1.0,
            ]);
            let b = gpu.local_aabb.transformed(&matrix);
            out = Some(match out {
                None => (b.min, b.max),
                Some((lo, hi)) => (lo.min(b.min), hi.max(b.max)),
            });
        }
        out
    }

    /// Hand over an egui frame (from `egui::Context::run_ui` + `tessellate`): drawn by the
    /// next [`Renderer::render_frame`], last, on top of everything (feature `egui`).
    ///
    /// Call it once per frame before `render_frame`. Texture changes are never lost: if no
    /// frame is rendered (minimized window), they accumulate until one is.
    #[cfg(feature = "egui")]
    pub fn set_egui(
        &mut self,
        textures: egui::TexturesDelta,
        primitives: Vec<egui::ClippedPrimitive>,
        pixels_per_point: f32,
    ) {
        self.egui_pass
            .set_frame(textures, primitives, pixels_per_point);
    }

    /// The largest texture side this GPU supports (tell egui, so its font atlas fits).
    #[must_use]
    pub fn max_texture_side(&self) -> usize {
        self.device.limits.max_image_dimension2_d as usize
    }

    /// Return how long rendering was blocked (and on what) since the previous call, and
    /// start a new period. Call it about once per second next to an FPS counter.
    pub fn take_wait_stats(&mut self) -> WaitStats {
        std::mem::take(&mut self.wait_stats)
    }

    /// Average GPU time of each pass (`trace`, `temporal`, `variance`, `atrous` (all
    /// iterations together), `composite`) since the previous call, in frame order. Empty
    /// if the GPU cannot write timestamps.
    pub fn take_gpu_pass_times(&mut self) -> Vec<GpuPassTime> {
        self.pass_times.take()
    }

    /// The GPU time of each pass of the newest *measured* frame, for the perf overlay and
    /// Tracy (`lg_profile`). Timestamps are read when a frame slot is reused, so this is
    /// the frame submitted `FRAMES_IN_FLIGHT` (2) frames ago; `seq` grows by one per
    /// measured frame. `None` before the first one or without timestamp support.
    #[must_use]
    pub fn last_gpu_frame(&self) -> Option<&lg_profile::GpuFrame> {
        self.last_gpu_frame.as_ref()
    }

    /// Instances in the last frame's TLAS (level + dynamic: what rays can hit) and raster
    /// draw calls of the hybrid path (0 with ray traced primary visibility), for the
    /// perf overlay.
    #[must_use]
    pub fn frame_counts(&self) -> (usize, usize) {
        (self.instance_list.len(), self.raster_draws.len())
    }

    /// Set what the denoiser does from the next frame on (cheap: call it every frame).
    /// Out-of-range numbers are clamped ([`DenoiseSettings::sanitized`]).
    pub fn set_denoise_settings(&mut self, settings: &DenoiseSettings) {
        self.denoise_settings = self.features.limit_denoise(settings.sanitized());
    }

    /// The denoiser settings in use.
    #[must_use]
    pub fn denoise_settings(&self) -> DenoiseSettings {
        self.denoise_settings
    }

    /// Set anti-aliasing, render scale and sharpening from the next frame on (cheap: call
    /// it every frame). Out-of-range numbers are clamped ([`PostSettings::sanitized`]).
    /// Changing the render scale or switching TAA on restarts the temporal histories.
    pub fn set_post_settings(&mut self, settings: &PostSettings) {
        self.post_settings = self.features.limit_post(settings.sanitized());
    }

    /// The anti-aliasing / upscaling settings in use.
    #[must_use]
    pub fn post_settings(&self) -> PostSettings {
        self.post_settings
    }

    /// Switch the reference path tracer (docs/learn/27) on or off and set its knobs, from
    /// the next frame on (cheap: call it every frame). While it is on, the image is the
    /// running mean of one path per pixel per frame, restarted whenever the camera, the
    /// scene (instances, overrides, lights, sky) or these settings change; anti-aliasing,
    /// upscaling, sharpening and the denoiser are bypassed (the denoise and post settings
    /// are kept for when it is switched off). Exposure and tone mapping are the real-time
    /// path's.
    pub fn set_reference_settings(&mut self, settings: &ReferenceSettings) {
        self.reference_settings = self.features.limit_reference(settings.sanitized());
    }

    /// The reference path tracer's settings in use.
    #[must_use]
    pub fn reference_settings(&self) -> ReferenceSettings {
        self.reference_settings
    }

    /// Samples per pixel in the reference image after the last rendered frame (`None`
    /// while the reference mode is off): what the "REFERENCE n spp" counters show.
    #[must_use]
    pub fn reference_samples(&self) -> Option<u32> {
        self.reference_settings
            .enabled
            .then(|| self.accumulator.samples())
    }

    /// Render resolution (traced and denoised) and output resolution (shown) of the last
    /// rendered frame, `None` before the first one.
    #[must_use]
    pub fn resolution(&self) -> Option<((u32, u32), (u32, u32))> {
        self.resolution
    }

    /// Upload `scene` to the GPU (one BLAS per mesh, material and mesh-info tables, one
    /// TLAS instance per node), replacing the previous scene. Blocks until done: call it
    /// at load time, not every frame.
    ///
    /// # Errors
    /// Fails if a GPU allocation or acceleration structure build fails, or if the scene is
    /// malformed (a node pointing at a missing mesh).
    pub fn load_scene(&mut self, scene: &SceneAsset) -> Result<()> {
        // The old scene's buffers, BLASes and textures (and the descriptor sets pointing
        // at them) may be in use by frames in flight. Loading is rare: wait for the GPU.
        // SAFETY: valid device; no other thread uses it.
        unsafe { self.device.device.device_wait_idle() }?;
        // Drop the old scene *first*, and point the tables at an empty scene, so a
        // failure half way leaves a consistent (empty) state, never materials pointing at
        // freed textures. Safe: the device is idle.
        self.scene = GpuScene::empty();
        self.textures.free_from(FIRST_FREE_SLOT);
        self.tables =
            ShadingTables::new(&self.device, &self.allocator, &self.scene, &self.dynamic)?;
        self.write_descriptor_sets();
        let gpu = GpuScene::upload(&self.device, &self.allocator, &mut self.textures, scene)?;
        let tables = ShadingTables::new(&self.device, &self.allocator, &gpu, &self.dynamic)?;
        // TLASes are rebuilt every frame, and grow by themselves in `render_frame` if the
        // scene is bigger.
        self.tables = tables;
        self.scene = gpu;
        self.write_descriptor_sets();
        // A new level: nothing of the old one's history, motion or probes applies.
        self.level_keys.clear();
        self.motion.clear();
        self.history.invalidate();
        self.gi.invalidate();
        // ...and a new level is a new scene to adapt to: jump, do not fade.
        self.exposure_reset = true;
        self.scene_generation += 1;
        Ok(())
    }

    /// Add the meshes (with their materials and textures) of another glTF file, a *mesh
    /// library*, to the loaded scene, without replacing anything. Returns the new meshes'
    /// index range: use those indices in [`LevelInstance::mesh`]. The file's nodes are
    /// ignored (the app places the meshes).
    ///
    /// Blocks while the images are decoded and everything is uploaded (and waits for the
    /// GPU to go idle first, because the mesh table is replaced). Fine for an editor
    /// "import" button; not something to do every frame.
    ///
    /// # Errors
    /// If a GPU allocation or BLAS build fails (meshes uploaded before the failure stay).
    pub fn append_library(&mut self, library: &SceneAsset) -> Result<std::ops::Range<u32>> {
        // SAFETY: valid device; no other thread uses it.
        unsafe { self.device.device.device_wait_idle() }?;
        let table_len = self.scene.mesh_infos.len() + library.meshes.len() + self.dynamic.len();
        anyhow::ensure!(table_len < (1 << 24), "too many meshes for a TLAS");
        let result = self.scene.append(
            &self.device,
            &self.allocator,
            &mut self.textures,
            library,
            "mesh library",
        );
        // Rebuild the tables even on failure: some meshes may have been added.
        self.scene_generation += 1;
        self.tables =
            ShadingTables::new(&self.device, &self.allocator, &self.scene, &self.dynamic)?;
        self.write_descriptor_sets();
        let range = result?;
        Ok(u32::try_from(range.start)?..u32::try_from(range.end)?)
    }

    /// Register a mesh that can then be drawn any number of times per frame, anywhere,
    /// through [`FrameParams::instances`] (players, props...). Uploads the geometry and
    /// builds its BLAS once; `material` applies to every instance (tint per instance with
    /// [`DynamicInstance::color_tint`]). The mesh's own `material` field is ignored.
    ///
    /// Blocks until the GPU is idle and the upload is done (a few milliseconds): call it
    /// at load time or when a new kind of object first appears, not every frame. Handles
    /// stay valid across [`Renderer::load_scene`].
    ///
    /// # Errors
    /// Fails if the mesh is empty or malformed (not whole triangles), or if a GPU
    /// allocation or the BLAS build fails.
    pub fn add_mesh(&mut self, mesh: &MeshAsset, material: MaterialDesc) -> Result<MeshHandle> {
        // The mesh-info/material tables are about to be replaced, and frames in flight may
        // be reading the old ones. Like `load_scene`: rare, so just wait for the GPU.
        // SAFETY: valid device; no other thread uses it.
        unsafe { self.device.device.device_wait_idle() }?;
        // The shader reads the custom index as a 24-bit mesh table index.
        let table_len = self.scene.mesh_infos.len() + self.dynamic.len() + 1;
        anyhow::ensure!(table_len < (1 << 24), "too many meshes for a TLAS");
        let gpu = GpuMesh::upload(&self.device, &self.allocator, mesh, true)
            .with_context(|| format!("failed to upload dynamic mesh '{}'", mesh.name))?;
        let handle = self
            .dynamic
            .push(&self.device, &self.allocator, gpu, material)?;
        self.scene_generation += 1;
        self.tables =
            ShadingTables::new(&self.device, &self.allocator, &self.scene, &self.dynamic)?;
        self.write_descriptor_sets();
        log::info!(
            "Dynamic mesh '{}' registered as {handle:?}: {} triangle(s)",
            mesh.name,
            mesh.indices.len() / 3
        );
        Ok(handle)
    }

    /// Render one frame of the loaded scene, seen from `params.camera_transform`.
    ///
    /// Does nothing while the window is minimized.
    ///
    /// # Errors
    /// Returns an error on unrecoverable Vulkan failures (e.g. device lost), or if a
    /// requested screenshot cannot be written.
    pub fn render_frame(&mut self, params: &FrameParams<'_>) -> Result<()> {
        if self.window_size.0 == 0 || self.window_size.1 == 0 {
            return Ok(()); // minimized: nothing to draw into
        }
        if self.needs_recreate || self.swapchain.is_none() {
            self.recreate_swapchain()?;
        }
        if self.swapchain.is_none() || self.post_images.is_none() {
            return Ok(()); // the surface has zero area right now
        }
        // CPU-only work first, so a bad handle is reported before any GPU state changes.
        self.gather_instances(params.instances)?;

        // 1. Wait until the GPU has finished the last submission that used this slot, so we
        //    may reset and re-record its command buffer and rewrite its TLAS instances.
        // Timing uses the wall clock: fine here, it is a render diagnostic, not gameplay.
        let fence_start = Instant::now();
        let in_flight = self.frames[self.frame_index].in_flight;
        // Profiler zones (`lg_profile`, feature `profile`; nothing in a default build)
        // split this call into waiting and working.
        let fence_zone = lg_profile::zone!("render: wait GPU fence");
        // SAFETY: the fence belongs to this device.
        unsafe {
            self.device
                .device
                .wait_for_fences(&[in_flight], true, u64::MAX)
        }?;
        lg_profile::end(fence_zone);
        let acquire_start = Instant::now();
        self.wait_stats.fence += acquire_start - fence_start;

        // Now this slot's TLAS, instance data and descriptor set are unused by the GPU, so
        // this is the one safe moment to replace them if this frame has more instances than
        // they can hold. Only this slot: the other one may still be in flight, and grows
        // when its own turn comes. No GPU-wide stall needed.
        self.ensure_instance_capacity()?;
        // The reference path tracer's accumulation image, on its first frame (its set has
        // never been bound since the image was last dropped, so writing it is safe).
        let reference = self.reference_settings.enabled;
        if reference
            && let Some(extent) = self.swapchain.as_ref().map(|s| s.extent)
            && let Some(pass) = &mut self.reference
        {
            if !pass.has_image() {
                self.accumulator.invalidate();
            }
            pass.ensure_image(&self.device, &self.allocator, extent)?;
        }
        // ...and to read the GPU times this slot measured last time.
        if let Some((recorded_at, times)) = self
            .gpu_timer
            .as_mut()
            .and_then(|t| t.take(self.frame_index))
        {
            self.wait_stats.traced += 1;
            self.last_gpu_frame = Some(lg_profile::GpuFrame {
                seq: self.last_gpu_frame.as_ref().map_or(0, |f| f.seq + 1),
                recorded_at,
                passes: times.clone(),
            });
            for (label, t) in times {
                self.pass_times.add(label, t);
                match label {
                    "trace" | "raster" | "shade" | "reference" => {
                        self.wait_stats.trace_gpu += t;
                    }
                    "gi_trace" | "gi_update" | "gi_probes" => self.wait_stats.gi_gpu += t,
                    "gradient" | "grad_filter" | "temporal" | "variance" | "atrous"
                    | "composite" => {
                        self.wait_stats.denoise_gpu += t;
                    }
                    _ => self.wait_stats.post_gpu += t,
                }
            }
        }
        // ...and the auto exposure state this slot's last frame copied out.
        if let Some(readout) = self.exposure.read(self.frame_index) {
            self.exposure_readout = Some(readout);
        }
        // Same moment for the lights: this slot's lighting buffer is free to overwrite.
        let header = self
            .lighting
            .encode(self.frame_counter, &mut self.gpu_lights);
        self.frame_lights[self.frame_index].write(&header, &self.gpu_lights)?;
        // What the reference image shows besides the camera (only needed in that mode).
        let scene_digest = reference.then(|| self.scene_digest(&header));
        // ...and the GI parameters (decided now: which probes, reset or not).
        let gi_frame = self.gi.frame(
            self.denoise_settings.debug_view == crate::DebugView::GiIrradiance,
            self.gi_resources.layout,
        );
        self.gi_resources.params[self.frame_index].write(0, &[gi_frame.params])?;
        // Same moment for the overlay: this slot's vertex buffer is no longer read by the
        // GPU, so it can be overwritten (or replaced by a bigger one).
        let overlay_vertices = params.overlay.map_or(&[][..], Overlay::vertices);
        self.overlay_pass.prepare(
            &self.device,
            &self.allocator,
            self.frame_index,
            overlay_vertices,
        )?;
        #[cfg(feature = "egui")]
        if let Some(swapchain) = &self.swapchain {
            self.egui_pass.prepare(
                &self.device,
                &self.allocator,
                self.frame_index,
                swapchain.extent,
            )?;
        }

        let (Some(swapchain), Some(post_images), Some(gbuffer)) =
            (&self.swapchain, &self.post_images, &self.denoise_images)
        else {
            self.motion.abandon();
            return Ok(()); // checked above
        };
        let device = &self.device.device;
        let frame = &self.frames[self.frame_index];

        // 2. Ask the presentation engine for an image. The call returns an index right away,
        //    but the image may still be on screen: `image_available` is signalled once it
        //    is truly free, and the GPU waits on that before writing to it.
        //    With FIFO on Wayland this call is where vsync *blocks*: the driver waits until
        //    the compositor releases an image (see `WaitStats`).
        // SAFETY: valid swapchain and an unsignalled semaphore (its last wait completed,
        // as proven by the fence above).
        let acquire_zone = lg_profile::zone!("render: acquire image");
        let acquired = unsafe {
            swapchain.loader.acquire_next_image(
                swapchain.swapchain,
                u64::MAX,
                frame.image_available,
                vk::Fence::null(),
            )
        };
        self.wait_stats.acquire += acquire_start.elapsed();
        lg_profile::end(acquire_zone);
        let image_index = match acquired {
            Ok((index, suboptimal)) => {
                // Suboptimal: still usable (and the semaphore *will* be signalled, so we
                // must consume it by rendering), but recreate afterwards.
                self.needs_recreate |= suboptimal;
                index
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                // No image was acquired and nothing was signalled: just retry next frame.
                self.needs_recreate = true;
                self.motion.abandon();
                return Ok(());
            }
            Err(err) => {
                self.motion.abandon();
                return Err(err).context("vkAcquireNextImageKHR failed");
            }
        };
        let swap_image = swapchain.images[image_index as usize];
        let swap_view = swapchain.views[image_index as usize];
        let render_finished = swapchain.render_finished[image_index as usize];
        let extent = swapchain.extent;

        // A screenshot needs a CPU-readable buffer for the copy recorded below: 4 bytes per
        // pixel from the swapchain image, or 8 (RGBA16F) from the storage image.
        let shot_source = if swapchain.readable {
            ShotSource::Swapchain(swapchain.format)
        } else {
            ShotSource::Storage
        };
        let readback = match self.screenshot_requests.first() {
            Some(_) => {
                if shot_source == ShotSource::Storage {
                    log::warn!(
                        "The surface does not allow reading swapchain images: the \
                         screenshot shows the ray traced image without the overlay"
                    );
                }
                let bytes_per_pixel = match shot_source {
                    ShotSource::Swapchain(_) => 4,
                    ShotSource::Storage => 8,
                };
                Some(Buffer::new(
                    &self.device,
                    &self.allocator,
                    "screenshot readback",
                    u64::from(extent.width) * u64::from(extent.height) * bytes_per_pixel,
                    vk::BufferUsageFlags::TRANSFER_DST,
                    MemoryLocation::GpuToCpu,
                )?)
            }
            None => None,
        };

        // Only reset the fence once we know we will submit work that signals it; resetting
        // and then bailing out (e.g. out-of-date) would make the next wait hang forever.
        // SAFETY: the fence is signalled and not in use by any pending submission.
        unsafe { device.reset_fences(&[frame.in_flight]) }?;

        // 3. Record commands.
        let record_zone = lg_profile::zone!("render: record commands");
        let cmd = frame.command_buffer;
        // SAFETY: the fence wait guarantees the GPU finished with this pool's buffer.
        unsafe {
            device.reset_command_pool(frame.command_pool, vk::CommandPoolResetFlags::empty())?;
            device.begin_command_buffer(
                cmd,
                // We re-record every frame, so each recording is submitted exactly once.
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
        }

        // egui texture uploads (transfers; ordered before the GUI draw by their barriers).
        #[cfg(feature = "egui")]
        self.egui_pass.record_uploads(cmd, self.frame_index);

        // 3a. Rebuild this frame's TLAS from scratch: level instances + this frame's dynamic
        // instances (gathered above), and upload the matching per-instance data. A full
        // build of a few hundred instances takes microseconds on the GPU (see
        // docs/learn/05 for why we rebuild instead of refitting).
        self.frame_instances[self.frame_index].record(
            &self.device,
            cmd,
            &self.instance_list,
            &self.instance_data,
        )?;

        // 3b. Trace (the viewport's pixels times the render scale, into the images'
        // top-left corner), denoise and composite into the post chain's scene image.
        let full = Viewport {
            x: 0,
            y: 0,
            width: extent.width,
            height: extent.height,
        };
        let view_rect = params
            .viewport
            .unwrap_or(full)
            .clamped(extent.width, extent.height);
        // Output resolution: the rectangle shown. Render resolution: what is traced.
        let output = vk::Extent2D {
            width: view_rect.width,
            height: view_rect.height,
        };
        // Reference mode (docs/learn/27): no anti-aliasing, upscaling or sharpening (the
        // accumulated sub-pixel samples anti-alias by themselves, and the comparison wants
        // the native image) and no denoiser (nothing noisy is left after accumulation); the
        // composite then only applies the exposure and tone mapping.
        let post_settings = if reference {
            PostSettings {
                aa: AntiAliasing::Off,
                render_scale: 1.0,
                sharpen: 0.0,
                ..self.post_settings
            }
        } else {
            self.post_settings
        };
        let traced = crate::post::pass::render_size(output, &post_settings);
        // The camera's aspect ratio is the *shown* rectangle's: rounding the render size
        // may change its ratio by a hair, which must not stretch the picture (see
        // `post::math::render_extent`).
        let aspect = output.width as f32 / output.height.max(1) as f32;
        let settings = if reference {
            DenoiseSettings {
                enabled: false,
                debug_view: crate::DebugView::Final,
                ..self.denoise_settings
            }
        } else {
            self.denoise_settings
        };
        let temporal = post_settings.aa.is_temporal();
        // TAA: shift the primary rays by a sub-pixel offset, a different one every frame
        // (Halton 2,3), by shifting the projection the rays are built from. Everything
        // else (motion vectors, the history's "last frame's camera") stays *unjittered*:
        // the trace shader subtracts the jitter from the motion vectors, so a still
        // camera has zero motion and the denoiser and TAA reproject at exact texel
        // centers, never resampling (blurring) their histories by the jitter
        // (docs/learn/15, "Jitter and the denoiser").
        let jitter = self.jitter.current(
            temporal,
            pmath::jitter_phase_count(traced.height, output.height),
        );
        let prev_jitter = self.jitter.swap_last(jitter);
        let traced_size = Vec2::new(traced.width as f32, traced.height as f32);
        let unjittered = dmath::projection(params.fov_y, aspect);
        let proj = pmath::jittered_projection(unjittered, jitter, traced_size);
        let view_proj = unjittered * dmath::view_matrix(&params.camera_transform);
        let frame_state = FrameState {
            size: (traced.width, traced.height),
            output_size: (output.width, output.height),
            camera_position: params.camera_transform.translation,
            denoise_enabled: settings.enabled,
            temporal_aa: temporal,
        };
        let (reset, prev_view_proj) =
            self.history
                .begin(&frame_state, view_proj, params.reset_history);
        match reset {
            // Rare and meaningful (play/stop, focus, teleport): visible in the normal log
            // (and the remote `logs`), so tools can verify a cut really reset history.
            Some(reason @ (ResetReason::Requested | ResetReason::CameraCut)) => {
                log::info!("History reset: {reason:?}");
            }
            // Resizes happen every frame while an editor panel is dragged: debug only.
            Some(reason) => log::debug!("History reset: {reason:?}"),
            None => {}
        }
        let parity = self.history.parity();
        // Frame N+1's passes read what frame N's wrote (histories), and overwrite images
        // frame N read (with compute shaders, or with the blit/screenshot copy): wait for
        // all of that first. Barriers order everything earlier *in submission order* on
        // this queue, so this covers the previous command buffer too.
        record_frame_start_barrier(device, cmd);
        let mut push = frame_push_constants(traced, params, proj, prev_view_proj, parity);
        push.jitter = jitter.to_array();
        push.lod_bias = pmath::texture_lod_bias(temporal, traced.height, output.height);
        push.reflection_cutoff = post_settings.reflection_cutoff();
        push.reflection_bias = post_settings.reflection_bias;
        push.reflected_highlights = u32::from(post_settings.reflected_highlights);
        let raster_primary = post_settings.primary == PrimaryVisibility::Raster && !reference;
        // Reference mode: restart or continue the accumulation, or stop at the cap.
        let reference_frame = scene_digest.map(|scene| {
            let frame = self.accumulator.begin(
                AccumulationKey {
                    inv_view: push.inv_view,
                    proj: unjittered,
                    size: [traced.width, traced.height],
                    max_depth: self.reference_settings.max_depth,
                    diffuse_indirect_only: self.reference_settings.diffuse_indirect_only,
                    scene,
                },
                self.reference_settings.max_samples,
            );
            if frame.reset {
                log::debug!("Reference accumulation restarted");
            }
            frame
        });
        if let Some(timer) = &mut self.gpu_timer {
            timer.record_start(cmd, self.frame_index);
        }
        // DDGI probe update (docs/learn/20), before anything shades the scene: the
        // shading pass (and the reflection rays) read the probes this updates.
        if let Some((_, probes, rays)) = gi_frame.batch {
            if gi_frame.reset {
                self.gi_resources.record_clear(device, cmd);
            }
            let mut gi_pass = |pass, label: Option<&'static str>| {
                self.trace_pass.record_gi(
                    cmd,
                    self.frame_index,
                    self.textures.set,
                    self.denoiser.set,
                    &push,
                    pass,
                    probes,
                    rays,
                );
                // Each pass reads what the previous one wrote (rays -> atlases -> probe
                // states); the last barrier makes the atlases visible to the shading.
                record_compute_barrier(device, cmd);
                if let (Some(timer), Some(label)) = (&mut self.gpu_timer, label) {
                    timer.mark(cmd, self.frame_index, label);
                }
            };
            gi_pass(GiPass::Trace, Some("gi_trace"));
            // The two atlas updates write different images: no barrier needed between
            // them, but one dispatch after the other on one queue is simplest.
            gi_pass(GiPass::UpdateIrradiance, None);
            gi_pass(GiPass::UpdateDistance, Some("gi_update"));
            gi_pass(GiPass::ProbeState, Some("gi_probes"));
        }
        if raster_primary {
            // Hybrid renderer (docs/learn/18): rasterize which triangle each pixel sees,
            // with the same jittered projection the rays would use (reversed-Z for the
            // depth test only), so both paths sample the very same positions. The
            // shading pass then finds instance transforms in the TLAS instance array.
            push.instances_address = self.frame_instances[self.frame_index]
                .tlas
                .instances_address();
            self.raster_pass.record(
                cmd,
                self.textures.set,
                (gbuffer.visibility.image, gbuffer.visibility.view),
                (gbuffer.raster_depth.image, gbuffer.raster_depth.view),
                traced,
                crate::raster_pass::reverse_z(proj) * dmath::view_matrix(&params.camera_transform),
                push.lod_bias,
                &self.raster_draws,
            );
            if let Some(timer) = &mut self.gpu_timer {
                timer.mark(cmd, self.frame_index, "raster");
            }
        }
        // A-SVGF temporal gradients (docs/learn/14): *before* the trace, because it
        // compares with last frame's noisy lighting, which the trace overwrites. Needs a
        // history (nothing to compare with after a reset) and the denoiser.
        let gradients = settings.enabled && settings.temporal_gradients && reset.is_none();
        if gradients {
            let (w, h) = dmath::gradient_extent((traced.width, traced.height));
            let gradient_push = TracePushConstants {
                gradient_mode: 1,
                // Re-trace last frame's sample position, not this frame's (see the
                // field's doc): the same surface point, so only lighting can differ.
                gradient_offset: (prev_jitter - jitter).to_array(),
                ..push
            };
            self.trace_pass.record(
                cmd,
                self.frame_index,
                self.textures.set,
                self.denoiser.set,
                &gradient_push,
                vk::Extent2D {
                    width: w,
                    height: h,
                },
                raster_primary,
            );
            if let Some(timer) = &mut self.gpu_timer {
                timer.mark(cmd, self.frame_index, "gradient");
            }
            // The gradient pass read `lit_diffuse`, which the trace overwrites (a
            // write-after-read hazard), and wrote the gradient image.
            record_compute_barrier(device, cmd);
        }
        if let (Some(frame), Some(reference_pass)) = (reference_frame, &self.reference) {
            // The reference path tracer instead of the real-time shading: same sets 0-2
            // (scene, textures, G-buffer), the mean of all samples into lit_base.
            let flags = if self.reference_settings.diffuse_indirect_only {
                FLAG_DIFFUSE_INDIRECT_ONLY
            } else {
                0
            } | if frame.trace { 0 } else { FLAG_RESOLVE_ONLY };
            reference_pass.record(
                cmd,
                [
                    self.trace_pass.set(self.frame_index),
                    self.textures.set,
                    self.denoiser.set,
                ],
                &ReferencePush {
                    inv_view: push.inv_view,
                    inv_proj: unjittered.inverse(),
                    render_size: [traced.width, traced.height],
                    pixel_spread: push.pixel_spread,
                    lod_bias: 0.0,
                    sample_index: frame.sample_index,
                    max_depth: self.reference_settings.max_depth,
                    flags,
                    parity,
                },
                traced,
            );
            if let Some(timer) = &mut self.gpu_timer {
                timer.mark(cmd, self.frame_index, "reference");
            }
        } else {
            self.trace_pass.record(
                cmd,
                self.frame_index,
                self.textures.set,
                self.denoiser.set,
                &push,
                traced,
                raster_primary,
            );
            if let Some(timer) = &mut self.gpu_timer {
                // Raster path: this pass shades the visibility buffer (no primary rays).
                let label = if raster_primary { "shade" } else { "trace" };
                timer.mark(cmd, self.frame_index, label);
            }
        }
        record_compute_barrier(device, cmd);
        let exposure = self.lighting.exposure();
        // Auto exposure (docs/learn/30): apply the GPU's adapted value once it exists;
        // meter only the real-time image (the reference's noisy first samples must not
        // move the exposure: it is frozen there, see below).
        let exposure_flags = match self.auto_exposure {
            Some(auto) => {
                (if self.exposure_valid {
                    FLAG_AUTO_EXPOSURE
                } else {
                    0
                }) | if reference {
                    0
                } else {
                    FLAG_METER
                        | if auto.metering == Metering::CenterWeighted {
                            FLAG_METER_CENTER
                        } else {
                            0
                        }
                }
            }
            None => 0,
        };
        record_denoise(
            &self.denoiser,
            device,
            cmd,
            self.gpu_timer.as_mut().map(|t| (t, self.frame_index)),
            &settings,
            DenoisePush {
                render_size: [traced.width, traced.height],
                cur: parity,
                // FLAG_GRADIENT: record_denoise reconstructs the gradient image the
                // gradient pass wrote, and the temporal pass uses it.
                flags: if reset.is_some() { FLAG_RESET } else { 0 }
                    | if gradients { FLAG_GRADIENT } else { 0 }
                    | if post_settings.reflected_highlights {
                        FLAG_REFLECTED_HIGHLIGHTS
                    } else {
                        0
                    }
                    | exposure_flags,
                temporal_alpha: settings.temporal_alpha,
                moments_alpha: MOMENTS_ALPHA.max(settings.temporal_alpha),
                exposure,
                phi_luminance: dmath::PHI_LUMINANCE,
                phi_normal: dmath::PHI_NORMAL,
                phi_depth: dmath::PHI_DEPTH,
                max_history: MAX_HISTORY,
                debug_view: settings.debug_view.index(),
                enabled: u32::from(settings.enabled),
                // Specular virtual motion (docs/learn/19): the temporal pass rebuilds each
                // pixel's view ray and reprojects the reflected point.
                prev_view_proj,
                inv_view_proj: view_proj.inverse(),
                camera_position: params.camera_transform.translation.extend(0.0).to_array(),
                // Reflection ray reuse (docs/learn/19): only where rays are traced.
                reflect_params: [
                    push.pixel_spread,
                    if push.reflection_cutoff > 0.0 {
                        settings.reflection_reuse as f32
                    } else {
                        0.0
                    },
                    (self.frame_counter % (1 << 20)) as f32,
                    // The resolve pass divides the sample densities by 1 - bias.
                    push.reflection_bias,
                ],
                ..DenoisePush::default()
            },
            traced,
        );
        // The composite wrote the scene image; the post passes sample it. (And the
        // exposure histogram, which the adapt pass reads.)
        record_compute_barrier(device, cmd);
        if let Some(auto) = self.auto_exposure {
            // Eye adaptation for the next frame: the histogram this composite filled ->
            // the exposure the next composite applies. Render code: wall-clock dt is fine.
            let now = Instant::now();
            let dt = self
                .exposure_last
                .map_or(0.0, |last| (now - last).as_secs_f32());
            self.exposure_last = Some(now);
            // Reference mode: frozen (the EV the real-time image had at this spot). If no
            // real-time frame was ever metered (started in reference mode, or a new level),
            // the reset still happens, without a meter (the reference's first frames are
            // nearly black: measured, they meter about EV -15): the shader then starts at
            // EV 0 clamped to the range, so a locked range (min == max,
            // LIGHTGO_EXPOSURE_EV) is exact here too.
            let frozen = reference;
            let mut flags = 0;
            if frozen {
                flags |= crate::exposure::pass::FLAG_FROZEN;
            }
            if self.exposure_reset {
                flags |= crate::exposure::pass::FLAG_RESET;
            }
            self.exposure.record(
                cmd,
                self.denoiser.set,
                &ExposurePush {
                    dt,
                    exposure,
                    compensation: auto.compensation,
                    min_ev: auto.min_ev,
                    max_ev: auto.max_ev,
                    speed_up: auto.speed_up,
                    speed_down: auto.speed_down,
                    low_percent: auto.low_percent,
                    high_percent: auto.high_percent,
                    flags,
                },
                self.frame_index,
            );
            self.exposure_reset = false;
            self.exposure_valid = true;
            if let Some(timer) = &mut self.gpu_timer {
                timer.mark(cmd, self.frame_index, "exposure");
            }
        }

        // 3b'. Anti-aliasing, upscaling to the output size, sharpening.
        let gbuffer_image = |image: &Image, format| UpscaleImage {
            image: image.image,
            view: image.view,
            format,
            size: traced,
        };
        let final_index = record_post(
            &self.post,
            cmd,
            self.gpu_timer.as_mut().map(|t| (t, self.frame_index)),
            &PostFrame {
                settings: post_settings,
                render_size: traced,
                output_size: output,
                jitter,
                exposure,
                reset: reset.is_some(),
                gbuffer_parity: parity,
                history_parity: parity,
                gbuffer_set: self.denoiser.set,
                depth: gbuffer_image(&gbuffer.depth_normal[parity as usize], DEPTH_NORMAL_FORMAT),
                motion: gbuffer_image(&gbuffer.motion, MOTION_FORMAT),
                images: post_images,
            },
        );
        let final_image = post_images.image(final_index);

        // 3c. Copy to the swapchain image (into the viewport rectangle).
        let mut swap_state = record_blit_to_swapchain(
            device,
            cmd,
            final_image,
            swap_image,
            view_rect,
            view_rect != full,
        );

        // 3d. Draw the overlay on top, with the raster pipeline. The blit's writes must be
        // finished and visible before the blending *reads* them (read-after-write), and
        // the image must be in the layout color attachments use.
        if self.overlay_pass.has_vertices(self.frame_index) {
            swap_state = record_transition(
                device,
                cmd,
                swap_image,
                swap_state,
                ImageState::COLOR_ATTACHMENT,
            );
            self.overlay_pass
                .record(cmd, self.frame_index, swap_view, extent);
        }

        // 3d'. The egui GUI, last: on top of the scene and the overlay. Same attachment
        // state as the overlay (a transition only if the overlay did not draw).
        #[cfg(feature = "egui")]
        if self.egui_pass.has_draws() {
            if !self.overlay_pass.has_vertices(self.frame_index) {
                swap_state = record_transition(
                    device,
                    cmd,
                    swap_image,
                    swap_state,
                    ImageState::COLOR_ATTACHMENT,
                );
            }
            self.egui_pass
                .record_draw(cmd, self.frame_index, swap_view, extent);
        }

        // 3e. Screenshot copy, then hand the image to the presentation engine.
        if let Some(buffer) = &readback {
            swap_state = record_screenshot_copy(
                device,
                cmd,
                shot_source,
                (swap_image, swap_state),
                final_image,
                buffer,
            );
        }
        record_transition(device, cmd, swap_image, swap_state, ImageState::PRESENT);
        // SAFETY: `cmd` is in the recording state.
        unsafe { device.end_command_buffer(cmd) }?;
        lg_profile::end(record_zone);

        // 4. Submit to the graphics queue.
        let submit_zone = lg_profile::zone!("render: submit");
        let wait = [vk::SemaphoreSubmitInfo::default()
            .semaphore(frame.image_available)
            // Only the blit into the swapchain image must wait for it to be free. The TLAS
            // build and the ray tracing dispatch run earlier in the pipeline, so the GPU
            // can do them while the image is still being shown.
            .stage_mask(vk::PipelineStageFlags2::BLIT)];
        let signal = [vk::SemaphoreSubmitInfo::default()
            .semaphore(render_finished)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        let command_buffers = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
        let submit = vk::SubmitInfo2::default()
            .wait_semaphore_infos(&wait)
            .command_buffer_infos(&command_buffers)
            .signal_semaphore_infos(&signal);
        // SAFETY: all handles are valid; the command buffer is fully recorded; the fence is
        // unsignalled.
        unsafe { device.queue_submit2(self.device.graphics_queue, &[submit], frame.in_flight) }
            .context("vkQueueSubmit2 failed")?;
        lg_profile::end(submit_zone);
        // Submitted: this frame is now "the previous frame" of the next one.
        self.history.commit(frame_state, view_proj);
        if let Some(frame) = &reference_frame {
            self.accumulator.commit(frame);
        }
        self.motion.commit();
        self.jitter.commit();
        self.resolution = Some(((traced.width, traced.height), (output.width, output.height)));

        // 5. Present: the presentation engine waits for `render_finished`, then shows it.
        let wait_semaphores = [render_finished];
        let swapchains = [swapchain.swapchain];
        let indices = [image_index];
        let present = vk::PresentInfoKHR::default()
            .wait_semaphores(&wait_semaphores)
            .swapchains(&swapchains)
            .image_indices(&indices);
        let present_start = Instant::now();
        let present_zone = lg_profile::zone!("render: present");
        // SAFETY: the image was acquired this frame and is transitioned to PRESENT_SRC_KHR
        // by the submitted command buffer.
        let presented = unsafe {
            swapchain
                .loader
                .queue_present(self.device.present_queue, &present)
        };
        self.wait_stats.present += present_start.elapsed();
        lg_profile::end(present_zone);
        self.wait_stats.frames += 1;
        match presented {
            Ok(suboptimal) => self.needs_recreate |= suboptimal,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => self.needs_recreate = true,
            Err(err) => return Err(err).context("vkQueuePresentKHR failed"),
        }

        if let Some(readback) = readback {
            // Rare one-off: simply block until this frame's GPU work is done.
            // SAFETY: the fence belongs to this device and was submitted above.
            unsafe { device.wait_for_fences(&[frame.in_flight], true, u64::MAX) }?;
            let pixels = readback
                .mapped()
                .context("screenshot buffer is not host-visible")?;
            let rgba8 = match shot_source {
                ShotSource::Swapchain(format) => screenshot::swapchain_to_rgba8(pixels, format)?,
                ShotSource::Storage => screenshot::rgba16f_to_srgb8(pixels),
            };
            // `readback` is dropped at the end of this block; the fence wait proved the
            // GPU is done with it.
            deliver_screenshots(
                std::mem::take(&mut self.screenshot_requests),
                &rgba8,
                extent.width,
                extent.height,
            )?;
        }

        self.frame_index = (self.frame_index + 1) % FRAMES_IN_FLIGHT;
        self.frame_counter = self.frame_counter.wrapping_add(1);
        Ok(())
    }

    fn recreate_swapchain(&mut self) -> Result<()> {
        // The old swapchain's images (and the storage image / descriptor sets we are about
        // to replace) may still be in use by in-flight frames. Waiting for the whole device
        // is the simplest correct answer; resizes are rare.
        // SAFETY: valid device; no other thread uses it.
        unsafe { self.device.device.device_wait_idle() }?;
        let present_mode = match self.options.present_mode {
            PresentModePreference::Vsync => PresentMode::Fifo,
            PresentModePreference::Mailbox => PresentMode::Mailbox,
        };
        let new = Swapchain::new(
            &self.instance,
            &self.device,
            &self.surface,
            self.window_size,
            present_mode,
            self.swapchain.as_ref(),
        )?;
        if let Some(swapchain) = &new {
            // Free the old images first (the device is idle): peak memory stays at one set.
            self.denoise_images = None;
            self.post_images = None;
            // The post-processing images (the composite's output among them) match the
            // swapchain size, so a full-scale frame fills them and the final blit is 1:1.
            // At a render scale below 1 only their top-left part is traced.
            let post = PostImages::new(&self.device, &self.allocator, swapchain.extent)?;
            // The G-buffer and denoiser images, same size; the denoiser's set points at
            // them and at the composite's output (safe to rewrite: the device is idle).
            let denoise = DenoiseImages::new(&self.device, &self.allocator, swapchain.extent)?;
            self.denoiser.write_set(&denoise, post.scene().view);
            self.post.write_set(&post);
            self.denoise_images = Some(denoise);
            self.post_images = Some(post);
            // New, cleared images: no history.
            self.history.invalidate();
            // The reference accumulation image has the swapchain's size too: created
            // again on the next reference frame (the device is idle, its set is free).
            if let Some(reference) = &mut self.reference {
                reference.drop_image();
            }
            self.accumulator.invalidate();
            // The overlay pipeline is built for one attachment format (normally unchanged).
            self.overlay_pass.set_color_format(swapchain.format)?;
            #[cfg(feature = "egui")]
            self.egui_pass.set_color_format(swapchain.format)?;
        }
        // Assigning drops the old swapchain (after the new one was created from it).
        self.swapchain = new;
        self.needs_recreate = false;
        Ok(())
    }

    /// Fill `instance_list` / `instance_data` for this frame: the level's instances (no
    /// tint), then one per dynamic instance. Also each keyed instance's motion since last
    /// frame (recorded in `motion`, committed once the frame is submitted).
    fn gather_instances(&mut self, dynamic: &[DynamicInstance]) -> Result<()> {
        self.motion.abandon(); // anything recorded by a frame that was not submitted
        self.instance_list.clear();
        self.instance_list.extend_from_slice(&self.scene.instances);
        self.instance_data.clear();
        self.instance_data
            .extend_from_slice(&self.scene.instance_data);
        for (data, &(key, matrix)) in self.instance_data.iter_mut().zip(&self.level_keys) {
            data.motion = affine_rows(self.motion.motion(KeySpace::Level, key, matrix));
        }
        // Dynamic meshes sit right after the scene's meshes in the mesh-info table.
        let table_base = u32::try_from(self.scene.mesh_infos.len())?;
        for inst in dynamic {
            let mesh = self.dynamic.get(inst.mesh).with_context(|| {
                format!(
                    "{:?} was not returned by this renderer's add_mesh",
                    inst.mesh
                )
            })?;
            let matrix = inst.transform.to_matrix();
            self.instance_list.push(accel::instance(
                mesh.blas.as_ref(),
                matrix,
                table_base + inst.mesh.0,
            ));
            let motion = self.motion.motion(KeySpace::Dynamic, inst.key, matrix);
            self.instance_data.push(GpuInstanceData {
                tint: inst.color_tint.map_or([1.0; 4], |c| c.to_array()),
                motion: affine_rows(motion),
                ..GpuInstanceData::UNTINTED
            });
        }
        // The raster path's draws: the same instances, in the same order (the
        // visibility buffer stores the index into this list = the TLAS instance id).
        self.raster_draws.clear();
        if self.post_settings.primary == PrimaryVisibility::Raster {
            let scene_meshes = self.scene.mesh_infos.len();
            for inst in &self.instance_list {
                let mesh = inst.instance_custom_index_and_mask.low_24() as usize;
                let (info, index_count) = if mesh < scene_meshes {
                    (
                        self.scene.mesh_infos[mesh],
                        self.scene.meshes[mesh].index_count,
                    )
                } else {
                    let i = mesh - scene_meshes;
                    let count = self
                        .dynamic
                        .get(MeshHandle(u32::try_from(i)?))
                        .map_or(0, |m| m.index_count);
                    (self.dynamic.mesh_infos()[i], count)
                };
                let m = inst.transform.matrix;
                self.raster_draws.push(crate::raster_pass::RasterDraw {
                    rows: [
                        [m[0], m[1], m[2], m[3]],
                        [m[4], m[5], m[6], m[7]],
                        [m[8], m[9], m[10], m[11]],
                    ],
                    mesh: info,
                    index_count,
                });
            }
        }
        Ok(())
    }

    /// Digest of everything the reference image depends on besides the camera and its
    /// settings (`reference::SceneHasher`): the scene generation, this frame's TLAS
    /// instances and their material overrides, the lights and sky.
    fn scene_digest(&self, header: &crate::lights::GpuLightingHeader) -> u64 {
        let mut h = SceneHasher::new();
        h.u32s(&[
            self.scene_generation as u32,
            (self.scene_generation >> 32) as u32,
        ]);
        for inst in &self.instance_list {
            h.instance(
                inst.instance_custom_index_and_mask.low_24(),
                &inst.transform.matrix,
            );
        }
        for data in &self.instance_data {
            h.instance_data(data);
        }
        h.lighting(header, &self.gpu_lights);
        h.finish()
    }

    /// Grow the current frame slot's TLAS + instance data if this frame's instance list
    /// does not fit. Only call right after waiting on that slot's fence.
    fn ensure_instance_capacity(&mut self) -> Result<()> {
        let needed = u32::try_from(self.instance_list.len())?;
        let f = self.frame_index;
        if needed <= self.frame_instances[f].capacity() {
            return Ok(());
        }
        let capacity = grown_capacity(needed, INITIAL_MAX_INSTANCES);
        log::info!("Growing TLAS of frame slot {f} to {capacity} instances ({needed} needed)");
        // Assigning drops the old TLAS and buffers: safe, the fence proved the GPU is done
        // with them, and the descriptor set is repointed right below, before any new use.
        self.frame_instances[f] =
            create_frame_instances(&self.device, &self.allocator, f, capacity)?;
        self.write_frame_descriptor_set(f);
        Ok(())
    }

    /// Point every descriptor set at the current tables and per-frame TLAS/instance
    /// data. Only call while the device is idle.
    fn write_descriptor_sets(&self) {
        for f in 0..FRAMES_IN_FLIGHT {
            self.write_frame_descriptor_set(f);
        }
    }

    /// Point frame slot `f`'s descriptor set at the current resources. Only call while that
    /// slot's set is not in use by the GPU.
    fn write_frame_descriptor_set(&self, f: usize) {
        let instances = &self.frame_instances[f];
        self.trace_pass.write_set(
            f,
            &TraceResources {
                mesh_infos: self.tables.mesh_infos.buffer,
                gi_irradiance: self.gi_resources.irradiance.view,
                gi_distance: self.gi_resources.distance.view,
                gi_probes: self.gi_resources.probes.buffer,
                gi_rays: self.gi_resources.rays.buffer,
                blue_noise: self.blue_noise.buffer,
            },
            FrameBindings {
                tlas: instances.tlas.handle(),
                instance_data: instances.data.buffer,
                lights: self.frame_lights[f].buffer.buffer,
                gi_params: self.gi_resources.params[f].buffer,
            },
        );
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        // Let the GPU finish everything before the fields (and their Vulkan objects) are
        // destroyed. Ignoring the error is all we can do in Drop (e.g. device lost).
        // SAFETY: valid device; no other thread uses it.
        if let Err(err) = unsafe { self.device.device.device_wait_idle() } {
            log::error!("vkDeviceWaitIdle failed during shutdown: {err}");
        }
        log::info!("Renderer shut down");
    }
}

/// Make sure the GPU can use [`STORAGE_FORMAT`] the way we do. Desktop GPUs all can; this
/// turns an obscure validation error into a clear message if one cannot.
fn check_storage_format(instance: &Instance, device: &Device) -> Result<()> {
    // SAFETY: plain query on a valid physical device.
    let props = unsafe {
        instance
            .instance
            .get_physical_device_format_properties(device.physical, STORAGE_FORMAT)
    };
    let needed = vk::FormatFeatureFlags::STORAGE_IMAGE
        | vk::FormatFeatureFlags::BLIT_SRC
        | vk::FormatFeatureFlags::TRANSFER_SRC;
    anyhow::ensure!(
        props.optimal_tiling_features.contains(needed),
        "GPU does not support {STORAGE_FORMAT:?} as a storage/blit-source image"
    );
    Ok(())
}

/// Frame slot `slot`'s TLAS + instance data, able to hold `capacity` instances.
fn create_frame_instances(
    device: &Device,
    allocator: &GpuAllocator,
    slot: usize,
    capacity: u32,
) -> Result<FrameInstances> {
    FrameInstances::new(device, allocator, &format!("TLAS frame {slot}"), capacity)
        .with_context(|| format!("failed to create the TLAS of frame slot {slot}"))
}

/// The camera matrices for one frame, traced at `extent` (the render resolution).
///
/// The shader turns pixels into rays, so it needs the *inverse* matrices: the inverse
/// view matrix is simply the camera's own transform (camera space -> world space).
/// `proj` is the (possibly jittered) projection; `prev_view_proj` (last frame's camera,
/// for motion vectors) and `parity` come from the history.
fn frame_push_constants(
    extent: vk::Extent2D,
    params: &FrameParams,
    proj: Mat4,
    prev_view_proj: Mat4,
    parity: u32,
) -> TracePushConstants {
    // Rotation + translation only: a scaled camera would distort the rays.
    let inv_view = dmath::camera_to_world(&params.camera_transform);
    // (Projection conventions differ per API. Vulkan's NDC has depth 0..1 and +y pointing
    // *down*; an OpenGL-style matrix (y up) would render the image upside down. See
    // `denoise::math::projection`.)
    TracePushConstants {
        inv_view,
        inv_proj: proj.inverse(),
        prev_view_proj,
        render_size: [extent.width, extent.height],
        time: params.time,
        pixel_spread: crate::pbr::pixel_spread_angle(params.fov_y, extent.height),
        parity,
        lod_bias: 0.0,
        jitter: [0.0; 2],
        gradient_offset: [0.0; 2],
        gradient_mode: 0,
        reflection_cutoff: 0.0,
        instances_address: 0,
        reflection_bias: 0.0,
        reflected_highlights: 0,
    }
}

/// Record the denoiser passes and the composite (which always runs: it also tonemaps).
/// `base` carries everything but the per-pass `src`/`dst`/`step_size`. Images ping-pong
/// through `filter_img` (see `gbuffer.glsl`):
///
/// ```text
/// temporal          -> PING
/// variance   PING   -> PONG              (-> history[cur] with 0 iterations)
/// a-trous 0  PONG   -> history[cur]      next frame's diffuse history (as in SVGF)
/// a-trous 1  hist   -> PING,  2: PING -> PONG,  3: PONG -> PING,  4: PING -> PONG
/// composite  last output (+ specular history[cur]) -> storage image
/// ```
fn record_denoise(
    denoiser: &Denoiser,
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    mut timer: Option<(&mut GpuTimer, usize)>,
    settings: &DenoiseSettings,
    base: DenoisePush,
    extent: vk::Extent2D,
) {
    let mut mark = |label| {
        if let Some((t, slot)) = &mut timer {
            t.mark(cmd, *slot, label);
        }
    };
    let cur = base.cur;
    let mut final_index = cur;
    if settings.enabled {
        let pass = |pass, src, dst, step_size| {
            let push = DenoisePush {
                src,
                dst,
                step_size,
                ..base
            };
            denoiser.dispatch(cmd, pass, &push, extent);
            record_compute_barrier(device, cmd);
        };
        // A-SVGF: reconstruct the gradient image (written by the trace's gradient pass
        // into PONG, one texel per 3x3 stratum) with a few à-trous passes at that small
        // size: PONG -> PING -> PONG -> history[cur]. history[cur] is free until the
        // first à-trous pass below (this frame's history is written there; last frame's,
        // which the temporal pass reads, is history[1 - cur]); PING is the temporal
        // pass's output, so the result must not end there.
        let gradients = base.flags & FLAG_GRADIENT != 0;
        let mut gradient_src = 0;
        if gradients {
            let (w, h) = dmath::gradient_extent((extent.width, extent.height));
            let strata = vk::Extent2D {
                width: w,
                height: h,
            };
            let chain = [(PONG, PING), (PING, PONG), (PONG, cur)];
            debug_assert_eq!(chain.len() as u32, dmath::GRADIENT_ATROUS_ITERATIONS);
            for (i, (src, dst)) in chain.into_iter().enumerate() {
                let push = DenoisePush {
                    src,
                    dst,
                    step_size: 1 << i,
                    ..base
                };
                denoiser.dispatch(cmd, Pass::Gradient, &push, strata);
                record_compute_barrier(device, cmd);
            }
            gradient_src = cur;
            mark("grad_filter");
        }
        // Reflection resolve (docs/learn/19, "Noise while moving"): re-estimate every
        // traced reflection from its neighbors' rays (ratio estimator) into PONG, which
        // is free here (the gradient chain above ended in history[cur]; the variance pass
        // writes PONG only after the temporal pass has read it).
        let resolved = base.reflect_params[1] > 0.0;
        if resolved {
            denoiser.dispatch(cmd, Pass::Reflect, &base, extent);
            record_compute_barrier(device, cmd);
            mark("reflect");
        }
        let push = DenoisePush {
            src: gradient_src,
            dst: PING,
            step_size: 0,
            flags: base.flags | if resolved { FLAG_RESOLVED } else { 0 },
            ..base
        };
        denoiser.dispatch(cmd, Pass::Temporal, &push, extent);
        record_compute_barrier(device, cmd);
        mark("temporal");
        let iterations = settings.atrous_iterations;
        pass(
            Pass::Variance,
            PING,
            if iterations == 0 { cur } else { PONG },
            0,
        );
        mark("variance");
        let mut src = PONG;
        for i in 0..iterations {
            let dst = match i {
                0 => cur,
                _ if src == PING => PONG,
                _ => PING,
            };
            pass(Pass::Atrous, src, dst, dmath::atrous_step(i));
            src = dst;
        }
        if iterations > 0 {
            final_index = src;
            mark("atrous");
        }
    }
    // The composite writes the storage image; the blit's barrier waits for it.
    let push = DenoisePush {
        src: final_index,
        dst: cur,
        ..base
    };
    denoiser.dispatch(cmd, Pass::Composite, &push, extent);
    mark("composite");
}

/// The first barrier of a frame. The previous frame's compute passes wrote images this
/// frame reads (histories) or overwrites, and its blit / screenshot copy *read* the final
/// post image, which this frame's passes may overwrite (write-after-read: an execution
/// dependency on those transfer stages is enough, nothing needs to be made visible from
/// a read). A global memory barrier covers every image at once.
fn record_frame_start_barrier(device: &ash::Device, cmd: vk::CommandBuffer) {
    let barrier = [vk::MemoryBarrier2::default()
        .src_stage_mask(
            vk::PipelineStageFlags2::COMPUTE_SHADER | vk::PipelineStageFlags2::ALL_TRANSFER,
        )
        .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
        .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
        .dst_access_mask(
            vk::AccessFlags2::SHADER_SAMPLED_READ
                | vk::AccessFlags2::SHADER_STORAGE_READ
                | vk::AccessFlags2::SHADER_STORAGE_WRITE,
        )];
    // SAFETY: `cmd` is recording.
    unsafe {
        device.cmd_pipeline_barrier2(
            cmd,
            &vk::DependencyInfo::default().memory_barriers(&barrier),
        );
    }
}

/// One level piece to draw: a mesh of the loaded scene placed by `transform`. See
/// [`Renderer::set_level_instances`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LevelInstance {
    /// Index into the loaded scene's meshes (`SceneAsset::meshes`).
    pub mesh: u32,
    /// Local -> world placement (non-uniform scale is fine).
    pub transform: Transform,
    /// Replace the mesh material's base color factor (linear RGB; alpha = how much: 1
    /// replaces it, 0 keeps the material's). The base color texture still applies.
    /// `None` = the material's own color.
    pub color_override: Option<Vec4>,
    /// Replace the material's roughness (0..1, after its texture). `None` = keep.
    pub roughness: Option<f32>,
    /// Replace the material's metalness (0..1). `None` = keep.
    pub metallic: Option<f32>,
    /// Replace the material's emission (linear RGB, may exceed 1). `None` = keep.
    pub emissive: Option<lg_math::Vec3>,
    /// Stable identity across frames (e.g. the ECS entity's bits), 0 = none. Keyed
    /// pieces that move (edited live) get correct motion vectors, so the denoiser
    /// follows them; see [`crate::DynamicInstance::key`].
    pub key: u64,
}

impl LevelInstance {
    /// `mesh` at `transform`, with the material as it is.
    #[must_use]
    pub fn new(mesh: u32, transform: Transform) -> Self {
        Self {
            mesh,
            transform,
            color_override: None,
            roughness: None,
            metallic: None,
            emissive: None,
            key: 0,
        }
    }
}

/// A captured frame, encoded as PNG (see [`Renderer::request_screenshot_png`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screenshot {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Where a screenshot goes.
enum ScreenshotTarget {
    File(PathBuf),
    Callback(Box<dyn FnOnce(Result<Screenshot, String>) + Send>),
}

/// Hand one captured frame to every request: write the files, encode the PNG once for
/// all callbacks. Every callback is called (with an error if encoding failed); a file
/// error is returned after all requests were served.
fn deliver_screenshots(
    targets: Vec<ScreenshotTarget>,
    rgba8: &[u8],
    width: u32,
    height: u32,
) -> Result<()> {
    let mut png: Option<Result<Screenshot, String>> = None;
    let mut file_error = None;
    for target in targets {
        match target {
            ScreenshotTarget::File(path) => {
                match screenshot::save_png(&path, rgba8, width, height) {
                    Ok(()) => {
                        log::info!("Screenshot saved to {} ({width}x{height})", path.display())
                    }
                    Err(e) => file_error = Some(e),
                }
            }
            ScreenshotTarget::Callback(deliver) => {
                let shot = png.get_or_insert_with(|| {
                    screenshot::encode_png(rgba8, width, height)
                        .map(|png| Screenshot { png, width, height })
                        .map_err(|e| format!("{e:#}"))
                });
                deliver(shot.clone());
            }
        }
    }
    file_error.map_or(Ok(()), Err)
}

/// Where a screenshot's pixels come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShotSource {
    /// The final swapchain image (overlay included), in this 8-bit format.
    Swapchain(vk::Format),
    /// The ray traced RGBA16F storage image (no overlay): fallback for surfaces that do
    /// not allow `TRANSFER_SRC` swapchain images.
    Storage,
}

/// What the swapchain image is doing at a point of the command buffer: its layout and
/// the last stage/access that touched it. Each barrier goes from one state to the next:
/// "wait for `stage` and make `access` visible, then change the layout".
#[derive(Debug, Clone, Copy)]
struct ImageState {
    layout: vk::ImageLayout,
    stage: vk::PipelineStageFlags2,
    access: vk::AccessFlags2,
}

impl ImageState {
    /// Written by the blit from the storage image.
    const BLITTED: Self = Self {
        layout: vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        stage: vk::PipelineStageFlags2::BLIT,
        access: vk::AccessFlags2::TRANSFER_WRITE,
    };
    /// Drawn into by the overlay. Blending *reads* the attachment too, so the access
    /// includes READ: the blit's writes must be visible to it.
    const COLOR_ATTACHMENT: Self = Self {
        layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        stage: vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
        access: vk::AccessFlags2::from_raw(
            vk::AccessFlags2::COLOR_ATTACHMENT_READ.as_raw()
                | vk::AccessFlags2::COLOR_ATTACHMENT_WRITE.as_raw(),
        ),
    };
    /// Read by the screenshot copy.
    const COPY_SOURCE: Self = Self {
        layout: vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
        stage: vk::PipelineStageFlags2::COPY,
        access: vk::AccessFlags2::TRANSFER_READ,
    };
    /// Handed to the presentation engine. Presentation is synchronized by the
    /// `render_finished` semaphore, so nothing later in this queue waits: stage NONE.
    const PRESENT: Self = Self {
        layout: vk::ImageLayout::PRESENT_SRC_KHR,
        stage: vk::PipelineStageFlags2::NONE,
        access: vk::AccessFlags2::NONE,
    };
}

/// Record a barrier moving `image` from state `from` to `to`; returns `to`.
fn record_transition(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    from: ImageState,
    to: ImageState,
) -> ImageState {
    // Only *writes* need to be made available; a previous read just needs the execution
    // dependency (the src stage), so read-only access bits are dropped from the src side.
    let src_access =
        from.access & (vk::AccessFlags2::TRANSFER_WRITE | vk::AccessFlags2::COLOR_ATTACHMENT_WRITE);
    let barrier = [vk::ImageMemoryBarrier2::default()
        .src_stage_mask(from.stage)
        .src_access_mask(src_access)
        .dst_stage_mask(to.stage)
        .dst_access_mask(to.access)
        .old_layout(from.layout)
        .new_layout(to.layout)
        .image(image)
        .subresource_range(color_subresource_range())];
    // SAFETY: `cmd` is recording; the image is alive for the whole submission and is in
    // `from.layout` at this point of the command buffer (the caller tracks it).
    unsafe {
        device.cmd_pipeline_barrier2(
            cmd,
            &vk::DependencyInfo::default().image_memory_barriers(&barrier),
        );
    }
    to
}

/// Blit the top-left `rect`-sized part of the final post image (in GENERAL, which
/// allows transfers too) into `rect` of the swapchain image. With `clear_first`, the
/// whole swapchain image is cleared to dark grey before (the viewport does not cover it;
/// GUI panels go on top). Returns the swapchain image's state ([`ImageState::BLITTED`]).
fn record_blit_to_swapchain(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    storage: &Image,
    swap_image: vk::Image,
    rect: Viewport,
    clear_first: bool,
) -> ImageState {
    // The swapchain image is written by a clear (if any) and the blit. Both are
    // "transfer" operations, in different stages: CLEAR and BLIT.
    let swap_dst_stage = if clear_first {
        vk::PipelineStageFlags2::CLEAR | vk::PipelineStageFlags2::BLIT
    } else {
        vk::PipelineStageFlags2::BLIT
    };
    let to_transfer = [
        // Final image: compute shader writes must be finished and visible to the
        // transfer reads (read-after-write). ALL_TRANSFER covers both the blit and a
        // possible screenshot copy. It stays in GENERAL (no layout change), where the
        // post passes keep it.
        vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::ALL_TRANSFER)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .image(storage.image)
            .subresource_range(color_subresource_range()),
        // Swapchain image: UNDEFINED (we overwrite it all) -> TRANSFER_DST. The src stage
        // is the stage our submit waits `image_available` at (BLIT), which chains this
        // transition after the semaphore wait, i.e. after the image is really free.
        vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::BLIT)
            .src_access_mask(vk::AccessFlags2::NONE)
            .dst_stage_mask(swap_dst_stage)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .image(swap_image)
            .subresource_range(color_subresource_range()),
    ];

    let offset = |x: u32, y: u32| vk::Offset3D {
        x: i32::try_from(x).unwrap_or(i32::MAX),
        y: i32::try_from(y).unwrap_or(i32::MAX),
        z: 0,
    };
    let corner = |x: u32, y: u32| vk::Offset3D {
        z: 1,
        ..offset(x, y)
    };
    // A blit (unlike a plain copy) converts between formats: RGBA16F linear in, the
    // swapchain's 8-bit sRGB out (the hardware applies the sRGB encoding). Same size on
    // both sides (we traced exactly `rect`'s pixel count), so no scaling happens and
    // NEAREST filtering is exact.
    let blit = [vk::ImageBlit::default()
        .src_subresource(color_layers())
        .src_offsets([offset(0, 0), corner(rect.width, rect.height)])
        .dst_subresource(color_layers())
        .dst_offsets([
            offset(rect.x, rect.y),
            corner(rect.x + rect.width, rect.y + rect.height),
        ])];
    debug_assert!(rect.width <= storage.extent.width && rect.height <= storage.extent.height);

    // SAFETY: `cmd` is recording; both images stay alive until the submission completes;
    // layouts match the barriers recorded just before; the regions lie inside both images
    // (`rect` was clamped to the swapchain extent, which the storage image matches).
    unsafe {
        device.cmd_pipeline_barrier2(
            cmd,
            &vk::DependencyInfo::default().image_memory_barriers(&to_transfer),
        );
        if clear_first {
            // Dark grey, the egui panel color: no flash of another color at a panel edge
            // while the window is being resized. (Values are linear; ~0.01 is sRGB ~27.)
            let color = vk::ClearColorValue {
                float32: [0.01, 0.01, 0.01, 1.0],
            };
            device.cmd_clear_color_image(
                cmd,
                swap_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &color,
                &[color_subresource_range()],
            );
            // Write-after-write on the same image (the clear, then the blit): the blit
            // must not start before the clear is done, or the clear could overwrite it.
            let after_clear = [vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::CLEAR)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::BLIT)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .image(swap_image)
                .subresource_range(color_subresource_range())];
            device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&after_clear),
            );
        }
        device.cmd_blit_image(
            cmd,
            storage.image,
            vk::ImageLayout::GENERAL,
            swap_image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &blit,
            vk::Filter::NEAREST,
        );
    }
    ImageState::BLITTED
}

/// Copy the screenshot's pixels into `buffer` and make them visible to the CPU once the
/// frame's fence signals. From the swapchain image (`swap`: image + its current state,
/// moved to TRANSFER_SRC first) or from the final post image (`storage`, GENERAL, made
/// visible to transfers by [`record_blit_to_swapchain`]). Returns the swapchain image's
/// new state.
fn record_screenshot_copy(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    source: ShotSource,
    swap: (vk::Image, ImageState),
    storage: &Image,
    buffer: &Buffer,
) -> ImageState {
    let (swap_image, mut swap_state) = swap;
    let (src_image, src_layout) = match source {
        ShotSource::Swapchain(_) => {
            swap_state =
                record_transition(device, cmd, swap_image, swap_state, ImageState::COPY_SOURCE);
            (swap_image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
        }
        ShotSource::Storage => (storage.image, vk::ImageLayout::GENERAL),
    };
    let extent = storage.extent; // same size as the swapchain image
    // Raw copy of the pixels, rows tightly packed (row length 0 = width).
    let region = [vk::BufferImageCopy::default()
        .buffer_offset(0)
        .buffer_row_length(0)
        .buffer_image_height(0)
        .image_subresource(color_layers())
        .image_extent(vk::Extent3D {
            width: extent.width,
            height: extent.height,
            depth: 1,
        })];
    // Make the copy's writes visible to the CPU once the fence is signalled.
    let to_host = [vk::BufferMemoryBarrier2::default()
        .src_stage_mask(vk::PipelineStageFlags2::COPY)
        .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
        .dst_stage_mask(vk::PipelineStageFlags2::HOST)
        .dst_access_mask(vk::AccessFlags2::HOST_READ)
        .buffer(buffer.buffer)
        .offset(0)
        .size(vk::WHOLE_SIZE)];
    // SAFETY: `cmd` is recording; the source image is in `src_layout` (barrier above, or
    // GENERAL where the post passes keep it); image and buffer outlive the submission (the renderer waits
    // for the fence before dropping the buffer); the buffer holds width x height pixels.
    unsafe {
        device.cmd_copy_image_to_buffer(cmd, src_image, src_layout, buffer.buffer, &region);
        device.cmd_pipeline_barrier2(
            cmd,
            &vk::DependencyInfo::default().buffer_memory_barriers(&to_host),
        );
    }
    swap_state
}

/// Mip 0, layer 0 of a color image (for blits and copies).
fn color_layers() -> vk::ImageSubresourceLayers {
    vk::ImageSubresourceLayers::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .mip_level(0)
        .base_array_layer(0)
        .layer_count(1)
}

#[cfg(test)]
mod tests {
    use super::Viewport;

    #[test]
    fn viewport_is_clamped_to_the_image() {
        let v = |x, y, width, height| Viewport {
            x,
            y,
            width,
            height,
        };
        assert_eq!(v(10, 20, 100, 50).clamped(800, 600), v(10, 20, 100, 50));
        // Sticks out: cut at the image edge.
        assert_eq!(
            v(700, 500, 300, 300).clamped(800, 600),
            v(700, 500, 100, 100)
        );
        // Empty or outside: still at least one pixel inside the image.
        assert_eq!(v(900, 0, 0, 10).clamped(800, 600), v(799, 0, 1, 10));
    }
}
