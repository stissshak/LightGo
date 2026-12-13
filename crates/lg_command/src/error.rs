//! [`CommandError`]: every way a command can fail, with messages meant to be read by an
//! LLM (or a person) who then fixes the call: what was wrong, and what would be valid.

use std::fmt;

use lg_reflect::ReflectError;
use serde::Serialize;

/// A failed command. Nothing changed in the world (commands are all-or-nothing).
#[derive(Debug, Clone, PartialEq)]
pub enum CommandError {
    /// The text was not valid JSON or not a valid command (unknown `op`, missing or
    /// misspelled field). Carries serde's message, which names the field.
    InvalidCommand(String),
    /// The world has no `TypeRegistry` resource.
    NoRegistry,
    /// No entity with that id/name. `hint` lists close names.
    EntityNotFound {
        entity: String,
        hint: String,
    },
    /// Several entities share the name (possible for entities spawned by game code).
    AmbiguousName {
        name: String,
        ids: Vec<u64>,
    },
    /// Unknown component type name (message lists the registered ones).
    UnknownComponent(ReflectError),
    MissingComponent {
        entity: String,
        component: String,
        has: Vec<String>,
    },
    ComponentExists {
        entity: String,
        component: String,
    },
    /// A value did not fit a component's type, path, range or read-only rules.
    InvalidValue {
        component: String,
        error: ReflectError,
    },
    NameTaken {
        name: String,
        id: u64,
    },
    IdTaken {
        id: u64,
    },
    /// Command `index` (0-based) of a batch failed; the batch was rolled back.
    InBatch {
        index: usize,
        op: &'static str,
        error: Box<CommandError>,
    },
    NothingToUndo,
    NothingToRedo,
    /// `undo`/`redo` sent to the stateless `execute` (they need a `History`).
    NeedsHistory,
    /// Bad scene document.
    Scene(String),
    /// A filter referred to something invalid.
    InvalidFilter(String),
    /// Unknown resource type name (message lists the registered ones).
    UnknownResource(ReflectError),
    /// The resource type is registered but this world has no value of it.
    ResourceMissing {
        resource: String,
    },
    /// A scene file path outside the allowed folders (see `scene::ScenePaths`).
    PathNotAllowed(String),
    /// The command was valid for the world's *types*, but the app hosting the world
    /// refused the result (e.g. a `StaticMesh` naming a mesh the renderer never loaded).
    /// It was rolled back. See [`History::execute_checked`](crate::History::execute_checked).
    Rejected {
        op: &'static str,
        reason: String,
    },
}

impl CommandError {
    /// Stable machine-readable kind, e.g. `"missing_component"`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            CommandError::InvalidCommand(_) => "invalid_command",
            CommandError::NoRegistry => "no_registry",
            CommandError::EntityNotFound { .. } => "entity_not_found",
            CommandError::AmbiguousName { .. } => "ambiguous_name",
            CommandError::UnknownComponent(_) => "unknown_component",
            CommandError::MissingComponent { .. } => "missing_component",
            CommandError::ComponentExists { .. } => "component_exists",
            CommandError::InvalidValue { .. } => "invalid_value",
            CommandError::NameTaken { .. } => "name_taken",
            CommandError::IdTaken { .. } => "id_taken",
            CommandError::InBatch { .. } => "batch_failed",
            CommandError::NothingToUndo => "nothing_to_undo",
            CommandError::NothingToRedo => "nothing_to_redo",
            CommandError::NeedsHistory => "needs_history",
            CommandError::Scene(_) => "invalid_scene",
            CommandError::InvalidFilter(_) => "invalid_filter",
            CommandError::UnknownResource(_) => "unknown_resource",
            CommandError::ResourceMissing { .. } => "resource_missing",
            CommandError::PathNotAllowed(_) => "path_not_allowed",
            CommandError::Rejected { .. } => "rejected",
        }
    }

    /// `{"error": {"kind": "...", "message": "..."}}`.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({"error": {"kind": self.kind(), "message": self.to_string()}})
    }
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandError::InvalidCommand(msg) => write!(f, "invalid command: {msg}"),
            CommandError::NoRegistry => f.write_str(
                "the world has no TypeRegistry resource; register component types first",
            ),
            CommandError::EntityNotFound { entity, hint } => {
                write!(f, "no entity {entity}{hint}")
            }
            CommandError::AmbiguousName { name, ids } => write!(
                f,
                "{} entities are named {name:?} (ids {ids:?}); refer to one by id",
                ids.len()
            ),
            CommandError::UnknownComponent(e) => write!(f, "{e}"),
            CommandError::MissingComponent {
                entity,
                component,
                has,
            } => write!(
                f,
                "entity {entity} has no `{component}` component (it has: {}); use add_component to add one",
                if has.is_empty() {
                    "nothing".to_owned()
                } else {
                    has.join(", ")
                }
            ),
            CommandError::ComponentExists { entity, component } => write!(
                f,
                "entity {entity} already has a `{component}` component; use set_component or set_field to change it"
            ),
            CommandError::InvalidValue { component, error } => {
                write!(f, "invalid value for `{component}`: {error}")
            }
            CommandError::NameTaken { name, id } => {
                write!(
                    f,
                    "the name {name:?} is already used by entity {id}; names must be unique"
                )
            }
            CommandError::IdTaken { id } => write!(f, "an entity with id {id} already exists"),
            CommandError::InBatch { index, op, error } => write!(
                f,
                "batch command #{index} ({op}) failed, so the whole batch was rolled back: {error}"
            ),
            CommandError::NothingToUndo => f.write_str("nothing to undo"),
            CommandError::NothingToRedo => f.write_str("nothing to redo"),
            CommandError::NeedsHistory => {
                f.write_str("undo/redo need a History (use History::execute)")
            }
            CommandError::Scene(msg) => write!(f, "invalid scene: {msg}"),
            CommandError::InvalidFilter(msg) => write!(f, "invalid filter: {msg}"),
            CommandError::UnknownResource(e) => write!(f, "{e}"),
            CommandError::PathNotAllowed(msg) => write!(f, "path not allowed: {msg}"),
            CommandError::Rejected { op, reason } => {
                write!(f, "{op} was rolled back: {reason}")
            }
            CommandError::ResourceMissing { resource } => write!(
                f,
                "resource `{resource}` is registered but this world has none (the app has not \
                 inserted it); list_resources shows which are present"
            ),
        }
    }
}

impl std::error::Error for CommandError {}

impl Serialize for CommandError {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(s)
    }
}
