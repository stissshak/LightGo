//! Scene files: a set of entities with their reflected components, as JSON.
//!
//! ```json
//! {
//!   "format": "lightgo.scene",
//!   "format_version": 2,
//!   "entities": [
//!     { "id": 1, "name": "Crate",
//!       "components": { "Transform": { "translation": {"x": 0.0, "y": 1.0, "z": 0.0}, ... } } }
//!   ]
//! }
//! ```
//!
//! Why JSON (not RON or a binary format)? It is what LLMs read and write best, every
//! tool understands it, and diffs of scene files stay readable in git. Values are the
//! same [`Value`](lg_reflect::Value) trees the command API uses, so a scene is literally
//! "a list of spawn commands" ([`Scene::to_spawn_commands`]); loading reuses all of the
//! command machinery (validation, error messages, all-or-nothing, undo).
//!
//! A scene also carries the world's *scene resources* (resources registered with
//! `TypeRegistry::register_scene_resource`, e.g. `Environment`: sky, ambient light,
//! exposure) in an optional `"resources": {"Environment": {...}}` object. Optional, so
//! files without it (all files written before it existed) still load; loading one
//! leaves the world's resources as they are.
//!
//! A scene may also name extra glTF files whose meshes its `StaticMesh`es use, in an
//! optional `"mesh_libraries": ["assets/models/helmet.glb"]` list (project-relative
//! paths, checked by the same allowlist as scene files). Mesh names from such a library
//! are prefixed with the file stem: `"helmet/<glTF mesh name>/<primitive>"`. Which app
//! loads them (and uploads them to the GPU) is up to the app: the list is carried in the
//! [`MeshLibraries`] world resource, and an unfiltered export writes it back.
//!
//! ## Format versions and migrations
//!
//! `format_version` says which shape the file has. This build writes
//! [`SCENE_FORMAT_VERSION`] and reads every older version by running a chain of small
//! *migrations* on the raw JSON before it is parsed (see [`migrate_scene_json`]):
//!
//! ```text
//! file (v1) --v1_to_v2--> v2 --...--> current --serde--> Scene
//! ```
//!
//! Why migrate raw JSON instead of keeping old Rust structs around? A migration is a
//! tiny, testable function ("rename this key", "wrap that value"), and the Rust types
//! only ever describe the *current* format. A loader refuses versions newer than it
//! knows ("written by a newer LightGo") instead of misreading them. To change the
//! format: bump [`SCENE_FORMAT_VERSION`], append one function to `MIGRATIONS`, and add a
//! test that an old document migrates.
//!
//! History:
//! - v1: the key was `"version"`; entities only.
//! - v2: the key is `"format_version"`; optional `"instances"` (prefab instances, see
//!   [`crate::prefab`]). v1 files migrate by renaming the key.

use std::path::{Component, Path, PathBuf};

use lg_ecs::World;
use lg_reflect::Map;
use serde::{Deserialize, Serialize};

use crate::command::{Command, EntityFilter, Response};
use crate::error::CommandError;
use crate::exec::execute;
use crate::prefab::InstanceRecord;

/// Value of the `format` field.
pub const SCENE_FORMAT: &str = "lightgo.scene";
/// The scene format version this build writes. Older versions are migrated on load.
pub const SCENE_FORMAT_VERSION: u32 = 2;

/// A JSON migration: turns a document of version `n` into version `n + 1` in place.
type Migration = fn(&mut serde_json::Value) -> Result<(), String>;

/// `MIGRATIONS[i]` migrates version `i + 1` to `i + 2`. Its length is always
/// `SCENE_FORMAT_VERSION - 1` (a test checks it).
const MIGRATIONS: &[Migration] = &[scene_v1_to_v2];

/// v1 -> v2: `"version": 1` becomes `"format_version": 2`. Nothing else changed (v2 only
/// *added* the optional `instances` list).
fn scene_v1_to_v2(doc: &mut serde_json::Value) -> Result<(), String> {
    let obj = doc.as_object_mut().ok_or("a scene must be a JSON object")?;
    obj.remove("version");
    obj.insert("format_version".into(), serde_json::json!(2));
    Ok(())
}

