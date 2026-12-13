//! Clock sync: which tick is the server on, and which tick should the client simulate?
//!
//! Two clocks matter on the client:
//!
//! - **server time estimate**: a snapshot for tick `s` left the server about RTT/2 ago,
//!   so the server is now near `s + RTT/2`. We keep a smoothed running estimate, advanced
//!   by real frame time between snapshots. Remote players are drawn at
//!   `server estimate - RTT/2 - interp delay`, i.e. a little behind the newest snapshot
//!   we expect to have received ([`ClockSync::render_tick`]).
//! - **client (prediction) tick**: our input for tick `t` must *arrive* before the server
//!   simulates `t`. It travels RTT/2, so we must simulate `t` around server time
//!   `t - RTT/2 - margin`. In other words the client runs **ahead** of the server:
//!
//!   ```text
//!   target_client_tick = server_estimate + RTT/2 + margin (+ slack correction)
//!   ```
//!
//!   `margin` (default 2 ticks) is the input jitter buffer: with it, an input that is
//!   delayed by up to ~30 ms extra still arrives in time.
//!
//! The server also reports how early our inputs actually arrive (`input_slack` in the
//! snapshot). If it's consistently below the margin (RTT estimate too low, asymmetric
//! route), a slow integrator nudges the target up, and vice versa. That closes the loop
//! without trusting the RTT estimate blindly.
//!
//! **No jumps in normal operation.** If the client is a bit off its target it runs its
//! fixed-tick simulation slightly faster or slower (at most +-5%), so ticks never get
//! skipped or repeated and nothing visible happens. Only when hopelessly off (start-up,
//! a huge lag spike) does it jump forward, or pause if far ahead.
//!
//! Everything here is plain arithmetic on numbers the caller passes in (frame time, RTT,
//! snapshot ticks): no wall clock is read, so it is fully testable.

use lg_core::Tick;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockConfig {
    pub tick_hz: u32,
    /// Server snapshot interval in ticks (see `ServerConfig::snapshot_interval`).
    pub snapshot_interval: u32,
    /// How many ticks early inputs should arrive at the server (jitter buffer).
    pub input_margin_ticks: f64,
    /// Max speed-up/slow-down of the client tick rate (0.05 = +-5%).
    pub max_time_scale_adjust: f64,
    /// Time-scale change per tick of error (0.02: 2.5 ticks off -> full 5%).
    pub time_scale_gain: f64,
    /// Farther than this from the target (ticks), jump forward / pause instead of
    /// gently adjusting.
    pub snap_threshold_ticks: f64,
    /// How much of each snapshot's timing error moves the server estimate (0..1).
    pub server_estimate_smoothing: f64,
    /// Gain of the input-slack integrator (ticks of correction per tick of slack error,
    /// per snapshot). Small, because slack reports lag by a whole RTT.
    pub slack_gain: f64,
    pub max_slack_correction: f64,
    /// Extra interpolation delay (ticks) on top of 2 snapshot intervals, before the
    /// adaptive jitter term is added.
    pub interp_margin_ticks: f64,
}

impl Default for ClockConfig {
    fn default() -> Self {
        Self {
            tick_hz: 64,
            snapshot_interval: 1,
            input_margin_ticks: 2.0,
            max_time_scale_adjust: 0.05,
            time_scale_gain: 0.02,
            snap_threshold_ticks: 8.0,
            server_estimate_smoothing: 0.1,
            slack_gain: 0.02,
            max_slack_correction: 8.0,
            interp_margin_ticks: 1.0,
        }
    }
}

/// Client clock state. See the module docs.
#[derive(Debug, Clone)]
pub struct ClockSync {
    cfg: ClockConfig,
    rtt_secs: f64,
    /// Fractional server tick estimate.
    server_est: Option<f64>,
    newest_snapshot: Option<Tick>,
    slack_correction: f64,
    /// Smoothed |snapshot arrival error| in ticks (feeds the adaptive interp delay).
    jitter: f64,
    /// Fractional client tick; `floor` = the last tick that should have been simulated.
    client_time: Option<f64>,
    time_scale: f64,
    /// Set by [`ClockSync::sync_client_tick`]: the next advance jumps straight to the
    /// target if behind (start-up, or after the server reset our prediction).
    jump_pending: bool,
    /// Estimator state from before the first snapshot of the current batch (snapshots
    /// with no `advance` in between, i.e. received in the same frame). See `on_snapshot`.
    batch_base: Option<BatchBase>,
}

