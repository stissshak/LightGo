//! `lightgo new`: create a standalone game project (docs/learn/21-game-projects.md).
//!
//! ```sh
//! cargo run -p lightgo-cli -- new ../my_game                     # engine by path
//! cargo run -p lightgo-cli -- new ../my_game --name "My Game"
//! cargo run -p lightgo-cli -- new ../my_game --git https://github.com/you/LightGo --branch main
//! ```
//!
//! The project is a normal Cargo package, its own workspace, that depends on the engine
//! through the `lightgo` facade crate:
//!
//! ```text
//! my_game/
//!   Cargo.toml            lightgo + lg_reflect, by path or git; features client, editor
//!   Cargo.lock            the engine's lock file: the exact versions the engine is tested with
//!   rust-toolchain.toml   the engine's Rust version
//!   .gitignore
//!   README.md
//!   src/main.rs           the Game (name, folder, first level) + a plugin with a component
//!   scenes/main.json      floor, walls, sun, spawn pad, a spinning beacon, 4 lamp posts
//!   prefabs/lamp_post.prefab.json   the lamp post prefab (placed 4 times by the scene)
//!   assets/README.md
//! ```
//!
//! Why templates as embedded text files (`include_str!`) and string replacement, not a
//! template engine? There are four placeholders; a dependency would be more to learn
//! than the 10 lines below. The template files live in `apps/lightgo-cli/template/`, so
//! they are easy to read and edit as what they are (Rust, TOML, JSON).

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Where the generated project gets the engine from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineSource {
    /// A local checkout (written as a path relative to the project when possible).
    Path(PathBuf),
    /// A git repository, optionally a branch, tag or rev (`branch = "main"` ...).
    Git {
        url: String,
        reference: Option<(String, String)>,
    },
}

/// What `lightgo new` was asked for.
#[derive(Debug, Clone)]
pub struct NewProject {
    /// The folder to create (must not exist, or be empty).
    pub path: PathBuf,
    /// Display name (window title); default: the folder name.
    pub name: Option<String>,
    pub engine: EngineSource,
}

/// The engine checkout this tool was built from (`apps/lightgo-cli/../..`).
#[must_use]
pub fn engine_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

// The template, compiled into the binary.
const T_CARGO: &str = include_str!("../template/Cargo.toml");
const T_MAIN: &str = include_str!("../template/main.rs");
const T_README: &str = include_str!("../template/README.md");
const T_GITIGNORE: &str = include_str!("../template/gitignore");
const T_ASSETS_README: &str = include_str!("../template/assets_README.md");
/// The first level (also used by this crate's tests).
pub const T_SCENE: &str = include_str!("../template/scenes/main.json");
/// The example prefab the template's scene places (`prefabs/lamp_post.prefab.json`).
pub const T_PREFAB: &str = include_str!("../template/prefabs/lamp_post.prefab.json");
/// The template's weapon table (`weapons.json`: the engine's rifle and rocket launcher).
pub const T_WEAPONS: &str = include_str!("../template/weapons.json");
/// The template's game mode (`mode.json`: deathmatch).
pub const T_MODE: &str = include_str!("../template/mode.json");
/// The engine's own toolchain file: games build with the compiler the engine is tested on.
const T_TOOLCHAIN: &str = include_str!("../../../rust-toolchain.toml");
/// The engine's lock file, so a new game resolves to the dependency versions the engine
/// was built and tested with (a fresh resolve could pick newer crates needing a newer
/// Rust). Cargo adds or drops entries as the game's own dependencies change.
const T_LOCK: &str = include_str!("../../../Cargo.lock");

/// A Rust package name from a display name or folder name: lowercase ASCII letters,
/// digits and `_`; starting with a letter.
#[must_use]
pub fn crate_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let out = out.trim_matches('_').to_owned();
    match out.chars().next() {
        Some(c) if c.is_ascii_alphabetic() => out,
        Some(_) => format!("game_{out}"),
        None => "game".to_owned(),
    }
}

