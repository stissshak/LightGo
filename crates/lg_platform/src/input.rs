//! Input as plain data.
//!
//! The platform layer fills an [`InputState`] from OS events; the game reads it once per
//! frame. The client turns it into `lg_engine::FrameInput`, and `lg_engine::InputMapper`
//! turns that into one input command per simulation tick.
//!
//! For a button in `FrameInput`, use "down at any point this frame":
//! `is_key_down(k) || was_key_pressed(k)` (same with mouse buttons). A quick tap can start
//! and end inside one frame; `is_key_down` alone would miss it.
//!
//! ## Two kinds of mouse movement
//!
//! The mouse is reported twice, on purpose, because aiming and pointing want different
//! things:
//! - [`InputState::mouse_delta`]: *raw relative motion* (`DeviceEvent::MouseMotion`), device
//!   counts straight from the mouse. No OS pointer acceleration (aim must be muscle
//!   memory: the same hand movement always turns the same angle), and it keeps coming while
//!   the cursor is locked or stuck against the window edge. Gameplay (the FPS camera) uses
//!   only this.
//! - [`InputState::cursor_position`]: the *absolute cursor position* in physical pixels
//!   (`WindowEvent::CursorMoved`), with the OS acceleration the user is used to on the
//!   desktop. A menu needs this: "which row is under the arrow?" is a question about a
//!   pixel, and summing raw deltas would drift away from where the OS draws the cursor.
//!   It is `None` while the cursor is outside the window (or before it first moved), and it
//!   says nothing useful while the cursor is captured for aiming (locked in place).
//!
//! Scrolling ([`InputState::scroll`]) and button releases ([`InputState::was_button_released`])
//! exist for the same menus: a click is "pressed, then released over the same thing", and a
//! slider is dragged while the button is held.

use std::collections::HashSet;

use crate::{KeyCode, MouseButton};

/// Snapshot of keyboard and mouse state for the current frame.
#[derive(Debug, Default, Clone)]
pub struct InputState {
    keys_down: HashSet<KeyCode>,
    keys_pressed: HashSet<KeyCode>,
    buttons_down: HashSet<MouseButton>,
    buttons_pressed: HashSet<MouseButton>,
    buttons_released: HashSet<MouseButton>,
    /// Raw mouse movement since the last frame, in device units (not pixels). Raw motion
    /// keeps working when the cursor is locked to the window, which an FPS camera needs.
    mouse_delta: (f64, f64),
    /// Cursor position in physical pixels from the window's top-left; `None` outside.
    cursor: Option<(f64, f64)>,
    /// Wheel movement since the last frame, in lines (+y = wheel away from the user).
    scroll: (f32, f32),
}

/// How many pixels of a touchpad's smooth scroll count as one wheel "line" (egui uses the
/// same 50).
const PIXELS_PER_SCROLL_LINE: f32 = 50.0;

impl InputState {
    /// Is the key held down right now?
    #[must_use]
    pub fn is_key_down(&self, key: KeyCode) -> bool {
        self.keys_down.contains(&key)
    }

    /// Was the key pressed during this frame (down edge, ignores OS key repeat)?
    #[must_use]
    pub fn was_key_pressed(&self, key: KeyCode) -> bool {
        self.keys_pressed.contains(&key)
    }

    /// Is the mouse button held down right now?
    #[must_use]
    pub fn is_button_down(&self, button: MouseButton) -> bool {
        self.buttons_down.contains(&button)
    }

    /// Was the mouse button pressed during this frame (down edge)? Stays true for the
    /// frame even if the button was already released again (a fast click).
    #[must_use]
    pub fn was_button_pressed(&self, button: MouseButton) -> bool {
        self.buttons_pressed.contains(&button)
    }

    /// Was the mouse button released during this frame (up edge)? Together with
    /// [`InputState::was_button_pressed`] both can be true in one frame (a fast click).
    #[must_use]
    pub fn was_button_released(&self, button: MouseButton) -> bool {
        self.buttons_released.contains(&button)
    }

    /// The cursor's position inside the window in **physical pixels** (`(x, y)`, origin at
    /// the top-left of the drawable area, +y down: the same space as the renderer's
    /// surface and the HUD overlay). `None` while the cursor is outside the window, after
    /// focus loss, or before it moved over the window at all.
    ///
    /// For menus and other pointing; never for aiming (see the module docs: aiming uses
    /// [`InputState::mouse_delta`]).
    #[must_use]
    pub fn cursor_position(&self) -> Option<(f64, f64)> {
        self.cursor
    }

    /// Mouse wheel movement accumulated since the previous frame, `(x, y)` in lines (one
    /// notch of a normal wheel is 1.0). +y means the wheel turned *away* from the user
    /// ("scroll up"), +x right. Touchpads report smooth pixel amounts, converted at 50
    /// pixels per line, so values can be fractional.
    #[must_use]
    pub fn scroll(&self) -> (f32, f32) {
        self.scroll
    }

    /// Raw mouse movement accumulated since the previous frame, `(dx, dy)` in device counts
    /// (+x right, +y down). Comes from `DeviceEvent::MouseMotion`, so it keeps working
    /// while the cursor is captured. It is only delivered while the window has focus;
    /// ignore it for aiming while the cursor isn't captured (menus).
    #[must_use]
    pub fn mouse_delta(&self) -> (f64, f64) {
        self.mouse_delta
    }

    pub(crate) fn key_event(&mut self, key: KeyCode, pressed: bool) {
        if pressed {
            // `insert` returns true only if the key was not already down: an OS key-repeat
            // event therefore does not count as a new press.
            if self.keys_down.insert(key) {
                self.keys_pressed.insert(key);
            }
        } else {
            self.keys_down.remove(&key);
        }
    }