#[derive(Debug, Clone, Copy)]
struct BatchBase {
    server_est: Option<f64>,
    slack_correction: f64,
    jitter: f64,
}

impl ClockSync {
    #[must_use]
    pub fn new(cfg: ClockConfig) -> Self {
        Self {
            cfg,
            rtt_secs: 0.0,
            server_est: None,
            newest_snapshot: None,
            slack_correction: 0.0,
            jitter: 0.0,
            client_time: None,
            time_scale: 1.0,
            jump_pending: false,
            batch_base: None,
        }
    }

    #[must_use]
    pub fn config(&self) -> &ClockConfig {
        &self.cfg
    }

    fn hz(&self) -> f64 {
        f64::from(self.cfg.tick_hz.max(1))
    }

    /// Current round-trip time estimate, measured by the transport (0 = not measured yet).
    ///
    /// The server estimate is "snapshot tick + RTT/2", so when the RTT estimate changes the
    /// server estimate moves with it (by half the change) instead of waiting for snapshots
    /// to drag it over. And the *first* real sample (0 -> something) re-arms the start-up
    /// jump: a client that started predicting before the transport had measured the RTT
    /// (it connects, and the first snapshot arrives, before any ack came back) would
    /// otherwise sit ~RTT/2 + RTT/2 too far behind and only creep forward at +5% speed,
    /// with every input arriving late (one correction per snapshot) for over a second.
    pub fn set_rtt(&mut self, rtt_secs: f32) {
        if !rtt_secs.is_finite() {
            return;
        }
        let new = f64::from(rtt_secs.clamp(0.0, 2.0));
        let shift = (new - self.rtt_secs) * self.hz() * 0.5;
        if let Some(est) = &mut self.server_est {
            *est += shift;
        }
        if self.rtt_secs == 0.0 && new > 0.0 && self.client_time.is_some() {
            self.jump_pending = true;
        }
        self.rtt_secs = new;
    }

    #[must_use]
    pub fn rtt_ticks(&self) -> f64 {
        self.rtt_secs * self.hz()
    }

    /// A snapshot for server `tick` arrived now. `input_slack` is the snapshot's field.
    /// Older (reordered) snapshots are ignored: they would drag the estimate backward.
    ///
    /// Several snapshots received with no [`ClockSync::advance`] in between (one frame's
    /// worth) count as **one** measurement: the newest. Why: "arrived now" is only true for
    /// the newest of a batch. After a frame hitch (say 300 ms with nobody reading the
    /// socket) ~20 snapshots arrive at once, oldest first. The oldest looks 300 ms late:
    /// it would snap the server estimate ~20 ticks into the past, and the next ones (still
    /// stale) would keep dragging it down, so the client clock would then pause to "wait"
    /// for a server that is really far ahead. So each newer snapshot of a batch first
    /// undoes the previous one's effect on the estimate, the input-slack integrator and the
    /// jitter estimate.
    ///
    /// Trade-off (measured in `remote_player_is_interpolated_smoothly`): with 0-1 frames of
    /// network jitter the render tick's per-frame step varies a little more than when
    /// every snapshot counted (max step deviation 2.4 cm instead of 1.2 cm per frame at
    /// 7 m/s; limit 3 cm), because the late twin of a pair no longer nudges the estimate.
    pub fn on_snapshot(&mut self, tick: Tick, input_slack: Option<i8>) {
        if self.newest_snapshot.is_some_and(|n| tick <= n) {
            return;
        }
        self.newest_snapshot = Some(tick);
        match self.batch_base {
            Some(base) => {
                self.server_est = base.server_est;
                self.slack_correction = base.slack_correction;
                self.jitter = base.jitter;
            }
            None => {
                self.batch_base = Some(BatchBase {
                    server_est: self.server_est,
                    slack_correction: self.slack_correction,
                    jitter: self.jitter,
                });
            }
        }
        let measured = f64::from(tick.0) + self.rtt_ticks() * 0.5;
        match self.server_est {
            None => self.server_est = Some(measured),
            Some(est) => {
                let err = measured - est;
                self.jitter += (err.abs().min(8.0) - self.jitter) * 0.1;
                self.server_est = Some(if err.abs() > self.cfg.snap_threshold_ticks {
                    measured
                } else {
                    est + err * self.cfg.server_estimate_smoothing
                });
            }
        }
        if let Some(slack) = input_slack {
            let err = self.cfg.input_margin_ticks - f64::from(slack);
            self.slack_correction = (self.slack_correction + err * self.cfg.slack_gain).clamp(
                -self.cfg.max_slack_correction,
                self.cfg.max_slack_correction,
            );
        }
    }

