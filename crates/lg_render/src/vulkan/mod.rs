//! Vulkan backend building blocks.
//!
//! Each type owns one group of Vulkan objects and destroys them in its `Drop` impl (RAII).
//! Vulkan objects must be destroyed *child first*: image views before the swapchain, the
//! swapchain before the device, the device and surface before the instance. The
//! [`crate::Renderer`] struct declares its fields in exactly that order, because Rust drops
//! struct fields top to bottom.

pub mod accel;
pub mod device;
pub mod frame;
pub mod instance;
pub mod memory;
mod select;
pub mod shader;
pub mod surface;
pub mod swapchain;
