//! Client-side prediction and reconciliation of the local player.
//!
//! The client doesn't wait for the server to move its own player: it runs the same
//! deterministic [`step`] immediately and remembers, for every tick, the input it used and
//! the state it predicted. When a snapshot says "after tick `s` you were at `S`":
//!
//! 1. find our predicted state for tick `s`;
//! 2. compare **bit for bit**. Equal (the normal case): nothing to do, and everything up to
//!    `s` is confirmed, so we forget it;
//! 3. different: the server's answer wins. Put `S` in place of our state at `s` and
//!    **replay** every stored input after `s` with `step`. Our "now" moves to where it
//!    should have been, and the inputs still in flight are not lost.
//!
//! # Why compare bitwise instead of "within epsilon"?
//!
//! Because we can. `step` is deterministic and the server sends the own state losslessly,
//! so if client and server used the same inputs, the bits are identical; any difference,
//! even one ulp, means something really diverged (a lost/late input, or a determinism bug).
//! An epsilon would hide determinism bugs, and worse: a "small" difference we accept is a
//! difference we keep, and it can grow (a 1-ulp-different velocity hits a wall corner on a
//! different tick). Replaying costs at most ~20 `step` calls (RTT / tick), microseconds.
//!
//! # Hiding the correction
//!
//! A correction teleports our predicted "now" by `position_error`. Snapping the camera by
//! even 5 cm is visible, so the renderer draws the player at `predicted + error_offset`,
//! where the offset starts at `old - new` (i.e. where we were drawn before) and decays to
//! zero over ~100 ms ([`Prediction::decay_error`]). The *simulation* is corrected
//! instantly; only the picture glides.

use std::collections::VecDeque;

use lg_core::Tick;
use lg_engine::{CollisionWorld, GameplayVolumes, MoveConfig, MoveState, PlayerInput, step_with_volumes};
use lg_math::Vec3;

use super::messages::move_state_bits_eq;

/// Ring capacity: 256 ticks = 4 s at 64 Hz. Unconfirmed ticks beyond that (RTT > 4 s or a
/// long server silence) are forgotten; the next snapshot then resets us.
pub const DEFAULT_CAPACITY: usize = 256;

#[derive(Debug, Clone, Copy)]
struct Entry {
    tick: Tick,
    /// Input that produced `state` from the previous entry's state. `None` for a base
    /// entry (a state received from the server, nothing to replay).
    input: Option<PlayerInput>,
    state: MoveState,
}

/// What [`Prediction::on_server_state`] found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reconcile {
    /// Our prediction for that tick was bit-identical: nothing changed.
    Match,
    /// Mismatch: rewound to the server state and replayed `replayed` inputs.
    /// `position_error` = old predicted position - corrected position (at our newest tick).
    Corrected {
        tick: Tick,
        position_error: Vec3,
        replayed: u32,
    },
    /// The server is ahead of our newest prediction (client clock behind, or just started):
    /// we adopted the server state as our newest state.
    Reset { tick: Tick },
    /// Older than (or equal to) a server state we already used: ignored (reordered packet).
    Stale,
    /// Older than anything we remember: ignored.
    Unknown,
}

/// The local player's prediction history.
#[derive(Debug, Clone)]
pub struct Prediction {
    move_cfg: MoveConfig,
    dt: f32,
    capacity: usize,
    /// Consecutive ticks, oldest first; never empty. The front is the newest state the
    /// server confirmed (or our starting point).
    ring: VecDeque<Entry>,
    last_server_tick: Option<Tick>,
    error_offset: Vec3,
    /// Time constant of the visual error decay (seconds).
    smoothing_tau: f32,
    /// Errors larger than this (m) snap instead of gliding (respawn, teleport).
    snap_distance: f32,
    corrections: u64,
    /// The level's jump pads / teleporters: predicted exactly like the server applies
    /// them (`step_with_volumes`), so using a pad causes no correction.
    volumes: GameplayVolumes,
}

impl Prediction {
    /// Start predicting from a state the server gave us for `tick`.
    #[must_use]
    pub fn new(tick: Tick, state: MoveState, move_cfg: MoveConfig, tick_hz: u32) -> Self {
        let mut ring = VecDeque::with_capacity(64);
        ring.push_back(Entry {
            tick,
            input: None,
            state,
        });
        Self {
            move_cfg,
            dt: 1.0 / tick_hz.max(1) as f32,
            capacity: DEFAULT_CAPACITY,
            ring,
            last_server_tick: None,
            error_offset: Vec3::ZERO,
            // e^(-0.1/0.033) ~ 5%: after 100 ms the offset is nearly gone.
            smoothing_tau: 0.033,
            snap_distance: 2.0,
            corrections: 0,
            volumes: GameplayVolumes::default(),
        }
    }

