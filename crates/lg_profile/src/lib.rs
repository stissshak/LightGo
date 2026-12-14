//! LightGo profiling: measure first, then optimize.
//!
//! Three layers, from "always there" to "opt in":
//!
//! 1. **Frame statistics** ([`stats`], [`monitor`]): frame times in a rolling window,
//!    percentiles and the "1% low", CPU time per main-loop phase, GPU time per render pass.
//!    Plain Rust, always compiled: the in-game perf overlay (F3) and the editor's
//!    Performance panel show them, no external tool needed.
//! 2. **Benchmarks** ([`bench`](mod@bench), feature `report`, on by default): `LIGHTGO_BENCH=<secs>`
//!    runs a scene for a fixed time and writes a JSON + CSV report to `target/bench/`;
//!    `cargo run -p lg_profile --example bench_compare -- a.json b.json` compares two.
//! 3. **Tracy** (feature `profile`, off by default): every [`zone!`] becomes a zone on a
//!    timeline in the [Tracy](https://github.com/wolfpld/tracy) profiler, frames are
//!    marked ([`frame_mark`]), values are plotted ([`plot`]) and the renderer's GPU pass
//!    timings become GPU zones ([`gpu::GpuZones`]).
//!
//! # Zero cost when off
//!
//! Engine code is sprinkled with zones:
//!
//! ```
//! fn simulate() {
//!     let _zone = lg_profile::zone!("simulate");
//!     // ... work ...
//! } // the zone ends here, when `_zone` is dropped
//! ```
//!
//! Without the `profile` feature, `zone!` expands to [`NoZone`], a zero-sized value with no
//! `Drop`: the optimizer removes it entirely, so a default build pays nothing. With the
//! feature, it expands to a Tracy span that starts now and ends when the guard is dropped.
//!
//! **Bind the guard to a named variable** (`let _zone = ...`). `let _ = zone!(..)` drops
//! it immediately and the zone measures nothing (the `_` pattern is not a variable).
//!
//! Why is the `cfg` check inside *this* crate (two definitions of each macro, one per
//! feature state) and not in the crate that writes `zone!`? A `#[cfg(feature = ...)]`
//! inside a macro body is evaluated in the crate where the macro is *expanded*, which
//! would make every engine crate need its own `profile` feature. Choosing the definition
//! here means one switch: `lg_profile/profile`. Cargo features are *unified* (a crate is
//! built once per build, with the union of the features anyone asked for), so when an app
//! enables `lg_profile/profile`, the zones in lg_ecs, lg_engine, lg_game and lg_render all
//! light up at once.
//!
//! See `docs/learn/22-profiling.md` for CPU vs GPU time, why frame time beats FPS, reading
//! a Tracy capture and finding a bottleneck.

pub mod gpu;
pub mod mode;
pub mod monitor;
pub mod stats;

#[cfg(feature = "report")]
pub mod bench;

pub use gpu::{GpuFrame, GpuZones};
pub use mode::OverlayMode;
pub use monitor::{PerfCounts, PerfMonitor, PerfSnapshot, Timing};
pub use stats::{FrameWindow, Summary, summarize};

/// `true` when built with the `profile` feature (Tracy zones are recorded).
pub const ENABLED: bool = cfg!(feature = "profile");

/// What [`zone!`] returns without the `profile` feature: nothing. Zero-sized and without
/// `Drop`, so creating and dropping it compiles to no instructions at all.
#[derive(Debug, Default)]
#[must_use = "bind the zone to a variable (`let _zone = ...`), or it ends immediately"]
pub struct NoZone;

/// The guard returned by [`zone!`] and [`zone_named`]: the zone lasts until it is dropped.
/// A Tracy span with `profile` (`None` if the Tracy client is not running), [`NoZone`]
/// without.
#[cfg(feature = "profile")]
pub type Zone = Option<tracy_client::Span>;
/// The guard returned by [`zone!`] and [`zone_named`]: the zone lasts until it is dropped.
/// A Tracy span with `profile`, [`NoZone`] without.
#[cfg(not(feature = "profile"))]
pub type Zone = NoZone;

/// Re-exports for the macros (not public API).
#[doc(hidden)]
pub mod __private {
    #[cfg(feature = "profile")]
    pub use tracy_client;
}

/// Open a profiling zone named by a string literal, ending when the returned guard is
/// dropped: `let _zone = lg_profile::zone!("physics");`.
///
/// With the `profile` feature it is a Tracy zone with this file and line; without, it
/// compiles to nothing (see the crate docs). For a name only known at run time (a system
/// name), use [`zone_named`].
#[cfg(feature = "profile")]
#[macro_export]
macro_rules! zone {
    ($name:literal) => {
        $crate::__private::tracy_client::Client::running().map(|client| {
            // `span_location!` makes one `static` per call site: the name, file and line
            // are registered once, and each zone only sends a pointer to them.
            client.span($crate::__private::tracy_client::span_location!($name), 0)
        })
    };
}

