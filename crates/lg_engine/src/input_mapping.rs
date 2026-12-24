//! Turning per-frame keyboard/mouse data into per-tick [`PlayerInput`]s.
//!
//! # The problem
//!
//! The OS hands us input once per *rendered frame* (say 144 Hz), but the simulation and the
//! network run per *tick* (64 Hz). A frame can run 0, 1 or several ticks (see
//! [`App`](crate::App)). Every tick needs exactly one [`PlayerInput`], and three things must
//! not get lost on the way:
//!
//! 1. **Mouse movement.** Frames that run 0 ticks still moved the mouse; that movement
//!    must arrive in the next tick. A frame that runs 3 ticks splits its movement evenly over
//!    the 3 (so the view turns smoothly instead of jumping on the first one).
//! 2. **Sub-quantum mouse movement.** On the wire a look delta is an `i16` in units of
//!    [`LOOK_UNIT`] (~0.0055 deg). Very slow, precise aiming can move less than half a unit
//!    per tick; plain rounding would turn that into 0 every tick and the crosshair would
//!    never move. So we only *send* whole units and **carry the remainder** to the next tick:
//!    over time the sum of what was sent equals the sum of what the mouse did.
//! 3. **Quick taps.** If you tap jump between two ticks (down and up within ~16 ms), no
//!    tick would ever see it "held". So buttons are **latched**: a button that was down at
//!    any point since the last tick counts as down for the next tick.
//!
//! This module is pure (no winit types; `lg_engine` must not depend on `lg_platform`). The
//! client converts `lg_platform::InputState` into a [`FrameInput`] once per frame, through the
//! player's key bindings ([`Bindings::frame_input`](crate::Bindings::frame_input)).
//!
//! # Conventions
//!
//! +Y up, yaw 0 looks down -Z, positive yaw turns left, positive pitch looks up. Screen
//! mouse coordinates have +x to the right and +y *down*, so: mouse right gives negative
//! yaw, mouse up (negative y) gives positive pitch.
//!
//! # Using it with [`App`](crate::App)
//!
//! ```ignore
//! // Once per frame, before app.update():
//! app.world_mut().resource_mut::<InputMapper>().unwrap().push_frame(&frame_input);
//! app.update(frame_dt);
//!
//! // A FixedUpdate system, added before MovementPlugin:
//! fn local_input_system(world: &mut World) {
//!     let tick = world.resource::<CurrentTick>().unwrap().0;
//!     let left = world.resource::<FrameTicks>().unwrap().remaining();
//!     let input = world.resource_mut::<InputMapper>().unwrap().next_tick(tick, left);
//!     // write `input` into the local player's CurrentInput, and send it to the server
//! }
//! ```

use lg_core::Tick;
use lg_math::Vec2;

use crate::input::{Buttons, LOOK_UNIT, PlayerInput};

/// One frame of raw player intent, as plain data.
///
/// For the booleans, `true` should mean "down at *any* point during this frame" (for
/// `lg_platform::InputState`: `is_key_down(k) || was_key_pressed(k)`), so even a tap that
/// starts and ends within one frame is seen.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FrameInput {
    /// Raw mouse motion this frame, in pixels/counts: +x right, +y down (screen convention).
    pub mouse_delta_px: Vec2,
    pub forward: bool,
    pub back: bool,
    pub left: bool,
    pub right: bool,
    pub jump: bool,
    pub crouch: bool,
    pub fire: bool,
    pub alt_fire: bool,
    pub reload: bool,
    /// Weapon key pressed this frame: 0 = none, `n` = the key for slot `n` (1..=7).
    /// See [`PlayerInput::weapon_slot`].
    pub weapon_slot: u8,
}

// Internal bitmask so latching is a single `|=`.
const FORWARD: u16 = 1 << 0;
const BACK: u16 = 1 << 1;
const LEFT: u16 = 1 << 2;
const RIGHT: u16 = 1 << 3;
const JUMP: u16 = 1 << 4;
const CROUCH: u16 = 1 << 5;
const FIRE: u16 = 1 << 6;
const ALT_FIRE: u16 = 1 << 7;
const RELOAD: u16 = 1 << 8;

