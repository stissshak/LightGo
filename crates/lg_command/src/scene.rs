//! Scene files: a set of entities with their reflected components, as JSON.
//!
//! ```json
//! {
//!   "format": "lightgo.scene",
//!   "version": 1,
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
//! `version` exists so the format can evolve: a loader refuses versions it does not
//! know instead of misreading them. Bump it on incompatible changes (and add a migration).

use std::path::Path;

use lg_ecs::World;
use lg_reflect::Map;
use serde::{Deserialize, Serialize};

use crate::command::{Command, EntityFilter, Response};
use crate::error::CommandError;
use crate::exec::execute;

/// Value of the `format` field.
pub const SCENE_FORMAT: &str = "lightgo.scene";
/// The scene version this build writes and reads.
pub const SCENE_VERSION: u32 = 1;

/// A scene document. See the module docs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scene {
    pub format: String,
    pub version: u32,
    pub entities: Vec<SceneEntity>,
}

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
            version: SCENE_VERSION,
            entities,
        }
    }

    /// Check `format` and `version`.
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
        if self.version != SCENE_VERSION {
            return Err(CommandError::Scene(format!(
                "unsupported version {} (this build reads version {SCENE_VERSION})",
                self.version
            )));
        }
        Ok(())
    }

    /// Pretty JSON (stable field order, so saving twice gives identical files).
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }

    /// Parse and validate.
    ///
    /// # Errors
    /// If the text is not a valid scene of a supported version.
    pub fn from_json(text: &str) -> Result<Self, CommandError> {
        // Check format/version on the raw JSON *first*: a future version may have a
        // different shape, and "unsupported version 2" is a much better error than
        // "unknown field `layers`".
        let raw: serde_json::Value =
            serde_json::from_str(text).map_err(|e| CommandError::Scene(e.to_string()))?;
        let header = Self {
            format: raw["format"].as_str().unwrap_or("<missing>").to_owned(),
            version: raw["version"]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0),
            entities: Vec::new(),
        };
        header.validate()?;
        let scene: Scene =
            serde_json::from_str(text).map_err(|e| CommandError::Scene(e.to_string()))?;
        Ok(scene)
    }

    /// One `spawn` per entity. With `keep_ids: false` the ids are left out and fresh ones
    /// get assigned.
    #[must_use]
    pub fn to_spawn_commands(&self, keep_ids: bool) -> Vec<Command> {
        self.entities
            .iter()
            .map(|e| Command::Spawn {
                name: e.name.clone(),
                id: keep_ids.then_some(e.id),
                components: e.components.clone(),
            })
            .collect()
    }
}

/// Capture the entities matching `filter` (all with `EntityFilter::default()`).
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
