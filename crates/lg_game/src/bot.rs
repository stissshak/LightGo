//! A simple aiming bot for tests and the headless bot client: turn toward the nearest
//! visible enemy *as this client draws it*, fire when roughly on target, strafe.
//!
//! It only produces [`PlayerInput`]s, exactly like a human's mouse and keyboard would: it
//! gets no secret server knowledge. That makes it a fair end-to-end test of lag
//! compensation: it aims at where enemies are *drawn* (in the past), and the server must
//! still count the hits.
//!
//! Usage: once per frame call [`AimBot::plan`] (it reads the session's view of the world),
//! then inside the frame's input callback call [`AimBot::input`] for each tick.

use std::f32::consts::{PI, TAU};

use lg_core::Tick;
use lg_engine::combat::{hitboxes, raycast_world};
use lg_engine::{Buttons, PlayerInput, sim_math};
use lg_math::{Vec2, Vec3};

use crate::{NetSession, move_config};

/// Bot settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BotConfig {
    /// Aim error (radians, each axis): a random offset that changes every ~0.4 s.
    pub aim_error: f32,
    /// Fastest turn per tick (radians).
    pub max_turn: f32,
    /// Strafe left/right while fighting (changes direction every `strafe_ticks`).
    pub strafe: bool,
    pub strafe_ticks: u32,
    /// Weapon slot request (1 = rifle, 2 = launcher), sent until it is selected.
    pub weapon_slot: u8,
}

impl Default for BotConfig {
    fn default() -> Self {
        Self {
            aim_error: 0.01,
            max_turn: 0.12,
            strafe: true,
            strafe_ticks: 45,
            weapon_slot: 1,
        }
    }
}

/// See the module docs.
#[derive(Debug, Clone)]
pub struct AimBot {
    cfg: BotConfig,
    rng: u64,
    /// Where we want to look.
    want: Option<(f32, f32)>,
    /// Our view angles as of the last input we produced.
    yaw: f32,
    pitch: f32,
    fire: bool,
    error: (f32, f32),
    ticks: u32,
    /// Selected weapon slot (0-based) as last seen.
    slot: u8,
    pub target: Option<u32>,
}

fn wrap(a: f32) -> f32 {
    (a + PI).rem_euclid(TAU) - PI
}

impl AimBot {
    #[must_use]
    pub fn new(cfg: BotConfig, seed: u64) -> Self {
        Self {
            cfg,
            rng: seed | 1,
            want: None,
            yaw: 0.0,
            pitch: 0.0,
            fire: false,
            error: (0.0, 0.0),
            ticks: 0,
            slot: 0,
            target: None,
        }
    }

    /// xorshift64: deterministic noise in [-1, 1).
    fn noise(&mut self) -> f32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        ((self.rng >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }

    /// Look at the world as `session` draws it and decide where to aim (once per frame).
    pub fn plan(&mut self, session: &NetSession) {
        let Some(own) = session.own_view() else {
            self.want = None;
            self.fire = false;
            return;
        };
        self.yaw = own.yaw;
        self.pitch = own.pitch;
        self.slot = session.combat().weapon().slot;
        let cfg = move_config();
        let world = session.world();
        let alive = session.combat().own().is_none_or(|o| o.alive());
        let mut best: Option<(f32, u32, Vec3, f32)> = None;
        for r in session.remote_players() {
            if !r.state.alive {
                continue;
            }
            let boxes = hitboxes(r.state.position, r.state.crouched, &cfg);
            let aim = boxes.center();
            let to = aim - own.eye;
            let dist = to.length();
            if dist < 1e-3 {
                continue;
            }
            // Visible: no wall between our eye and their middle.
            if raycast_world(world, own.eye, to / dist, dist).is_some() {
                continue;
            }
            // Angular radius of the body box, roughly: half width / distance.
            let size = cfg.half_width / dist;
            if best.is_none_or(|b| dist < b.0) {
                best = Some((dist, r.id, aim, size));
            }
        }
        self.target = best.map(|b| b.1);
        let Some((_, _, aim, size)) = best.filter(|_| alive) else {
            self.want = None;
            self.fire = false;
            return;
        };
        if self.ticks.is_multiple_of(26) {
            self.error = (
                self.noise() * self.cfg.aim_error,
                self.noise() * self.cfg.aim_error,
            );
        }
        let d = aim - own.eye;
        // Inverse of `view_direction`: dir = (-sin y cos p, sin p, -cos y cos p).
        let yaw = sim_math::atan2(-d.x, -d.z) + self.error.0;
        let flat = sim_math::sqrt(d.x * d.x + d.z * d.z);
        let pitch = sim_math::atan2(d.y, flat) + self.error.1;
        self.want = Some((yaw, pitch));
        let off = Vec2::new(wrap(yaw - own.yaw), pitch - own.pitch).length();
        self.fire = off < size.max(0.02);
    }

    /// The input for `tick` (call from the frame's input callback).
    pub fn input(&mut self, tick: Tick) -> PlayerInput {
        self.ticks += 1;
        let mut look = Vec2::ZERO;
        if let Some((yaw, pitch)) = self.want {
            let m = self.cfg.max_turn;
            look.x = wrap(yaw - self.yaw).clamp(-m, m);
            look.y = (pitch - self.pitch).clamp(-m, m);
            self.yaw = wrap(self.yaw + look.x);
            self.pitch += look.y;
        }
        let strafe = if self.cfg.strafe {
            if (self.ticks / self.cfg.strafe_ticks.max(1)).is_multiple_of(2) {
                1.0
            } else {
                -1.0
            }
        } else {
            0.0
        };
        let mut buttons = Buttons::NONE;
        buttons.set(Buttons::FIRE, self.fire);
        let want_slot = self.cfg.weapon_slot;
        PlayerInput {
            tick,
            move_axis: Vec2::new(strafe, 0.0),
            look_delta: look,
            buttons,
            weapon_slot: if want_slot != 0 && want_slot - 1 != self.slot {
                want_slot
            } else {
                0
            },
            ..PlayerInput::default()
        }
        .quantized()
    }
}
