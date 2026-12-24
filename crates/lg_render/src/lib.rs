//! LightGo renderer.
//!
//! Milestone 3: a Vulkan 1.3 backend that ray traces a glTF scene (loaded by `lg_assets`)
//! with ray traced shadows from any number of lights ([`Renderer::set_lighting`], see
//! `docs/learn/12-lights.md`). A compute shader uses ray queries against a per-frame TLAS, writes into
//! a storage image, which is blitted to the swapchain. A 2D [`Overlay`] (HUD: rectangles,
//! lines, bitmap-font text) is then rasterized on top of the swapchain image. The public
//! surface is [`Renderer`] (`load_scene`, `add_mesh`, `render_frame(&FrameParams)`) and
//! the overlay API; the Vulkan plumbing lives in the private `vulkan` module, one file
//! per concept.
//!
//! Milestone 7a: the lighting is denoised (an SVGF-style spatiotemporal filter over a
//! G-buffer, see [`denoise`] and `docs/learn/14-denoising.md`), so soft shadows can use
//! one shadow ray per light. [`Renderer::set_denoise_settings`] switches it and picks
//! debug views.
//!
//! Milestone 7b (stage 1): anti-aliasing (FXAA, SMAA, TAA), a render scale below native
//! with upscaling (TAAU, or bicubic for the other modes) and CAS sharpening, all after
//! the tonemap ([`post`], `docs/learn/15-anti-aliasing-and-upscaling.md`), chosen with
//! [`Renderer::set_post_settings`].
//!
//! Milestone 7d: dynamic diffuse global illumination ([`gi`], DDGI probes ray traced every
//! frame; `docs/learn/20-global-illumination.md`), chosen with [`Renderer::set_gi`].
//!
//! Auto exposure (eye adaptation): a GPU luminance histogram metered every frame and an
//! adapted exposure, without CPU round trips ([`exposure`],
//! `docs/learn/30-exposure-and-sky-light.md`), chosen with [`Renderer::set_auto_exposure`].
//!
//! Reference path tracer: a ground-truth render mode at the same camera, for comparing
//! the real-time image against ([`mod@reference`], `docs/learn/27-reference-path-tracer.md`),
//! switched with [`Renderer::set_reference_settings`].
//!
//! GPUs without hardware ray tracing are supported by a raster-only path with fewer effects
//! ([`Renderer::supports_ray_tracing`], `docs/learn/32-without-ray-tracing.md`).
//!
//! Feature `egui`: a painter for [egui](https://github.com/emilk/egui) GUIs
//! ([`Renderer::set_egui`]), drawn last, on top of the frame and the overlay. The editor
//! (`apps/editor`) uses it; see `docs/learn/11-editor.md`.
//!
//! New to Vulkan? Read `docs/learn/01-vulkan-basics.md`, then
//! `docs/learn/03-ray-tracing-basics.md`, `docs/learn/05-scenes-and-shadows.md` and
//! `docs/learn/08-overlay-and-hud.md`.

pub mod blue_noise;
pub mod denoise;
mod dynamic;
#[cfg(feature = "egui")]
mod egui_pass;
#[cfg(feature = "egui")]
mod egui_textures;
pub mod exposure;
mod features;
mod font;
pub mod gi;
mod gpu_timer;
mod lights;
mod overlay;
mod overlay_pass;
pub mod pbr;
pub mod perf_overlay;
pub mod post;
pub mod raster_pass;
pub mod reference;
mod renderer;
mod scene;
mod screenshot;
mod textures;
mod trace_pass;
mod vulkan;

pub use denoise::{DEFAULT_REFLECTION_REUSE, DebugView, DenoiseSettings};
pub use dynamic::{DynamicInstance, MaterialDesc, MeshHandle};
pub use exposure::{AutoExposure, ExposureReadout};
pub use gi::{GiSettings, GiVolumeDesc};
pub use gpu_timer::GpuPassTime;
pub use lights::{Environment, Light, LightType, MAX_LIGHTS};
pub use overlay::{Anchor, Color, Overlay, OverlayVertex, srgb_to_linear, text_size};
pub use perf_overlay::draw_perf_overlay;
pub use post::{
    AntiAliasing, DEFAULT_REFLECTION_BIAS, DEFAULT_REFLECTION_CUTOFF, PostSettings,
    PrimaryVisibility,
};
pub use reference::ReferenceSettings;
pub use renderer::{
    FrameParams, LevelInstance, PresentModePreference, Renderer, RendererOptions, Screenshot,
    Viewport, WaitStats,
};
pub use textures::mip_count;
pub use vulkan::device::NoSuitableGpuError;
