//! Logging setup.
//!
//! Engine code logs through the `log` facade (`log::info!`, `log::warn!`, ...).
//! Binaries call [`init`] once at startup. Control verbosity with `RUST_LOG`,
//! e.g. `RUST_LOG=lg_render=debug cargo run -p client`.
//!
//! Every line is printed to stderr (env_logger) *and* copied into the in-memory ring
//! buffer of [`crate::log_capture`], which the remote-control endpoint serves to tools.
//! A packaged game also appends every captured line to a log file
//! ([`init_with_file`], called by `crate::ship::init`).

use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use log::{Level, LevelFilter, Log, Metadata, Record};

use crate::log_capture;

/// The installed logger: env_logger for the terminal, plus capture (and a file).
struct CaptureLogger {
    inner: env_logger::Logger,
    /// The log file of a packaged game. A `Mutex` because the `log` facade calls us from
    /// any thread; each line is one `write_all`, so lines never interleave. Unbuffered on
    /// purpose: the last lines before a crash must already be on disk.
    file: Option<Mutex<std::fs::File>>,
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
            let message = record.args().to_string();
            log_capture::push(record.level(), record.target(), &message);
            if let Some(file) = &self.file {
                let line = format!(
                    "{} {:5} {}: {message}\n",
                    crate::ship::format_utc(now_unix_ms()),
                    record.level(),
                    record.target()
                );
                // A poisoned lock only means another thread panicked mid-write; the
                // file is still a file.
                let mut f = file.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = f.write_all(line.as_bytes());
            }
        }
    }

    fn flush(&self) {
        self.inner.flush();
        if let Some(file) = &self.file {
            let _ = file
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .flush();
        }
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Initialize the global logger. Safe to call more than once (later calls do nothing).
pub fn init() {
    init_with_file(None);
}

/// [`init`], also writing every captured line (info and above, plus what `RUST_LOG`
/// enables) to `file` (created or truncated). A file that cannot be opened is reported
/// on stderr and skipped: logging must never stop the game.
pub fn init_with_file(file: Option<&Path>) {
    let file = file.and_then(|path| match std::fs::File::create(path) {
        Ok(f) => Some(Mutex::new(f)),
        Err(e) => {
            eprintln!("cannot write the log file {}: {e}", path.display());
            None
        }
    });
    let inner = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .build();
    // The `log` macros skip anything above `max_level` before even calling us, so it must
    // be at least Info for capture to see info lines.
    let max = inner.filter().max(LevelFilter::Info);
    if log::set_boxed_logger(Box::new(CaptureLogger { inner, file })).is_ok() {
        log::set_max_level(max);
    }
}
