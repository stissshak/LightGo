//! Logging setup.
//!
//! Engine code logs through the `log` facade (`log::info!`, `log::warn!`, ...).
//! Binaries call [`init`] once at startup. Control verbosity with `RUST_LOG`,
//! e.g. `RUST_LOG=lg_render=debug cargo run -p client`.
//!
//! Every line is printed to stderr (env_logger) *and* copied into the in-memory ring
//! buffer of [`crate::log_capture`], which the remote-control endpoint serves to tools.

use log::{Level, LevelFilter, Log, Metadata, Record};

use crate::log_capture;

/// The installed logger: env_logger for the terminal, plus capture.
struct CaptureLogger {
    inner: env_logger::Logger,
}

impl CaptureLogger {
    /// Info and above are always captured (tools want them even when `RUST_LOG=warn`
    /// keeps the terminal quiet); more verbose lines only if `RUST_LOG` enables them.
    fn captures(&self, metadata: &Metadata) -> bool {
        metadata.level() <= Level::Info || self.inner.enabled(metadata)
    }
}

impl Log for CaptureLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        self.captures(metadata)
    }

    fn log(&self, record: &Record) {
        if self.inner.matches(record) {
            self.inner.log(record);
        }
        if self.captures(record.metadata()) {
            log_capture::push(record.level(), record.target(), &record.args().to_string());
        }
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

/// Initialize the global logger. Safe to call more than once (later calls do nothing).
pub fn init() {
    let inner = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .build();
    // The `log` macros skip anything above `max_level` before even calling us, so it must
    // be at least Info for capture to see info lines.
    let max = inner.filter().max(LevelFilter::Info);
    if log::set_boxed_logger(Box::new(CaptureLogger { inner })).is_ok() {
        log::set_max_level(max);
    }
}
