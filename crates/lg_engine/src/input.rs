//! Player input as plain data: the "command" a client sends to the server every tick.
//!
//! In an authoritative-server shooter the client never says "I am at (x, y, z)" (that would
//! make cheating trivial). It only says "on tick 812 I held W and moved the mouse this
//! much". The server runs the same [`movement::step`](crate::movement::step) with that input
//! and decides where the player really is. The client runs it too, immediately, so the game
//! feels responsive ("client-side prediction").
//!
//! ## Wire format (12 bytes, little-endian)
//!
//! | bytes | field          | encoding                                                  |
//! |-------|----------------|-----------------------------------------------------------|
//! | 0..4  | `tick`         | `u32`                                                     |
//! | 4     | `move_axis.x`  | `i8`, value * 127 rounded; precision 1/127 (~0.008)       |
//! | 5     | `move_axis.y`  | `i8`, same                                                |
//! | 6..8  | `look_delta.x` | `i16`, units of pi/32768 rad (~0.0055 deg), range +-pi    |
//! | 8..10 | `look_delta.y` | `i16`, same                                               |
//! | 10    | flags          | bit0 jump, bit1 crouch, bit2 fire, bit3 alt-fire, bit4 reload, bits 5-7 `weapon_slot` (0..=7) |
//! | 11    | `view_age`     | `u8`, quarter ticks (see [`PlayerInput::view_age`])       |
//!
//! Milestone 6 grew the format by exactly one byte (`view_age`, for lag compensation);
//! weapon selection fits in the spare flag bits, so it costs nothing. (Data-driven weapons,
//! `docs/learn/24`, widened it from 2 to 3 bits: a game may have up to 7 weapons.)
//!
//! **Quantization rule:** the client must simulate the *decoded* input (see
//! [`PlayerInput::quantized`]), never the raw floats, otherwise its prediction drifts from
//! the server by the rounding error every tick. Mouse movement smaller than one unit is lost
//! by rounding; [`InputMapper`](crate::input_mapping::InputMapper) carries the remainder over
//! to the next tick.

use lg_core::Tick;
use lg_math::Vec2;

/// Bitflags for weapon buttons. Hand-rolled instead of the `bitflags` crate: three bits do
/// not justify a dependency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Buttons(u8);

impl Buttons {
    pub const NONE: Self = Self(0);
    pub const FIRE: Self = Self(1 << 0);
    pub const ALT_FIRE: Self = Self(1 << 1);
    pub const RELOAD: Self = Self(1 << 2);
    /// Every defined bit. Anything outside is invalid on the wire.
    pub const ALL: Self = Self(0b111);

    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// `None` if `bits` contains undefined flags.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Option<Self> {
        if bits & !Self::ALL.0 == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn set(&mut self, other: Self, on: bool) {
        if on {
            self.0 |= other.0;
        } else {
            self.0 &= !other.0;
        }
    }
}

impl std::ops::BitOr for Buttons {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for Buttons {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// One tick of player intent.
///
/// Conventions (shared with [`movement`](crate::movement)): +Y is up, yaw 0 looks down -Z.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PlayerInput {
    /// The simulation tick this input is for.
    pub tick: Tick,
    /// x = strafe (+1 right), y = forward (+1 forward), each in -1..1. Values outside are
    /// clamped; a vector longer than 1 is normalized by the movement code.
    pub move_axis: Vec2,
    /// Change of view angles this tick, in radians: x = yaw (+ turns left, i.e.
    /// counter-clockwise seen from above), y = pitch (+ looks up).
    pub look_delta: Vec2,
    pub jump: bool,
    pub crouch: bool,
    pub buttons: Buttons,
    /// Weapon selection request: 0 = keep the current weapon, `n` in 1..=7 = switch to
    /// weapon slot `n - 1` (keys 1..7). Three bits on the wire.
    ///
    /// Why a *slot number* and not a "next weapon" bit? A "next" toggle applied twice (the
    /// server repeats a missing input!) would switch twice; "select slot 2" applied twice is
    /// still slot 2. Absolute requests are idempotent, which is what you want for anything
    /// the server may have to guess.
    pub weapon_slot: u8,
    /// How old the world this player *saw* was when this input was sampled, in quarter
    /// ticks: other players were drawn at server tick `tick - view_age / 4` (the client
    /// draws remote players in the past, see `lg_net`'s interpolation). The server needs it
    /// for **lag compensation**: a shot fired on this tick is checked against the other
    /// players rewound to that moment. 0 = unknown/no rewind. The server clamps it (a lying
    /// client can't rewind further than the cap). Range 0..=63.75 ticks (~1 s).
    pub view_age: u8,
}

/// Why [`PlayerInput::from_bytes`] rejected a packet. Packets come from the network, so
/// garbage must be rejected rather than trusted (or panicked on).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDecodeError {
    /// Fewer than [`PlayerInput::ENCODED_LEN`] bytes.
    TooShort { len: usize },
    /// Flag bits that no field uses were set.
    UnknownFlags(u8),
}