    /// Use the level's gameplay volumes (must be the server's: same level file).
    #[must_use]
    pub fn with_volumes(mut self, volumes: GameplayVolumes) -> Self {
        self.volumes = volumes;
        self
    }

    fn newest(&self) -> &Entry {
        self.ring.back().expect("ring is never empty")
    }

    /// The newest predicted tick.
    #[must_use]
    pub fn current_tick(&self) -> Tick {
        self.newest().tick
    }

    /// The newest predicted state (what the local player sees, minus the error offset).
    #[must_use]
    pub fn current_state(&self) -> MoveState {
        self.newest().state
    }

    /// Predicted state at `tick`, if still remembered.
    #[must_use]
    pub fn state_at(&self, tick: Tick) -> Option<MoveState> {
        let front = self.ring.front()?.tick.0;
        let i = tick.0.checked_sub(front)? as usize;
        self.ring.get(i).map(|e| e.state)
    }

    /// Number of mismatches corrected so far.
    #[must_use]
    pub fn corrections(&self) -> u64 {
        self.corrections
    }

    /// Simulate the next tick (`current_tick() + 1`) with `input`. The input is quantized
    /// first (exactly what the server will decode) and its tick is set. Returns the input
    /// as stored, which is what must be sent.
    pub fn predict(&mut self, input: PlayerInput, world: &dyn CollisionWorld) -> PlayerInput {
        let tick = self.current_tick().next();
        let input = PlayerInput { tick, ..input }.quantized();
        let state = step_with_volumes(
            &self.newest().state,
            &input,
            &self.move_cfg,
            world,
            &self.volumes,
            self.dt,
        );
        self.ring.push_back(Entry {
            tick,
            input: Some(input),
            state,
        });
        while self.ring.len() > self.capacity {
            self.ring.pop_front();
        }
        input
    }

    /// Rewrite stored (not yet confirmed) inputs in place: `f(tick, &mut input)` for each.
    /// States are *not* recomputed now; the next server state that disagrees triggers the
    /// usual rewind + replay, which then uses the rewritten inputs.
    ///
    /// Why: when the client learns it died on tick `d`, the server will have frozen its
    /// inputs from `d + 1` on (dead players only look around), but the ring still holds the
    /// running/jumping inputs we predicted with. Left alone, every replay would repeat that
    /// mistake and each following snapshot would correct us again. Rewriting them once
    /// makes the very next replay right.
    pub fn map_inputs(&mut self, mut f: impl FnMut(Tick, &mut PlayerInput)) {
        for e in &mut self.ring {
            if let Some(input) = &mut e.input {
                f(e.tick, input);
            }
        }
    }

    /// The newest `k` inputs (oldest first), for the [`InputMessage`](super::InputMessage).
    #[must_use]
    pub fn recent_inputs(&self, k: usize) -> Vec<PlayerInput> {
        let inputs: Vec<PlayerInput> = self
            .ring
            .iter()
            .rev()
            .filter_map(|e| e.input)
            .take(k)
            .collect();
        inputs.into_iter().rev().collect()
    }

    /// The server says our player's state after `tick` was `server`. Compare and, if
    /// needed, rewind + replay. See the module docs.
    pub fn on_server_state(
        &mut self,
        tick: Tick,
        server: &MoveState,
        world: &dyn CollisionWorld,
    ) -> Reconcile {
        if self.last_server_tick.is_some_and(|t| tick <= t) {
            return Reconcile::Stale;
        }
        let front = self.ring.front().expect("ring is never empty").tick;
        if tick < front {
            return Reconcile::Unknown;
        }
        self.last_server_tick = Some(tick);
        let old_pos = self.current_state().position;

        if tick > self.current_tick() {
            // We are behind the server: nothing to compare, just take its state.
            self.ring.clear();
            self.ring.push_back(Entry {
                tick,
                input: None,
                state: *server,
            });
            self.add_error(old_pos - server.position);
            return Reconcile::Reset { tick };
        }

        // Everything before `tick` is now irrelevant: the server has spoken about `tick`.
        let i = (tick.0 - front.0) as usize;
        self.ring.drain(..i);
        let confirmed = &mut self.ring[0];
        if move_state_bits_eq(&confirmed.state, server) {
            return Reconcile::Match;
        }

        // Mismatch: rewind and replay.
        confirmed.state = *server;
        for j in 1..self.ring.len() {
            let prev = self.ring[j - 1].state;
            let e = &mut self.ring[j];
            // Every entry after the front was predicted by us, so it has an input.
            if let Some(input) = e.input {
                e.state = step_with_volumes(
                    &prev,
                    &input,
                    &self.move_cfg,
                    world,
                    &self.volumes,
                    self.dt,
                );
            }
        }
        self.corrections += 1;
        let position_error = old_pos - self.current_state().position;
        self.add_error(position_error);
        Reconcile::Corrected {
            tick,
            position_error,
            replayed: (self.ring.len() - 1) as u32,
        }
    }