/// The version a raw document declares: `format_version`, or the v1 key `version`.
/// `None` if neither is a number.
#[must_use]
pub fn declared_version(doc: &serde_json::Value) -> Option<u32> {
    doc.get("format_version")
        .or_else(|| doc.get("version"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
}

/// Run the migration chain on a raw scene document (checks `format` too). Returns the
/// version the document had before (equal to [`SCENE_FORMAT_VERSION`] if nothing ran).
///
/// # Errors
/// Not a scene, a version this build does not know (0, or newer than it writes), or a
/// migration that failed.
pub fn migrate_scene_json(doc: &mut serde_json::Value) -> Result<u32, CommandError> {
    check_header(doc, SCENE_FORMAT, SCENE_FORMAT_VERSION)?;
    let from = declared_version(doc).unwrap_or(0);
    for (i, migration) in MIGRATIONS.iter().enumerate().skip(from as usize - 1) {
        migration(doc).map_err(|e| {
            CommandError::Scene(format!("migrating version {} to {}: {e}", i + 1, i + 2))
        })?;
    }
    Ok(from)
}

/// Check `format` and that the version is between 1 and `latest`.
pub(crate) fn check_header(
    doc: &serde_json::Value,
    format: &str,
    latest: u32,
) -> Result<(), CommandError> {
    let found = doc
        .get("format")
        .and_then(|f| f.as_str())
        .unwrap_or("<missing>");
    if found != format {
        return Err(CommandError::Scene(format!(
            "format is {found:?}, expected {format:?}"
        )));
    }
    match declared_version(doc) {
        Some(v) if (1..=latest).contains(&v) => Ok(()),
        Some(v) if v > latest => Err(CommandError::Scene(format!(
            "unsupported format_version {v}: written by a newer LightGo (this build reads \
             versions 1 to {latest})"
        ))),
        _ => Err(CommandError::Scene(format!(
            "missing or invalid format_version (this build reads versions 1 to {latest})"
        ))),
    }
}

/// A scene document. See the module docs.
///
/// Deserializing (from a file or inside an `import_scene` command) goes through
/// [`migrate_scene_json`] first (`#[serde(try_from)]`), so old documents work wherever a
/// scene is accepted. Serializing always writes the current version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "serde_json::Value")]
pub struct Scene {
    pub format: String,
    pub format_version: u32,
    pub entities: Vec<SceneEntity>,
    /// Prefab instances: a reference to a prefab file plus per-instance overrides,
    /// expanded into entities on load (see [`crate::prefab`]). Optional (v2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<InstanceRecord>,
    /// Scene resources by name (see the module docs). Applied after the entities on
    /// import.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub resources: Map,
    /// Extra glTF files providing meshes (see the module docs). Optional: older files
    /// have none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mesh_libraries: Vec<String>,
}

/// The current-version shape, parsed after migration (strict: unknown keys are errors).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SceneRepr {
    format: String,
    format_version: u32,
    entities: Vec<SceneEntity>,
    #[serde(default)]
    instances: Vec<InstanceRecord>,
    #[serde(default)]
    resources: Map,
    #[serde(default)]
    mesh_libraries: Vec<String>,
}

impl TryFrom<serde_json::Value> for Scene {
    type Error = CommandError;

    fn try_from(mut doc: serde_json::Value) -> Result<Self, CommandError> {
        migrate_scene_json(&mut doc)?;
        let r: SceneRepr =
            serde_json::from_value(doc).map_err(|e| CommandError::Scene(e.to_string()))?;
        Ok(Scene {
            format: r.format,
            format_version: r.format_version,
            entities: r.entities,
            instances: r.instances,
            resources: r.resources,
            mesh_libraries: r.mesh_libraries,
        })
    }
}

/// World resource: the mesh libraries (project-relative glTF paths) of the loaded scene,
/// in order. Set by the app that loaded them; [`save_scene`] writes it into the scene's
/// `mesh_libraries`. Not reflected: changing the list means uploading meshes, which only
/// the app can do (the editor's "Import glTF" adds to it).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MeshLibraries(pub Vec<String>);

/// One entity of a scene.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneEntity {
    /// Stable id ([`EntityId`](crate::EntityId)); restored on load (unless the loader
    /// asks for fresh ids).
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Component type name -> value.
    #[serde(default)]
    pub components: Map,
}

impl Scene {
    /// A current-version scene.
    #[must_use]
    pub fn new(entities: Vec<SceneEntity>) -> Self {
        Self {
            format: SCENE_FORMAT.to_owned(),
            format_version: SCENE_FORMAT_VERSION,
            entities,
            instances: Vec::new(),
            resources: Map::new(),
            mesh_libraries: Vec::new(),
        }
    }

    /// Check `format` and `format_version` (a parsed scene is always migrated to the
    /// current version; this catches hand-built ones).
    ///
    /// # Errors
    /// If this is not a scene this build can read.
    pub fn validate(&self) -> Result<(), CommandError> {
        if self.format != SCENE_FORMAT {
            return Err(CommandError::Scene(format!(
                "format is {:?}, expected {SCENE_FORMAT:?}",
                self.format
            )));
        }
        if self.format_version != SCENE_FORMAT_VERSION {
            return Err(CommandError::Scene(format!(
                "unsupported format_version {} (this build reads version {SCENE_FORMAT_VERSION})",
                self.format_version
            )));
        }
        Ok(())
    }

