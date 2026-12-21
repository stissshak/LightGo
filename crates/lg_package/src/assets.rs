//! Which data files go into the package: the ones the game actually uses.
//!
//! Copying the whole project would ship work files, half-finished levels and the 200 MB
//! sample model you tried once. So we start from what the game loads and follow
//! references, the way a linker keeps only reachable code:
//!
//! 1. **Roots**: every scene file (`"format": "lightgo.scene"`) in the scene folders, the
//!    project's `levels`, its rules files (`weapons.json`, `mode.json`), its
//!    `extra_files`, and what the engine always needs: the default mesh library
//!    (`assets/levels/test_level.glb`, which scene files draw their `floor_cube/0` ...
//!    from) and the sound set (`assets/sounds/`: the first root that has one provides all
//!    of it, as at run time).
//! 2. **References**, followed transitively: a scene's `mesh_libraries` (glTF files), its
//!    prefab instances (`"prefab": "prefabs/x.prefab.json"`), and any other string value
//!    that names a data file (ends in `.glb`, `.gltf`, `.png`, `.wav`, ...); a prefab's
//!    nested instances; a `.gltf` file's external buffers and images (`uri`s, relative
//!    to the `.gltf` file; `.glb` files embed theirs).
//!
//! Every relative path is looked up like the engine does at run time
//! (`lg_core::paths::resolve`): the game root first, then the engine root. A reference
//! that resolves nowhere is a **warning** (the package is still written: the game may
//! never open that scene), naming the file that referenced it.
//!
//! `--all-assets` ([`AssetSpec::all_assets`]) adds every file under the game's `assets/`,
//! `scenes/` and `prefabs/` (and the engine's default level and sounds) on top, for games
//! that load files by names computed at run time.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

/// The engine's default mesh library (`lg_game::level::DEFAULT_LEVEL`).
pub const DEFAULT_MESH_LIBRARY: &str = "assets/levels/test_level.glb";
/// The sound folder (`lg_audio`; the first asset root having it provides the whole set).
pub const SOUNDS_DIR: &str = "assets/sounds";

/// Extensions of files a scene may name.
const ASSET_EXTENSIONS: &[&str] = &[
    "glb", "gltf", "bin", "png", "jpg", "jpeg", "ktx2", "dds", "wav", "ogg", "flac",
];

/// What to collect.
#[derive(Debug, Clone, Default)]
pub struct AssetSpec {
    /// Asset roots in lookup order: the game root, then the engine root.
    pub roots: Vec<PathBuf>,
    /// Folders of the game root (`roots[0]`) searched for scene files.
    pub scene_folders: Vec<String>,
    /// Levels to ship (relative paths).
    pub levels: Vec<String>,
    /// Rules files shipped when present (no warning when absent).
    pub data_files: Vec<String>,
    /// Files or folders to ship (warning when absent).
    pub extra_files: Vec<String>,
    /// Ship every file of the game's data folders too (`--all-assets`).
    pub all_assets: bool,
}

/// The collected files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssetPlan {
    /// Package-relative path (forward slashes) -> the file to copy.
    pub files: BTreeMap<String, PathBuf>,
    /// Missing references and unreadable files, for the user.
    pub warnings: Vec<String>,
}

impl AssetPlan {
    /// Total size of the files in bytes.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.files
            .values()
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum()
    }
}