    fn add_error(&mut self, e: Vec3) {
        self.error_offset += e;
        if !self.error_offset.is_finite() || self.error_offset.length() > self.snap_distance {
            self.error_offset = Vec3::ZERO;
        }
    }

    /// Visual offset to add to the predicted position when drawing the local player
    /// (and its camera). Decays toward zero via [`Prediction::decay_error`].
    #[must_use]
    pub fn error_offset(&self) -> Vec3 {
        self.error_offset
    }

    /// Advance the visual error decay by one *rendered* frame. Rendering-only: it never
    /// feeds back into the simulation (so std `exp` is fine here).
    pub fn decay_error(&mut self, frame_dt: f32) {
        let k = (-frame_dt.max(0.0) / self.smoothing_tau).exp();
        self.error_offset *= k;
        if self.error_offset.length_squared() < 1e-8 {
            self.error_offset = Vec3::ZERO;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_engine::AabbWorld;
    use lg_math::Vec2;

    fn fwd() -> PlayerInput {
        PlayerInput {
            move_axis: Vec2::new(0.0, 1.0),
            ..Default::default()
        }
    }

    fn setup() -> (AabbWorld, Prediction, MoveConfig) {
        let cfg = MoveConfig::default();
        let p = Prediction::new(Tick(10), MoveState::new(Vec3::ZERO, &cfg), cfg, 64);
        (AabbWorld::with_ground(0.0), p, cfg)
    }

    #[test]
    fn matching_server_state_changes_nothing() {
        let (world, mut p, _) = setup();
        for _ in 0..5 {
            p.predict(fwd(), &world);
        }
        let at12 = p.state_at(Tick(12)).unwrap();
        let now = p.current_state();
        assert_eq!(p.on_server_state(Tick(12), &at12, &world), Reconcile::Match);
        assert!(move_state_bits_eq(&p.current_state(), &now));
        assert_eq!(p.on_server_state(Tick(11), &at12, &world), Reconcile::Stale);
        assert_eq!(
            p.recent_inputs(8).len(),
            4,
            "ticks before the confirmed one are forgotten"
        );
        assert_eq!(p.recent_inputs(8)[0].tick, Tick(12));
    }

    #[test]
    fn mismatch_rewinds_and_replays() {
        let (world, mut p, cfg) = setup();
        for _ in 0..6 {
            p.predict(fwd(), &world);
        }
        // Server says: at tick 12 you were 1 m to the right (e.g. got pushed).
        let mut server = p.state_at(Tick(12)).unwrap();
        server.position.x += 1.0;
        let r = p.on_server_state(Tick(12), &server, &world);
        let Reconcile::Corrected {
            position_error,
            replayed,
            ..
        } = r
        else {
            panic!("{r:?}")
        };
        assert_eq!(replayed, 4);
        assert!((position_error.x + 1.0).abs() < 1e-4);
        // The replay is exactly what a fresh simulation from the server state gives.
        let mut s = server;
        for _ in 13..=16 {
            s = lg_engine::step(&s, &fwd().quantized(), &cfg, &world, 1.0 / 64.0);
        }
        assert!(move_state_bits_eq(&s, &p.current_state()));
        // Visual offset glides back to zero in ~100 ms.
        assert!((p.error_offset().x + 1.0).abs() < 1e-4);
        for _ in 0..15 {
            p.decay_error(1.0 / 144.0);
        }
        assert!(p.error_offset().length() < 0.06);
    }

    #[test]
    fn server_ahead_resets() {
        let (world, mut p, cfg) = setup();
        p.predict(fwd(), &world);
        let s = MoveState::new(Vec3::new(50.0, 0.0, 0.0), &cfg);
        assert_eq!(
            p.on_server_state(Tick(40), &s, &world),
            Reconcile::Reset { tick: Tick(40) }
        );
        assert_eq!(p.current_tick(), Tick(40));
        assert_eq!(p.error_offset(), Vec3::ZERO, "big jumps snap");
        assert_eq!(p.on_server_state(Tick(5), &s, &world), Reconcile::Stale);
    }
}
