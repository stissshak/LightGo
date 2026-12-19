//! [`App`]: the game loop.
//!
//! One *frame* (`App::update`) does, in order:
//!
//! 1. **Accumulate** the real time that passed since the last frame into the
//!    [`FixedClock`].
//! 2. **FixedUpdate**, 0..N times: every time a whole tick's worth of time has piled up,
//!    advance the simulation by exactly one tick (`dt = 1/tick_rate`). Before each tick we
//!    copy `Transform -> PreviousTransform` so rendering can blend the last two ticks.
//! 3. **alpha**: how far we are between the last tick and the next one (`0..1`).
//! 4. **Update**: per-frame work that is *not* simulation (UI, debug, audio later).
//! 5. **Extract**: build a plain-data [`RenderSnapshot`] by
//!    interpolating with alpha. The renderer only ever sees that snapshot.
//!
//! Why split simulation from frames? The server and every client must compute *exactly the
//! same* simulation for tick N (client prediction relies on it). That is only possible if
//! every tick uses the same `dt`, independent of how fast a given machine renders.

use std::time::{Duration, Instant};

use lg_core::{FixedClock, Tick};
use lg_ecs::{Schedule, World};
use lg_math::Transform;

use crate::interp::{PreviousTransform, RenderSnapshot, extract_render_snapshot};

/// The tick number currently being simulated (inside FixedUpdate), or the last completed
/// tick (outside it). Gameplay reads time from here, never from the wall clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CurrentTick(pub Tick);

/// Length of one simulation tick in seconds (`FixedClock::dt()`), as a resource so systems
/// don't need access to the clock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FixedDt(pub f32);

/// Interpolation factor for this frame, `0..1`: 0 = draw the previous tick, ~1 = draw the
/// latest tick. Written after the FixedUpdate ticks, read by Extract.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FrameAlpha(pub f32);

/// Real time of the current frame. For *non-simulation* Update systems only (UI fades,
/// debug overlays). Simulation must use [`FixedDt`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FrameDt(pub Duration);

/// Where we are among this frame's ticks, for FixedUpdate systems that need it.
///
/// Only *input sampling* should read this (see
/// [`InputMapper::next_tick`](crate::input_mapping::InputMapper::next_tick)): the mouse
/// movement of one frame is split evenly across that frame's ticks, so the sampler must know
/// how many ticks are left. Simulation must not depend on it: the server ticks on its own
/// schedule and never sees client frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameTicks {
    /// 0-based index of the tick being simulated within this frame.
    pub index: u32,
    /// How many ticks this frame runs in total.
    pub count: u32,
}

impl FrameTicks {
    /// Ticks left in this frame *including* the current one (at least 1 inside FixedUpdate).
    #[must_use]
    pub fn remaining(&self) -> u32 {
        self.count.saturating_sub(self.index).max(1)
    }
}

/// Insert this resource from any system to make [`App::run_headless`] return.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AppExit;

/// Which schedule a system belongs to. See the module docs for the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    /// Simulation. Runs 0..N times per frame at the fixed tick rate. Must be deterministic:
    /// use [`CurrentTick`] / [`FixedDt`], never wall-clock time or frame dt.
    FixedUpdate,
    /// Once per frame, after the ticks. Not simulation: nothing here may change state the
    /// server cares about.
    Update,
    /// Once per frame, last: turn the World into plain data for the renderer.
    Extract,
}

/// Something that configures an [`App`]: adds systems, inserts resources, spawns entities.
/// Bundling features as plugins keeps `main` short and lets the server and the client
/// pick different sets (e.g. the server never adds rendering plugins).
pub trait Plugin {
    fn build(&self, app: &mut App);
}

/// Owns the [`World`], the [`FixedClock`] and the per-stage schedules.
pub struct App {
    world: World,
    clock: FixedClock,
    fixed_update: Schedule,
    update: Schedule,
    extract: Schedule,
}

impl Default for App {
    /// A 64 Hz app (a common competitive tick rate; CS2 uses 64, Valorant 128).
    fn default() -> Self {
        Self::new(64)
    }
}

impl App {
    /// Create an app whose simulation runs at `tick_hz` ticks per second.
    ///
    /// Built-in: an Extract system that fills the [`RenderSnapshot`] resource. It is added
    /// first, so your own Extract systems run after it and may append to the snapshot.
    ///
    /// # Panics
    /// Panics if `tick_hz` is zero.
    #[must_use]
    pub fn new(tick_hz: u32) -> Self {
        let clock = FixedClock::new(tick_hz);
        let mut world = World::new();
        world.insert_resource(CurrentTick(clock.current_tick()));
        world.insert_resource(FixedDt(clock.dt()));
        world.insert_resource(FrameAlpha(0.0));
        world.insert_resource(FrameDt(Duration::ZERO));
        world.insert_resource(RenderSnapshot::default());

        let mut extract = Schedule::new();
        extract.add_system(extract_render_snapshot);

        Self {
            world,
            clock,
            fixed_update: Schedule::new(),
            update: Schedule::new(),
            extract,
        }
    }