/// A project-relative path in our canonical form (`a/b/c.json`), or `None` if it is
/// absolute or climbs out of the project (`../x`): such files cannot keep their place in
/// a self-contained package.
#[must_use]
pub fn normalize(rel: &str) -> Option<String> {
    let rel = rel.replace('\\', "/");
    let path = Path::new(&rel);
    let mut parts: Vec<String> = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// `%20` and friends in glTF `uri`s (they are URIs, so spaces are encoded).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extension(rel: &str) -> String {
    Path::new(rel)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Does this string value name a file to ship?
fn names_a_file(key: Option<&str>, s: &str) -> bool {
    if s.contains('\n') || s.len() > 260 || s.starts_with("data:") {
        return false;
    }
    if key == Some("prefab") || s.ends_with(".prefab.json") {
        return true;
    }
    ASSET_EXTENSIONS.contains(&extension(s).as_str()) && s.contains('.')
}

/// Every file reference in a scene or prefab document (see the module docs).
fn json_references(doc: &Value, out: &mut Vec<String>) {
    fn walk(v: &Value, key: Option<&str>, out: &mut Vec<String>) {
        match v {
            Value::String(s) if names_a_file(key, s) => out.push(s.clone()),
            Value::Array(a) => {
                for x in a {
                    // Array items inherit the key (`mesh_libraries: ["a.glb"]`).
                    walk(x, key, out);
                }
            }
            Value::Object(o) => {
                for (k, x) in o {
                    walk(x, Some(k), out);
                }
            }
            _ => {}
        }
    }
    walk(doc, None, out);
}

/// External files of a `.gltf` (buffers, images), relative to the project.
fn gltf_references(doc: &Value, gltf_rel: &str) -> Vec<String> {
    let dir = Path::new(gltf_rel)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let mut out = Vec::new();
    for list in ["buffers", "images"] {
        for item in doc[list].as_array().into_iter().flatten() {
            if let Some(uri) = item["uri"].as_str()
                && !uri.starts_with("data:")
                && !uri.contains("://")
            {
                let uri = percent_decode(uri);
                out.push(if dir.is_empty() {
                    uri
                } else {
                    format!("{dir}/{uri}")
                });
            }
        }
    }
    out
}

/// Is this JSON a LightGo scene file?
fn is_scene(doc: &Value) -> bool {
    doc["format"] == "lightgo.scene"
}

/// All files under `dir` (recursive, sorted, skipping hidden files), as paths relative
/// to `base` with forward slashes.
fn files_under(base: &Path, dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![base.join(dir)];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(rel) = p.strip_prefix(base) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}

struct Collector<'a> {
    spec: &'a AssetSpec,
    plan: AssetPlan,
    /// (path, who referenced it) still to visit.
    queue: VecDeque<(String, String)>,
    seen: BTreeSet<String>,
}

impl Collector<'_> {
    fn find(&self, rel: &str) -> Option<PathBuf> {
        self.spec
            .roots
            .iter()
            .map(|r| r.join(rel))
            .find(|p| p.is_file())
    }

    fn push(&mut self, rel: &str, from: &str) {
        match normalize(rel) {
            Some(n) => self.queue.push_back((n, from.to_owned())),
            None => self.plan.warnings.push(format!(
                "{from}: `{rel}` is outside the project folder (absolute or `..`): not packaged"
            )),
        }
    }

    fn add(&mut self, rel: String, source: PathBuf) {
        self.plan.files.insert(rel, source);
    }

    fn run(&mut self) {
        while let Some((rel, from)) = self.queue.pop_front() {
            if !self.seen.insert(rel.clone()) {
                continue;
            }
            let Some(source) = self.find(&rel) else {
                let roots: Vec<String> = self
                    .spec
                    .roots
                    .iter()
                    .map(|r| r.display().to_string())
                    .collect();
                self.plan.warnings.push(format!(
                    "{from} references `{rel}`: not found (looked in {})",
                    roots.join(", ")
                ));
                continue;
            };
            let ext = extension(&rel);
            if ext == "json" || ext == "gltf" {
                match std::fs::read_to_string(&source)
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                {
                    Some(doc) => {
                        let refs = if ext == "gltf" {
                            gltf_references(&doc, &rel)
                        } else {
                            let mut r = Vec::new();
                            json_references(&doc, &mut r);
                            r
                        };
                        for r in refs {
                            self.push(&r, &rel);
                        }
                    }
                    None => self
                        .plan
                        .warnings
                        .push(format!("{rel}: not valid JSON (copied as is)")),
                }
            }
            self.add(rel, source);
        }
    }
}

