//! LightGo renderer.
//!
//! Milestone 3: a Vulkan 1.3 backend that ray traces a glTF scene (loaded by `lg_assets`)
//! with sun shadows. A compute shader uses ray queries against a per-frame TLAS, writes into
//! a storage image, which is blitted to the swapchain. A 2D [`Overlay`] (HUD: rectangles,
//! lines, bitmap-font text) is then rasterized on top of the swapchain image. The public
//! surface is [`Renderer`] (`load_scene`, `add_mesh`, `render_frame(&FrameParams)`) and
//! the overlay API; the Vulkan plumbing lives in the private [`vulkan`] module, one file
//! per concept.
//!
//! New to Vulkan? Read `docs/learn/01-vulkan-basics.md`, then
//! `docs/learn/03-ray-tracing-basics.md`, `docs/learn/05-scenes-and-shadows.md` and
//! `docs/learn/08-overlay-and-hud.md`.

mod dynamic;
mod font;
mod overlay;
mod overlay_pass;
mod renderer;
mod scene;
mod screenshot;
mod trace_pass;
mod vulkan;

pub use dynamic::{DynamicInstance, MaterialDesc, MeshHandle};
pub use overlay::{Anchor, Color, Overlay, OverlayVertex, srgb_to_linear, text_size};
pub use renderer::{
    FrameParams, LevelInstance, PresentModePreference, Renderer, RendererOptions, Screenshot,
    WaitStats,
};
pub use vulkan::device::NoSuitableGpuError;
