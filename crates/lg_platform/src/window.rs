//! The OS window.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use winit::window::CursorGrabMode;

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
    /// Is the cursor currently captured (grabbed + hidden)? Shared by all clones. An atomic
    /// rather than a `Cell` because `Window` must stay `Send + Sync` (the renderer may hold
    /// a clone on another thread later); `Relaxed` is enough, it guards no other data.
    cursor_captured: Arc<AtomicBool>,
    /// A resize the OS applied immediately in [`Window::request_inner_size`] (Wayland
    /// does this: the client picks its own surface size). winit sends *no* `Resized`
    /// event in that case, so the runner reports it to the app after the frame. A mutex
    /// for the same `Send + Sync` reason as above.
    pending_resize: Arc<Mutex<Option<(u32, u32)>>>,
}

impl Window {
    pub(crate) fn new(inner: winit::window::Window) -> Self {
        Self {
            inner: Arc::new(inner),
            cursor_captured: Arc::new(AtomicBool::new(false)),
            pending_resize: Arc::new(Mutex::new(None)),
        }
    }

    /// Capture the mouse for FPS controls (`true`), or give it back (`false`).
    ///
    /// Capturing **grabs** the cursor and **hides** it:
    /// - `CursorGrabMode::Locked` pins the cursor in place (Wayland, macOS). Ideal.
    /// - Where locking isn't supported (Windows, X11) we fall back to `Confined`: the
    ///   cursor can't leave the window but may still slide to its edge. That's fine because
    ///   aiming reads *raw* mouse motion (`DeviceEvent::MouseMotion`, see
    ///   [`InputState::mouse_delta`](crate::InputState::mouse_delta)), which keeps
    ///   reporting movement even when the cursor is stuck against an edge.
    ///
    /// The platform layer releases the capture automatically when the window loses focus
    /// (alt-tab must give the user their mouse back); check [`Window::is_cursor_captured`]
    /// and re-capture e.g. on the next click into the window.
    ///
    /// Returns whether the cursor is captured afterwards: `false` if the OS refused (it can,
    /// e.g. while the window isn't focused).
    pub fn set_cursor_captured(&self, captured: bool) -> bool {
        if captured {
            let grab = self
                .inner
                .set_cursor_grab(CursorGrabMode::Locked)
                .or_else(|_| self.inner.set_cursor_grab(CursorGrabMode::Confined));
            match grab {
                Ok(()) => {
                    self.inner.set_cursor_visible(false);
                    self.cursor_captured.store(true, Ordering::Relaxed);
                    true
                }
                Err(err) => {
                    log::warn!("could not capture the cursor: {err}");
                    false
                }
            }
        } else {
            self.release_cursor();
            false
        }
    }

    /// Is the cursor captured right now (see [`Window::set_cursor_captured`])?
    #[must_use]
    pub fn is_cursor_captured(&self) -> bool {
        self.cursor_captured.load(Ordering::Relaxed)
    }

    pub(crate) fn release_cursor(&self) {
        if let Err(err) = self.inner.set_cursor_grab(CursorGrabMode::None) {
            log::warn!("could not release the cursor: {err}");
        }
        self.inner.set_cursor_visible(true);
        self.cursor_captured.store(false, Ordering::Relaxed);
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
    /// the real new size arrives through [`crate::App::resized`] (later, or right after
    /// this frame when the OS applied it on the spot, as Wayland does).
    pub fn request_inner_size(&self, width: u32, height: u32) {
        let applied = self
            .inner
            .request_inner_size(winit::dpi::PhysicalSize::new(width, height));
        if let Some(size) = applied {
            *self
                .pending_resize
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some((size.width, size.height));
        }
    }

    /// The size applied immediately by [`Window::request_inner_size`], once.
    pub(crate) fn take_pending_resize(&self) -> Option<(u32, u32)> {
        self.pending_resize
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Physical pixels per logical pixel (1.0 on a standard display, 2.0 on a "Retina" /
    /// 200% display). GUIs lay out in logical units so text has the same physical size
    /// everywhere.
    #[must_use]
    pub fn scale_factor(&self) -> f64 {
        self.inner.scale_factor()
    }

    /// The winit window, for in-crate integrations (`EguiInput`).
    #[cfg(feature = "egui")]
    pub(crate) fn winit(&self) -> &winit::window::Window {
        &self.inner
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
