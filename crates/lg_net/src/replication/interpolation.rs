//! Interpolation of *other* players ("entity interpolation").
//!
//! We can't predict other players (we don't have their inputs), and drawing each snapshot
//! as it arrives would look jerky: snapshots arrive at uneven times and some are lost.
//! Instead we draw remote players slightly **in the past**: at `render_tick = newest
//! snapshot tick we expect to have - interp_delay` (see `ClockSync::render_tick`), a moment
//! for which we (usually) already have a snapshot *before* and *after*. Then we just blend
//! between the two, which is always smooth.
//!
//! The delay is the price: other players are shown ~3 ticks (~50 ms at 64 Hz) behind the
//! newest snapshot, plus the snapshot's one-way trip, behind where the server has them. Lag compensation on the server (a later
//! milestone) undoes exactly this when checking hits.
//!
//! If a snapshot is missing (loss), we interpolate across the gap: still smooth. If we run
//! out of snapshots entirely (bad loss streak), we **extrapolate** along the last velocity
//! for a few ticks, then freeze. Extrapolation is a guess and guesses are wrong when the
//! player turns, so it is capped ([`InterpConfig::max_extrapolation_ticks`]).

use std::collections::VecDeque;

use lg_core::Tick;
use lg_math::Vec3;

use super::messages::RemotePlayer;
use super::quant::angle_diff;

/// How far behind the render tick [`InterpolationBuffer::prune`] keeps samples anyway.
const PRUNE_MARGIN_TICKS: f64 = 2.0;

/// A remote player's drawable state.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct InterpState {
    pub position: Vec3,
    pub yaw: f32,
    pub pitch: f32,
    pub crouched: bool,
    pub on_ground: bool,
    /// Dead players are drawn lying down; not blended (the nearer sample wins).
    pub alive: bool,
    pub weapon: u8,
    /// The player's teleport counter (`MoveState::teleport_seq`). Two samples with
    /// different counters are on either side of a teleport: never blended.
    pub teleport_seq: u8,
}