/// `to` written relative to the folder `from` (both absolute and normalized), e.g.
/// `/a/LightGo` from `/a/my_game` is `../LightGo`. `None` if they share no folder
/// (only the root `/`, or another drive on Windows): the absolute path reads better then
/// than `../../../home/...`.
#[must_use]
pub fn relative_path(from: &Path, to: &Path) -> Option<PathBuf> {
    let from: Vec<Component> = from.components().collect();
    let to: Vec<Component> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let shares_a_folder = from[..common]
        .iter()
        .any(|c| matches!(c, Component::Normal(_)));
    if !shares_a_folder {
        return None;
    }
    let mut rel = PathBuf::new();
    for _ in common..from.len() {
        rel.push("..");
    }
    for c in &to[common..] {
        rel.push(c.as_os_str());
    }
    if rel.as_os_str().is_empty() {
        rel.push(".");
    }
    Some(rel)
}

/// A TOML basic string: quotes and backslashes escaped (Windows paths).
fn toml_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The dependency lines for `crate_name` (an engine crate) from `source`. `project` is
/// the absolute project folder (for relative paths).
fn dependency(krate: &str, extra: &str, source: &EngineSource, project: &Path) -> String {
    match source {
        EngineSource::Path(engine) => {
            let dir = engine.join("crates").join(krate);
            let shown = relative_path(project, &dir).unwrap_or(dir);
            // Forward slashes work on every OS and read better in TOML.
            let shown = shown.to_string_lossy().replace('\\', "/");
            format!("{krate} = {{ path = {}{extra} }}", toml_string(&shown))
        }
        EngineSource::Git { url, reference } => {
            let r = reference
                .as_ref()
                .map(|(k, v)| format!(", {k} = {}", toml_string(v)))
                .unwrap_or_default();
            format!("{krate} = {{ git = {}{r}{extra} }}", toml_string(url))
        }
    }
}

/// Make `path` absolute and drop `.` / `..` without touching the disk (the folder may
/// not exist yet).
fn absolute(path: &Path) -> Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

/// Create the project. Returns the files written (absolute paths).
///
/// # Errors
/// If the folder exists and is not empty, or a file cannot be written.
pub fn generate(req: &NewProject) -> Result<Vec<PathBuf>> {
    let dir = absolute(&req.path)?;
    if dir.exists()
        && std::fs::read_dir(&dir)
            .with_context(|| format!("{} is not a folder", dir.display()))?
            .next()
            .is_some()
    {
        bail!(
            "{} already exists and is not empty: pick a new folder",
            dir.display()
        );
    }
    let folder_name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "game".to_owned());
    let name = req.name.clone().unwrap_or_else(|| folder_name.clone());
    let krate = crate_name(req.name.as_deref().unwrap_or(&folder_name));
    let engine = match &req.engine {
        EngineSource::Path(p) => EngineSource::Path(
            p.canonicalize()
                .with_context(|| format!("engine folder {} not found", p.display()))?,
        ),
        git => git.clone(),
    };
    // Path dependencies are written relative to the project's *real* location: resolve
    // symlinks of the part that already exists (the parent).
    let project_abs = match (dir.parent(), dir.file_name()) {
        (Some(parent), Some(leaf)) if parent.exists() => parent.canonicalize()?.join(leaf),
        _ => dir.clone(),
    };
    // No features on the dependency line: the project's own `client`/`editor` features
    // switch them on, so `lightgo package` can build without the editor (template
    // Cargo.toml).
    let lightgo = dependency("lightgo", "", &engine, &project_abs);
    let reflect = dependency("lg_reflect", "", &engine, &project_abs);
    let source = match &engine {
        EngineSource::Path(p) => format!("path: {}", p.display()),
        EngineSource::Git { url, .. } => format!("git: {url}"),
    };
    // `{{NAME}}` goes into Rust and TOML strings: keep it free of quotes and backslashes.
    let safe_name: String = name.chars().filter(|c| !matches!(c, '"' | '\\')).collect();
    let fill = |t: &str| {
        t.replace("{{NAME}}", &safe_name)
            .replace("{{CRATE}}", &krate)
            .replace("{{LIGHTGO_DEP}}", &lightgo)
            .replace("{{REFLECT_DEP}}", &reflect)
            .replace("{{ENGINE_SOURCE}}", &source)
    };
    let files: [(&str, String); 11] = [
        ("Cargo.toml", fill(T_CARGO)),
        ("Cargo.lock", T_LOCK.to_owned()),
        ("rust-toolchain.toml", T_TOOLCHAIN.to_owned()),
        (".gitignore", T_GITIGNORE.to_owned()),
        ("README.md", fill(T_README)),
        ("src/main.rs", fill(T_MAIN)),
        ("scenes/main.json", T_SCENE.to_owned()),
        ("prefabs/lamp_post.prefab.json", T_PREFAB.to_owned()),
        ("weapons.json", T_WEAPONS.to_owned()),
        ("mode.json", T_MODE.to_owned()),
        ("assets/README.md", T_ASSETS_README.to_owned()),
    ];
    let mut written = Vec::new();
    for (rel, text) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        std::fs::write(&path, text).with_context(|| format!("cannot write {}", path.display()))?;
        written.push(path);
    }
    Ok(written)
}