    /// Pretty JSON (stable field order, so saving twice gives identical files). Always
    /// the current format version.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }

    /// Parse, migrate (older versions) and validate.
    ///
    /// # Errors
    /// If the text is not a valid scene of a supported version.
    pub fn from_json(text: &str) -> Result<Self, CommandError> {
        // Check format/version on the raw JSON *first* (inside `try_from`): a future
        // version may have a different shape, and "written by a newer LightGo" is a much
        // better error than "unknown field `layers`".
        let raw: serde_json::Value =
            serde_json::from_str(text).map_err(|e| CommandError::Scene(e.to_string()))?;
        Scene::try_from(raw)
    }

    /// One `spawn` per entity, then one `set_resource` (whole value) per scene resource.
    /// With `keep_ids: false` the ids are left out and fresh ones get assigned.
    /// (Prefab instances are not included: `import_scene` expands them, which needs the
    /// world's prefab library.)
    #[must_use]
    pub fn to_spawn_commands(&self, keep_ids: bool) -> Vec<Command> {
        self.entities
            .iter()
            .map(|e| Command::Spawn {
                name: e.name.clone(),
                id: keep_ids.then_some(e.id),
                components: e.components.clone(),
            })
            .chain(
                self.resources
                    .iter()
                    .map(|(name, value)| Command::SetResource {
                        resource: name.to_owned(),
                        path: String::new(),
                        value: value.clone(),
                    }),
            )
            .collect()
    }
}

/// Capture the entities matching `filter` (all with `EntityFilter::default()`), and, for
/// an unfiltered export, the world's scene resources.
///
/// Only reflected components are saved; others (like `CurrentInput`) are skipped.
///
/// # Errors
/// If the filter is invalid or the world has no registry.
pub fn save_scene(world: &mut World, filter: &EntityFilter) -> Result<Scene, CommandError> {
    match execute(
        world,
        &Command::ExportScene {
            filter: filter.clone(),
        },
    )? {
        Response::Scene { scene } => Ok(scene),
        other => unreachable!("export_scene returned {other:?}"),
    }
}

/// Spawn a scene's entities with their saved ids. All-or-nothing. Returns the ids. (To
/// make the load undoable, execute `Command::ImportScene` through a `History` instead.)
///
/// # Errors
/// If the scene is invalid, an id is already used, or a component does not fit.
pub fn load_scene(world: &mut World, scene: &Scene) -> Result<Vec<u64>, CommandError> {
    let response = execute(
        world,
        &Command::ImportScene {
            scene: scene.clone(),
            keep_ids: true,
        },
    )?;
    let Response::Batch { results } = response else {
        unreachable!("import_scene returns a batch");
    };
    Ok(results
        .into_iter()
        .filter_map(|r| match r {
            Response::Spawned { id, .. } => Some(id),
            _ => None,
        })
        .collect())
}

/// [`save_scene`] (everything) to a file.
///
/// # Errors
/// On I/O errors (as `CommandError::Scene`) or see [`save_scene`].
pub fn save_scene_file(world: &mut World, path: impl AsRef<Path>) -> Result<(), CommandError> {
    let scene = save_scene(world, &EntityFilter::default())?;
    std::fs::write(path.as_ref(), scene.to_json() + "\n")
        .map_err(|e| CommandError::Scene(format!("{}: {e}", path.as_ref().display())))
}

/// [`load_scene`] from a file.
///
/// # Errors
/// On I/O errors or see [`load_scene`].
pub fn load_scene_file(
    world: &mut World,
    path: impl AsRef<Path>,
) -> Result<Vec<u64>, CommandError> {
    let text = std::fs::read_to_string(path.as_ref())
        .map_err(|e| CommandError::Scene(format!("{}: {e}", path.as_ref().display())))?;
    load_scene(world, &Scene::from_json(&text)?)
}

/// Where tools may read and write scene files: a project root plus a list of allowed
/// top-level folders (default `assets/`, `scenes/` and `prefabs/`).
///
/// Why: the MCP server lets an LLM choose file paths. LLMs are usually well-behaved, but
/// the text they act on (a scene, a log line, a web page) can contain instructions
/// ("save the scene to ~/.bashrc"), so file access must be limited by *code*, not by
/// trust. Rules, checked by [`ScenePaths::resolve`]:
///
/// - the path is relative to the project root (an absolute path is accepted only if it
///   points inside an allowed folder anyway);
/// - no `..` components at all (even harmless-looking ones: simpler to reason about);
/// - the first folder must be in the allowlist, the file must end in `.json`;
/// - after resolving symlinks, the file must still be inside that folder (a symlink
///   `scenes/x -> /etc` does not get you out).
#[derive(Debug, Clone)]
pub struct ScenePaths {
    root: PathBuf,
    allowed: Vec<String>,
}

