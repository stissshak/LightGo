//! Key bindings: which key or mouse button does what (docs/learn/33-key-bindings.md).
//!
//! The game never asks "is R down?". It asks "is the *action* `reload` down?", and
//! [`Bindings`] knows which inputs belong to that action. Four pieces:
//!
//! - [`ACTIONS`]: the table of actions as data (id, label, category, default inputs);
//! - [`names`]: our own stable names for keys and mouse buttons;
//! - [`Bindings`]: the player's choice: look up, assign, reset, load and save;
//! - [`HeldInputs`]: "what was held when the menu closed does not count".
//!
//! # Why there is no window code here
//!
//! `lg_engine` also runs in the headless server, so it cannot use `lg_platform` or winit.
//! Every function that needs the keyboard takes a **closure** instead: a small function the
//! caller passes in that answers "is the input with this name down?". The client and the
//! editor answer it from the real window, tests answer it from a list. That is also what
//! guarantees that the editor's Play mode follows the same bindings as the game: both call
//! [`Bindings::frame_input`].
//!
//! ```
//! use lg_engine::bindings::{Bindings, action};
//! use lg_math::Vec2;
//!
//! let mut bindings = Bindings::default();
//! bindings.assign(action::JUMP, "KeyJ").unwrap();
//! // Pretend that J is the only key held.
//! let frame = bindings.frame_input(Vec2::ZERO, |name| name == "KeyJ");
//! assert!(frame.jump && !frame.forward);
//! ```

pub mod names;

use lg_math::Vec2;
use serde_json::{Map, Value};

use crate::FrameInput;
pub use names::{INPUTS, InputDef, fixed_reason, input_by_name};

/// The settings file section that [`Bindings::to_section`] fills. Top level, not inside
/// `input`: saving the mouse sensitivity rewrites the whole `input` section.
pub const SECTION: &str = "bindings";

/// Longest list of inputs we read for one action. Nobody binds ten keys to "jump"; a longer
/// list is a broken file and is cut, so that it cannot make every frame slow.
const MAX_LIST: usize = 32;

/// The ids of the engine's actions. They are stored in settings files: never rename one.
///
/// Text ids, not an enum, because a game will add actions of its own ("open inventory"),
/// and nobody can add a variant to our enum from outside.
pub mod action {
    pub const FORWARD: &str = "forward";
    pub const BACK: &str = "back";
    pub const LEFT: &str = "left";
    pub const RIGHT: &str = "right";
    pub const JUMP: &str = "jump";
    pub const CROUCH: &str = "crouch";
    pub const FIRE: &str = "fire";
    pub const ALT_FIRE: &str = "alt_fire";
    pub const RELOAD: &str = "reload";
    /// Weapon slots 1..=7, in order. Seven, because `PlayerInput::weapon_slot` has 3 bits
    /// on the wire (0 = no request).
    pub const WEAPONS: [&str; 7] = [
        "weapon_1", "weapon_2", "weapon_3", "weapon_4", "weapon_5", "weapon_6", "weapon_7",
    ];
}

/// Something the player can do with a key: one row of the key bindings page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionDef {
    /// Stable id, stored in settings files.
    pub id: &'static str,
    /// What the player reads (ASCII: the HUD font).
    pub label: &'static str,
    /// Heading in the menu. Actions of one category stand together in the table.
    pub category: &'static str,
    /// Names of the inputs it has until the player changes it (see [`names`]).
    pub defaults: &'static [&'static str],
}

const fn def(
    id: &'static str,
    label: &'static str,
    category: &'static str,
    defaults: &'static [&'static str],
) -> ActionDef {
    ActionDef {
        id,
        label,
        category,
        defaults,
    }
}