    /// Let a plugin configure the app. Returns `self` for chaining.
    pub fn add_plugin(&mut self, plugin: impl Plugin) -> &mut Self {
        plugin.build(self);
        self
    }

    /// Append a system to a stage. Within a stage, systems run in the order they were
    /// added (lg_ecs has no ordering constraints yet), so e.g. "read input" must be added
    /// before "move players".
    pub fn add_system<F>(&mut self, stage: Stage, system: F) -> &mut Self
    where
        F: FnMut(&mut World) + Send + 'static,
    {
        self.schedule_mut(stage).add_system(system);
        self
    }

    /// Insert (or replace) a resource. Shorthand for `app.world_mut().insert_resource(..)`.
    pub fn insert_resource<R: std::any::Any + Send + Sync>(&mut self, resource: R) -> &mut Self {
        self.world.insert_resource(resource);
        self
    }

    #[must_use]
    pub fn world(&self) -> &World {
        &self.world
    }

    pub fn world_mut(&mut self) -> &mut World {
        &mut self.world
    }

    #[must_use]
    pub fn clock(&self) -> &FixedClock {
        &self.clock
    }

    /// The last completed simulation tick.
    #[must_use]
    pub fn current_tick(&self) -> Tick {
        self.clock.current_tick()
    }

    #[must_use]
    pub fn schedule(&self, stage: Stage) -> &Schedule {
        match stage {
            Stage::FixedUpdate => &self.fixed_update,
            Stage::Update => &self.update,
            Stage::Extract => &self.extract,
        }
    }

    fn schedule_mut(&mut self, stage: Stage) -> &mut Schedule {
        match stage {
            Stage::FixedUpdate => &mut self.fixed_update,
            Stage::Update => &mut self.update,
            Stage::Extract => &mut self.extract,
        }
    }

    /// Run one frame that lasted `frame_dt` of real time. Returns how many simulation ticks
    /// ran (0 if the frame was shorter than a tick and not enough time has piled up yet;
    /// capped by the clock so a long stall can't freeze us).
    pub fn update(&mut self, frame_dt: Duration) -> u32 {
        self.frame(frame_dt, true)
    }

    fn frame(&mut self, frame_dt: Duration, extract: bool) -> u32 {
        let ticks = self.clock.accumulate(frame_dt);
        for index in 0..ticks {
            self.world.insert_resource(FrameTicks {
                index,
                count: ticks,
            });
            self.run_fixed_tick();
            // Stop simulating as soon as someone asked to exit, so "exit at tick N" is exact.
            if self.world.resource::<AppExit>().is_some() {
                break;
            }
        }

        // After the ticks, whatever time is left in the accumulator is "how far into the
        // next tick" we are. Rendering shows the state that far between prev and current.
        self.world.insert_resource(FrameAlpha(self.clock.alpha()));
        self.world.insert_resource(FrameDt(frame_dt));
        {
            let _zone = lg_profile::zone!("Stage::Update");
            self.update.run(&mut self.world);
        }
        if extract {
            let _zone = lg_profile::zone!("Stage::Extract");
            self.extract.run(&mut self.world);
        }
        ticks
    }

    /// Simulate exactly one tick.
    fn run_fixed_tick(&mut self) {
        // 1. Remember where everything was, so rendering can blend old -> new.
        //    Must happen *before* the simulation systems move things.
        save_previous_transforms(&mut self.world);

        // 2. Advance the tick counter; systems in this tick see the new number.
        let tick = self.clock.advance();
        self.world.insert_resource(CurrentTick(tick));
        self.world.insert_resource(FixedDt(self.clock.dt()));

        // 3. Simulate.
        let _zone = lg_profile::zone!("Stage::FixedUpdate (tick)");
        self.fixed_update.run(&mut self.world);
    }

    /// Run as a headless server: simulate at `hz` ticks per second in real time, sleeping
    /// between ticks, until some system inserts the [`AppExit`] resource.
    ///
    /// Update still runs every loop iteration; Extract is skipped (nobody renders).
    /// If `hz` differs from the tick rate given to [`App::new`] the clock is replaced (tick
    /// counter restarts at 0), so call this before simulating anything.
    ///
    /// Reading the wall clock *here* is fine: this is the loop driver deciding *when* to
    /// run a tick. The simulation itself still only sees `FixedDt`.
    pub fn run_headless(&mut self, hz: u32) {
        let wanted = FixedClock::new(hz);
        if wanted.tick_duration() != self.clock.tick_duration() {
            if self.clock.current_tick() != Tick(0) {
                log::warn!("run_headless({hz}): replacing a clock that already ticked");
            }
            self.clock = wanted;
            self.world
                .insert_resource(CurrentTick(self.clock.current_tick()));
            self.world.insert_resource(FixedDt(self.clock.dt()));
        }
        self.world.remove_resource::<AppExit>();

        let tick = self.clock.tick_duration();
        let mut last = Instant::now();
        while self.world.resource::<AppExit>().is_none() {
            let now = Instant::now();
            self.frame(now - last, false);
            last = now;

            // Sleep until the next tick is due. alpha * tick = time already accumulated
            // toward the next tick. A server has nothing to do in between (later: it
            // will wake up early for network packets).
            let waited = tick.mul_f32(self.clock.alpha().clamp(0.0, 1.0));
            if let Some(remaining) = tick.checked_sub(waited) {
                std::thread::sleep(remaining);
            }
        }
    }
}