impl FrameInput {
    fn button_bits(&self) -> u16 {
        let mut bits = 0;
        for (on, bit) in [
            (self.forward, FORWARD),
            (self.back, BACK),
            (self.left, LEFT),
            (self.right, RIGHT),
            (self.jump, JUMP),
            (self.crouch, CROUCH),
            (self.fire, FIRE),
            (self.alt_fire, ALT_FIRE),
            (self.reload, RELOAD),
        ] {
            if on {
                bits |= bit;
            }
        }
        bits
    }
}

/// Largest look delta we put into one tick, in [`LOOK_UNIT`]s. The wire is an `i16`; we
/// stay symmetric (+-32767) and carry anything beyond to the following ticks.
const MAX_LOOK_UNITS: f64 = i16::MAX as f64;

/// Converts per-frame [`FrameInput`]s into exactly one [`PlayerInput`] per tick. See the
/// module docs for the rules (even split, remainder carry, latching).
///
/// Every `PlayerInput` it returns is already quantized (`out.quantized() == out`), so the
/// client can feed it straight into prediction *and* send it: both sides see the same
/// numbers.
#[derive(Debug, Clone, PartialEq)]
pub struct InputMapper {
    /// Radians of view rotation per pixel of mouse movement.
    sensitivity: f32,
    /// Look movement not yet sent, in look units: x = yaw, y = pitch. `f64` so that
    /// summing thousands of tiny frame deltas doesn't lose precision. (This is client-side
    /// input sampling, not simulation: only the quantized output must be deterministic.)
    pending: [f64; 2],
    /// Buttons down in the most recent frame.
    held: u16,
    /// Buttons down in any frame pushed since the last tick. Reset after every tick, so a
    /// button released before the next tick doesn't register again.
    latched: u16,
    /// Newest weapon key pressed since the last tick (0 = none). Latched like a button, so
    /// a quick tap between two ticks still switches; reset after every tick, because a
    /// selection is a one-off request, not something held.
    weapon_select: u8,
}

impl Default for InputMapper {
    fn default() -> Self {
        Self::new(Self::DEFAULT_SENSITIVITY)
    }
}

impl InputMapper {
    /// 0.044 degrees per pixel = Counter-Strike's `m_yaw 0.022` at in-game sensitivity 2.
    pub const DEFAULT_SENSITIVITY: f32 = 0.044 * (std::f32::consts::PI / 180.0);

    /// A mapper with `sensitivity` radians per pixel. Negative values invert the axes.
    #[must_use]
    pub fn new(sensitivity: f32) -> Self {
        Self {
            sensitivity,
            pending: [0.0; 2],
            held: 0,
            latched: 0,
            weapon_select: 0,
        }
    }

    #[must_use]
    pub fn sensitivity(&self) -> f32 {
        self.sensitivity
    }

    /// Change the sensitivity. Affects mouse movement pushed from now on; movement already
    /// accumulated keeps the sensitivity it was recorded with.
    pub fn set_sensitivity(&mut self, sensitivity: f32) {
        self.sensitivity = sensitivity;
    }

    /// Look rotation recorded but not yet handed out in a tick (radians; x = yaw,
    /// y = pitch). A renderer can add this to the camera so aiming has no tick delay.
    #[must_use]
    pub fn pending_look(&self) -> Vec2 {
        Vec2::new(
            (self.pending[0] * f64::from(LOOK_UNIT)) as f32,
            (self.pending[1] * f64::from(LOOK_UNIT)) as f32,
        )
    }

    /// Forget pending mouse movement and all buttons, e.g. when the window loses focus or
    /// the cursor is released (we would never see the key-up events).
    pub fn clear(&mut self) {
        self.pending = [0.0; 2];
        self.held = 0;
        self.latched = 0;
        self.weapon_select = 0;
    }

