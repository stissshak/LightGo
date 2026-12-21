//! Hot reload: watch the project's files and tell the app what changed, so an edited
//! scene, prefab, mesh, texture or sound shows up without restarting.
//!
//! ```text
//! OS file events --notify--> channel --poll()--> Debouncer --(quiet 200 ms)--> FileChange
//!   (many per save)                               (one per file)                 (classified)
//! ```
//!
//! What each app does with a [`FileChange`] is up to the app (editor and client: see
//! `docs/learn/23-prefabs-and-hot-reload.md`); this module only *detects* changes. It is
//! headless (no renderer), so the dedicated server can use it too.
//!
//! **Why debounce?** One "save" is rarely one event: editors write a temp file and rename
//! it, truncate then write, or write in chunks; a glTF exporter writes the `.gltf`, then
//! the `.bin`, then textures. Reloading on the first event would read a half-written file.
//! So we wait until a file has been quiet for [`QUIET`] and then report it once
//! ([`Debouncer`], a pure function of the event times: testable without a file system).
//!
//! **Why not reload our own saves?** The editor writing `scenes/a.json` produces events
//! for that file like anyone else's write. Reloading it would replace the world with
//! what is already in it (and reset the undo history). Apps remember the hash of what
//! they last wrote or read ([`ContentMemo`]; prefabs: `lg_command::PrefabLibrary`) and
//! ignore a change whose content is identical: no reload loops, whatever the timing.
//!
//! **Who enables it:** the editor by default, the client with `LIGHTGO_HOT_RELOAD=1`,
//! the dedicated server only with `LIGHTGO_HOT_RELOAD=1` ([`enabled`]).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

/// How long a file must be quiet before its change is reported.
pub const QUIET: Duration = Duration::from_millis(200);

/// What kind of file changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChangeKind {
    /// A scene (`.json`, not a prefab).
    Scene,
    /// A prefab (`.prefab.json`).
    Prefab,
    /// A mesh or texture: glTF (`.glb`, `.gltf`, `.bin`) or an image.
    Asset,
    /// A sound (`.wav`, `.ogg`).
    Sound,
}

/// The kind of a file by its name, `None` for files we do not reload.
#[must_use]
pub fn classify(path: &str) -> Option<ChangeKind> {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(lg_command::prefab::PREFAB_SUFFIX) {
        return Some(ChangeKind::Prefab);
    }
    let ext = lower.rsplit_once('.').map(|(_, e)| e)?;
    match ext {
        "json" => Some(ChangeKind::Scene),
        "glb" | "gltf" | "bin" | "png" | "jpg" | "jpeg" | "ktx2" => Some(ChangeKind::Asset),
        "wav" | "ogg" => Some(ChangeKind::Sound),
        _ => None,
    }
}

/// One reported change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub kind: ChangeKind,
    /// Relative to the asset root it is under, with `/` separators (`scenes/a.json`):
    /// the same form scene files and tools use.
    pub path: String,
    /// The file on disk.
    pub file: PathBuf,
}

/// Collapses bursts of events per file into one, reported after [`QUIET`] (or the
/// configured period) without new events for that file. Pure: time is passed in.
#[derive(Debug, Clone)]
pub struct Debouncer {
    quiet: Duration,
    /// File -> time of its latest event.
    pending: BTreeMap<PathBuf, Instant>,
}

impl Default for Debouncer {
    fn default() -> Self {
        Self::new(QUIET)
    }
}

impl Debouncer {
    #[must_use]
    pub fn new(quiet: Duration) -> Self {
        Self {
            quiet,
            pending: BTreeMap::new(),
        }
    }

    /// An event for `file` at `now`: (re)starts its quiet period.
    pub fn push(&mut self, file: PathBuf, now: Instant) {
        self.pending.insert(file, now);
    }

    /// Files quiet for the whole period at `now`, removed from the pending set, sorted.
    pub fn take_ready(&mut self, now: Instant) -> Vec<PathBuf> {
        let ready: Vec<PathBuf> = self
            .pending
            .iter()
            .filter(|(_, t)| now.saturating_duration_since(**t) >= self.quiet)
            .map(|(p, _)| p.clone())
            .collect();
        for p in &ready {
            self.pending.remove(p);
        }
        ready
    }

