//! The command and response *data types*. Everything here is plain serde data, so a
//! command can arrive as JSON from an LLM, be built by an editor button, be stored in
//! the undo stack, or be logged, all in the same form.
//!
//! JSON shape: `{"op": "<snake_case name>", ...fields}`, e.g.
//! `{"op": "set_field", "entity": "Crate", "component": "Transform",
//!   "path": "translation.y", "value": 2.5}`.

use lg_reflect::{Map, Value};
use serde::{Deserialize, Serialize};

use crate::event::ChangeEvent;
use crate::prefab::{InstanceRecord, Prefab};
use crate::scene::Scene;

/// How a command names an entity: by stable id (`3`) or by unique name (`"Crate"`).
///
/// `#[serde(untagged)]`: serde tries the variants in order, so a JSON number becomes
/// `Id` and a JSON string becomes `Name`. No wrapper object needed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EntityRef {
    Id(u64),
    Name(String),
}

impl std::fmt::Display for EntityRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EntityRef::Id(id) => write!(f, "{id}"),
            EntityRef::Name(n) => write!(f, "{n:?}"),
        }
    }
}

impl From<u64> for EntityRef {
    fn from(id: u64) -> Self {
        EntityRef::Id(id)
    }
}

impl From<&str> for EntityRef {
    fn from(name: &str) -> Self {
        EntityRef::Name(name.to_owned())
    }
}

/// A request to the world. Mutating commands are undoable; queries change nothing.
///
/// `deny_unknown_fields` makes a typo like `"componnet"` an error instead of a silently
/// ignored field: a must when the sender is an LLM.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    // ---- mutations (undoable) ------------------------------------------------------
    /// Create an entity. `components` maps component type names to values; types marked
    /// "partial" in their schema accept incomplete objects (missing fields = default).
    Spawn {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Explicit stable id (scene loading, undo). Normally omitted: one is assigned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        #[serde(default)]
        components: Map,
    },
    /// Delete an entity and all its components.
    Despawn {
        entity: EntityRef,
    },
    /// Set (or with `null`, clear) the entity's unique name.
    Rename {
        entity: EntityRef,
        name: Option<String>,
    },
    /// Add a component the entity does not have yet.
    AddComponent {
        entity: EntityRef,
        component: String,
        #[serde(default = "empty_object")]
        value: Value,
    },
    /// Update a component the entity has. `value` may be partial: only the given fields
    /// change (`{"translation": {"y": 2}}` moves only along y).
    SetComponent {
        entity: EntityRef,
        component: String,
        value: Value,
    },
    /// Set one field by path, e.g. `"translation.x"` or `"waypoints[2]"`.
    SetField {
        entity: EntityRef,
        component: String,
        path: String,
        value: Value,
    },
    RemoveComponent {
        entity: EntityRef,
        component: String,
    },
    /// Several commands as one all-or-nothing step: if one fails, the earlier ones are
    /// rolled back; one undo reverts all of them.
    Batch {
        commands: Vec<Command>,
    },
    /// Copy entities (one undo step): plain entities with every component, prefab
    /// instances as new instances *with their overrides*. Copies get free names and are
    /// moved by `offset` (default: in place). An instance root's members come along
    /// with it, so listing them too changes nothing.
    Duplicate {
        entities: Vec<EntityRef>,
        /// World-space move of the copies, a `Vec3` (`[x, y, z]`). Default: none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<Value>,
    },
    /// Move, rotate and/or scale several entities together around a pivot (one undo
    /// step), like the editor's gizmo on a multi-selection. Applied in the order scale,
    /// rotate, translate; instance roots carry their members.
    TransformEntities {
        entities: Vec<EntityRef>,
        /// World-space move, a `Vec3`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        translate: Option<Value>,
        /// Rotation about the pivot, a `Quat` (accepts `{"yaw_pitch_roll_deg": [y, p, r]}`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rotate: Option<Value>,
        /// Scale factors along the world axes, a `Vec3` (`[2, 2, 2]` doubles everything).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale: Option<Value>,
        /// `"center"` (default: the middle of the entities' positions), `"first"`,
        /// `"individual"` (each around itself) or a point `[x, y, z]`.
        #[serde(default)]
        pivot: crate::multi::Pivot,
    },
    /// Spawn every entity of a scene (one undo step). With `keep_ids: false` the scene's
    /// ids are ignored and fresh ones assigned (to import a scene twice, say).
    ImportScene {
        scene: Scene,
        #[serde(default = "yes")]
        keep_ids: bool,
    },

    /// Change a reflected *resource* (a World singleton such as `MoveConfig`). With a
    /// `path`, set that one field; without, `value` is a partial patch of the resource.
    SetResource {
        resource: String,
        #[serde(default)]
        path: String,
        value: Value,
    },

    // ---- prefabs (mutations, undoable; see `crate::prefab`) ------------------------
    /// Place an instance of a prefab file: its entities are spawned (root first) with
    /// deterministic ids and names (`<name>/<prefab entity name>`).
    InstantiatePrefab {
        /// Prefab file, e.g. `prefabs/pillar.prefab.json`.
        prefab: String,
        /// Instance (root) name; default `<file stem>_<n>`, the first free one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Explicit root id (undo, scene loading). Normally omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        /// Placement (a partial `Transform`): prefab space -> world. Default identity.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transform: Option<Value>,
    },
    /// Save entities as a new prefab file (the first one becomes the root, placed at
    /// the origin of prefab space) and replace them with an instance of it.
    CreatePrefabFromEntities {
        entities: Vec<EntityRef>,
        /// New prefab file, e.g. `prefabs/pillar.prefab.json` (must not exist yet).
        path: String,
        /// Instance name; default the root entity's name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Write an instance's overrides into its prefab file (every other instance is
    /// updated, keeping its own overrides).
    ApplyOverridesToPrefab {
        /// The instance (its root or any of its entities).
        entity: EntityRef,
    },
    /// Put a field, a component or a whole instance back to the prefab's values.
    RevertOverride {
        /// An instance entity. With no `component`: every override of that entity (the
        /// root: of the whole instance, deleted entities included).
        entity: EntityRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        component: Option<String>,
        /// Field path inside the component; `""` = the whole component.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        path: String,
    },
    /// Turn an instance into plain entities (no link to the prefab any more).
    UnpackPrefab {
        entity: EntityRef,
    },
    /// Write a whole prefab document (create or replace the file) and update every
    /// instance, keeping their overrides.
    SavePrefab {
        path: String,
        prefab: Prefab,
    },

    // ---- history (need a `History`) ----------------------------------------------
    Undo,
    Redo,

    // ---- queries (read-only) -----------------------------------------------------------
    /// Entities matching `filter` (all if omitted). With `include_values`, each entity's
    /// component values are included too.
    ListEntities {
        #[serde(default)]
        filter: EntityFilter,
        #[serde(default)]
        include_values: bool,
    },
    /// One entity with all its component values.
    GetEntity {
        entity: EntityRef,
    },
    /// One field (or a whole component with `path: ""`).
    GetField {
        entity: EntityRef,
        component: String,
        #[serde(default)]
        path: String,
    },
    /// Every registered component type with its JSON Schema.
    ListComponentTypes,
    /// The JSON Schema of one component type, or of a field inside it (`path`).
    DescribeType {
        component: String,
        #[serde(default)]
        path: String,
    },
    /// The matching entities as a scene document (what `save_scene` writes).
    ExportScene {
        #[serde(default)]
        filter: EntityFilter,
    },
    /// Every registered resource type, whether this world has it, and its JSON Schema.
    ListResources,
    /// A resource's value, or one field of it (`path`).
    GetResource {
        resource: String,
        #[serde(default)]
        path: String,
    },
    /// A prefab document.
    GetPrefab {
        path: String,
    },
    /// The instance an entity belongs to, as its record (prefab, placement, overrides).
    GetInstance {
        entity: EntityRef,
    },
    /// Prefab files of the project and how many instances of each this world has.
    ListPrefabs,
}