/// Parse `new <path> [--name N] [--engine-path P | --git URL [--branch B | --tag T |
/// --rev R]]` (the arguments after `new`).
///
/// # Errors
/// On a missing value or an unknown option.
pub fn parse_new(args: &[String]) -> Result<NewProject> {
    let mut path = None;
    let mut name = None;
    let mut engine_path = None;
    let mut git = None;
    let mut reference = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |what: &str| {
            it.next()
                .cloned()
                .with_context(|| format!("{a} needs {what}"))
        };
        match a.as_str() {
            "--name" => name = Some(value("a name")?),
            "--engine-path" => engine_path = Some(PathBuf::from(value("a folder")?)),
            "--git" => git = Some(value("a repository URL")?),
            "--branch" | "--tag" | "--rev" => {
                let v = value("a value")?;
                reference = Some((a.trim_start_matches("--").to_owned(), v));
            }
            other if other.starts_with('-') => bail!("unknown option {other} (try --help)"),
            p if path.is_none() => path = Some(PathBuf::from(p)),
            extra => bail!("unexpected argument {extra:?}"),
        }
    }
    let path = path.context("which folder? `lightgo new <path>`")?;
    let engine = match (git, engine_path) {
        (Some(_), Some(_)) => bail!("--git and --engine-path exclude each other"),
        (Some(url), None) => EngineSource::Git { url, reference },
        (None, p) => {
            if reference.is_some() {
                bail!("--branch/--tag/--rev need --git");
            }
            EngineSource::Path(p.unwrap_or_else(engine_root))
        }
    };
    Ok(NewProject { path, name, engine })
}