/// Largest `weapon_slot` value (3 bits on the wire): slot requests 1..=7, so a game has at
/// most 7 weapons (`lg_engine::combat::MAX_WEAPONS`).
pub const MAX_WEAPON_SLOT_REQUEST: u8 = 7;

impl std::fmt::Display for InputDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooShort { len } => write!(
                f,
                "input packet too short: {len} < {} bytes",
                PlayerInput::ENCODED_LEN
            ),
            Self::UnknownFlags(bits) => {
                write!(f, "input packet has unknown flag bits {bits:#010b}")
            }
        }
    }
}

impl std::error::Error for InputDecodeError {}

const AXIS_SCALE: f32 = 127.0;
/// Radians per look unit on the wire: pi / 32768, so i16 covers -pi..pi. Look deltas are
/// rounded to multiples of this (see [`InputMapper`](crate::input_mapping::InputMapper),
/// which carries the rounding remainder over to the next tick).
pub const LOOK_UNIT: f32 = std::f32::consts::PI / 32768.0;

const FLAG_JUMP: u8 = 1 << 0;
const FLAG_CROUCH: u8 = 1 << 1;
const BUTTONS_SHIFT: u32 = 2;
const SLOT_SHIFT: u32 = 5;
const SLOT_MASK: u8 = 0b111;

fn quantize_axis(v: f32) -> i8 {
    // `as` from f32 saturates (and maps NaN to 0) in Rust, so this never panics.
    (v.clamp(-1.0, 1.0) * AXIS_SCALE).round() as i8
}

fn dequantize_axis(q: i8) -> f32 {
    // -128 is not produced by the encoder; clamp so a hostile client can't exceed 1.0.
    (f32::from(q) / AXIS_SCALE).max(-1.0)
}

fn quantize_look(v: f32) -> i16 {
    (v / LOOK_UNIT).round() as i16
}

fn dequantize_look(q: i16) -> f32 {
    f32::from(q) * LOOK_UNIT
}

impl PlayerInput {
    /// Size of [`PlayerInput::to_bytes`] output.
    pub const ENCODED_LEN: usize = 12;