fn empty_object() -> Value {
    Value::Map(Map::new())
}

fn yes() -> bool {
    true
}

impl Command {
    /// The `op` name, for messages and history labels.
    #[must_use]
    pub fn op(&self) -> &'static str {
        match self {
            Command::Spawn { .. } => "spawn",
            Command::Despawn { .. } => "despawn",
            Command::Rename { .. } => "rename",
            Command::AddComponent { .. } => "add_component",
            Command::SetComponent { .. } => "set_component",
            Command::SetField { .. } => "set_field",
            Command::RemoveComponent { .. } => "remove_component",
            Command::Batch { .. } => "batch",
            Command::ImportScene { .. } => "import_scene",
            Command::Duplicate { .. } => "duplicate",
            Command::TransformEntities { .. } => "transform_entities",
            Command::SetResource { .. } => "set_resource",
            Command::Undo => "undo",
            Command::Redo => "redo",
            Command::ListEntities { .. } => "list_entities",
            Command::GetEntity { .. } => "get_entity",
            Command::GetField { .. } => "get_field",
            Command::ListComponentTypes => "list_component_types",
            Command::DescribeType { .. } => "describe_type",
            Command::ExportScene { .. } => "export_scene",
            Command::ListResources => "list_resources",
            Command::GetResource { .. } => "get_resource",
            Command::InstantiatePrefab { .. } => "instantiate_prefab",
            Command::CreatePrefabFromEntities { .. } => "create_prefab_from_entities",
            Command::ApplyOverridesToPrefab { .. } => "apply_overrides_to_prefab",
            Command::RevertOverride { .. } => "revert_override",
            Command::UnpackPrefab { .. } => "unpack_prefab",
            Command::SavePrefab { .. } => "save_prefab",
            Command::GetPrefab { .. } => "get_prefab",
            Command::GetInstance { .. } => "get_instance",
            Command::ListPrefabs => "list_prefabs",
        }
    }

    /// Does this command change the world (and so belong in the undo history)?
    #[must_use]
    pub fn is_mutation(&self) -> bool {
        matches!(
            self,
            Command::Spawn { .. }
                | Command::Despawn { .. }
                | Command::Rename { .. }
                | Command::AddComponent { .. }
                | Command::SetComponent { .. }
                | Command::SetField { .. }
                | Command::RemoveComponent { .. }
                | Command::Batch { .. }
                | Command::ImportScene { .. }
                | Command::Duplicate { .. }
                | Command::TransformEntities { .. }
                | Command::SetResource { .. }
                | Command::InstantiatePrefab { .. }
                | Command::CreatePrefabFromEntities { .. }
                | Command::ApplyOverridesToPrefab { .. }
                | Command::RevertOverride { .. }
                | Command::UnpackPrefab { .. }
                | Command::SavePrefab { .. }
        )
    }

    /// Can running this command change the world? [`Command::is_mutation`] plus `undo`
    /// and `redo` (which change the world too, through the history).
    ///
    /// Used by hosts that only allow *inspection*: in online play the client's world is a
    /// copy of the server's, so a remote tool may look but not touch.
    #[must_use]
    pub fn changes_world(&self) -> bool {
        self.is_mutation() || matches!(self, Command::Undo | Command::Redo)
    }

    /// Parse from JSON with an LLM-readable error.
    ///
    /// # Errors
    /// If the JSON is malformed or not a valid command.
    pub fn from_json(text: &str) -> Result<Self, crate::CommandError> {
        serde_json::from_str(text).map_err(|e| crate::CommandError::InvalidCommand(e.to_string()))
    }

    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// Which entities a query selects. All conditions must hold (AND). Every field is
