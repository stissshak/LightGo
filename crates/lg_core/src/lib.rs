//! Core utilities shared by every LightGo crate.
//!
//! This crate has no engine dependencies on purpose: everything else depends on it.

pub mod log_capture;
pub mod log_init;
pub mod time;

pub use time::{FixedClock, Tick};
