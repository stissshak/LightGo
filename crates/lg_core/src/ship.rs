//! Ship mode: how a *packaged* game (`crate::package`) behaves differently from a
//! developer build. See `docs/learn/26-packaging.md`.
//!
//! A developer runs the game from a terminal: log lines scroll by, a panic prints its
//! message and (with `RUST_BACKTRACE=1`) a backtrace, and that is all they need. A player
//! double-clicks an icon: there is no terminal, so the same panic just makes the window
//! vanish, and nobody can tell what happened. Ship mode fixes that:
//!
//! | what | developer build | packaged game |
//! |---|---|---|
//! | log lines | stderr | stderr **and** `<data dir>/logs/<app>.log` (the previous run's kept as `<app>.prev.log`) |
//! | panic | message on stderr | + a crash report file (`<data dir>/crashes/crash-<time>-<app>.txt`: version, OS, GPU, backtrace, last log lines) + a short message box |
//! | fatal error at start (no GPU, ...) | message on stderr | + logged to the file + message box |
//!
//! `<data dir>` is `lg_core::config::user_data_dir(id)` (`~/.local/share/lightgo/my_game`
//! on Linux, `%LOCALAPPDATA%\LightGo\my_game` on Windows). The other ship-mode rules live
//! where they apply: hot reload is off unless `LIGHTGO_HOT_RELOAD=1`
//! (`lg_game::hot_reload::enabled`), the client's remote-control endpoint needs the
//! package to allow it (`lightgo package --remote`), settings default to the package's
//! `settings.json`.
//!
//! Message boxes: Windows has one built in (`MessageBoxW` in user32.dll, which every
//! windowed program links anyway). Linux has no system-wide API for it; we try the usual
//! desktop helpers (`zenity`, `kdialog`) and give up quietly if neither is installed: the
//! report file is the part that matters. `LIGHTGO_NO_DIALOG=1` disables the box (scripts,
//! smoke tests); the dedicated server never shows one. `LIGHTGO_CRASH_TEST=1` makes a
//! packaged game panic right after startup, to try all of this.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::package::{self, Package};

/// The GPU the renderer picked ([`set_gpu_name`]), for crash reports.
static GPU_NAME: Mutex<Option<String>> = Mutex::new(None);

/// Record the GPU's name (the renderer calls this when it picks a device), so a crash
/// report can say which GPU and driver family it happened on.
pub fn set_gpu_name(name: &str) {
    if let Ok(mut g) = GPU_NAME.lock() {
        *g = Some(name.to_owned());
    }
}

/// The GPU name, if the renderer recorded one (and the lock is free: called from a panic
/// hook, so never wait).
#[must_use]
pub fn gpu_name() -> Option<String> {
    GPU_NAME.try_lock().ok().and_then(|g| g.clone())
}

/// Start logging for `app` (`"client"`, `"server"`, ...): always to stderr; in a packaged
/// game also to a log file, plus the crash-report panic hook. Call once, first thing.
/// Returns the log file's path, if there is one.
pub fn init(app: &str) -> Option<PathBuf> {
    let Some(pkg) = package::current() else {
        crate::log_init::init();
        return None;
    };
    let log_file = log_file_path(pkg, app);
    crate::log_init::init_with_file(log_file.as_deref());
    install_panic_hook(app);
    log::info!(
        "{} {} (engine {}, {}), packaged at {}",
        pkg.manifest.name,
        pkg.manifest.version,
        pkg.manifest.engine_version,
        pkg.manifest.profile,
        pkg.root.display()
    );
    if let Some(f) = &log_file {
        log::info!("Log file: {}", f.display());
    }
    // `LIGHTGO_CRASH_TEST=1`: crash on purpose, to see the crash report and message box
    // of a packaged game without breaking anything (docs/learn/26-packaging.md).
    if std::env::var("LIGHTGO_CRASH_TEST").is_ok_and(|v| v == "1") {
        panic!("LIGHTGO_CRASH_TEST=1: a deliberate crash to test the crash reporter");
    }
    log_file
}

/// `<data dir>/logs/<app>.log`, after moving the previous run's file to `<app>.prev.log`.
fn log_file_path(pkg: &Package, app: &str) -> Option<PathBuf> {
    let dir = crate::config::user_data_dir(&pkg.manifest.id)?.join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    let file = dir.join(format!("{app}.log"));
    if file.exists() {
        // Keep one previous run: "it crashed, then I restarted it" is the usual story,
        // and the interesting log is the one before the restart.
        std::fs::rename(&file, dir.join(format!("{app}.prev.log"))).ok();
    }
    Some(file)
}