/// Open a profiling zone named by a string literal, ending when the returned guard is
/// dropped: `let _zone = lg_profile::zone!("physics");`.
///
/// With the `profile` feature it is a Tracy zone with this file and line; without, it
/// compiles to nothing (see the crate docs). For a name only known at run time (a system
/// name), use [`zone_named`].
#[cfg(not(feature = "profile"))]
#[macro_export]
macro_rules! zone {
    ($name:literal) => {
        $crate::NoZone
    };
}

/// A zone whose name is only known at run time (an ECS system's type name, a render pass
/// label). Slightly more expensive than [`zone!`] with `profile` (Tracy copies the name for
/// every zone), free without it. The zone's source location is the caller's.
#[cfg(feature = "profile")]
#[inline]
#[track_caller]
pub fn zone_named(name: &str) -> Zone {
    let at = std::panic::Location::caller();
    tracy_client::Client::running()
        .map(|client| client.span_alloc(Some(name), "", at.file(), at.line(), 0))
}

/// A zone whose name is only known at run time (an ECS system's type name, a render pass
/// label). Slightly more expensive than [`zone!`] with `profile` (Tracy copies the name for
/// every zone), free without it. The zone's source location is the caller's.
#[cfg(not(feature = "profile"))]
#[inline(always)]
pub fn zone_named(_name: &str) -> Zone {
    NoZone
}

/// End a zone before its scope ends: `lg_profile::end(zone)`. (Plain `drop(zone)` works
/// too, but clippy flags dropping the zero-sized [`NoZone`] of default builds.)
#[inline(always)]
pub fn end(zone: Zone) {
    let _ = zone;
}

/// Start the Tracy client (no-op without `profile`). Call once at the top of `main`, before
/// any zone: `app` names the program in the viewer ("client", "server", "editor").
pub fn init(app: &str) {
    #[cfg(feature = "profile")]
    {
        let client = tracy_client::Client::start();
        client.set_thread_name("main");
        client.message(&format!("LightGo {app}"), 0);
        log::info!(
            "Tracy profiling on ({app}): connect the Tracy {TRACY_VIEWER_VERSION} viewer \
             (docs/learn/22-profiling.md)"
        );
    }
    #[cfg(not(feature = "profile"))]
    let _ = app;
}

/// The Tracy viewer version whose network protocol our `tracy-client` speaks. A different
/// viewer version refuses to connect (or shows "protocol mismatch").
pub const TRACY_VIEWER_VERSION: &str = "0.15.0";

/// End of a frame (Tracy's frame mark, which slices the timeline into frames and drives
/// its frame-time graph). The client and editor call it once per rendered frame, the
/// server once per tick. No-op without `profile`.
#[inline]
pub fn frame_mark() {
    #[cfg(feature = "profile")]
    if let Some(client) = tracy_client::Client::running() {
        client.frame_mark();
    }
}

/// Add a point to the Tracy plot `name` (a graph of a value over time, e.g. GPU ms or the
/// entity count). No-op without `profile`.
#[inline]
pub fn plot(name: &'static str, value: f64) {
    #[cfg(feature = "profile")]
    plots::plot(name, value);
    #[cfg(not(feature = "profile"))]
    let _ = (name, value);
}

/// A text message on the Tracy timeline (e.g. "benchmark started"). No-op without
/// `profile`.
#[inline]
pub fn message(text: &str) {
    #[cfg(feature = "profile")]
    if let Some(client) = tracy_client::Client::running() {
        client.message(text, 0);
    }
    #[cfg(not(feature = "profile"))]
    let _ = text;
}

#[cfg(feature = "profile")]
mod plots {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use tracy_client::PlotName;

    /// Tracy identifies a plot by the *address* of its NUL-terminated name, so each name
    /// must be turned into a `PlotName` once and reused (`PlotName::new_leak` leaks the
    /// copy on purpose: it must live as long as the program). This cache does that for
    /// names chosen at run time.
    static NAMES: Mutex<Option<HashMap<&'static str, PlotName>>> = Mutex::new(None);

    pub fn plot(name: &'static str, value: f64) {
        let Some(client) = tracy_client::Client::running() else {
            return;
        };
        let Ok(mut names) = NAMES.lock() else {
            return;
        };
        let plot = *names
            .get_or_insert_with(HashMap::new)
            .entry(name)
            .or_insert_with(|| PlotName::new_leak(name.to_owned()));
        client.plot(plot, value);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn zones_compile_and_nest() {
        let _outer = crate::zone!("outer");
        {
            let _inner = crate::zone_named("inner");
        }
        crate::plot("test plot", 1.0);
        crate::frame_mark();
        crate::message("hello");
    }

    #[cfg(not(feature = "profile"))]
    #[test]
    fn default_zones_are_zero_sized() {
        assert_eq!(std::mem::size_of_val(&crate::zone!("x")), 0);
        assert!(!std::mem::needs_drop::<crate::Zone>());
        const { assert!(!crate::ENABLED) };
    }
}
