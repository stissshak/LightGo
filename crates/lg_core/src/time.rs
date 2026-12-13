//! Fixed-timestep simulation clock ("Fix Your Timestep").
//!
//! The simulation always advances in equal steps called *ticks* (1/64 s by default).
//! Rendering happens as often as the GPU allows; between two ticks it draws an
//! interpolated state using [`FixedClock::alpha`].
//!
//! Why fixed steps? The server and every client must run *the same* simulation for
//! the same tick number, so prediction on the client matches the server. With a
//! variable `dt` that would be impossible.

use std::time::Duration;

/// A simulation tick number. The whole engine (input, snapshots, lag compensation)
/// agrees on time by tick number, never by wall-clock time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Tick(pub u32);

impl Tick {
    /// The next tick. Wraps at `u32::MAX` (at 128 Hz that is ~388 days).
    #[must_use]
    pub fn next(self) -> Tick {
        Tick(self.0.wrapping_add(1))
    }
}

/// Accumulates real elapsed time and tells the game loop how many ticks to run.
#[derive(Debug, Clone)]
pub struct FixedClock {
    tick_duration: Duration,
    accumulator: Duration,
    current: Tick,
    /// Upper bound on ticks run per frame, so a long stall (debugger, window drag)
    /// does not cause a "spiral of death" where we never catch up.
    max_ticks_per_frame: u32,
}

impl FixedClock {
    /// Create a clock running at `hz` ticks per second (e.g. 64 or 128).
    ///
    /// # Panics
    /// Panics if `hz` is zero.
    #[must_use]
    pub fn new(hz: u32) -> Self {
        assert!(hz > 0, "tick rate must be positive");
        Self {
            tick_duration: Duration::from_secs(1) / hz,
            accumulator: Duration::ZERO,
            current: Tick(0),
            max_ticks_per_frame: 8,
        }
    }

    /// Duration of one tick.
    #[must_use]
    pub fn tick_duration(&self) -> Duration {
        self.tick_duration
    }

    /// Tick length in seconds, as gameplay code uses it for `dt`.
    #[must_use]
    pub fn dt(&self) -> f32 {
        self.tick_duration.as_secs_f32()
    }

    /// The most recently completed tick.
    #[must_use]
    pub fn current_tick(&self) -> Tick {
        self.current
    }

    /// Add real frame time. Returns how many ticks should be simulated now.
    /// Call [`FixedClock::advance`] once per tick you run.
    pub fn accumulate(&mut self, frame_time: Duration) -> u32 {
        self.accumulator += frame_time;
        let due = (self.accumulator.as_nanos() / self.tick_duration.as_nanos()) as u32;
        if due > self.max_ticks_per_frame {
            // Drop the excess time instead of trying to catch up.
            self.accumulator = self.tick_duration * self.max_ticks_per_frame;
            self.max_ticks_per_frame
        } else {
            due
        }
    }

    /// Mark one tick as simulated.
    pub fn advance(&mut self) -> Tick {
        self.accumulator = self.accumulator.saturating_sub(self.tick_duration);
        self.current = self.current.next();
        self.current
    }

    /// How far we are between the last tick and the next one, in `[0, 1)`.
    /// The renderer blends `previous` and `current` state with this value.
    #[must_use]
    pub fn alpha(&self) -> f32 {
        (self.accumulator.as_secs_f64() / self.tick_duration.as_secs_f64()) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_expected_tick_count() {
        let mut clock = FixedClock::new(64);
        let n = clock.accumulate(Duration::from_millis(50)); // 50 ms ≈ 3.2 ticks
        assert_eq!(n, 3);
        for _ in 0..n {
            clock.advance();
        }
        assert_eq!(clock.current_tick(), Tick(3));
        assert!(clock.alpha() > 0.0 && clock.alpha() < 1.0);
    }

    #[test]
    fn clamps_long_stalls() {
        let mut clock = FixedClock::new(64);
        assert_eq!(clock.accumulate(Duration::from_secs(10)), 8);
    }

    #[test]
    fn tick_wraps() {
        assert_eq!(Tick(u32::MAX).next(), Tick(0));
    }
}