/// Parse `package [--release | --debug] [--target linux|windows] [--out DIR] [--server]
/// [--all-assets] [--archive zip|tar.gz] [--remote] [--project DIR] [--offline]` (the
/// arguments after `package`). See `lg_package` and docs/learn/26-packaging.md.
///
/// # Errors
/// On a missing value or an unknown option.
pub fn parse_package(args: &[String]) -> Result<lg_package::PackageOptions> {
    let mut o = lg_package::PackageOptions::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |what: &str| {
            it.next()
                .cloned()
                .with_context(|| format!("{a} needs {what}"))
        };
        match a.as_str() {
            // Release is the default (players get optimized builds); the flag is accepted
            // so `lightgo package --release` reads as intended.
            "--release" => o.release = true,
            "--debug" => o.release = false,
            "--server" => o.server = true,
            "--all-assets" => o.all_assets = true,
            "--remote" => o.allow_remote = true,
            "--offline" => o.offline = true,
            "--out" | "-o" => o.out = Some(PathBuf::from(value("a folder")?)),
            "--project" | "-p" => o.project = PathBuf::from(value("a folder")?),
            "--target" => {
                let v = value("linux or windows")?;
                o.target = lg_package::TargetOs::from_name(&v)
                    .with_context(|| format!("--target {v}: use linux, windows or host"))?;
            }
            "--archive" => {
                let v = value("zip or tar.gz")?;
                o.archive = Some(
                    lg_package::ArchiveKind::from_name(&v)
                        .with_context(|| format!("--archive {v}: use zip or tar.gz"))?,
                );
            }
            "--zip" => o.archive = Some(lg_package::ArchiveKind::Zip),
            "--tar" => o.archive = Some(lg_package::ArchiveKind::TarGz),
            other => bail!("unknown option {other} (try `lightgo help`)"),
        }
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_names_are_valid_package_names() {
        assert_eq!(crate_name("My Game"), "my_game");
        assert_eq!(crate_name("  rocket--arena 2 "), "rocket_arena_2");
        assert_eq!(crate_name("3d shooter"), "game_3d_shooter");
        assert_eq!(crate_name("!!!"), "game");
    }

    #[test]
    fn relative_paths_between_folders() {
        let rel = |a: &str, b: &str| relative_path(Path::new(a), Path::new(b)).unwrap();
        assert_eq!(rel("/a/my_game", "/a/LightGo"), PathBuf::from("../LightGo"));
        assert_eq!(
            rel("/a/b/my_game", "/a/LightGo/crates/x"),
            PathBuf::from("../../LightGo/crates/x")
        );
        assert_eq!(rel("/a", "/a"), PathBuf::from("."));
        // Only the root in common: absolute instead.
        assert!(relative_path(Path::new("/tmp/g"), Path::new("/home/e")).is_none());
    }

    #[test]
    fn options_parse() {
        let a = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let p = parse_new(&a(&["x", "--name", "X Y"])).unwrap();
        assert_eq!(p.name.as_deref(), Some("X Y"));
        assert_eq!(p.engine, EngineSource::Path(engine_root()));
        let p = parse_new(&a(&["x", "--git", "https://e/x.git", "--tag", "v1"])).unwrap();
        assert_eq!(
            p.engine,
            EngineSource::Git {
                url: "https://e/x.git".into(),
                reference: Some(("tag".into(), "v1".into()))
            }
        );
        assert!(parse_new(&a(&[])).is_err());
        assert!(parse_new(&a(&["x", "--rev", "abc"])).is_err());
        assert!(parse_new(&a(&["x", "--bogus"])).is_err());
    }

    #[test]
    fn package_options_parse() {
        let a = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let o = parse_package(&a(&[])).unwrap();
        assert!(o.release && !o.server && !o.all_assets && o.archive.is_none());
        let o = parse_package(&a(&[
            "--debug",
            "--server",
            "--target",
            "windows",
            "--out",
            "d",
            "--archive",
            "zip",
            "--all-assets",
            "--remote",
        ]))
        .unwrap();
        assert!(!o.release && o.server && o.all_assets && o.allow_remote);
        assert_eq!(o.target, lg_package::TargetOs::Windows);
        assert_eq!(o.out, Some(PathBuf::from("d")));
        assert_eq!(o.archive, Some(lg_package::ArchiveKind::Zip));
        assert!(parse_package(&a(&["--target", "amiga"])).is_err());
        assert!(parse_package(&a(&["--bogus"])).is_err());
    }

    #[test]
    fn git_dependency_lines() {
        let src = EngineSource::Git {
            url: "https://e/x.git".into(),
            reference: Some(("branch".into(), "main".into())),
        };
        assert_eq!(
            dependency("lg_reflect", "", &src, Path::new("/p")),
            "lg_reflect = { git = \"https://e/x.git\", branch = \"main\" }"
        );
    }
}
