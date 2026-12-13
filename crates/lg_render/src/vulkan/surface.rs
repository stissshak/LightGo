//! The *surface*: Vulkan's handle to "the drawable area of an OS window".
//!
//! Vulkan itself knows nothing about windows. A `VkSurfaceKHR` (from the instance extension
//! VK_KHR_surface plus a platform-specific one such as VK_KHR_wayland_surface) is the bridge.
//! We need it early: choosing a GPU requires asking "can this GPU present to this surface?".

use anyhow::{Context, Result};
use ash::{khr, vk};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

use super::instance::Instance;

pub struct Surface {
    pub loader: khr::surface::Instance,
    pub surface: vk::SurfaceKHR,
    /// Keeps the OS window alive for as long as the surface exists (dropped after it).
    _window: lg_platform::Window,
}

impl Surface {
    pub fn new(instance: &Instance, window: &lg_platform::Window) -> Result<Self> {
        let display = window.display_handle()?.as_raw();
        let handle = window.window_handle()?.as_raw();
        // SAFETY: the raw handles come from a live window, and we store a clone of that
        // window in `self`, so it outlives the surface. The surface is destroyed in `Drop`
        // before the instance (enforced by the Renderer's field order).
        let surface = unsafe {
            ash_window::create_surface(&instance.entry, &instance.instance, display, handle, None)
        }
        .context("failed to create a Vulkan surface for the window")?;
        Ok(Self {
            loader: khr::surface::Instance::new(&instance.entry, &instance.instance),
            surface,
            _window: window.clone(),
        })
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: the swapchain built on this surface has already been destroyed (Renderer
        // field order), and the instance is still alive.
        unsafe { self.loader.destroy_surface(self.surface, None) };
    }
}