/// Copy `Transform -> PreviousTransform` for every entity that has both.
fn save_previous_transforms(world: &mut World) {
    for (transform, previous) in world.query::<(&Transform, &mut PreviousTransform)>() {
        previous.0 = *transform;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interp::Camera;
    use lg_math::Vec3;

    fn tick_dt(hz: u32) -> Duration {
        Duration::from_secs(1) / hz
    }

    #[derive(Default)]
    struct Counter {
        fixed: u32,
        update: u32,
        last_tick: Tick,
    }

    #[test]
    fn runs_ticks_and_stages() {
        let mut app = App::new(64);
        app.insert_resource(Counter::default());
        app.add_system(Stage::FixedUpdate, |w: &mut World| {
            let tick = w.resource::<CurrentTick>().unwrap().0;
            let c = w.resource_mut::<Counter>().unwrap();
            c.fixed += 1;
            c.last_tick = tick;
        });
        app.add_system(Stage::Update, |w: &mut World| {
            w.resource_mut::<Counter>().unwrap().update += 1;
        });

        // Half a tick: no simulation yet, but Update still runs.
        assert_eq!(app.update(tick_dt(128)), 0);
        // Another half: exactly one tick due.
        assert_eq!(app.update(tick_dt(128)), 1);
        // 3 ticks at once.
        assert_eq!(app.update(tick_dt(64) * 3), 3);

        let c = app.world().resource::<Counter>().unwrap();
        assert_eq!(c.fixed, 4);
        assert_eq!(c.update, 3);
        assert_eq!(c.last_tick, Tick(4));
        assert_eq!(app.current_tick(), Tick(4));
        assert_eq!(app.world().resource::<FixedDt>().unwrap().0, 1.0 / 64.0);
    }

    #[test]
    fn interpolates_between_ticks() {
        let mut app = App::new(64);
        let e = app.world_mut().spawn((
            Transform::IDENTITY,
            PreviousTransform::default(),
            Camera::default(),
        ));
        // Move +1 m on x every tick.
        app.add_system(Stage::FixedUpdate, |w: &mut World| {
            for t in w.query::<&mut Transform>() {
                t.translation.x += 1.0;
            }
        });

        app.update(tick_dt(64)); // tick 1: prev x=0, current x=1, alpha 0
        app.update(tick_dt(64)); // tick 2: prev x=1, current x=2
        assert_eq!(
            app.world()
                .get::<PreviousTransform>(e)
                .unwrap()
                .0
                .translation
                .x,
            1.0
        );

        app.update(tick_dt(128)); // half a tick later: no tick, alpha = 0.5
        let alpha = app.world().resource::<FrameAlpha>().unwrap().0;
        assert!((alpha - 0.5).abs() < 1e-6, "alpha {alpha}");

        let snap = app.world().resource::<RenderSnapshot>().unwrap();
        assert_eq!(snap.objects.len(), 1);
        assert_eq!(snap.objects[0].entity, e);
        let x = snap.objects[0].transform.translation.x;
        assert!((x - 1.5).abs() < 1e-5, "x {x}");
        assert!((snap.camera.transform.translation - Vec3::new(1.5, 0.0, 0.0)).length() < 1e-5);
    }

    #[test]
    fn plugin_builds() {
        struct P;
        impl Plugin for P {
            fn build(&self, app: &mut App) {
                app.insert_resource(42_u32);
                app.add_system(Stage::Update, |_w: &mut World| {});
            }
        }
        let mut app = App::default();
        app.add_plugin(P);
        assert_eq!(app.world().resource::<u32>(), Some(&42));
        assert_eq!(app.schedule(Stage::Update).len(), 1);
    }

    #[test]
    fn run_headless_stops_on_exit() {
        let mut app = App::new(64);
        app.add_system(Stage::FixedUpdate, |w: &mut World| {
            if w.resource::<CurrentTick>().unwrap().0 == Tick(5) {
                w.insert_resource(AppExit);
            }
        });
        // 1000 Hz keeps the test fast (~5 ms).
        app.run_headless(1000);
        assert_eq!(app.current_tick(), Tick(5));
        assert_eq!(app.world().resource::<FixedDt>().unwrap().0, 0.001);
    }
}
