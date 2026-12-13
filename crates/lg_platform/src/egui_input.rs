//! [`EguiInput`]: window events in, egui input out (feature `egui`).
//!
//! egui is an *immediate mode* GUI: every frame the app describes the whole UI from
//! scratch ("a button labelled Save here"), and egui answers with what was clicked and
//! with triangles to draw. For that it needs one [`egui::RawInput`] per frame: pointer
//! position and buttons, typed text, keys with modifiers, scroll, the screen size in
//! *points* (logical pixels) and the scale factor.
//!
//! Translating winit events into that is a lot of fiddly code (IME, dead keys, clipboard
//! on Wayland and X11, cursor icons), and the egui project maintains exactly that as the
//! `egui-winit` crate, built on the same winit 0.30 we use. So we wrap it instead of
//! rewriting it. What stays ours: *where* it plugs in. The platform runner shows every
//! window event to the app ([`crate::App::raw_window_event`]); the app forwards it here.
//! Winit types never leave this crate.
//!
//! ## Who owns the input: egui or the game view?
//!
//! Both see every event: [`crate::InputState`] is filled as always, and egui gets its
//! copy. The app then asks egui (`Context::egui_wants_keyboard_input`, or a widget's
//! `Response::hovered`) whether an event was meant for the GUI. Example: typing "w" in
//! a text field must not fly the editor camera forward, so the camera only reads WASD
//! when egui does not want the keyboard. (Not feeding the game the event at all would
//! be wrong the other way round: a key released while the mouse is over a panel would
//! never reach `InputState`, leaving the key "stuck".)

use crate::Window;
use crate::runner::RawWindowEvent;

/// egui's input state for one window. Create it once the window exists.
pub struct EguiInput {
    state: egui_winit::State,
}

impl EguiInput {
    /// `max_texture_side`: the largest texture the renderer can create (egui splits its
    /// font atlas to fit).
    #[must_use]
    pub fn new(ctx: egui::Context, window: &Window, max_texture_side: Option<usize>) -> Self {
        let winit = window.winit();
        let state = egui_winit::State::new(
            ctx,
            egui::ViewportId::ROOT,
            winit,
            Some(window.scale_factor() as f32),
            winit.theme(),
            max_texture_side,
        );
        Self { state }
    }

    /// Feed one window event. Returns `true` if egui *consumed* it, i.e. wants it for
    /// itself (a click on a panel, a key while a text field has focus). Informational:
    /// the event still reaches `InputState`.
    pub fn on_event(&mut self, window: &Window, event: &RawWindowEvent<'_>) -> bool {
        self.state.on_window_event(window.winit(), event.0).consumed
    }

    /// Everything that happened since the last call, for `egui::Context::run_ui`.
    pub fn take_input(&mut self, window: &Window) -> egui::RawInput {
        self.state.take_egui_input(window.winit())
    }

    /// Apply what egui asked the platform to do this frame: cursor icon (resize arrows,
    /// text I-beam), clipboard writes, IME position.
    pub fn handle_output(&mut self, window: &Window, output: egui::PlatformOutput) {
        self.state.handle_platform_output(window.winit(), output);
    }

    /// The egui context this input belongs to.
    #[must_use]
    pub fn ctx(&self) -> &egui::Context {
        self.state.egui_ctx()
    }
}