    /// Anything waiting?
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Remembers the hash of each file's text as we last wrote or read it, to recognize our
/// own writes coming back as change events (see the module docs).
#[derive(Debug, Clone, Default)]
pub struct ContentMemo {
    hashes: HashMap<String, u64>,
}

impl ContentMemo {
    /// We wrote or read `text` as `path`.
    pub fn remember(&mut self, path: &str, text: &str) {
        self.hashes
            .insert(path.to_owned(), lg_command::prefab::fnv1a(text.as_bytes()));
    }

    /// Is `text` exactly what we last wrote or read as `path`?
    #[must_use]
    pub fn is_echo(&self, path: &str, text: &str) -> bool {
        self.hashes.get(path) == Some(&lg_command::prefab::fnv1a(text.as_bytes()))
    }
}

/// `LIGHTGO_HOT_RELOAD`: `1`/`on`/`true` enables, `0`/`off`/`false` disables, unset or
/// anything else means `default` (editor: on, client and server: off). A packaged game
/// (`lg_core::package`) ignores `default`: off unless the variable turns it on (players do
/// not edit the game's files while playing, and a watcher costs a thread and file handles).
#[must_use]
pub fn enabled(default: bool) -> bool {
    let default = default && !lg_core::package::is_packaged();
    match std::env::var("LIGHTGO_HOT_RELOAD")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "1" | "on" | "true" | "yes" => true,
        "0" | "off" | "false" | "no" => false,
        _ => default,
    }
}

/// A running file watcher. Create one per app with [`HotReload::for_project`]; call
/// [`HotReload::poll`] once a frame (cheap: it drains a channel).
pub struct HotReload {
    /// Kept alive: dropping the watcher stops the OS watch.
    _watcher: RecommendedWatcher,
    events: Receiver<notify::Result<notify::Event>>,
    /// Canonical roots, for making paths relative.
    roots: Vec<PathBuf>,
    debouncer: Debouncer,
}

impl HotReload {
    /// Watch `folders` (recursively) under each of `roots` that exist.
    ///
    /// # Errors
    /// If the OS watcher cannot be created or no folder could be watched.
    pub fn start(roots: &[PathBuf], folders: &[String]) -> anyhow::Result<Self> {
        let (tx, events) = channel();
        // The callback runs on notify's own thread; a channel hands events to the app's
        // thread, which polls it once a frame (no locks, nothing shared).
        let mut watcher = notify::recommended_watcher(move |event| {
            // The receiver is gone only when the app shuts down: nothing to do then.
            let _ = tx.send(event);
        })?;
        let mut canonical = Vec::new();
        let mut watched = Vec::new();
        for root in roots {
            let Ok(root) = root.canonicalize() else {
                continue;
            };
            if canonical.contains(&root) {
                continue;
            }
            for folder in folders {
                let dir = root.join(folder);
                if dir.is_dir() && watcher.watch(&dir, RecursiveMode::Recursive).is_ok() {
                    watched.push(dir);
                }
            }
            canonical.push(root);
        }
        anyhow::ensure!(!watched.is_empty(), "nothing to watch under {roots:?}");
        log::info!(
            "Hot reload: watching {}",
            watched
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        // Longest root first, so a game folder inside the engine tree wins.
        canonical.sort_by_key(|r| std::cmp::Reverse(r.as_os_str().len()));
        Ok(Self {
            _watcher: watcher,
            events,
            roots: canonical,
            debouncer: Debouncer::default(),
        })
    }

    /// Watch the game's folders: its scene folders plus `assets` (meshes, textures,
    /// sounds), under the game root and then the engine root (`lg_core::paths`).
    ///
    /// # Errors
    /// See [`HotReload::start`].
    pub fn for_project() -> anyhow::Result<Self> {
        let mut folders: Vec<String> = crate::project::scene_paths().allowed().to_vec();
        for f in ["assets", "scenes", "prefabs"] {
            if !folders.iter().any(|x| x == f) {
                folders.push(f.to_owned());
            }
        }
        Self::start(&lg_core::paths::asset_roots(), &folders)
    }

    /// Changes whose files have been quiet long enough, classified. Unknown file types
    /// (editor swap files, `.tmp`) are dropped.
    pub fn poll(&mut self, now: Instant) -> Vec<FileChange> {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Ok(event) if is_content_change(&event.kind) => {
                    for p in event.paths {
                        self.debouncer.push(p, now);
                    }
                }
                Ok(_) => {}
                Err(e) => log::warn!("hot reload: watcher error: {e}"),
            }
        }
        self.debouncer
            .take_ready(now)
            .into_iter()
            .filter_map(|file| {
                let path = self.relative(&file)?;
                Some(FileChange {
                    kind: classify(&path)?,
                    path,
                    file,
                })
            })
            .collect()
    }

    fn relative(&self, file: &Path) -> Option<String> {
        self.roots.iter().find_map(|root| {
            file.strip_prefix(root)
                .ok()
                .map(|r| r.to_string_lossy().replace('\\', "/"))
        })
    }
}

