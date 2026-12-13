//! LightGo platform layer: a thin wrapper over [`winit`] 0.30.
//!
//! It owns the OS window and the event loop, and turns OS events into plain data
//! ([`InputState`]) so the rest of the engine never sees a winit type except the key and
//! button enums re-exported below.
//!
//! Usage: implement [`App`] and call [`run`]. The platform layer calls your app back when
//! the window exists ([`App::init`]), when it is resized ([`App::resized`]) and once per
//! frame ([`App::frame`]).

mod input;
mod runner;
mod window;

pub use input::InputState;
pub use runner::{App, AppControl, WindowConfig, run};
pub use window::Window;

/// Mouse buttons.
pub use winit::event::MouseButton;
/// Physical key codes (layout-independent: `KeyW` is the key where W is on a QWERTY board).
pub use winit::keyboard::KeyCode;
