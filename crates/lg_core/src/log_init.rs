//! Logging setup.
//!
//! Engine code logs through the `log` facade (`log::info!`, `log::warn!`, ...).
//! Binaries call [`init`] once at startup. Control verbosity with `RUST_LOG`,
//! e.g. `RUST_LOG=lg_render=debug cargo run -p client`.

/// Initialize the global logger. Safe to call more than once (later calls do nothing).
pub fn init() {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .try_init();
}
