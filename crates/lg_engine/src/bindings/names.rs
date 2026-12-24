//! The names of physical inputs (keys and mouse buttons), as text.
//!
//! **Why our own names.** The settings file has to store "the F key" for years. `winit`
//! can print its key codes, but that text is for debugging: a winit update may change it,
//! and every saved binding would be lost. So this file fixes the names. For keys we use the
//! W3C names (`KeyR`, `ControlLeft`, `Digit1`; the standard browsers use for
//! `KeyboardEvent.code`), for the mouse `MouseLeft`, `MouseRight`, `MouseMiddle`, `Mouse4`
//! and `Mouse5`. **Never rename one**: add a new name instead.
//!
//! **Why text and not an enum.** `lg_engine` also runs in the headless server, so it must
//! not know `winit`. And a settings file may hold names this version does not know
//! (a gamepad button of a newer version); as text they can simply be kept.
//!
//! **Physical positions.** `KeyW` is the key where W is on a US keyboard, whatever is
//! printed on it. That is what WASD movement needs, but on a French AZERTY keyboard the
//! menu shows `W` for the key printed `Z` (docs/learn/33).

/// One key or mouse button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputDef {
    /// The stable name in settings files.
    pub name: &'static str,
    /// What the player reads. Printable ASCII only: the HUD font has nothing else.
    pub label: &'static str,
}

const fn input(name: &'static str, label: &'static str) -> InputDef {
    InputDef { name, label }
}

/// Every input we have a name for. An input missing here can neither be bound nor captured.
/// A new key also needs a line in [`named_input_functions!`](crate::named_input_functions)
/// (a test in `lg_client` compares the two lists).
pub const INPUTS: &[InputDef] = &[
    // Mouse. The two side buttons are "Mouse 4" and "Mouse 5" in most games.
    input("MouseLeft", "Left Mouse"),
    input("MouseRight", "Right Mouse"),
    input("MouseMiddle", "Middle Mouse"),
    input("Mouse4", "Mouse 4"),
    input("Mouse5", "Mouse 5"),
    // Letters.
    input("KeyA", "A"),
    input("KeyB", "B"),
    input("KeyC", "C"),
    input("KeyD", "D"),
    input("KeyE", "E"),
    input("KeyF", "F"),
    input("KeyG", "G"),
    input("KeyH", "H"),
    input("KeyI", "I"),
    input("KeyJ", "J"),
    input("KeyK", "K"),
    input("KeyL", "L"),
    input("KeyM", "M"),
    input("KeyN", "N"),
    input("KeyO", "O"),
    input("KeyP", "P"),
    input("KeyQ", "Q"),
    input("KeyR", "R"),
    input("KeyS", "S"),
    input("KeyT", "T"),
    input("KeyU", "U"),
    input("KeyV", "V"),
    input("KeyW", "W"),
    input("KeyX", "X"),
    input("KeyY", "Y"),
    input("KeyZ", "Z"),
    // Digits above the letters.
    input("Digit0", "0"),
    input("Digit1", "1"),
    input("Digit2", "2"),
    input("Digit3", "3"),
    input("Digit4", "4"),
    input("Digit5", "5"),
    input("Digit6", "6"),
    input("Digit7", "7"),
    input("Digit8", "8"),
    input("Digit9", "9"),
    // Punctuation, labelled as on a US keyboard.
    input("Backquote", "`"),
    input("Minus", "-"),
    input("Equal", "="),
    input("BracketLeft", "["),
    input("BracketRight", "]"),
    input("Backslash", "\\"),
    input("Semicolon", ";"),
    input("Quote", "'"),
    input("Comma", ","),
    input("Period", "."),
    input("Slash", "/"),
    input("IntlBackslash", "Intl \\"),
    input("IntlRo", "Intl Ro"),
    input("IntlYen", "Intl Yen"),
    // Modifiers and editing keys.
    input("Space", "Space"),
    input("ShiftLeft", "Left Shift"),
    input("ShiftRight", "Right Shift"),
    input("ControlLeft", "Left Ctrl"),
    input("ControlRight", "Right Ctrl"),
    input("AltLeft", "Left Alt"),
    input("AltRight", "Right Alt"),
    input("CapsLock", "Caps Lock"),
    input("Backspace", "Backspace"),
    input("Insert", "Insert"),
    input("Delete", "Delete"),
    input("Home", "Home"),
    input("End", "End"),
    input("PageUp", "Page Up"),
    input("PageDown", "Page Down"),
    // Number pad.
    input("Numpad0", "Num 0"),
    input("Numpad1", "Num 1"),
    input("Numpad2", "Num 2"),
    input("Numpad3", "Num 3"),
    input("Numpad4", "Num 4"),
    input("Numpad5", "Num 5"),
    input("Numpad6", "Num 6"),
    input("Numpad7", "Num 7"),
    input("Numpad8", "Num 8"),
    input("Numpad9", "Num 9"),
    input("NumpadAdd", "Num +"),
    input("NumpadSubtract", "Num -"),
    input("NumpadMultiply", "Num *"),
    input("NumpadDivide", "Num /"),
    input("NumpadDecimal", "Num ."),
    // Fixed: listed so that the capture can say why it refuses them ([`fixed_reason`]).
    input("Escape", "Esc"),
    input("Tab", "Tab"),
    input("Enter", "Enter"),
    input("NumpadEnter", "Num Enter"),
    input("ArrowUp", "Up"),
    input("ArrowDown", "Down"),
    input("ArrowLeft", "Left"),
    input("ArrowRight", "Right"),
    input("F1", "F1"),
    input("F2", "F2"),
    input("F3", "F3"),
    input("F4", "F4"),
    input("F5", "F5"),
    input("F6", "F6"),
    input("F7", "F7"),
    input("F8", "F8"),
    input("F9", "F9"),
    input("F10", "F10"),
    input("F11", "F11"),
    input("F12", "F12"),
];