/// Events that can mean "the content is different now" (created, written, renamed into
/// place). Access (open/read) events are ignored, or reading a file would trigger its
/// own reload.
fn is_content_change(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Any
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounce_waits_for_quiet_and_reports_each_file_once() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut d = Debouncer::new(ms(200));
        let a = PathBuf::from("scenes/a.json");
        let b = PathBuf::from("assets/b.glb");
        // A burst for `a` (an editor writing in chunks), one event for `b`.
        d.push(a.clone(), t0);
        d.push(a.clone(), t0 + ms(50));
        d.push(b.clone(), t0 + ms(60));
        d.push(a.clone(), t0 + ms(120));
        assert!(d.take_ready(t0 + ms(200)).is_empty(), "still busy");
        assert_eq!(
            d.take_ready(t0 + ms(260)),
            std::slice::from_ref(&b),
            "b was quiet for 200 ms"
        );
        assert!(
            d.take_ready(t0 + ms(300)).is_empty(),
            "a's last event was at 120"
        );
        assert_eq!(d.take_ready(t0 + ms(320)), std::slice::from_ref(&a));
        assert!(d.is_idle());
        assert!(d.take_ready(t0 + ms(1000)).is_empty(), "reported once");
        // A new event after the report starts a new period.
        d.push(a.clone(), t0 + ms(1000));
        assert_eq!(d.take_ready(t0 + ms(1200)), [a]);
    }

    #[test]
    fn files_are_classified_by_name() {
        assert_eq!(classify("prefabs/p.prefab.json"), Some(ChangeKind::Prefab));
        assert_eq!(classify("scenes/a.JSON"), Some(ChangeKind::Scene));
        assert_eq!(classify("assets/levels/x.glb"), Some(ChangeKind::Asset));
        assert_eq!(classify("assets/t/albedo.png"), Some(ChangeKind::Asset));
        assert_eq!(classify("assets/sounds/shot.wav"), Some(ChangeKind::Sound));
        assert_eq!(classify("scenes/.a.json.swp"), None);
        assert_eq!(classify("scenes/README"), None);
    }

    #[test]
    fn our_own_writes_are_recognized() {
        let mut memo = ContentMemo::default();
        memo.remember("scenes/a.json", "{1}");
        assert!(memo.is_echo("scenes/a.json", "{1}"));
        assert!(!memo.is_echo("scenes/a.json", "{2}"));
        assert!(!memo.is_echo("scenes/b.json", "{1}"));
    }

    #[test]
    fn a_real_write_is_reported_after_the_quiet_period() {
        let root = std::env::temp_dir().join(format!("lg_hot_{}", std::process::id()));
        std::fs::create_dir_all(root.join("scenes")).unwrap();
        let mut hot = HotReload::start(std::slice::from_ref(&root), &["scenes".into()]).unwrap();
        std::fs::write(root.join("scenes/x.json"), "{}").unwrap();
        std::fs::write(root.join("scenes/x.json"), "{\"a\": 1}").unwrap();
        // Poll until the OS delivered the events and they went quiet (a few hundred ms).
        let start = Instant::now();
        let mut got = Vec::new();
        while got.is_empty() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
            got = hot.poll(Instant::now());
        }
        std::fs::remove_dir_all(&root).ok();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].path, "scenes/x.json");
        assert_eq!(got[0].kind, ChangeKind::Scene);
    }
}