/// Everything a crash report says. Built by the panic hook from the `PanicHookInfo`, the
/// package manifest and the log buffer; formatted by [`format_crash_report`] (separate so
/// tests can check the text without panicking).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrashReport {
    /// `"client"`, `"server"`.
    pub app: String,
    pub game: String,
    pub game_version: String,
    pub engine_version: String,
    /// `"linux x86_64"`.
    pub os: String,
    pub unix_secs: u64,
    pub thread: String,
    /// The panic message.
    pub message: String,
    /// `file:line:column` of the panic.
    pub location: String,
    pub gpu: Option<String>,
    pub backtrace: String,
    /// The last log lines before the crash (oldest first).
    pub recent_log: Vec<String>,
}

/// The crash report file's text. Plain text, readable by a player who opens it and by
/// the developer they send it to; the most useful facts first.
#[must_use]
pub fn format_crash_report(r: &CrashReport) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "{} crash report", r.game);
    let _ = writeln!(s, "==============================");
    let _ = writeln!(s, "time:     {}", format_utc(r.unix_secs * 1000));
    let _ = writeln!(s, "app:      {}", r.app);
    let _ = writeln!(s, "game:     {} {}", r.game, r.game_version);
    let _ = writeln!(s, "engine:   LightGo {}", r.engine_version);
    let _ = writeln!(s, "os:       {}", r.os);
    let _ = writeln!(
        s,
        "gpu:      {}",
        r.gpu.as_deref().unwrap_or("unknown (no GPU chosen yet)")
    );
    let _ = writeln!(s, "thread:   {}", r.thread);
    let _ = writeln!(s);
    let _ = writeln!(s, "panic at {}:", r.location);
    for line in r.message.lines() {
        let _ = writeln!(s, "    {line}");
    }
    let _ = writeln!(s);
    let _ = writeln!(s, "backtrace:");
    let _ = writeln!(s, "{}", r.backtrace.trim_end());
    let _ = writeln!(s);
    let _ = writeln!(s, "last {} log lines:", r.recent_log.len());
    for line in &r.recent_log {
        let _ = writeln!(s, "{line}");
    }
    s
}

/// `unix_ms` as `2026-12-20T13:45:07.123Z` (UTC). Our own few lines instead of a date
/// crate: logs and crash reports are the only place we print dates.
#[must_use]
pub fn format_utc(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    // Days since 1970-01-01 -> civil date (Howard Hinnant's `civil_from_days`).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60,
        unix_ms % 1000
    )
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Chain a crash reporter in front of Rust's default panic hook (which prints the
/// message to stderr): write the report, then show a short message box (not for the
/// server). Only for packaged games ([`init`] does it).
fn install_panic_hook(app: &str) {
    let app = app.to_owned();
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        // A panic inside this hook (disk full while writing, ...) would call the hook
        // again; the flag turns that into "just the default message".
        static IN_HOOK: AtomicBool = AtomicBool::new(false);
        if IN_HOOK.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(pkg) = package::current() else {
            return;
        };
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".to_owned());
        let report = CrashReport {
            app: app.clone(),
            game: pkg.manifest.name.clone(),
            game_version: pkg.manifest.version.clone(),
            engine_version: pkg.manifest.engine_version.clone(),
            os: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
            unix_secs: now_unix_ms() / 1000,
            thread: std::thread::current()
                .name()
                .unwrap_or("<unnamed>")
                .to_owned(),
            message: message.clone(),
            location: info
                .location()
                .map_or_else(|| "?".to_owned(), |l| l.to_string()),
            gpu: gpu_name(),
            // `force_capture`: a backtrace even without RUST_BACKTRACE (players never
            // set it). Release builds keep function names (symbols are not stripped).
            backtrace: std::backtrace::Backtrace::force_capture().to_string(),
            recent_log: crate::log_capture::try_tail(60)
                .into_iter()
                .map(|l| {
                    format!(
                        "{} {:5} {}: {}",
                        format_utc(l.unix_ms),
                        l.level,
                        l.target,
                        l.message
                    )
                })
                .collect(),
        };
        // No `log::` calls here: the panic may have happened inside the logger, holding
        // its lock. Plain stderr only.
        let written = write_crash_report(pkg, &report);
        let where_ = match &written {
            Some(p) => format!("A crash report was saved to:\n{}", p.display()),
            None => "The crash report could not be saved.".to_owned(),
        };
        eprintln!("{where_}");
        if app != "server" {
            show_message(
                &format!("{} crashed", pkg.manifest.name),
                &format!(
                    "{} stopped because of an internal error:\n\n{message}\n\n{where_}\n\nPlease send it to the game's developer.",
                    pkg.manifest.name
                ),
            );
        }
    }));
}

/// Write `report` into `<data dir>/crashes/`; the file's path.
fn write_crash_report(pkg: &Package, report: &CrashReport) -> Option<PathBuf> {
    let dir = crate::config::user_data_dir(&pkg.manifest.id)?.join("crashes");
    write_crash_report_in(&dir, report)
}

