//! The OS window.

use std::sync::Arc;

use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle,
};

/// The game window. Cheap to clone: every clone refers to the same OS window.
///
/// Why an `Arc`? The renderer creates a Vulkan *surface* from this window's raw handles,
/// and that surface must never outlive the window. By holding a clone, the renderer keeps
/// the window alive for as long as it needs it, with no `unsafe` contract for callers.
#[derive(Clone)]
pub struct Window {
    inner: Arc<winit::window::Window>,
}

impl Window {
    pub(crate) fn new(inner: winit::window::Window) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Size of the drawable area in physical pixels, `(width, height)`.
    /// Can be `(0, 0)` while the window is minimized.
    #[must_use]
    pub fn inner_size(&self) -> (u32, u32) {
        let size = self.inner.inner_size();
        (size.width, size.height)
    }

    /// Ask the OS to schedule another frame.
    pub fn request_redraw(&self) {
        self.inner.request_redraw();
    }

    /// Ask the OS to resize the drawable area. The OS may ignore or adjust the request;
    /// the real new size arrives later through [`crate::App::resized`].
    pub fn request_inner_size(&self, width: u32, height: u32) {
        let _ = self
            .inner
            .request_inner_size(winit::dpi::PhysicalSize::new(width, height));
    }

    /// Change the window title.
    pub fn set_title(&self, title: &str) {
        self.inner.set_title(title);
    }
}

// Forward the raw-window-handle traits so graphics APIs (ash-window) can create surfaces.
impl HasWindowHandle for Window {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        self.inner.window_handle()
    }
}

impl HasDisplayHandle for Window {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        self.inner.display_handle()
    }
}
