//! The event loop and the [`App`] callbacks.
//!
//! winit 0.30 uses the `ApplicationHandler` trait: winit owns the loop and calls our
//! handler for every event. [`Runner`] is that handler; it forwards the interesting events
//! to the game's [`App`] as simple calls.

use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, DeviceEvents, EventLoop};
use winit::keyboard::PhysicalKey;
use winit::window::WindowId;

use crate::{InputState, Window};

/// Whether the app wants to keep running after a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppControl {
    Continue,
    Exit,
}

/// Initial window settings.
#[derive(Debug, Clone)]
pub struct WindowConfig {
    pub title: String,
    pub width: u32,
    pub height: u32,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            title: "LightGo".to_owned(),
            width: 1280,
            height: 720,
        }
    }
}

/// Callbacks the platform layer drives. Errors returned from any callback stop the loop and
/// are returned from [`run`].
pub trait App {
    /// Called once, as soon as the window exists. Create the renderer here.
    fn init(&mut self, window: &Window) -> anyhow::Result<()>;

    /// The drawable size changed (physical pixels). `(0, 0)` means minimized.
    fn resized(&mut self, width: u32, height: u32);

    /// Called once per frame (as fast as the renderer's present mode allows).
    /// `input` holds the state accumulated since the previous frame.
    fn frame(&mut self, window: &Window, input: &InputState) -> anyhow::Result<AppControl>;

    /// Every OS window event, before the platform layer turns it into [`InputState`].
    ///
    /// Games ignore this (the default does nothing). A GUI toolkit needs more than
    /// `InputState` has: typed *text* (with the keyboard layout and dead keys applied),
    /// IME composition, scale factor changes, every button and the exact event order
    /// (`InputState` has the cursor position and the wheel, enough for a game's own
    /// menus). The editor hands these to egui through `EguiInput` (feature `egui`). The
    /// event is opaque on purpose ([`RawWindowEvent`]), so winit types still stay inside
    /// this crate.
    fn raw_window_event(&mut self, _window: &Window, _event: &RawWindowEvent<'_>) {}

    /// The user asked to close the window (its close button, Alt+F4). Return `true`
    /// (the default) to close now, `false` to keep running: the editor does that to ask
    /// about unsaved changes first, then exits itself with [`AppControl::Exit`].
    fn close_requested(&mut self) -> bool {
        true
    }
}

/// One OS window event, passed through untouched (see [`App::raw_window_event`]). Only
/// code inside `lg_platform` (such as `EguiInput`) can look inside.
pub struct RawWindowEvent<'a>(
    #[cfg_attr(not(feature = "egui"), allow(dead_code))] pub(crate) &'a WindowEvent,
);