/// Write `report` as `crash-<time>-<app>.txt` into `dir` (the panic hook uses
/// `<data dir>/crashes/`); the file's path.
pub fn write_crash_report_in(dir: &Path, report: &CrashReport) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    let file = dir.join(format!("crash-{}-{}.txt", report.unix_secs, report.app));
    std::fs::write(&file, format_crash_report(report)).ok()?;
    Some(file)
}

/// A fatal error at startup in a packaged game (no Vulkan device, missing level, ...):
/// log it and show it in a message box (the player has no terminal). Does nothing extra
/// in a developer build, where `main` returning the error prints it.
pub fn report_fatal_error(app: &str, error: &str) {
    let Some(pkg) = package::current() else {
        return;
    };
    log::error!("{app} failed to start: {error}");
    if app != "server" {
        show_message(
            &format!("{} could not start", pkg.manifest.name),
            &format!(
                "{error}\n\nThis game needs a GPU with hardware ray tracing (NVIDIA RTX 20 series, AMD RX 6000 series or newer) and a current Vulkan driver."
            ),
        );
    }
}

/// Show a modal message box, best effort (see the module docs). Disabled by
/// `LIGHTGO_NO_DIALOG=1`.
pub fn show_message(title: &str, text: &str) {
    if std::env::var("LIGHTGO_NO_DIALOG").is_ok_and(|v| !v.is_empty() && v != "0") {
        return;
    }
    show_message_impl(title, text);
}

#[cfg(windows)]
fn show_message_impl(title: &str, text: &str) {
    use std::ffi::c_void;
    // `MessageBoxW` from user32.dll. Declared by hand instead of pulling in the
    // `windows` crate for one function. `W` = the UTF-16 ("wide") variant, so any
    // language's text shows correctly.
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(hwnd: *mut c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
    }
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (text, title) = (wide(text), wide(title));
    const MB_OK_ICONERROR: u32 = 0x0000_0010;
    // SAFETY: both pointers point to NUL-terminated UTF-16 buffers that live until the
    // call returns; a null owner window is allowed (the box has no parent).
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK_ICONERROR,
        );
    }
}

#[cfg(not(windows))]
fn show_message_impl(title: &str, text: &str) {
    use std::process::{Command, Stdio};
    let has_display =
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
    if !has_display {
        return;
    }
    let tries: [(&str, Vec<&str>); 2] = [
        ("zenity", vec!["--error", "--title", title, "--text", text]),
        ("kdialog", vec!["--title", title, "--error", text]),
    ];
    for (program, args) in tries {
        let shown = Command::new(program)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
        if shown {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> CrashReport {
        CrashReport {
            app: "client".into(),
            game: "My Game".into(),
            game_version: "1.0.0".into(),
            engine_version: "0.1.0 (abc1234)".into(),
            os: "linux x86_64".into(),
            unix_secs: 1_797_768_000, // 2026-12-20T12:00:00Z
            thread: "main".into(),
            message: "index out of bounds\nsecond line".into(),
            location: "src/main.rs:10:5".into(),
            gpu: Some("NVIDIA GeForce RTX 4060 Laptop GPU".into()),
            backtrace: "   0: my_game::main\n   1: std::rt::lang_start\n".into(),
            recent_log: vec!["2026-12-20T11:59:59.000Z INFO  lg_render: Selected GPU".into()],
        }
    }

    #[test]
    fn crash_report_lists_the_facts_first() {
        let text = format_crash_report(&sample());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "My Game crash report");
        assert!(
            text.contains("time:     2026-12-20T12:00:00.000Z"),
            "{text}"
        );
        assert!(text.contains("game:     My Game 1.0.0"));
        assert!(text.contains("engine:   LightGo 0.1.0 (abc1234)"));
        assert!(text.contains("gpu:      NVIDIA GeForce RTX 4060 Laptop GPU"));
        assert!(
            text.contains("panic at src/main.rs:10:5:\n    index out of bounds\n    second line")
        );
        assert!(text.contains("backtrace:\n   0: my_game::main"));
        assert!(text.contains("last 1 log lines:\n2026-12-20T11:59:59.000Z INFO"));
        let unknown = format_crash_report(&CrashReport {
            gpu: None,
            ..sample()
        });
        assert!(unknown.contains("gpu:      unknown"));
    }

    #[test]
    fn crash_report_file_is_written() {
        let dir = std::env::temp_dir().join(format!("lg_core_crash_{}", std::process::id()));
        let file = write_crash_report_in(&dir, &sample()).expect("written");
        assert_eq!(
            file.file_name().unwrap().to_string_lossy(),
            "crash-1797768000-client.txt"
        );
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .starts_with("My Game crash report")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn utc_dates() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_utc(951_782_400_123), "2000-02-29T00:00:00.123Z");
        assert_eq!(format_utc(1_797_768_000_000), "2026-12-20T12:00:00.000Z");
    }

    #[test]
    fn gpu_name_is_remembered() {
        set_gpu_name("Test GPU");
        assert_eq!(gpu_name().as_deref(), Some("Test GPU"));
    }
}
