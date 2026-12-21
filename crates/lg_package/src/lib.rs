//! **Packaging a game for players**: `lightgo package` as a library. The `lightgo` CLI,
//! the editor's *File > Package game...* and the MCP `package_game` tool all call
//! [`package`] (or [`Job::spawn`] to run it in the background). See
//! `docs/learn/26-packaging.md`.
//!
//! What it does, in order:
//!
//! 1. **Inspect** the project with `cargo metadata` ([`project`]): a game project made by
//!    `lightgo new`, or a workspace that describes itself (the engine repository packages
//!    the arena).
//! 2. **Build** the player's executable in release with only the `client` feature (no
//!    editor, no profiler), and with `server` also a headless dedicated server (no
//!    renderer, window or audio linked) ([`build`]).
//! 3. **Collect** the data files the game actually uses, following references from its
//!    scenes ([`assets`]), with warnings for missing ones.
//! 4. **Write** a self-contained folder ([`write_package`]):
//!
//! ```text
//! dist/My_Game/
//!   my_game(.exe)               the game
//!   my_game-server(.exe)        the dedicated server (--server)
//!   lightgo-package.json        marks the folder as a packaged game (lg_core::package)
//!   settings.json               default player settings (yours if the project has one)
//!   README.txt                  for players: requirements, how to run, where logs go
//!   THIRD_PARTY_LICENSES.txt    license notices of every crate in the executables
//!   assets/ scenes/ prefabs/ weapons.json mode.json ...   the data, same relative paths
//! ```
//!
//! 5. Optionally **archive** it ([`archive`]): `My_Game-linux.tar.gz` / `-windows.zip`.
//!
//! The packaged game finds its data next to its executable (`lightgo-package.json` marks
//! the folder), with no environment variable and without ever reading the engine
//! checkout it was built from (`lg_core::paths`).

pub mod archive;
pub mod assets;
pub mod build;
pub mod licenses;
pub mod project;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use lg_core::package::{MANIFEST_FILE, PackageManifest};

pub use archive::ArchiveKind;
pub use build::TargetOs;
pub use project::{BuildSpec, ProjectInfo};

/// What to package and how. `Default` = the current folder, release, this OS, no server,
/// no archive, into `<project>/dist`.
#[derive(Debug, Clone)]
pub struct PackageOptions {
    /// The project folder (with its `Cargo.toml`).
    pub project: PathBuf,
    /// The folder the package folder is written into; default `<project>/dist`.
    pub out: Option<PathBuf>,
    /// Release build (default). `false`: a debug build (faster to build, for testing).
    pub release: bool,
    pub target: TargetOs,
    /// Also build the headless dedicated server.
    pub server: bool,
    /// Ship every file of the game's data folders, not only the referenced ones.
    pub all_assets: bool,
    /// Also write an archive of the folder.
    pub archive: Option<ArchiveKind>,
    /// Let the packaged client open the remote-control endpoint (`--remote`, for
    /// `lightgo-mcp`). Off by default.
    pub allow_remote: bool,
    /// Skip the build and reuse these executables (client, server): tests, and
    /// repackaging data without recompiling.
    pub prebuilt: Option<(PathBuf, Option<PathBuf>)>,
    /// `cargo metadata/tree --offline`.
    pub offline: bool,
}

impl Default for PackageOptions {
    fn default() -> Self {
        Self {
            project: PathBuf::from("."),
            out: None,
            release: true,
            target: TargetOs::Host,
            server: false,
            all_assets: false,
            archive: None,
            allow_remote: false,
            prebuilt: None,
            offline: false,
        }
    }
}

/// Progress of a packaging run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A new step ("Building the game (release)").
    Step(String),
    /// A line of build output.
    Log(String),
    /// Something the user should look at (a missing file); the package is still written.
    Warning(String),
}

/// What a finished run produced.
#[derive(Debug, Clone, PartialEq)]
pub struct PackageReport {
    /// The package folder.
    pub folder: PathBuf,
    /// The archive, if one was asked for.
    pub archive: Option<PathBuf>,
    /// Package-relative files written, sorted.
    pub files: Vec<String>,
    /// Size of the folder in bytes.
    pub bytes: u64,
    pub warnings: Vec<String>,
    /// Wall time of the whole run in seconds.
    pub seconds: f32,
}