/// Open a window and run `app` until it exits or the window is closed.
///
/// # Errors
/// Returns an error if the event loop or window cannot be created, or if an [`App`]
/// callback returns one.
pub fn run<A: App>(config: WindowConfig, app: A) -> anyhow::Result<()> {
    let event_loop = EventLoop::new()?;
    // Poll: run the loop continuously instead of sleeping until the next OS event. A game
    // redraws every frame anyway; vsync (FIFO present mode) is what limits the frame rate.
    event_loop.set_control_flow(ControlFlow::Poll);
    // Raw device events (mouse motion for aiming) only while our window has focus: an FPS
    // camera must not spin while the user moves the mouse in another program. This is
    // winit's default; we set it explicitly because the aiming code relies on it.
    event_loop.listen_device_events(DeviceEvents::WhenFocused);

    let mut runner = Runner {
        config,
        app: Some(app),
        window: None,
        input: InputState::default(),
        error: None,
    };
    event_loop.run_app(&mut runner)?;
    match runner.error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

struct Runner<A: App> {
    config: WindowConfig,
    // Field order matters for drop order: the app (which owns the renderer and its Vulkan
    // surface) must be destroyed before the window. We also drop both explicitly in
    // `exiting`, while the event loop is still alive.
    app: Option<A>,
    window: Option<Window>,
    input: InputState,
    error: Option<anyhow::Error>,
}

impl<A: App> Runner<A> {
    fn fail(&mut self, event_loop: &ActiveEventLoop, err: anyhow::Error) {
        log::error!("{err:#}");
        self.error = Some(err);
        event_loop.exit();
    }
}

impl<A: App> ApplicationHandler for Runner<A> {
    // On desktop `resumed` is called once at startup; it is the earliest point where winit
    // allows creating windows.
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = winit::window::Window::default_attributes()
            .with_title(self.config.title.clone())
            .with_inner_size(winit::dpi::PhysicalSize::new(
                self.config.width,
                self.config.height,
            ));
        let window = match event_loop.create_window(attributes) {
            Ok(w) => Window::new(w),
            Err(err) => return self.fail(event_loop, err.into()),
        };
        let result = match self.app.as_mut() {
            Some(app) => app.init(&window),
            None => Ok(()),
        };
        self.window = Some(window);
        if let Err(err) = result {
            self.fail(event_loop, err);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let (Some(app), Some(window)) = (self.app.as_mut(), self.window.as_ref()) else {
            return;
        };
        // Redraws are our own frame tick, not input: no need to show them to the app.
        if !matches!(event, WindowEvent::RedrawRequested) {
            app.raw_window_event(window, &RawWindowEvent(&event));
        }
        match event {
            WindowEvent::CloseRequested => {
                if app.close_requested() {
                    event_loop.exit();
                }
            }
            WindowEvent::Resized(size) => {
                log::debug!("window resized to {}x{}", size.width, size.height);
                app.resized(size.width, size.height);
            }
            WindowEvent::Focused(false) => {
                // We won't see key-up events while unfocused, so forget held keys (no
                // "stuck W" after alt-tab), and hand the mouse back to the OS.
                self.input.clear();
                if window.is_cursor_captured() {
                    window.release_cursor();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    self.input
                        .key_event(code, event.state == ElementState::Pressed);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.input
                    .button_event(button, state == ElementState::Pressed);
            }
            // The absolute cursor position, for menus (aiming uses raw `MouseMotion`
            // below; see the `input` module docs for why there are two).
            WindowEvent::CursorMoved { position, .. } => {
                self.input.cursor_moved(Some((position.x, position.y)));
            }
            WindowEvent::CursorLeft { .. } => self.input.cursor_moved(None),
            WindowEvent::MouseWheel { delta, .. } => match delta {
                MouseScrollDelta::LineDelta(x, y) => self.input.scrolled(x, y, false),
                MouseScrollDelta::PixelDelta(p) => {
                    self.input.scrolled(p.x as f32, p.y as f32, true);
                }
            },
            WindowEvent::RedrawRequested => {
                let result = app.frame(window, &self.input);
                self.input.end_frame();
                if let Some((width, height)) = window.take_pending_resize() {
                    log::debug!("window resized to {width}x{height} (applied on request)");
                    app.resized(width, height);
                }
                match result {
                    Ok(AppControl::Continue) => {}
                    Ok(AppControl::Exit) => event_loop.exit(),
                    Err(err) => self.fail(event_loop, err),
                }
            }
            _ => {}
        }
    }

    // Device events come straight from the input device, not from the window. For aiming
    // we want `MouseMotion` (raw, unaccelerated counts) rather than
    // `WindowEvent::CursorMoved` (cursor position in pixels): the cursor position stops
    // changing when it is locked or hits the window edge, and it has the OS pointer
    // acceleration applied, which ruins muscle memory.
    fn device_event(&mut self, _: &ActiveEventLoop, _: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta } = event {
            self.input.mouse_motion(delta.0, delta.1);
        }
    }

    // Called when the loop has handled all pending events: schedule the next frame.
    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // App first (renderer, Vulkan surface), then the window.
        self.app = None;
        self.window = None;
    }
}