    /// Encode to the compact wire format (see module docs).
    #[must_use]
    pub fn to_bytes(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..4].copy_from_slice(&self.tick.0.to_le_bytes());
        out[4] = quantize_axis(self.move_axis.x).to_le_bytes()[0];
        out[5] = quantize_axis(self.move_axis.y).to_le_bytes()[0];
        out[6..8].copy_from_slice(&quantize_look(self.look_delta.x).to_le_bytes());
        out[8..10].copy_from_slice(&quantize_look(self.look_delta.y).to_le_bytes());
        let mut flags = self.buttons.bits() << BUTTONS_SHIFT;
        // Out-of-range requests are dropped (become "keep"), like out-of-range axes are
        // clamped: the encoder never produces bits the decoder would reject.
        if self.weapon_slot <= MAX_WEAPON_SLOT_REQUEST {
            flags |= (self.weapon_slot & SLOT_MASK) << SLOT_SHIFT;
        }
        if self.jump {
            flags |= FLAG_JUMP;
        }
        if self.crouch {
            flags |= FLAG_CROUCH;
        }
        out[10] = flags;
        out[11] = self.view_age;
        out
    }

    /// Decode the wire format. Extra trailing bytes are ignored (the caller frames packets).
    ///
    /// # Errors
    /// [`InputDecodeError`] if the slice is too short or has unknown flag bits.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, InputDecodeError> {
        let Some(b) = bytes.get(..Self::ENCODED_LEN) else {
            return Err(InputDecodeError::TooShort { len: bytes.len() });
        };
        let flags = b[10];
        let buttons = Buttons::from_bits((flags >> BUTTONS_SHIFT) & Buttons::ALL.bits())
            .ok_or(InputDecodeError::UnknownFlags(flags))?;
        Ok(Self {
            tick: Tick(u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
            move_axis: Vec2::new(
                dequantize_axis(i8::from_le_bytes([b[4]])),
                dequantize_axis(i8::from_le_bytes([b[5]])),
            ),
            look_delta: Vec2::new(
                dequantize_look(i16::from_le_bytes([b[6], b[7]])),
                dequantize_look(i16::from_le_bytes([b[8], b[9]])),
            ),
            jump: flags & FLAG_JUMP != 0,
            crouch: flags & FLAG_CROUCH != 0,
            buttons,
            weapon_slot: (flags >> SLOT_SHIFT) & SLOT_MASK,
            view_age: b[11],
        })
    }

    /// This input with every *action* removed: no movement, jump, crouch, buttons or weapon
    /// switch; only the mouse look stays. What a dead player's input becomes (they can
    /// look around but not act). Server and client apply the same function, so the
    /// client's prediction of a dead player still matches the server bit for bit.
    #[must_use]
    pub fn without_actions(&self) -> Self {
        Self {
            tick: self.tick,
            look_delta: self.look_delta,
            view_age: self.view_age,
            ..Self::default()
        }
    }

    /// This input as the server will see it: encoded and decoded once. Clients must feed
    /// *this* into prediction so both sides simulate identical numbers.
    #[must_use]
    pub fn quantized(&self) -> Self {
        Self::from_bytes(&self.to_bytes()).expect("own encoding always decodes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> PlayerInput {
        PlayerInput {
            tick: Tick(0xDEAD_BEEF),
            move_axis: Vec2::new(-0.37, 1.0),
            look_delta: Vec2::new(0.0123, -0.5),
            jump: true,
            crouch: false,
            buttons: Buttons::FIRE | Buttons::RELOAD,
            weapon_slot: 2,
            view_age: 37,
        }
    }

    #[test]
    fn round_trip_within_precision() {
        let a = sample();
        let bytes = a.to_bytes();
        assert_eq!(bytes.len(), 12);
        let b = PlayerInput::from_bytes(&bytes).unwrap();
        assert_eq!(b.tick, a.tick);
        assert_eq!(b.weapon_slot, 2);
        assert_eq!(b.view_age, 37);
        assert_eq!(b.jump, a.jump);
        assert_eq!(b.crouch, a.crouch);
        assert_eq!(b.buttons, a.buttons);
        // Half a quantization step is the worst-case error.
        assert!((b.move_axis - a.move_axis).abs().max_element() <= 0.5 / 127.0 + 1e-6);
        assert!((b.look_delta - a.look_delta).abs().max_element() <= 0.5 * LOOK_UNIT + 1e-7);
    }

    #[test]
    fn quantized_is_a_fixed_point() {
        // Encoding an already-quantized input must give the same bytes and values: this is
        // what lets the client predict with exactly the numbers the server will use.
        let q = sample().quantized();
        assert_eq!(q.quantized(), q);
        assert_eq!(q.to_bytes(), sample().to_bytes());
    }

    #[test]
    fn extremes_and_all_flags() {
        let a = PlayerInput {
            tick: Tick(u32::MAX),
            move_axis: Vec2::new(-5.0, f32::NAN),
            look_delta: Vec2::new(100.0, -100.0),
            jump: true,
            crouch: true,
            buttons: Buttons::ALL,
            weapon_slot: 3,
            view_age: 255,
        };
        let b = PlayerInput::from_bytes(&a.to_bytes()).unwrap();
        assert_eq!(b.move_axis, Vec2::new(-1.0, 0.0)); // clamped, NaN -> 0
        assert!(b.look_delta.x > 3.1 && b.look_delta.y < -3.1); // saturated at +-pi
        assert!(b.jump && b.crouch);
        assert!(
            b.buttons
                .contains(Buttons::FIRE | Buttons::ALT_FIRE | Buttons::RELOAD)
        );
        assert_eq!((b.weapon_slot, b.view_age), (3, 255));
        // An impossible slot request is dropped by the encoder, not sent as garbage.
        let c = PlayerInput {
            weapon_slot: 9,
            ..a
        };
        assert_eq!(c.quantized().weapon_slot, 0);
    }

    #[test]
    fn without_actions_keeps_only_look() {
        let a = sample().quantized();
        let d = a.without_actions();
        assert_eq!(d.look_delta, a.look_delta);
        assert_eq!(d.tick, a.tick);
        assert!(!d.jump && !d.crouch && d.buttons == Buttons::NONE && d.weapon_slot == 0);
        assert_eq!(d.move_axis, Vec2::ZERO);
        assert_eq!(d.quantized(), d);
    }

    #[test]
    fn default_round_trips_exactly() {
        let a = PlayerInput::default();
        assert_eq!(PlayerInput::from_bytes(&a.to_bytes()).unwrap(), a);
    }

    #[test]
    fn rejects_bad_packets() {
        assert_eq!(
            PlayerInput::from_bytes(&[0; 5]),
            Err(InputDecodeError::TooShort { len: 5 })
        );
        // Since the slot took bits 5-7 every bit of the flag byte has a meaning, so any
        // flag byte decodes (and re-encodes to itself: nothing is silently changed).
        for flags in 0..=255u8 {
            let mut bytes = sample().to_bytes();
            bytes[10] = flags;
            let d = PlayerInput::from_bytes(&bytes).unwrap();
            assert_eq!(d.to_bytes()[10], flags);
        }
        // A hostile -128 axis value still decodes to at most magnitude 1.
        let mut bytes = sample().to_bytes();
        bytes[4] = 0x80;
        assert_eq!(PlayerInput::from_bytes(&bytes).unwrap().move_axis.x, -1.0);
    }
}