    pub(crate) fn button_event(&mut self, button: MouseButton, pressed: bool) {
        if pressed {
            if self.buttons_down.insert(button) {
                self.buttons_pressed.insert(button);
            }
        } else if self.buttons_down.remove(&button) {
            // Only a button we saw go down can come up: a release whose press happened
            // before we had focus (e.g. the click that focused the window from another
            // program) is not a click on our UI.
            self.buttons_released.insert(button);
        }
    }

    /// The cursor moved to `(x, y)` physical pixels (`None`: it left the window).
    pub(crate) fn cursor_moved(&mut self, position: Option<(f64, f64)>) {
        self.cursor = position;
    }

    /// Wheel lines (`LineDelta`) or touchpad pixels (`pixels: true`, `PixelDelta`).
    pub(crate) fn scrolled(&mut self, dx: f32, dy: f32, pixels: bool) {
        let per_line = if pixels { PIXELS_PER_SCROLL_LINE } else { 1.0 };
        self.scroll.0 += dx / per_line;
        self.scroll.1 += dy / per_line;
    }

    pub(crate) fn mouse_motion(&mut self, dx: f64, dy: f64) {
        self.mouse_delta.0 += dx;
        self.mouse_delta.1 += dy;
    }

    /// Clear per-frame data (edges and deltas). Held keys stay held.
    pub(crate) fn end_frame(&mut self) {
        self.keys_pressed.clear();
        self.buttons_pressed.clear();
        self.buttons_released.clear();
        self.mouse_delta = (0.0, 0.0);
        self.scroll = (0.0, 0.0);
        // The cursor position is a state, not an edge: it stays until the next move.
    }

    /// Forget everything, e.g. when the window loses focus (we would miss the key-up events).
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn press_is_an_edge() {
        let mut input = InputState::default();
        input.key_event(KeyCode::KeyW, true);
        assert!(input.is_key_down(KeyCode::KeyW));
        assert!(input.was_key_pressed(KeyCode::KeyW));
        input.end_frame();
        // OS key repeat: still down, but not a new press.
        input.key_event(KeyCode::KeyW, true);
        assert!(input.is_key_down(KeyCode::KeyW));
        assert!(!input.was_key_pressed(KeyCode::KeyW));
        input.key_event(KeyCode::KeyW, false);
        assert!(!input.is_key_down(KeyCode::KeyW));
    }

    #[test]
    fn fast_click_is_seen_for_one_frame() {
        let mut input = InputState::default();
        input.button_event(MouseButton::Left, true);
        input.button_event(MouseButton::Left, false);
        assert!(!input.is_button_down(MouseButton::Left));
        assert!(input.was_button_pressed(MouseButton::Left));
        input.end_frame();
        assert!(!input.was_button_pressed(MouseButton::Left));
    }

    #[test]
    fn clear_forgets_everything() {
        let mut input = InputState::default();
        input.key_event(KeyCode::KeyW, true);
        input.mouse_motion(5.0, 5.0);
        input.cursor_moved(Some((10.0, 20.0)));
        input.scrolled(0.0, 1.0, false);
        input.clear();
        assert!(!input.is_key_down(KeyCode::KeyW));
        assert_eq!(input.mouse_delta(), (0.0, 0.0));
        assert_eq!(input.cursor_position(), None);
        assert_eq!(input.scroll(), (0.0, 0.0));
    }

    #[test]
    fn release_is_an_edge_and_only_after_a_press() {
        let mut input = InputState::default();
        // A release we never saw go down (focus click from another window): no edge.
        input.button_event(MouseButton::Left, false);
        assert!(!input.was_button_released(MouseButton::Left));
        input.button_event(MouseButton::Left, true);
        assert!(!input.was_button_released(MouseButton::Left));
        input.end_frame();
        input.button_event(MouseButton::Left, false);
        assert!(input.was_button_released(MouseButton::Left));
        assert!(!input.was_button_pressed(MouseButton::Left));
        input.end_frame();
        assert!(!input.was_button_released(MouseButton::Left));
        // A click inside one frame shows both edges.
        input.button_event(MouseButton::Left, true);
        input.button_event(MouseButton::Left, false);
        assert!(input.was_button_pressed(MouseButton::Left));
        assert!(input.was_button_released(MouseButton::Left));
    }

    #[test]
    fn cursor_position_persists_until_it_leaves() {
        let mut input = InputState::default();
        assert_eq!(input.cursor_position(), None);
        input.cursor_moved(Some((100.5, 40.0)));
        input.end_frame();
        assert_eq!(input.cursor_position(), Some((100.5, 40.0)));
        input.cursor_moved(None);
        assert_eq!(input.cursor_position(), None);
    }

    #[test]
    fn scroll_accumulates_lines_and_pixels_then_resets() {
        let mut input = InputState::default();
        input.scrolled(0.0, 1.0, false);
        input.scrolled(0.0, 1.0, false);
        input.scrolled(0.0, -25.0, true); // half a line of touchpad
        assert_eq!(input.scroll(), (0.0, 1.5));
        input.end_frame();
        assert_eq!(input.scroll(), (0.0, 0.0));
    }

    #[test]
    fn mouse_delta_accumulates_and_resets() {
        let mut input = InputState::default();
        input.mouse_motion(1.0, 2.0);
        input.mouse_motion(3.0, -1.0);
        assert_eq!(input.mouse_delta(), (4.0, 1.0));
        input.end_frame();
        assert_eq!(input.mouse_delta(), (0.0, 0.0));
    }
}
