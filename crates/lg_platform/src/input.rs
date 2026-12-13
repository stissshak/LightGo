//! Input as plain data.
//!
//! The platform layer fills an [`InputState`] from OS events; the game reads it once per
//! frame. The client turns it into `lg_engine::FrameInput`, and `lg_engine::InputMapper`
//! turns that into one input command per simulation tick.
//!
//! For a button in `FrameInput`, use "down at any point this frame":
//! `is_key_down(k) || was_key_pressed(k)` (same with mouse buttons). A quick tap can start
//! and end inside one frame; `is_key_down` alone would miss it.

use std::collections::HashSet;

use crate::{KeyCode, MouseButton};

/// Snapshot of keyboard and mouse state for the current frame.
#[derive(Debug, Default, Clone)]
pub struct InputState {
    keys_down: HashSet<KeyCode>,
    keys_pressed: HashSet<KeyCode>,
    buttons_down: HashSet<MouseButton>,
    buttons_pressed: HashSet<MouseButton>,
    /// Raw mouse movement since the last frame, in device units (not pixels). Raw motion
    /// keeps working when the cursor is locked to the window, which an FPS camera needs.
    mouse_delta: (f64, f64),
}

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
        } else {
            self.buttons_down.remove(&button);
        }
    }

    pub(crate) fn mouse_motion(&mut self, dx: f64, dy: f64) {
        self.mouse_delta.0 += dx;
        self.mouse_delta.1 += dy;
    }

    /// Clear per-frame data (edges and deltas). Held keys stay held.
    pub(crate) fn end_frame(&mut self) {
        self.keys_pressed.clear();
        self.buttons_pressed.clear();
        self.mouse_delta = (0.0, 0.0);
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
        input.clear();
        assert!(!input.is_key_down(KeyCode::KeyW));
        assert_eq!(input.mouse_delta(), (0.0, 0.0));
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