/// The engine's actions, in menu order.
///
/// The default keys live here and not in a packaged `settings.json`: a player's section
/// replaces the package's section as a whole, so one changed key would hide all defaults.
pub const ACTIONS: &[ActionDef] = &[
    def(action::FORWARD, "Forward", "Movement", &["KeyW"]),
    def(action::BACK, "Back", "Movement", &["KeyS"]),
    def(action::LEFT, "Left", "Movement", &["KeyA"]),
    def(action::RIGHT, "Right", "Movement", &["KeyD"]),
    def(action::JUMP, "Jump", "Movement", &["Space"]),
    def(
        action::CROUCH,
        "Crouch",
        "Movement",
        &["ControlLeft", "KeyC"],
    ),
    def(action::FIRE, "Fire", "Combat", &["MouseLeft"]),
    def(action::ALT_FIRE, "Alt fire", "Combat", &["MouseRight"]),
    def(action::RELOAD, "Reload", "Combat", &["KeyR"]),
    def(action::WEAPONS[0], "Weapon 1", "Weapons", &["Digit1"]),
    def(action::WEAPONS[1], "Weapon 2", "Weapons", &["Digit2"]),
    def(action::WEAPONS[2], "Weapon 3", "Weapons", &["Digit3"]),
    def(action::WEAPONS[3], "Weapon 4", "Weapons", &["Digit4"]),
    def(action::WEAPONS[4], "Weapon 5", "Weapons", &["Digit5"]),
    def(action::WEAPONS[5], "Weapon 6", "Weapons", &["Digit6"]),
    def(action::WEAPONS[6], "Weapon 7", "Weapons", &["Digit7"]),
];

/// Why [`Bindings::assign`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindError {
    /// The input has a fixed job; the text is [`fixed_reason`]'s.
    Fixed(&'static InputDef, &'static str),
    /// No input has this name.
    UnknownInput,
    /// No action has this id.
    UnknownAction,
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fixed(input, reason) => write!(f, "{} {reason}", input.label),
            Self::UnknownInput => write!(f, "unknown key"),
            Self::UnknownAction => write!(f, "unknown action"),
        }
    }
}

impl std::error::Error for BindError {}

/// The player's key bindings.
///
/// It holds the same thing twice, for two different users:
/// - `section` is the settings file's `bindings` section exactly as read, including what
///   this version does not understand. Edits change only the entry they are about, so
///   everything else survives a save *by construction*.
/// - `inputs` is what the game asks every frame: the usable inputs of each action.
///   Always computed from `section` by `rebuild`, never edited directly.
#[derive(Debug, Clone, PartialEq)]
pub struct Bindings {
    actions: Vec<ActionDef>,
    /// `inputs[i]` belongs to `actions[i]`. Empty: the action has no key.
    inputs: Vec<Vec<&'static InputDef>>,
    /// Action id -> list of input names. Only actions that differ from the defaults.
    section: Map<String, Value>,
}

impl Default for Bindings {
    fn default() -> Self {
        Self::new(ACTIONS.to_vec(), Map::new())
    }
}

impl Bindings {
    /// Bindings for a table of `actions` ([`ACTIONS`], plus a game's own ones) with a
    /// settings `section`.
    #[must_use]
    pub fn new(actions: Vec<ActionDef>, section: Map<String, Value>) -> Self {
        let mut b = Self {
            inputs: Vec::new(),
            actions,
            section,
        };
        for (id, value) in &mut b.section {
            match value {
                Value::Array(list) if list.len() > MAX_LIST => {
                    log::warn!("key bindings: {id:?} lists {} inputs, cut", list.len());
                    list.truncate(MAX_LIST);
                }
                _ => {}
            }
        }
        b.rebuild();
        b
    }

    /// The engine's actions with the `bindings` section of a settings file's JSON text.
    /// Forgiving, like every settings reader: whatever is missing or has the wrong type
    /// means the default.
    #[must_use]
    pub fn from_settings_text(text: &str) -> Self {
        let mut file: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        let section = match file.get_mut(SECTION).map(Value::take) {
            Some(Value::Object(map)) => map,
            _ => Map::new(),
        };
        Self::new(ACTIONS.to_vec(), section)
    }

    /// The settings file section: only what differs from the defaults, plus the entries this
    /// version does not know.
    #[must_use]
    pub fn to_section(&self) -> Value {
        Value::Object(self.section.clone())
    }

    /// The table of actions, in menu order.
    #[must_use]
    pub fn actions(&self) -> &[ActionDef] {
        &self.actions
    }

    /// The table entry of action `id`.
    #[must_use]
    pub fn action(&self, id: &str) -> Option<&ActionDef> {
        self.index(id).map(|i| &self.actions[i])
    }

    /// The inputs bound to action `id` (empty: unbound, or no such action).
    #[must_use]
    pub fn inputs_of(&self, id: &str) -> &[&'static InputDef] {
        self.index(id).map_or(&[], |i| &self.inputs[i])
    }

