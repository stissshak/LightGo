//! LightGo renderer.
//!
//! Milestone 2: a Vulkan 1.3 backend that ray traces a single rotating triangle. A compute
//! shader uses ray queries against a per-frame TLAS, writes into a storage image, which is
//! blitted to the swapchain. The public surface is just [`Renderer`]; the Vulkan plumbing
//! lives in the private [`vulkan`] module, one file per concept.
//!
//! New to Vulkan? Read `docs/learn/01-vulkan-basics.md`, then
//! `docs/learn/03-ray-tracing-basics.md`.

mod renderer;
mod screenshot;
mod trace_pass;
mod vulkan;

pub use renderer::{PresentModePreference, Renderer, RendererOptions};
pub use vulkan::device::NoSuitableGpuError;
