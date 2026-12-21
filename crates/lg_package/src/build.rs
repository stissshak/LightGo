//! Building the game's executables by running `cargo build`.
//!
//! We run Cargo as a program instead of linking anything: the game is the user's crate,
//! with the user's dependencies and toolchain (`rust-toolchain.toml`), and only Cargo
//! knows how to build it. `--message-format=json-render-diagnostics` makes Cargo print
//! one JSON object per line on stdout; the `compiler-artifact` message of our binary
//! names the executable it wrote (`"executable": "/.../target/release/my_game"`), so we
//! never guess paths like `target/<triple>/release/` (a custom `CARGO_TARGET_DIR` or
//! `--target` changes them). The usual human progress ("Compiling foo v1.0") still goes
//! to stderr, which we forward line by line as progress.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::Event;
use crate::project::{BuildSpec, cargo};

/// Which operating system to build for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetOs {
    /// The machine we run on.
    Host,
    Linux,
    Windows,
}

impl TargetOs {
    /// From `host`, `linux`, `windows`.
    #[must_use]
    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "host" | "native" => Some(Self::Host),
            "linux" => Some(Self::Linux),
            "windows" | "win" => Some(Self::Windows),
            _ => None,
        }
    }

    /// The OS this resolves to (`Host` becomes the running OS).
    #[must_use]
    pub fn resolved(self) -> Self {
        match self {
            Self::Host if cfg!(windows) => Self::Windows,
            Self::Host => Self::Linux,
            other => other,
        }
    }

    /// `"linux"` / `"windows"`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self.resolved() {
            Self::Windows => "windows",
            _ => "linux",
        }
    }

    /// Executable file suffix.
    #[must_use]
    pub fn exe_suffix(self) -> &'static str {
        if self.resolved() == Self::Windows {
            ".exe"
        } else {
            ""
        }
    }

    /// Is this a cross build (another OS than the one we run on)?
    #[must_use]
    pub fn is_cross(self) -> bool {
        self.resolved() != Self::Host.resolved()
    }

    /// The `--target` triple for a cross build (`None` for a native build). From Linux,
    /// Windows means the GNU ABI (`x86_64-pc-windows-gnu`): the MSVC one needs
    /// Microsoft's linker and SDK, which do not run on Linux without extra tools.
    #[must_use]
    pub fn cross_triple(self) -> Option<&'static str> {
        if !self.is_cross() {
            return None;
        }
        Some(match self.resolved() {
            Self::Windows => "x86_64-pc-windows-gnu",
            _ => "x86_64-unknown-linux-gnu",
        })
    }
}

/// Check that a cross build to `os` can work here, with a helpful error if not.
///
/// # Errors
/// The Rust target or the cross linker is missing.
pub fn check_cross(os: TargetOs) -> Result<()> {
    let Some(triple) = os.cross_triple() else {
        return Ok(());
    };
    let installed = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.trim() == triple)
        })
        .unwrap_or(false);
    let linker = if triple.contains("windows-gnu") {
        Some("x86_64-w64-mingw32-gcc")
    } else {
        None
    };
    let linker_ok = linker.is_none_or(|l| {
        Command::new(l)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    });
    if installed && linker_ok {
        return Ok(());
    }
    let mut why = Vec::new();
    if !installed {
        why.push(format!(
            "the Rust target is missing (`rustup target add {triple}`)"
        ));
    }
    if let (false, Some(l)) = (linker_ok, linker) {
        why.push(format!(
            "the MinGW-w64 linker `{l}` is not installed (e.g. `pacman -S mingw-w64-gcc`)"
        ));
    }
    bail!(
        "cannot build for {} from this machine: {}.\n\
         Alternatives: run `lightgo package` on {} itself, or use the CI job that packages \
         on Linux and Windows (.github/workflows/ci.yml, `package`), see \
         docs/learn/26-packaging.md.",
        os.name(),
        why.join("; "),
        os.name()
    )
}

/// One line from the build, from either output stream.
enum Line {
    Json(String),
    Text(String),
}

/// Build `spec` in `dir`; the executable's path. Progress lines go to `events`. Setting
/// `cancel` kills Cargo.
///
/// # Errors
/// Cargo fails, is cancelled, or does not report the executable.
pub fn cargo_build(
    dir: &Path,
    spec: &BuildSpec,
    release: bool,
    os: TargetOs,
    events: &mut dyn FnMut(Event),
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf> {
    let mut args = vec![
        "build".to_owned(),
        "--message-format=json-render-diagnostics".to_owned(),
    ];
    args.extend(spec.select_args());
    args.extend(["--bin".to_owned(), spec.bin.clone()]);
    if release {
        args.push("--release".into());
    }
    if let Some(triple) = os.cross_triple() {
        args.extend(["--target".to_owned(), triple.to_owned()]);
    }
    events(Event::Log(format!("$ cargo {}", args.join(" "))));
    let mut child = Command::new(cargo())
        .args(&args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run cargo")?;
    // Two reader threads feed one channel: reading both pipes from one thread could
    // block on one while Cargo blocks writing the other (a full pipe buffer).
    let (tx, rx) = mpsc::channel();
    let out = child.stdout.take().expect("piped");
    let err = child.stderr.take().expect("piped");
    let tx2 = tx.clone();
    let t1 = std::thread::spawn(move || {
        for l in BufReader::new(out).lines().map_while(Result::ok) {
            let _ = tx.send(Line::Json(l));
        }
    });
    let t2 = std::thread::spawn(move || {
        for l in BufReader::new(err).lines().map_while(Result::ok) {
            let _ = tx2.send(Line::Text(l));
        }
    });
    let mut exe = None;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("cancelled");
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Line::Text(l)) => events(Event::Log(l)),
            Ok(Line::Json(l)) => {
                let Ok(msg) = serde_json::from_str::<Value>(&l) else {
                    events(Event::Log(l));
                    continue;
                };
                if msg["reason"] == "compiler-artifact"
                    && msg["target"]["name"] == spec.bin.as_str()
                    && let Some(path) = msg["executable"].as_str()
                {
                    exe = Some(PathBuf::from(path));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = t1.join();
    let _ = t2.join();
    let status = child.wait()?;
    if !status.success() {
        bail!("cargo build failed ({status}); the log above says why");
    }
    exe.context("cargo did not report the executable it built")
}
