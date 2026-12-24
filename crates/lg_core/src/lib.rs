//! Core utilities shared by every LightGo crate.
//!
//! This crate has no engine dependencies on purpose: everything else depends on it.
//!
//! - [`FixedClock`] / [`Tick`]: the fixed-timestep clock. Gameplay counts ticks and uses
//!   [`FixedClock::dt`], never wall-clock time, so every machine simulates the same steps.
//! - [`config`]: where per-user settings files live.
//! - [`paths`]: the asset roots (game project folder, then engine folder) that relative
//!   file paths are looked up in.
//! - [`log_init`]: `env_logger` setup (`RUST_LOG`); [`log_capture`]: the in-memory ring of
//!   recent log lines that remote tools read.
//! - [`package`]: "is this a packaged game?" (`lightgo-package.json` next to the
//!   executable); [`ship`]: what changes then (log file, crash reports).
//! - [`settings_file`]: the game client's settings file (read by the editor, too).
//!
//! ```
//! use std::time::Duration;
//! use lg_core::{FixedClock, Tick};
//!
//! let mut clock = FixedClock::new(64); // 64 ticks per second
//! // A 40 ms frame: 2 whole ticks are due (15.625 ms each), the rest carries over.
//! let due = clock.accumulate(Duration::from_millis(40));
//! assert_eq!(due, 2);
//! for _ in 0..due {
//!     clock.advance(); // run one simulation tick here, with dt = clock.dt()
//! }
//! assert_eq!(clock.current_tick(), Tick(2));
//! assert!((clock.dt() - 1.0 / 64.0).abs() < 1e-9);
//! ```

pub mod config;
pub mod log_capture;
pub mod log_init;
pub mod package;
pub mod paths;
pub mod settings_file;
pub mod ship;
pub mod time;

pub use time::{FixedClock, Tick};