    /// Record one frame of input. Call once per frame, before the frame's ticks run.
    pub fn push_frame(&mut self, frame: &FrameInput) {
        let units = f64::from(self.sensitivity) / f64::from(LOOK_UNIT);
        let dx = f64::from(frame.mouse_delta_px.x) * units;
        let dy = f64::from(frame.mouse_delta_px.y) * units;
        // A NaN from a broken driver would poison `pending` forever: drop that frame's mouse.
        if dx.is_finite() && dy.is_finite() {
            self.pending[0] -= dx; // mouse right (+x) turns right = negative yaw
            self.pending[1] -= dy; // mouse up (-y) looks up = positive pitch
        }
        self.held = frame.button_bits();
        self.latched |= self.held;
        if frame.weapon_slot != 0 {
            self.weapon_select = frame.weapon_slot;
        }
    }

    /// Produce the input for `tick`. `ticks_left_in_frame` is how many ticks this frame
    /// still runs *including this one* ([`FrameTicks::remaining`](crate::FrameTicks::remaining));
    /// the pending mouse movement is divided by it. 0 is treated as 1.
    pub fn next_tick(&mut self, tick: Tick, ticks_left_in_frame: u32) -> PlayerInput {
        let share = f64::from(ticks_left_in_frame.max(1));
        let mut look = [0.0f32; 2];
        for (axis, out) in look.iter_mut().enumerate() {
            // Send only whole units; whatever is left (|rest| <= 0.5 unit, or the excess
            // over the i16 range) stays pending for the next tick.
            let units = (self.pending[axis] / share)
                .round()
                .clamp(-MAX_LOOK_UNITS, MAX_LOOK_UNITS);
            self.pending[axis] -= units;
            *out = units as f32 * LOOK_UNIT;
        }

        // `latched` catches taps since the last tick; `held` covers further ticks of the
        // same frame (no new frame pushed in between, so the button is still down).
        let b = self.latched | self.held;
        let axis = |pos: u16, neg: u16| {
            f32::from(u8::from(b & pos != 0)) - f32::from(u8::from(b & neg != 0))
        };
        let mut buttons = Buttons::NONE;
        buttons.set(Buttons::FIRE, b & FIRE != 0);
        buttons.set(Buttons::ALT_FIRE, b & ALT_FIRE != 0);
        buttons.set(Buttons::RELOAD, b & RELOAD != 0);
        let input = PlayerInput {
            tick,
            move_axis: Vec2::new(axis(RIGHT, LEFT), axis(FORWARD, BACK)),
            look_delta: Vec2::new(look[0], look[1]),
            jump: b & JUMP != 0,
            crouch: b & CROUCH != 0,
            buttons,
            weapon_slot: self.weapon_select,
            // Filled in by the network client (it knows the interpolation render time).
            view_age: 0,
        };

        // This tick consumed the taps. The next frame's `push_frame` decides what is
        // still down.
        self.latched = 0;
        self.weapon_select = 0;

        // `look` is already a whole number of units and the axes are -1/0/1, so this is a
        // no-op numerically; it guarantees the "always quantized" promise.
        input.quantized()
    }