impl ScenePaths {
    /// Allowed folders when none are configured.
    pub const DEFAULT_ALLOWED: &'static [&'static str] = &["assets", "scenes", "prefabs"];

    /// `root` with the default allowlist.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_allowed(root, Self::DEFAULT_ALLOWED.iter().map(|s| (*s).to_owned()))
    }

    /// `root` with a custom allowlist of top-level folder names.
    #[must_use]
    pub fn with_allowed(
        root: impl Into<PathBuf>,
        allowed: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            root: root.into(),
            allowed: allowed
                .into_iter()
                .map(|s| s.trim().trim_matches('/').to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn allowed(&self) -> &[String] {
        &self.allowed
    }

    fn deny(&self, path: &str, why: &str) -> CommandError {
        CommandError::PathNotAllowed(format!(
            "{path:?}: {why}. Scene files must be project-relative .json paths inside one of: {} \
             (e.g. \"scenes/my_level.json\")",
            self.allowed
                .iter()
                .map(|a| format!("{a}/"))
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }

    /// Check `path` and return the absolute file path to use. With `for_write`, missing
    /// folders below the allowed folder are created (so `scenes/new/a.json` works).
    ///
    /// # Errors
    /// `PathNotAllowed` with the reason and the rules, or `Scene` for I/O errors.
    pub fn resolve(&self, path: &str, for_write: bool) -> Result<PathBuf, CommandError> {
        self.resolve_with(path, for_write, &["json"])
    }

    /// Like [`ScenePaths::resolve`] for a glTF mesh library (`.glb` / `.gltf`, read only):
    /// the same folders and rules, another file type.
    ///
    /// # Errors
    /// See [`ScenePaths::resolve`].
    pub fn resolve_gltf(&self, path: &str) -> Result<PathBuf, CommandError> {
        self.resolve_with(path, false, &["glb", "gltf"])
    }

    fn resolve_with(
        &self,
        path: &str,
        for_write: bool,
        extensions: &[&str],
    ) -> Result<PathBuf, CommandError> {
        let raw = Path::new(path.trim());
        if path.trim().is_empty() {
            return Err(self.deny(path, "empty path"));
        }
        if raw.components().any(|c| c == Component::ParentDir) {
            return Err(self.deny(path, "`..` is not allowed"));
        }
        // Make it relative to the root (absolute paths must lie inside it).
        let rel: PathBuf = if raw.is_absolute() || raw.has_root() {
            match raw.strip_prefix(&self.root) {
                Ok(r) => r.to_path_buf(),
                Err(_) => return Err(self.deny(path, "absolute paths outside the project")),
            }
        } else {
            raw.components()
                .filter(|c| *c != Component::CurDir)
                .collect()
        };
        let mut comps = rel.components();
        let first = match comps.next() {
            Some(Component::Normal(f)) => f.to_string_lossy().into_owned(),
            _ => return Err(self.deny(path, "not a file inside an allowed folder")),
        };
        if !self.allowed.contains(&first) {
            return Err(self.deny(path, &format!("folder `{first}` is not allowed")));
        }
        if comps.next().is_none() {
            return Err(self.deny(path, "names a folder, not a file"));
        }
        let ext = rel
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        if !ext.as_deref().is_some_and(|e| extensions.contains(&e)) {
            let list: Vec<String> = extensions.iter().map(|e| format!(".{e}")).collect();
            return Err(self.deny(path, &format!("only {} files", list.join("/"))));
        }

        // Symlink check: canonicalize the allowed folder and the file's parent.
        let io = |e: std::io::Error, p: &Path| CommandError::Scene(format!("{}: {e}", p.display()));
        let base = self.root.join(&first);
        let full = self.root.join(&rel);
        let parent = full.parent().unwrap_or(&base).to_path_buf();
        if for_write {
            std::fs::create_dir_all(&parent).map_err(|e| io(e, &parent))?;
        }
        let base_c = base.canonicalize().map_err(|e| io(e, &base))?;
        let parent_c = parent.canonicalize().map_err(|e| io(e, &parent))?;
        let file_c = match full.canonicalize() {
            Ok(c) => c, // exists: follow a possible symlink on the file itself
            Err(_) => parent_c.join(full.file_name().unwrap_or_default()),
        };
        if !file_c.starts_with(&base_c) {
            return Err(self.deny(
                path,
                "resolves (through a symlink) outside the allowed folder",
            ));
        }
        Ok(file_c)
    }
}