impl From<&RemotePlayer> for InterpState {
    fn from(p: &RemotePlayer) -> Self {
        Self {
            position: p.position(),
            yaw: p.yaw_rad(),
            pitch: p.pitch_rad(),
            crouched: p.crouched,
            on_ground: p.on_ground,
            alive: p.alive,
            weapon: p.weapon,
            teleport_seq: p.teleport_seq,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InterpConfig {
    /// How far past the newest sample we may extrapolate (ticks). 4 ticks = 62 ms.
    pub max_extrapolation_ticks: f64,
    /// Two consecutive samples farther apart than this (m) are a teleport/respawn: jump,
    /// don't glide across the map.
    pub teleport_distance: f32,
    /// Samples kept (bounded memory even if the caller never prunes).
    pub capacity: usize,
}

impl Default for InterpConfig {
    fn default() -> Self {
        Self {
            max_extrapolation_ticks: 4.0,
            teleport_distance: 4.0,
            capacity: 64,
        }
    }
}

/// Received states of one remote player, ordered by server tick.
#[derive(Debug, Clone, Default)]
pub struct InterpolationBuffer {
    cfg: InterpConfig,
    samples: VecDeque<(Tick, InterpState)>,
}

fn wrap(a: f32) -> f32 {
    angle_diff(a, 0.0)
}

impl InterpolationBuffer {
    #[must_use]
    pub fn new(cfg: InterpConfig) -> Self {
        Self {
            cfg,
            samples: VecDeque::new(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    #[must_use]
    pub fn newest_tick(&self) -> Option<Tick> {
        self.samples.back().map(|s| s.0)
    }

    /// Add the state at server `tick`. Out-of-order packets are inserted in order;
    /// duplicates are ignored.
    pub fn push(&mut self, tick: Tick, state: InterpState) {
        let i = self.samples.partition_point(|s| s.0 < tick);
        if self.samples.get(i).is_some_and(|s| s.0 == tick) {
            return;
        }
        self.samples.insert(i, (tick, state));
        while self.samples.len() > self.cfg.capacity.max(2) {
            self.samples.pop_front();
        }
    }

    /// Forget samples that can no longer matter: keep the newest one at or before
    /// `render_tick - PRUNE_MARGIN_TICKS` (the "from" side of the blend) and everything
    /// after it.
    ///
    /// Why the margin: pruning happens when the frame's time is applied, *before* the
    /// frame's snapshots are read. A late snapshot can then nudge the render tick back a
    /// little (the server estimate drops, the jitter estimate and so the interpolation
    /// delay grow). Without the margin the sample we need for the blend could already be
    /// gone, and the player would be drawn frozen at the next sample for a frame.
    pub fn prune(&mut self, render_tick: f64) {
        let keep_from = render_tick - PRUNE_MARGIN_TICKS;
        while self.samples.len() >= 2 && f64::from(self.samples[1].0.0) <= keep_from {
            self.samples.pop_front();
        }
    }

    /// The state to draw at (fractional) server tick `render_tick`.
    #[must_use]
    pub fn sample(&self, render_tick: f64) -> Option<InterpState> {
        let first = *self.samples.front()?;
        if render_tick <= f64::from(first.0.0) {
            return Some(first.1);
        }
        // Index of the first sample after render_tick.
        let i = self
            .samples
            .partition_point(|s| f64::from(s.0.0) <= render_tick);
        if i < self.samples.len() {
            let (ta, a) = self.samples[i - 1];
            let (tb, b) = self.samples[i];
            let alpha = ((render_tick - f64::from(ta.0)) / f64::from(tb.0 - ta.0)) as f32;
            return Some(self.blend(&a, &b, alpha));
        }

        // Past the newest sample: extrapolate a little from the last two.
        let (tb, b) = *self.samples.back()?;
        let Some(&(ta, a)) = self.samples.get(self.samples.len().wrapping_sub(2)) else {
            return Some(b);
        };
        let ahead = (render_tick - f64::from(tb.0)).min(self.cfg.max_extrapolation_ticks);
        let alpha = 1.0 + (ahead / f64::from(tb.0 - ta.0)) as f32;
        Some(self.blend(&a, &b, alpha))
    }

    /// `alpha` in 0..1 blends a -> b; above 1 extrapolates along a -> b.
    ///
    /// Teleports snap: the server says so explicitly with `teleport_seq` (a teleporter
    /// may move you only 3 m, which the distance test alone would happily glide across,
    /// sliding the player through a wall). The distance test stays as a safety net for
    /// jumps the counter doesn't cover.
    fn blend(&self, a: &InterpState, b: &InterpState, alpha: f32) -> InterpState {
        if a.teleport_seq != b.teleport_seq
            || a.position.distance(b.position) > self.cfg.teleport_distance
        {
            return if alpha < 1.0 { *a } else { *b };
        }
        let near = if alpha < 0.5 { a } else { b };
        InterpState {
            position: a.position.lerp(b.position, alpha),
            // Shortest way around: from 179 deg to -179 deg is +2 deg, not -358.
            yaw: wrap(a.yaw + angle_diff(b.yaw, a.yaw) * alpha),
            pitch: a.pitch + (b.pitch - a.pitch) * alpha,
            crouched: near.crouched,
            on_ground: near.on_ground,
            alive: near.alive,
            weapon: near.weapon,
            teleport_seq: near.teleport_seq,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    fn at(x: f32, yaw: f32) -> InterpState {
        InterpState {
            position: Vec3::new(x, 0.0, 0.0),
            yaw,
            ..Default::default()
        }
    }

    #[test]
    fn lerps_between_and_across_gaps() {
        let mut b = InterpolationBuffer::new(InterpConfig::default());
        b.push(Tick(10), at(0.0, 0.0));
        b.push(Tick(14), at(0.4, 0.0)); // ticks 11..13 lost
        b.push(Tick(12), at(0.2, 0.0)); // ... and one arrives late
        b.push(Tick(12), at(9.0, 0.0)); // duplicate ignored
        assert_eq!(b.len(), 3);
        assert!((b.sample(11.0).unwrap().position.x - 0.1).abs() < 1e-6);
        assert!((b.sample(13.5).unwrap().position.x - 0.35).abs() < 1e-6);
        assert_eq!(b.sample(5.0).unwrap().position.x, 0.0);
    }

    #[test]
    fn yaw_takes_short_way() {
        let mut b = InterpolationBuffer::new(InterpConfig::default());
        b.push(Tick(0), at(0.0, PI - 0.1));
        b.push(Tick(2), at(0.0, -PI + 0.1));
        let y = b.sample(1.0).unwrap().yaw;
        assert!(y.abs() > PI - 1e-3, "crossed through +-pi, got {y}");
    }

    #[test]
    fn extrapolation_is_capped() {
        let mut b = InterpolationBuffer::new(InterpConfig::default());
        b.push(Tick(0), at(0.0, 0.0));
        b.push(Tick(1), at(0.1, 0.0));
        assert!((b.sample(3.0).unwrap().position.x - 0.3).abs() < 1e-5);
        // Capped at 4 ticks past the newest sample.
        assert!((b.sample(100.0).unwrap().position.x - 0.5).abs() < 1e-5);
    }

    #[test]
    fn teleport_snaps_and_prune_keeps_from_sample() {
        let mut b = InterpolationBuffer::new(InterpConfig::default());
        b.push(Tick(0), at(0.0, 0.0));
        b.push(Tick(2), at(50.0, 0.0));
        assert_eq!(b.sample(1.0).unwrap().position.x, 0.0);
        assert_eq!(b.sample(2.0).unwrap().position.x, 50.0);
        b.push(Tick(4), at(50.2, 0.0));
        // Rendering at 3.0 needs 2 and 4; 0 can go (prune keeps a safety margin).
        b.prune(3.0 + PRUNE_MARGIN_TICKS);
        assert_eq!(b.len(), 2);
        assert!((b.sample(3.0).unwrap().position.x - 50.1).abs() < 1e-4);
    }

    #[test]
    fn teleport_counter_snaps_even_short_jumps() {
        let mut b = InterpolationBuffer::new(InterpConfig::default());
        b.push(Tick(0), at(0.0, 0.0));
        // 2 m (well under `teleport_distance`), but the counter says "teleported".
        b.push(
            Tick(2),
            InterpState {
                teleport_seq: 1,
                ..at(2.0, 1.0)
            },
        );
        // Held at the old spot until the snapshot that shows the new one, then a clean cut
        // (no frame ever shows the player halfway, inside whatever lies between).
        assert_eq!(b.sample(1.0).unwrap().position.x, 0.0, "halfway: old spot");
        assert_eq!(b.sample(1.99).unwrap().position.x, 0.0, "still old spot");
        assert_eq!(b.sample(2.0).unwrap().position.x, 2.0, "new spot");
        assert_eq!(b.sample(2.0).unwrap().yaw, 1.0, "facing snaps too");
        // Extrapolating past a teleport must not continue the jump's "velocity".
        assert_eq!(b.sample(4.0).unwrap().position.x, 2.0);
        // Without the counter the same 2 m are glided over.
        let mut c = InterpolationBuffer::new(InterpConfig::default());
        c.push(Tick(0), at(0.0, 0.0));
        c.push(Tick(2), at(2.0, 0.0));
        assert!((c.sample(1.0).unwrap().position.x - 1.0).abs() < 1e-6);
    }
}