    /// Estimated (fractional) current server tick.
    #[must_use]
    pub fn server_tick_estimate(&self) -> Option<f64> {
        self.server_est
    }

    /// The tick the client should have simulated by now: see the module docs.
    #[must_use]
    pub fn target_client_tick(&self) -> Option<f64> {
        self.server_est.map(|s| {
            s + self.rtt_ticks() * 0.5 + self.cfg.input_margin_ticks + self.slack_correction
        })
    }

    /// Interpolation delay in ticks: two snapshot intervals (so a single lost snapshot
    /// still leaves one to blend toward) + a margin + twice the measured arrival jitter.
    #[must_use]
    pub fn interp_delay_ticks(&self) -> f64 {
        2.0 * f64::from(self.cfg.snapshot_interval)
            + self.cfg.interp_margin_ticks
            + 2.0 * self.jitter
    }

    /// The (fractional) tick of the newest snapshot we expect to have *received* by now:
    /// the server estimate minus the one-way trip the snapshot needs to reach us.
    #[must_use]
    pub fn arrival_tick(&self) -> Option<f64> {
        self.server_est.map(|s| s - self.rtt_ticks() * 0.5)
    }

    /// The (fractional) server tick at which remote players should be drawn: the
    /// interpolation delay behind the newest snapshot we expect to have, so there is
    /// (usually) a snapshot on both sides of it.
    #[must_use]
    pub fn render_tick(&self) -> Option<f64> {
        self.arrival_tick().map(|a| a - self.interp_delay_ticks())
    }

    /// Time scale the client simulation runs at, for a given client tick position.
    #[must_use]
    pub fn time_scale_for(&self, client_time: f64) -> f64 {
        let Some(target) = self.target_client_tick() else {
            return 1.0;
        };
        let m = self.cfg.max_time_scale_adjust;
        (1.0 + (target - client_time) * self.cfg.time_scale_gain).clamp(1.0 - m, 1.0 + m)
    }

    /// The time scale used by the last [`ClockSync::advance`].
    #[must_use]
    pub fn time_scale(&self) -> f64 {
        self.time_scale
    }

    /// Tell the clock which tick the client has simulated up to (prediction start or a
    /// reset). Never moves the clock backward.
    pub fn sync_client_tick(&mut self, tick: Tick) {
        let t = f64::from(tick.0);
        if self.client_time.is_none_or(|c| c < t) {
            self.client_time = Some(t);
        }
        self.jump_pending = true;
    }

    #[must_use]
    pub fn client_time(&self) -> Option<f64> {
        self.client_time
    }