impl PackageReport {
    /// A few lines for a terminal or a log.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut s = format!(
            "Packaged {} ({} files, {}) in {:.0} s",
            self.folder.display(),
            self.files.len(),
            human_bytes(self.bytes),
            self.seconds
        );
        if let Some(a) = &self.archive {
            let size = std::fs::metadata(a).map(|m| m.len()).unwrap_or(0);
            let _ = write!(s, "\nArchive: {} ({})", a.display(), human_bytes(size));
        }
        if !self.warnings.is_empty() {
            let _ = write!(s, "\n{} warning(s):", self.warnings.len());
            for w in &self.warnings {
                let _ = write!(s, "\n  - {w}");
            }
        }
        s
    }
}

/// `12.3 MB`.
#[must_use]
pub fn human_bytes(b: u64) -> String {
    let b = b as f64;
    if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.0} KB", (b / 1e3).ceil())
    }
}

/// The package folder's name for a game called `name`: letters, digits, `-`, `_`
/// (spaces become `_`), so it is easy to type in a terminal on every OS.
#[must_use]
pub fn folder_name(name: &str) -> String {
    let s: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let s = s.trim_matches('_').to_owned();
    if s.is_empty() { "Game".into() } else { s }
}

/// The default player settings written as `settings.json` when the project has none:
/// the engine's defaults, except the performance overlay, which players do not want on
/// by default (developers turn it on with F3). Same shape as the player's own
/// `client_settings.json` (`lg_client::settings`; a test there checks these values).
pub const DEFAULT_SETTINGS: &str = r#"{
  "graphics": { "aa": "taa", "render_scale": 1.0, "sharpen": 0.5 },
  "audio": { "master": 0.8, "sfx": 1.0 },
  "input": { "sensitivity": 0.044, "fov": 70.0 },
  "hud": { "perf_overlay": "off" }
}
"#;

/// The README for players.
#[must_use]
pub fn readme(m: &PackageManifest) -> String {
    let exe = m.client.clone().unwrap_or_else(|| "the game".into());
    let mut s = format!(
        "{name} {version}\n{line}\n\n\
         Made with the LightGo engine ({engine}).\n\n\
         REQUIREMENTS\n\
         - A GPU with hardware ray tracing and a current Vulkan driver: NVIDIA RTX 20 series,\n  \
         AMD Radeon RX 6000 series or newer.\n\
         - {os}.\n\n\
         PLAY\n\
         Run `{exe}` in this folder. Keep the folder together: the game reads assets/,\n\
         scenes/ and the other files next to the executable.\n\n\
         - Offline:            {exe}\n\
         - Join a server:      {exe} --connect HOST:PORT\n",
        name = m.name,
        version = m.version,
        line = "=".repeat(m.name.len() + m.version.len() + 1),
        engine = m.engine_version,
        os = if m.target.starts_with("windows") {
            "Windows 10 or newer, 64-bit"
        } else {
            "Linux, 64-bit, with Vulkan and ALSA/PipeWire"
        },
    );
    if let Some(server) = &m.server {
        let _ = write!(
            s,
            "- Host a server:      {server} --port 27015   (headless: no GPU needed; UDP port)\n"
        );
    }
    let _ = write!(
        s,
        "\nControls: mouse to look, WASD to move, Space to jump, Ctrl/C to crouch, left mouse \
         to fire,\nR to reload, 1/2 to switch weapons, Tab for the scoreboard, Escape for the \
         menu, F3 for\nthe frame rate.\n\n\
         SETTINGS, LOGS, CRASH REPORTS\n\
         - Your settings (menu > Settings) are saved in the user config folder:\n  \
         Linux ~/.config/lightgo/{id}/, Windows %APPDATA%\\LightGo\\{id}\\.\n  \
         settings.json in this folder holds the defaults.\n\
         - Each run writes a log: Linux ~/.local/share/lightgo/{id}/logs/,\n  \
         Windows %LOCALAPPDATA%\\LightGo\\{id}\\logs\\.\n\
         - If the game crashes, a report is saved next to them in crashes/. Please send it\n  \
         to the developer.\n\n\
         Third-party licenses: THIRD_PARTY_LICENSES.txt.\n",
        id = m.id
    );
    s
}