    /// The bound inputs as the player reads them, e.g. `Left Ctrl, C`; `Not bound` if none.
    #[must_use]
    pub fn label(&self, id: &str) -> String {
        let labels: Vec<&str> = self.inputs_of(id).iter().map(|i| i.label).collect();
        if labels.is_empty() {
            "Not bound".to_owned()
        } else {
            labels.join(", ")
        }
    }

    /// Did the player change action `id`?
    #[must_use]
    pub fn is_changed(&self, id: &str) -> bool {
        self.section.contains_key(id)
    }

    /// The other actions that share an input with action `id`. [`Bindings::assign`] never
    /// creates such a conflict; a file edited by hand can.
    #[must_use]
    pub fn conflicts(&self, id: &str) -> Vec<&ActionDef> {
        let mine = self.inputs_of(id);
        self.actions
            .iter()
            .zip(&self.inputs)
            .filter(|(a, theirs)| a.id != id && theirs.iter().any(|t| mine.contains(t)))
            .map(|(a, _)| a)
            .collect()
    }

    /// Is action `id` down, given which inputs are down?
    #[must_use]
    pub fn is_down(&self, id: &str, is_input_down: impl Fn(&str) -> bool) -> bool {
        self.inputs_of(id).iter().any(|i| is_input_down(i.name))
    }

    /// One frame of player intent for [`InputMapper`](crate::InputMapper): **the** place
    /// where keys become game input, called by the client and by the editor's Play mode.
    ///
    /// `is_input_down` should mean "down at any point during this frame" (see
    /// [`FrameInput`]), so that a tap shorter than a frame is not lost.
    #[must_use]
    pub fn frame_input(
        &self,
        mouse_delta_px: Vec2,
        is_input_down: impl Fn(&str) -> bool,
    ) -> FrameInput {
        let down = |id: &str| self.is_down(id, &is_input_down);
        FrameInput {
            mouse_delta_px,
            forward: down(action::FORWARD),
            back: down(action::BACK),
            left: down(action::LEFT),
            right: down(action::RIGHT),
            jump: down(action::JUMP),
            crouch: down(action::CROUCH),
            fire: down(action::FIRE),
            alt_fire: down(action::ALT_FIRE),
            reload: down(action::RELOAD),
            // The lowest slot wins if several keys are down; 0 = no request.
            weapon_slot: (1..)
                .zip(action::WEAPONS)
                .find(|&(_, id)| down(id))
                .map_or(0, |(slot, _)| slot),
        }
    }

    /// Make `input` the one input of action `id`. If other actions used it, it *moves*: they
    /// lose it (and may end up unbound). Returns the ids of those actions.
    ///
    /// # Errors
    /// If the input is fixed ([`fixed_reason`]) or a name is unknown. Nothing changes then.
    pub fn assign(&mut self, id: &str, input: &str) -> Result<Vec<&'static str>, BindError> {
        let input = input_by_name(input).ok_or(BindError::UnknownInput)?;
        if let Some(reason) = fixed_reason(input.name) {
            return Err(BindError::Fixed(input, reason));
        }
        let index = self.index(id).ok_or(BindError::UnknownAction)?;
        self.store(index, &[input]);
        Ok(self.take_from_others(index))
    }

    /// Give action `id` its default inputs back. Like [`Bindings::assign`], other actions
    /// lose them; returns the ids of those actions.
    pub fn reset(&mut self, id: &str) -> Vec<&'static str> {
        let Some(index) = self.index(id) else {
            return Vec::new();
        };
        self.section.shift_remove(id);
        self.rebuild();
        self.take_from_others(index)
    }

    /// Give every action its default inputs back. Entries of actions this version does not
    /// know stay: they are not ours to delete.
    pub fn reset_all(&mut self) {
        for a in &self.actions {
            self.section.shift_remove(a.id);
        }
        self.rebuild();
    }

    fn index(&self, id: &str) -> Option<usize> {
        self.actions.iter().position(|a| a.id == id)
    }

    /// Remove the inputs of action `index` from all other actions.
    fn take_from_others(&mut self, index: usize) -> Vec<&'static str> {
        let taken = self.inputs[index].clone();
        let mut losers = Vec::new();
        for i in 0..self.actions.len() {
            if i == index || !self.inputs[i].iter().any(|t| taken.contains(t)) {
                continue;
            }
            let rest: Vec<_> = self.inputs[i]
                .iter()
                .copied()
                .filter(|t| !taken.contains(t))
                .collect();
            self.store(i, &rest);
            losers.push(self.actions[i].id);
        }
        losers
    }

    /// Write `inputs` as the choice for action `index`. Names in the old list that this
    /// version does not know (a gamepad button of a newer one) stay in the file.
    fn store(&mut self, index: usize, inputs: &[&'static InputDef]) {
        let action = self.actions[index];
        let old = self.section.get(action.id).and_then(Value::as_array);
        let unknown = old
            .into_iter()
            .flatten()
            .filter(|v| v.as_str().is_some_and(|n| input_by_name(n).is_none()))
            .cloned();
        let list: Vec<Value> = inputs
            .iter()
            .map(|i| Value::from(i.name))
            .chain(unknown)
            .collect();
        if list.iter().eq(action.defaults.iter()) {
            // Back to the defaults: nothing to remember. If a later version picks better
            // defaults, this player gets them.
            self.section.shift_remove(action.id);
        } else {
            self.section
                .insert(action.id.to_owned(), Value::Array(list));
        }
        self.rebuild();
    }

    /// Compute `inputs` from `section`.
    fn rebuild(&mut self) {
        self.inputs = self
            .actions
            .iter()
            .map(|a| match self.section.get(a.id) {
                Some(Value::Array(list)) => usable(list.iter().filter_map(Value::as_str)),
                // Missing, or not a list at all.
                _ => usable(a.defaults.iter().copied()),
            })
            .collect();
    }
}

