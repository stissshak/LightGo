//! LightGo renderer.
//!
//! Milestone 1: a Vulkan 1.3 backend that clears the window to a color each frame, using
//! dynamic rendering and synchronization2. The public surface is just [`Renderer`]; the
//! Vulkan plumbing lives in the private [`vulkan`] module, one file per concept.
//!
//! New to Vulkan? Read `docs/learn/01-vulkan-basics.md` first.

mod renderer;
mod vulkan;

pub use renderer::{PresentModePreference, Renderer, RendererOptions};
pub use vulkan::device::NoSuitableGpuError;