/// Collect the files of `spec` (see the module docs).
#[must_use]
pub fn collect(spec: &AssetSpec) -> AssetPlan {
    let mut c = Collector {
        spec,
        plan: AssetPlan::default(),
        queue: VecDeque::new(),
        seen: BTreeSet::new(),
    };
    let game_root = spec.roots.first().cloned().unwrap_or_default();

    // Scene files of the game (the engine's demo scenes are not the game's).
    for folder in &spec.scene_folders {
        for rel in files_under(&game_root, folder) {
            if extension(&rel) != "json" || rel.ends_with(".prefab.json") {
                continue;
            }
            let doc = std::fs::read_to_string(game_root.join(&rel))
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok());
            if doc.as_ref().is_some_and(is_scene) {
                c.push(&rel, "scene folder");
            }
        }
    }
    for level in &spec.levels {
        c.push(level, "project `levels`");
    }
    c.push(DEFAULT_MESH_LIBRARY, "the engine (default mesh library)");
    for data in &spec.data_files {
        if game_root.join(data).is_file() {
            c.push(data, "rules file");
        }
    }
    // Sounds: the whole set from the first root that has the folder.
    match spec.roots.iter().find(|r| r.join(SOUNDS_DIR).is_dir()) {
        Some(root) => {
            for rel in files_under(root, SOUNDS_DIR) {
                let src = root.join(&rel);
                c.seen.insert(rel.clone());
                c.add(rel, src);
            }
        }
        None => c.plan.warnings.push(format!(
            "no `{SOUNDS_DIR}/` in any asset root: the game will be silent"
        )),
    }
    for extra in &spec.extra_files {
        let found = spec.roots.iter().find(|r| r.join(extra).exists());
        match found {
            Some(root) if root.join(extra).is_dir() => {
                for rel in files_under(root, extra) {
                    c.push(&rel, "project `extra_files`");
                }
            }
            Some(_) => c.push(extra, "project `extra_files`"),
            None => c
                .plan
                .warnings
                .push(format!("project `extra_files` lists `{extra}`: not found")),
        }
    }
    if spec.all_assets {
        for folder in ["assets", "scenes", "prefabs"] {
            for rel in files_under(&game_root, folder) {
                c.push(&rel, "--all-assets");
            }
        }
    }
    c.run();
    // Attribution for downloaded sample models (scripts/fetch_sample_assets.*).
    if c.plan
        .files
        .keys()
        .any(|k| k.starts_with("assets/external/"))
    {
        const EXTERNAL_LICENSES: &str = "assets/external/LICENSES.md";
        if let Some(p) = c.find(EXTERNAL_LICENSES) {
            c.add(EXTERNAL_LICENSES.into(), p);
        }
    }
    c.plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_normalized_and_kept_inside() {
        assert_eq!(
            normalize("./scenes/a.json").as_deref(),
            Some("scenes/a.json")
        );
        assert_eq!(
            normalize("assets\\x\\..\\y.glb").as_deref(),
            Some("assets/y.glb")
        );
        assert_eq!(normalize("../outside.glb"), None);
        assert_eq!(normalize("/abs/x.glb"), None);
        assert_eq!(percent_decode("my%20model.bin"), "my model.bin");
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[test]
    fn strings_that_name_files() {
        assert!(names_a_file(Some("prefab"), "prefabs/a.prefab.json"));
        assert!(names_a_file(Some("mesh_libraries"), "assets/m.glb"));
        assert!(names_a_file(Some("sound"), "assets/sfx/boom.wav"));
        assert!(!names_a_file(Some("mesh"), "crate_cube/0"));
        assert!(!names_a_file(Some("name"), "wall_north"));
        assert!(!names_a_file(
            Some("uri"),
            "data:application/octet-stream;base64,AAA"
        ));
    }
}