/// optional; `{}` selects everything.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EntityFilter {
    /// Exact name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Case-insensitive substring of the name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_contains: Option<String>,
    /// Must have all of these component types.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub with: Vec<String>,
    /// Must have none of these component types.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub without: Vec<String>,
    /// Field conditions, e.g. `{"component": "Transform", "path": "translation.y",
    /// "op": "gt", "value": 1.0}`. An entity without the component does not match.
    #[serde(rename = "where", skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<FieldCondition>,
    /// Return at most this many (in id order).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// One `where` condition of an [`EntityFilter`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldCondition {
    pub component: String,
    #[serde(default)]
    pub path: String,
    pub op: CompareOp,
    pub value: Value,
}

/// Comparison of a [`FieldCondition`]. `eq`/`ne` work on any value (numbers compare by
/// value, so `1` equals `1.0`); `lt`/`le`/`gt`/`ge` need numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// The result of a successful command.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Response {
    /// A mutation without anything more specific to report.
    Done,
    Spawned {
        id: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Despawned {
        id: u64,
        /// Components that are not reflected: gone for good (an undo cannot restore
        /// them).
        #[serde(skip_serializing_if = "Vec::is_empty")]
        lost_components: Vec<String>,
    },
    /// One response per command of a batch (or per entity of an imported scene).
    Batch {
        results: Vec<Response>,
    },
    /// `duplicate`: the ids of the copies (plain entities and instance roots), in the
    /// order of the originals.
    Duplicated {
        ids: Vec<u64>,
    },
    Undone {
        op: String,
    },
    Redone {
        op: String,
    },
    Entities {
        count: usize,
        entities: Vec<EntityInfo>,
    },
    Entity {
        entity: EntityInfo,
    },
    Value {
        value: Value,
    },
    ComponentTypes {
        types: Vec<ComponentTypeInfo>,
    },
    Type {
        component: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        path: String,
        schema: serde_json::Value,
    },
    Scene {
        scene: Scene,
    },
    Resources {
        resources: Vec<ResourceInfo>,
    },
    /// A prefab instance was placed (or created from entities).
    Instantiated {
        /// The root's id (= the instance id).
        id: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        prefab: String,
        /// Ids of the other entities of the instance.
        members: Vec<u64>,
    },
    Prefab {
        path: String,
        prefab: Prefab,
    },
    Instance {
        /// The instance as a scene file would store it.
        instance: InstanceRecord,
        /// Its entities: id, name and key (the `entity` of overrides).
        members: Vec<MemberInfo>,
    },
    Prefabs {
        prefabs: Vec<PrefabInfo>,
    },
}

/// One entity of a prefab instance (`get_instance`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemberInfo {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The prefab entity's key (what overrides call `entity`).
    pub key: u64,
}

/// A prefab file (`list_prefabs`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PrefabInfo {
    pub path: String,
    /// Instances of it in this world.
    pub instances: usize,
}

/// An entity as tools see it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EntityInfo {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Reflected component type names, alphabetical.
    pub components: Vec<String>,
    /// Component values (only when requested).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<Map>,
    /// Rust names of components that exist but are not reflected (not editable/saveable).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreflected: Vec<String>,
}

/// A registered component type.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ComponentTypeInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
    /// JSON Schema of the component's value.
    pub schema: serde_json::Value,
}

/// A registered resource type.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResourceInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
    /// Does this world currently have the resource? (Registered types may be absent,
    /// e.g. `MoveConfig` before the game inserted one.)
    pub present: bool,
    /// JSON Schema of the resource's value.
    pub schema: serde_json::Value,
}

/// Successful execution: the response plus what changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub response: Response,
    pub events: Vec<ChangeEvent>,
}