    /// Advance by one rendered frame of `frame_dt` real seconds. Returns the client tick
    /// that should now be simulated up to (inclusive); the caller predicts every tick
    /// between its current one and this.
    pub fn advance(&mut self, frame_dt: f32) -> Option<Tick> {
        let ticks = f64::from(frame_dt.max(0.0)) * self.hz();
        if ticks > 0.0 {
            // Time passes: snapshots from now on are a new batch (see `on_snapshot`).
            self.batch_base = None;
        }
        if let Some(s) = &mut self.server_est {
            *s += ticks;
        }
        let target = self.target_client_tick()?;
        let client = self.client_time?;
        // Compare with where the client would be after this frame at normal speed.
        let diff = target - (client + ticks);
        let jump = std::mem::take(&mut self.jump_pending);
        let next = if diff > self.cfg.snap_threshold_ticks || (jump && diff > 0.0) {
            self.time_scale = 1.0;
            target // hopelessly behind: jump
        } else if diff < -self.cfg.snap_threshold_ticks {
            self.time_scale = 0.0;
            client // far ahead: pause until the server catches up
        } else {
            self.time_scale = self.time_scale_for(client + ticks);
            client + ticks * self.time_scale
        };
        self.client_time = Some(next);
        Some(Tick(next.floor().clamp(0.0, f64::from(u32::MAX)) as u32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DT: f32 = 1.0 / 64.0;
    /// One frame of `DT` in ticks.
    const DT_TICKS: f64 = 1.0;

    #[test]
    fn converges_to_rtt_half_plus_margin_without_jumps() {
        let mut c = ClockSync::new(ClockConfig::default());
        c.set_rtt(0.1); // 6.4 ticks
        c.on_snapshot(Tick(100), None);
        c.sync_client_tick(Tick(100));
        let first = c.advance(DT).unwrap();
        // Start-up: jumped straight to ~server + rtt/2 + rtt/2 + margin.
        assert!(
            (f64::from(first.0) - (100.0 + 1.0 + 6.4 + 2.0)).abs() <= 1.0,
            "{first:?}"
        );

        // The RTT rises to 150 ms: the target moves ~3 ticks ahead, which must be reached
        // by running slightly faster, not by jumping.
        c.set_rtt(0.15);
        let mut prev = first;
        for f in 1..400u32 {
            c.on_snapshot(Tick(100 + f), Some(2));
            let t = c.advance(DT).unwrap();
            assert!(t.0 - prev.0 <= 2, "no jumps during adjustment");
            prev = t;
        }
        let target = c.target_client_tick().unwrap();
        let ct = c.client_time().unwrap();
        assert!((ct - target).abs() < 0.5, "client {ct} target {target}");
        assert!((c.time_scale() - 1.0).abs() < 0.01);
    }

    #[test]
    fn first_rtt_sample_after_start_jumps_to_the_right_place() {
        let mut c = ClockSync::new(ClockConfig::default());
        // Prediction starts before the transport measured the RTT (reads 0).
        c.on_snapshot(Tick(100), None);
        c.sync_client_tick(Tick(100));
        c.advance(DT); // consumes the start-up jump with RTT 0
        // Then the first sample: 100 ms = 6.4 ticks.
        c.set_rtt(0.1);
        assert!((c.server_tick_estimate().unwrap() - (100.0 + DT_TICKS + 3.2)).abs() < 1e-5);
        let t = c.advance(DT).unwrap();
        let target = c.target_client_tick().unwrap();
        assert!(
            (f64::from(t.0) - target).abs() <= 1.0,
            "jumped to the target at once: {t:?} vs {target}"
        );
        // Later RTT changes shift the estimate but don't jump.
        let before = c.client_time().unwrap();
        c.set_rtt(0.15);
        c.advance(DT);
        assert!(c.client_time().unwrap() - before < 1.2);
    }

    #[test]
    fn burst_after_a_hitch_does_not_drag_the_estimate_back() {
        let mut c = ClockSync::new(ClockConfig::default());
        c.set_rtt(0.05);
        for t in 100..200 {
            c.advance(DT);
            c.on_snapshot(Tick(t), Some(2));
        }
        let before = c.server_tick_estimate().unwrap();
        // A 320 ms frame (20.5 ticks) during which nobody read the socket, then all 20
        // snapshots of that time arrive in one go, oldest first.
        c.advance(0.32);
        for t in 200..220 {
            c.on_snapshot(Tick(t), Some(2));
        }
        let after = c.server_tick_estimate().unwrap();
        assert!(
            (after - (before + 20.5)).abs() < 1.5,
            "estimate {before} -> {after}: should follow the wall clock, not the oldest snapshot"
        );
    }

    #[test]
    fn slack_feedback_moves_target() {
        let mut c = ClockSync::new(ClockConfig::default());
        c.on_snapshot(Tick(10), Some(2));
        let base = c.target_client_tick().unwrap() - 10.0;
        for t in 11..100 {
            // One snapshot per frame (snapshots without time passing in between are one
            // batch, see `on_snapshot`).
            c.advance(DT);
            c.on_snapshot(Tick(t), Some(-1)); // inputs arriving 1 tick late
        }
        let later = c.target_client_tick().unwrap() - c.server_tick_estimate().unwrap();
        assert!(later > base + 2.0, "target moved ahead: {base} -> {later}");
    }

    #[test]
    fn ignores_reordered_snapshots_and_bad_rtt() {
        let mut c = ClockSync::new(ClockConfig::default());
        c.set_rtt(f32::NAN);
        c.on_snapshot(Tick(50), None);
        c.on_snapshot(Tick(40), None);
        assert_eq!(c.server_tick_estimate(), Some(50.0));
        assert!(c.render_tick().unwrap() < 50.0 - 2.0);
    }
}