/// Write the package folder `folder` from built executables and the collected data.
/// Replaces an older package in the same folder; refuses to touch a non-empty folder
/// that is not a package (it might be anything).
///
/// # Errors
/// I/O errors, or `folder` exists, is not empty and has no [`MANIFEST_FILE`].
pub fn write_package(
    folder: &Path,
    manifest: &PackageManifest,
    exes: &[(PathBuf, String)],
    plan: &assets::AssetPlan,
    settings: &str,
    notices: &str,
) -> Result<Vec<String>> {
    if folder.exists() {
        let empty = std::fs::read_dir(folder)?.next().is_none();
        if !empty && !folder.join(MANIFEST_FILE).is_file() {
            bail!(
                "{} exists and is not a LightGo package: choose another output folder",
                folder.display()
            );
        }
        std::fs::remove_dir_all(folder)
            .with_context(|| format!("cannot replace {}", folder.display()))?;
    }
    std::fs::create_dir_all(folder)?;
    let mut written = BTreeSet::new();
    for (src, name) in exes {
        let dst = folder.join(name);
        std::fs::copy(src, &dst)
            .with_context(|| format!("cannot copy {} to {}", src.display(), dst.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755))?;
        }
        written.insert(name.clone());
    }
    for (rel, src) in &plan.files {
        let dst = folder.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, &dst)
            .with_context(|| format!("cannot copy {} to {}", src.display(), dst.display()))?;
        written.insert(rel.clone());
    }
    for (name, text) in [
        (MANIFEST_FILE, manifest.to_json()),
        ("settings.json", settings.to_owned()),
        ("README.txt", readme(manifest)),
        ("THIRD_PARTY_LICENSES.txt", notices.to_owned()),
    ] {
        std::fs::write(folder.join(name), text)?;
        written.insert(name.to_owned());
    }
    Ok(written.into_iter().collect())
}

/// Folder size in bytes.
fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                total += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

/// The engine version for the manifest: the crate version, plus the git commit of the
/// engine checkout when it is a git repository.
fn engine_version(engine_root: Option<&Path>) -> String {
    let v = env!("CARGO_PKG_VERSION");
    let commit = engine_root.and_then(|root| {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .current_dir(root)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
    });
    match commit {
        Some(c) => format!("{v} ({c})"),
        None => v.to_owned(),
    }
}