/// The input called `name`, `None` if we do not know it.
#[must_use]
pub fn input_by_name(name: &str) -> Option<&'static InputDef> {
    INPUTS.iter().find(|i| i.name == name)
}

/// Why `name` cannot be bound, as the end of the sentence "Tab ...". `None`: it can.
///
/// These inputs have one meaning everywhere, so the player can always get out of the menu,
/// however strange the bindings are. The menu also reacts to W/A/S/D and Space, but those
/// are game keys first: they stay bindable, and the menu keeps its own use of them (menu
/// and game never read keys at the same time).
#[must_use]
pub fn fixed_reason(name: &str) -> Option<&'static str> {
    match name {
        "Escape" => Some("opens the menu"),
        "Tab" => Some("shows the scoreboard"),
        "Enter" | "NumpadEnter" | "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" => {
            Some("is a menu key")
        }
        // All of F1..F12, also those without a job today: the engine will need more.
        "F1" | "F2" | "F3" | "F4" | "F5" | "F6" | "F7" | "F8" | "F9" | "F10" | "F11" | "F12" => {
            Some("is reserved")
        }
        _ => None,
    }
}

/// Defines the bridge from input *names* to the window library, in the crate that calls it:
///
/// - `fn input_held(input: &InputState, name: &str) -> bool`: down right now;
/// - `fn input_pressed(input: &InputState, name: &str) -> bool`: went down this frame.
///
/// Unknown names are never held or pressed.
///
/// Why a macro? `lg_engine` must not depend on `winit`, so it cannot write
/// `KeyCode::KeyW` in a normal function. A macro is only a text template: `$KeyCode` is
/// filled in by the caller (the client, the editor), and only there does it have to exist.
/// That way there is one list for both programs, and a name that winit does not have is a
/// compile error.
///
/// ```ignore
/// use lg_platform::{InputState, KeyCode, MouseButton};
/// lg_engine::named_input_functions!(InputState, KeyCode, MouseButton);
/// ```
#[macro_export]
macro_rules! named_input_functions {
    ($InputState:ty, $KeyCode:ty, $MouseButton:ty) => {
        /// The mouse button called `name` (`lg_engine::bindings`).
        fn mouse_button_by_name(name: &str) -> Option<$MouseButton> {
            Some(match name {
                "MouseLeft" => <$MouseButton>::Left,
                "MouseRight" => <$MouseButton>::Right,
                "MouseMiddle" => <$MouseButton>::Middle,
                "Mouse4" => <$MouseButton>::Back,
                "Mouse5" => <$MouseButton>::Forward,
                _ => return None,
            })
        }

        /// The key called `name` (`lg_engine::bindings`).
        fn key_by_name(name: &str) -> Option<$KeyCode> {
            Some(match name {
                "KeyA" => <$KeyCode>::KeyA,
                "KeyB" => <$KeyCode>::KeyB,
                "KeyC" => <$KeyCode>::KeyC,
                "KeyD" => <$KeyCode>::KeyD,
                "KeyE" => <$KeyCode>::KeyE,
                "KeyF" => <$KeyCode>::KeyF,
                "KeyG" => <$KeyCode>::KeyG,
                "KeyH" => <$KeyCode>::KeyH,
                "KeyI" => <$KeyCode>::KeyI,
                "KeyJ" => <$KeyCode>::KeyJ,
                "KeyK" => <$KeyCode>::KeyK,
                "KeyL" => <$KeyCode>::KeyL,
                "KeyM" => <$KeyCode>::KeyM,
                "KeyN" => <$KeyCode>::KeyN,
                "KeyO" => <$KeyCode>::KeyO,
                "KeyP" => <$KeyCode>::KeyP,
                "KeyQ" => <$KeyCode>::KeyQ,
                "KeyR" => <$KeyCode>::KeyR,
                "KeyS" => <$KeyCode>::KeyS,
                "KeyT" => <$KeyCode>::KeyT,
                "KeyU" => <$KeyCode>::KeyU,
                "KeyV" => <$KeyCode>::KeyV,
                "KeyW" => <$KeyCode>::KeyW,
                "KeyX" => <$KeyCode>::KeyX,
                "KeyY" => <$KeyCode>::KeyY,
                "KeyZ" => <$KeyCode>::KeyZ,
                "Digit0" => <$KeyCode>::Digit0,
                "Digit1" => <$KeyCode>::Digit1,
                "Digit2" => <$KeyCode>::Digit2,
                "Digit3" => <$KeyCode>::Digit3,
                "Digit4" => <$KeyCode>::Digit4,
                "Digit5" => <$KeyCode>::Digit5,
                "Digit6" => <$KeyCode>::Digit6,
                "Digit7" => <$KeyCode>::Digit7,
                "Digit8" => <$KeyCode>::Digit8,
                "Digit9" => <$KeyCode>::Digit9,
                "Backquote" => <$KeyCode>::Backquote,
                "Minus" => <$KeyCode>::Minus,
                "Equal" => <$KeyCode>::Equal,
                "BracketLeft" => <$KeyCode>::BracketLeft,
                "BracketRight" => <$KeyCode>::BracketRight,
                "Backslash" => <$KeyCode>::Backslash,
                "Semicolon" => <$KeyCode>::Semicolon,
                "Quote" => <$KeyCode>::Quote,
                "Comma" => <$KeyCode>::Comma,
                "Period" => <$KeyCode>::Period,
                "Slash" => <$KeyCode>::Slash,
                "IntlBackslash" => <$KeyCode>::IntlBackslash,
                "IntlRo" => <$KeyCode>::IntlRo,
                "IntlYen" => <$KeyCode>::IntlYen,
                "Space" => <$KeyCode>::Space,
                "ShiftLeft" => <$KeyCode>::ShiftLeft,
                "ShiftRight" => <$KeyCode>::ShiftRight,
                "ControlLeft" => <$KeyCode>::ControlLeft,
                "ControlRight" => <$KeyCode>::ControlRight,
                "AltLeft" => <$KeyCode>::AltLeft,
                "AltRight" => <$KeyCode>::AltRight,
                "CapsLock" => <$KeyCode>::CapsLock,
                "Backspace" => <$KeyCode>::Backspace,
                "Insert" => <$KeyCode>::Insert,
                "Delete" => <$KeyCode>::Delete,
                "Home" => <$KeyCode>::Home,
                "End" => <$KeyCode>::End,
                "PageUp" => <$KeyCode>::PageUp,
                "PageDown" => <$KeyCode>::PageDown,
                "Numpad0" => <$KeyCode>::Numpad0,
                "Numpad1" => <$KeyCode>::Numpad1,
                "Numpad2" => <$KeyCode>::Numpad2,
                "Numpad3" => <$KeyCode>::Numpad3,
                "Numpad4" => <$KeyCode>::Numpad4,
                "Numpad5" => <$KeyCode>::Numpad5,
                "Numpad6" => <$KeyCode>::Numpad6,
                "Numpad7" => <$KeyCode>::Numpad7,
                "Numpad8" => <$KeyCode>::Numpad8,
                "Numpad9" => <$KeyCode>::Numpad9,
                "NumpadAdd" => <$KeyCode>::NumpadAdd,
                "NumpadSubtract" => <$KeyCode>::NumpadSubtract,
                "NumpadMultiply" => <$KeyCode>::NumpadMultiply,
                "NumpadDivide" => <$KeyCode>::NumpadDivide,
                "NumpadDecimal" => <$KeyCode>::NumpadDecimal,
                "Escape" => <$KeyCode>::Escape,
                "Tab" => <$KeyCode>::Tab,
                "Enter" => <$KeyCode>::Enter,
                "NumpadEnter" => <$KeyCode>::NumpadEnter,
                "ArrowUp" => <$KeyCode>::ArrowUp,
                "ArrowDown" => <$KeyCode>::ArrowDown,
                "ArrowLeft" => <$KeyCode>::ArrowLeft,
                "ArrowRight" => <$KeyCode>::ArrowRight,
                "F1" => <$KeyCode>::F1,
                "F2" => <$KeyCode>::F2,
                "F3" => <$KeyCode>::F3,
                "F4" => <$KeyCode>::F4,
                "F5" => <$KeyCode>::F5,
                "F6" => <$KeyCode>::F6,
                "F7" => <$KeyCode>::F7,
                "F8" => <$KeyCode>::F8,
                "F9" => <$KeyCode>::F9,
                "F10" => <$KeyCode>::F10,
                "F11" => <$KeyCode>::F11,
                "F12" => <$KeyCode>::F12,
                _ => return None,
            })
        }

        /// Is the input called `name` down right now?
        fn input_held(input: &$InputState, name: &str) -> bool {
            key_by_name(name).is_some_and(|k| input.is_key_down(k))
                || mouse_button_by_name(name).is_some_and(|b| input.is_button_down(b))
        }

        /// Did the input called `name` go down during this frame?
        fn input_pressed(input: &$InputState, name: &str) -> bool {
            key_by_name(name).is_some_and(|k| input.was_key_pressed(k))
                || mouse_button_by_name(name).is_some_and(|b| input.was_button_pressed(b))
        }
    };
}