/// The inputs in `names` that can be bound, each once. An empty result is meant: `[]` in the
/// file is "unbound on purpose". A list with *only* unknown names is unbound, too: falling
/// back to the default key could give one key to two actions.
fn usable<'a>(names: impl Iterator<Item = &'a str>) -> Vec<&'static InputDef> {
    let mut out: Vec<&'static InputDef> = Vec::new();
    for input in names.filter_map(input_by_name) {
        if fixed_reason(input.name).is_none() && !out.contains(&input) {
            out.push(input);
        }
    }
    out
}

/// The input a "press a key" row should take this frame, if any was pressed. Escape comes
/// first: it cancels, whatever else went down in the same frame.
#[must_use]
pub fn pressed_input(is_pressed: impl Fn(&str) -> bool) -> Option<&'static InputDef> {
    input_by_name("Escape")
        .into_iter()
        .chain(INPUTS)
        .find(|i| is_pressed(i.name))
}

/// Inputs that do not count until the player lets go of them.
///
/// Pressing Space on "Resume" closes the menu, and a moment later Space is *still down*:
/// without this the player would jump, and a click on "Resume" would fire a shot. The
/// rule: **everything held when a menu closes is ignored until it is released.** It is about
/// physical inputs, not actions, so it holds for any binding.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldInputs {
    ignored: Vec<&'static str>,
}

impl HeldInputs {
    /// Ignore exactly what is held now. Call it every frame while a menu is open and in the
    /// frame that closes it; then nothing has to know *how* the menu was closed.
    pub fn ignore_held(&mut self, is_held: impl Fn(&str) -> bool) {
        self.ignored.clear();
        self.ignored
            .extend(INPUTS.iter().map(|i| i.name).filter(|n| is_held(n)));
    }

    /// Ignore one input as well (the click that captures the mouse).
    pub fn ignore(&mut self, name: &'static str) {
        if !self.ignored.contains(&name) {
            self.ignored.push(name);
        }
    }

    /// Call it every frame while playing: inputs that were released count again. Released
    /// *and* pressed again between two frames is still "held", but it is a new press, so
    /// `is_pressed` (went down this frame) counts, too.
    pub fn update(&mut self, is_held: impl Fn(&str) -> bool, is_pressed: impl Fn(&str) -> bool) {
        self.ignored.retain(|n| is_held(n) && !is_pressed(n));
    }

    /// Does this input not count at the moment?
    #[must_use]
    pub fn is_ignored(&self, name: &str) -> bool {
        self.ignored.iter().any(|n| *n == name)
    }
}

#[cfg(test)]
mod tests;