/// Package the game: see the crate docs. Progress goes to `events`; setting `cancel`
/// stops a running build.
///
/// # Errors
/// Not a game project, a failed build, a cross build that cannot work here, or I/O.
pub fn package(
    opts: &PackageOptions,
    events: &mut dyn FnMut(Event),
    cancel: &Arc<AtomicBool>,
) -> Result<PackageReport> {
    let started = Instant::now();
    events(Event::Step(format!(
        "Reading the project in {}",
        opts.project.display()
    )));
    let project_dir = opts
        .project
        .canonicalize()
        .with_context(|| format!("project folder {} not found", opts.project.display()))?;
    let meta = project::cargo_metadata_for(
        &project_dir,
        opts.offline,
        opts.target.cross_triple(),
    )?;
    let info = project::inspect_metadata(&project_dir, &meta)?;
    for n in &info.notes {
        events(Event::Warning(n.clone()));
    }
    let server_spec = if opts.server {
        Some(
            info.server
                .clone()
                .map_err(|e| anyhow::anyhow!("--server: {e}"))?,
        )
    } else {
        None
    };
    build::check_cross(opts.target)?;
    let suffix = opts.target.exe_suffix();
    let profile = if opts.release { "release" } else { "debug" };

    // Build (or take the prebuilt executables). Each build's binary is copied aside at
    // once: a game project's client and server are the *same* binary name built with
    // different features, so the second build overwrites the first in `target/`.
    let stage = std::env::temp_dir().join(format!("lg_package_{}", std::process::id()));
    std::fs::create_dir_all(&stage)?;
    let mut exes: Vec<(PathBuf, String)> = Vec::new();
    match &opts.prebuilt {
        Some((client, server)) => {
            exes.push((client.clone(), format!("{}{suffix}", info.client.exe_name)));
            if let (Some(s), Some(spec)) = (server, &server_spec) {
                exes.push((s.clone(), format!("{}{suffix}", spec.exe_name)));
            }
        }
        None => {
            let mut builds = vec![("game", &info.client)];
            if let Some(s) = &server_spec {
                builds.push(("dedicated server", s));
            }
            for (what, spec) in builds {
                events(Event::Step(format!(
                    "Building the {what} ({profile}, {}): cargo build {}",
                    opts.target.name(),
                    spec.select_args().join(" ")
                )));
                let built = build::cargo_build(
                    &info.cargo_dir,
                    spec,
                    opts.release,
                    opts.target,
                    events,
                    cancel,
                )?;
                let name = format!("{}{suffix}", spec.exe_name);
                let staged = stage.join(&name);
                std::fs::copy(&built, &staged)
                    .with_context(|| format!("cannot copy {}", built.display()))?;
                exes.push((staged, name));
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }

    events(Event::Step("Collecting the game's data files".into()));
    let mut roots = vec![info.root.clone()];
    if let Some(e) = &info.engine_root
        && e.canonicalize().ok() != info.root.canonicalize().ok()
    {
        roots.push(e.clone());
    }
    let plan = assets::collect(&assets::AssetSpec {
        roots,
        scene_folders: info.scene_folders.clone(),
        levels: info.levels.clone(),
        data_files: info.data_files.clone(),
        extra_files: info.extra_files.clone(),
        all_assets: opts.all_assets,
    });
    for w in &plan.warnings {
        events(Event::Warning(w.clone()));
    }
    events(Event::Log(format!(
        "{} data files, {}",
        plan.files.len(),
        human_bytes(plan.total_bytes())
    )));

    events(Event::Step("Collecting license notices".into()));
    let mut crates = BTreeSet::new();
    let mut specs = vec![&info.client];
    specs.extend(server_spec.as_ref());
    let mut warnings = plan.warnings.clone();
    warnings.extend(info.notes.iter().cloned());
    for spec in specs {
        match licenses::crates_in_build(&info.cargo_dir, spec, opts.target) {
            Ok(list) => crates.extend(list),
            Err(e) => {
                let w = format!("license list incomplete: {e:#}");
                events(Event::Warning(w.clone()));
                warnings.push(w);
            }
        }
    }
    let crates: Vec<_> = crates.into_iter().collect();
    let notices = licenses::format_notices(
        &info.name,
        &info.client.package,
        &crates,
        &meta,
        info.engine_root.as_deref(),
    );

    let manifest = PackageManifest {
        name: info.name.clone(),
        id: info.id.clone(),
        version: info.version.clone(),
        engine_version: engine_version(info.engine_root.as_deref()),
        target: format!("{}-x86_64", opts.target.name()),
        profile: profile.into(),
        client: Some(format!("{}{suffix}", info.client.exe_name)),
        server: server_spec
            .as_ref()
            .map(|s| format!("{}{suffix}", s.exe_name)),
        allow_remote: opts.allow_remote,
        built_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
    };
    let settings = std::fs::read_to_string(info.root.join("settings.json"))
        .unwrap_or_else(|_| DEFAULT_SETTINGS.to_owned());
    let out = opts
        .out
        .clone()
        .unwrap_or_else(|| project_dir.join("dist"));
    let top = folder_name(&info.name);
    let folder = out.join(&top);
    events(Event::Step(format!("Writing {}", folder.display())));
    let files = write_package(&folder, &manifest, &exes, &plan, &settings, &notices)?;
    std::fs::remove_dir_all(&stage).ok();

    let archive = match opts.archive {
        Some(kind) => {
            let path = out.join(format!("{top}-{}.{}", opts.target.name(), kind.extension()));
            events(Event::Step(format!("Writing {}", path.display())));
            let executables: BTreeSet<String> = exes.iter().map(|(_, n)| n.clone()).collect();
            archive::write(kind, &folder, &top, &path, &executables)?;
            Some(path)
        }
        None => None,
    };
    Ok(PackageReport {
        bytes: dir_bytes(&folder),
        folder,
        archive,
        files,
        warnings,
        seconds: started.elapsed().as_secs_f32(),
    })
}

/// Where a background job is.
#[derive(Debug, Clone, PartialEq)]
pub enum JobState {
    Running,
    Done(PackageReport),
    Failed(String),
}

/// Everything a job has said so far.
#[derive(Debug, Clone)]
pub struct JobStatus {
    pub state: JobState,
    /// The current step.
    pub step: String,
    /// The last [`Job::LOG_LINES`] lines (steps, build output, warnings), oldest first.
    pub log: Vec<String>,
    /// Lines ever logged (to show "new since").
    pub lines_total: usize,
    pub warnings: Vec<String>,
    pub seconds: f32,
}

/// [`package`] on a background thread: the editor keeps drawing frames and the MCP server
/// keeps answering while Cargo compiles for minutes. Poll [`Job::status`].
pub struct Job {
    status: Arc<Mutex<JobStatus>>,
    cancel: Arc<AtomicBool>,
    started: Instant,
}

impl Job {
    /// Log lines kept.
    pub const LOG_LINES: usize = 400;

    /// Start packaging on a new thread.
    #[must_use]
    pub fn spawn(opts: PackageOptions) -> Self {
        let status = Arc::new(Mutex::new(JobStatus {
            state: JobState::Running,
            step: "Starting".into(),
            log: Vec::new(),
            lines_total: 0,
            warnings: Vec::new(),
            seconds: 0.0,
        }));
        let cancel = Arc::new(AtomicBool::new(false));
        let (s, c) = (status.clone(), cancel.clone());
        let started = Instant::now();
        std::thread::Builder::new()
            .name("lg_package".into())
            .spawn(move || {
                let push = |line: String| {
                    let mut st = s.lock().unwrap_or_else(PoisonError::into_inner);
                    st.log.push(line);
                    st.lines_total += 1;
                    if st.log.len() > Self::LOG_LINES {
                        st.log.remove(0);
                    }
                };
                let mut on_event = |e: Event| match e {
                    Event::Step(t) => {
                        s.lock().unwrap_or_else(PoisonError::into_inner).step = t.clone();
                        push(format!("== {t}"));
                    }
                    Event::Log(t) => push(t),
                    Event::Warning(t) => {
                        s.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .warnings
                            .push(t.clone());
                        push(format!("warning: {t}"));
                    }
                };
                let result = package(&opts, &mut on_event, &c);
                let mut st = s.lock().unwrap_or_else(PoisonError::into_inner);
                st.seconds = started.elapsed().as_secs_f32();
                st.state = match result {
                    Ok(r) => {
                        st.step = "Done".into();
                        JobState::Done(r)
                    }
                    Err(e) => {
                        st.step = "Failed".into();
                        JobState::Failed(format!("{e:#}"))
                    }
                };
            })
            .expect("spawn the packaging thread");
        Self {
            status,
            cancel,
            started,
        }
    }

    /// A snapshot of the job.
    #[must_use]
    pub fn status(&self) -> JobStatus {
        let mut st = self
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if st.state == JobState::Running {
            st.seconds = self.started.elapsed().as_secs_f32();
        }
        st
    }

    /// Ask the job to stop (kills a running `cargo build`).
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Is it still running?
    #[must_use]
    pub fn running(&self) -> bool {
        self.status().state == JobState::Running
    }
}

/// Open `folder` in the system's file manager (best effort).
pub fn reveal(folder: &Path) {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if let Err(e) = std::process::Command::new(program).arg(folder).spawn() {
        log::warn!("cannot open {}: {e}", folder.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names_are_easy_to_type() {
        assert_eq!(folder_name("My Game"), "My_Game");
        assert_eq!(folder_name("LightGo Arena!"), "LightGo_Arena");
        assert_eq!(folder_name("??"), "Game");
    }

    #[test]
    fn default_settings_are_valid_json_with_the_four_sections() {
        let v: serde_json::Value = serde_json::from_str(DEFAULT_SETTINGS).unwrap();
        for s in ["graphics", "audio", "input", "hud"] {
            assert!(v[s].is_object(), "{s}");
        }
        assert_eq!(v["hud"]["perf_overlay"], "off");
    }

    #[test]
    fn readme_names_the_executables_and_folders() {
        let m = PackageManifest {
            name: "My Game".into(),
            id: "my_game".into(),
            client: Some("my_game.exe".into()),
            server: Some("my_game-server.exe".into()),
            target: "windows-x86_64".into(),
            ..PackageManifest::default()
        };
        let r = readme(&m);
        assert!(r.contains("Run `my_game.exe`"));
        assert!(r.contains("my_game-server.exe --port 27015"));
        assert!(r.contains("Windows 10"));
        assert!(r.contains("%LOCALAPPDATA%\\LightGo\\my_game\\logs"));
    }
}