    /// Convenience for callers that know the tick count up front: push `frame`, then
    /// produce the inputs for `ticks` ticks starting at `first_tick`.
    pub fn map_frame(
        &mut self,
        frame: &FrameInput,
        first_tick: Tick,
        ticks: u32,
    ) -> impl Iterator<Item = PlayerInput> + '_ {
        self.push_frame(frame);
        (0..ticks).map(move |i| {
            let tick = Tick(first_tick.0.wrapping_add(i));
            self.next_tick(tick, ticks - i)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(radians: f32) -> i32 {
        (radians / LOOK_UNIT).round() as i32
    }

    fn mouse(x: f32, y: f32) -> FrameInput {
        FrameInput {
            mouse_delta_px: Vec2::new(x, y),
            ..FrameInput::default()
        }
    }

    #[test]
    fn sign_conventions() {
        let mut m = InputMapper::new(LOOK_UNIT); // 1 unit per pixel
        let out: Vec<_> = m.map_frame(&mouse(10.0, -4.0), Tick(1), 1).collect();
        // Mouse right turns right (negative yaw); mouse up looks up (positive pitch).
        assert_eq!(units(out[0].look_delta.x), -10);
        assert_eq!(units(out[0].look_delta.y), 4);

        let keys = FrameInput {
            forward: true,
            right: true,
            ..FrameInput::default()
        };
        let out: Vec<_> = m.map_frame(&keys, Tick(2), 1).collect();
        assert_eq!(out[0].move_axis, Vec2::new(1.0, 1.0));
        let both = FrameInput {
            forward: true,
            back: true,
            left: true,
            ..FrameInput::default()
        };
        let out: Vec<_> = m.map_frame(&both, Tick(3), 1).collect();
        assert_eq!(out[0].move_axis, Vec2::new(-1.0, 0.0)); // forward + back cancel
    }

    #[test]
    fn remainder_is_carried_not_lost() {
        // 0.3 units per pixel, 1 pixel per frame, one tick per frame: rounding each tick on
        // its own would send 0 forever. With the carry, 10 ticks send 3 units in total.
        let mut m = InputMapper::new(0.3 * LOOK_UNIT);
        let mut sent = 0;
        for t in 0..10 {
            let out: Vec<_> = m.map_frame(&mouse(1.0, 0.0), Tick(t), 1).collect();
            let u = units(out[0].look_delta.x);
            assert!((-1..=0).contains(&u), "one unit at most per tick, got {u}");
            sent += u;
        }
        assert_eq!(sent, -3);
        // What's left is below half a unit.
        assert!(m.pending_look().x.abs() <= 0.5 * LOOK_UNIT);

        // Long run: total sent tracks total moved within half a unit.
        let mut m = InputMapper::new(0.137 * LOOK_UNIT);
        let mut sent = 0i64;
        for t in 0..5000 {
            for input in m.map_frame(&mouse(-1.0, 2.0), Tick(t), 1) {
                sent += i64::from(units(input.look_delta.x));
            }
        }
        let moved = 5000.0 * 0.137;
        assert!(
            (sent as f64 - moved).abs() <= 0.5,
            "sent {sent}, moved {moved}"
        );
    }

    #[test]
    fn taps_between_ticks_are_latched() {
        let mut m = InputMapper::default();
        let jump = FrameInput {
            jump: true,
            fire: true,
            ..FrameInput::default()
        };
        // Frame 1: tap (0 ticks run). Frame 2: released, 1 tick runs: still sees the tap.
        assert_eq!(m.map_frame(&jump, Tick(1), 0).count(), 0);
        let out: Vec<_> = m.map_frame(&FrameInput::default(), Tick(1), 1).collect();
        assert!(out[0].jump);
        assert!(out[0].buttons.contains(Buttons::FIRE));
        // ...but only for one tick.
        let out: Vec<_> = m.map_frame(&FrameInput::default(), Tick(2), 1).collect();
        assert!(!out[0].jump && out[0].buttons == Buttons::NONE);

        // Held for a tick, released before the next one: no extra tick.
        let out: Vec<_> = m.map_frame(&jump, Tick(3), 1).collect();
        assert!(out[0].jump);
        let out: Vec<_> = m.map_frame(&FrameInput::default(), Tick(4), 1).collect();
        assert!(!out[0].jump);

        // Held buttons keep registering every tick.
        for t in 3..6 {
            let out: Vec<_> = m.map_frame(&jump, Tick(t), 1).collect();
            assert!(out[0].jump);
        }
    }

    #[test]
    fn weapon_select_is_a_one_tick_request() {
        let mut m = InputMapper::default();
        let two = FrameInput {
            weapon_slot: 2,
            ..FrameInput::default()
        };
        // Tapped in a frame that runs no tick: delivered with the next tick, once.
        assert_eq!(m.map_frame(&two, Tick(1), 0).count(), 0);
        let out: Vec<_> = m.map_frame(&FrameInput::default(), Tick(1), 2).collect();
        assert_eq!((out[0].weapon_slot, out[1].weapon_slot), (2, 0));
    }

    #[test]
    fn multiple_ticks_per_frame_split_the_mouse() {
        let mut m = InputMapper::new(LOOK_UNIT);
        let out: Vec<_> = m
            .map_frame(
                &FrameInput {
                    mouse_delta_px: Vec2::new(-100.0, 0.0),
                    crouch: true,
                    ..FrameInput::default()
                },
                Tick(7),
                3,
            )
            .collect();
        let yaw: Vec<i32> = out.iter().map(|i| units(i.look_delta.x)).collect();
        // 100/3 = 33.3 -> 33; 67/2 = 33.5 -> 34; 33 left. Even split, nothing lost.
        assert_eq!(yaw, vec![33, 34, 33]);
        assert_eq!(
            out.iter().map(|i| i.tick).collect::<Vec<_>>(),
            vec![Tick(7), Tick(8), Tick(9)]
        );
        assert!(out.iter().all(|i| i.crouch)); // held across all of the frame's ticks
        assert!(out.iter().all(|i| i.quantized() == *i));
    }

    #[test]
    fn zero_tick_frames_accumulate() {
        let mut m = InputMapper::new(LOOK_UNIT);
        for _ in 0..3 {
            assert_eq!(m.map_frame(&mouse(5.0, 1.0), Tick(1), 0).count(), 0);
        }
        assert_eq!(units(m.pending_look().x), -15);
        let out: Vec<_> = m.map_frame(&mouse(5.0, 1.0), Tick(1), 1).collect();
        assert_eq!(units(out[0].look_delta.x), -20);
        assert_eq!(units(out[0].look_delta.y), -4);
        assert_eq!(m.pending_look(), Vec2::ZERO);
    }

    #[test]
    fn huge_flicks_saturate_and_carry() {
        // 40000 units in one tick doesn't fit an i16: send the max now, the rest next tick.
        let mut m = InputMapper::new(LOOK_UNIT);
        let out: Vec<_> = m.map_frame(&mouse(-40_000.0, 0.0), Tick(1), 1).collect();
        assert_eq!(units(out[0].look_delta.x), 32_767);
        let out: Vec<_> = m.map_frame(&FrameInput::default(), Tick(2), 1).collect();
        assert_eq!(units(out[0].look_delta.x), 40_000 - 32_767);
    }

    #[test]
    fn nan_mouse_is_ignored_and_clear_resets() {
        let mut m = InputMapper::new(LOOK_UNIT);
        m.push_frame(&mouse(f32::NAN, 1.0));
        assert_eq!(m.pending_look(), Vec2::ZERO);
        m.push_frame(&FrameInput {
            mouse_delta_px: Vec2::new(3.0, 0.0),
            jump: true,
            ..FrameInput::default()
        });
        m.clear();
        let input = m.next_tick(Tick(1), 1);
        assert_eq!(input.look_delta, Vec2::ZERO);
        assert!(!input.jump);
    }

    #[test]
    fn drives_app_ticks_via_frame_ticks() {
        use crate::{App, CurrentTick, FrameTicks, Stage};
        use std::time::Duration;

        #[derive(Default)]
        struct Sent(Vec<PlayerInput>);
        fn sample(world: &mut lg_ecs::World) {
            let tick = world.resource::<CurrentTick>().unwrap().0;
            let left = world.resource::<FrameTicks>().unwrap().remaining();
            let input = world
                .resource_mut::<InputMapper>()
                .unwrap()
                .next_tick(tick, left);
            world.resource_mut::<Sent>().unwrap().0.push(input);
        }

        let mut app = App::new(64);
        app.insert_resource(InputMapper::new(LOOK_UNIT));
        app.insert_resource(Sent::default());
        app.add_system(Stage::FixedUpdate, sample);
        let tick = Duration::from_secs(1) / 64;
        // A 3-tick frame moving 90 px, then a 0-tick frame moving 10 px, then a 1-tick one.
        for (px, dt) in [(90.0, tick * 3), (10.0, tick / 4), (0.0, tick * 3 / 4)] {
            app.world_mut()
                .resource_mut::<InputMapper>()
                .unwrap()
                .push_frame(&mouse(px, 0.0));
            app.update(dt);
        }
        let sent = &app.world().resource::<Sent>().unwrap().0;
        let yaw: Vec<i32> = sent.iter().map(|i| units(i.look_delta.x)).collect();
        assert_eq!(yaw, vec![-30, -30, -30, -10]);
        assert_eq!(sent.last().unwrap().tick, Tick(4));
    }
}
