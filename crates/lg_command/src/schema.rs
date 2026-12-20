//! JSON Schema for [`Command`]: what a tool may send, as data.
//!
//! Why: an LLM calls tools whose *input schema* it reads before calling. A precise schema
//! ("`entity` is an id or a name, `path` is a string like `translation.x`") means the
//! model gets the call right the first time; `{"type": "object"}` means it guesses. The
//! MCP server uses [`op_params_schema`] as the input schema of each world tool
//! (`set_field`, `spawn`, ...) and [`command_json_schema`] for its generic
//! `execute_command` tool.
//!
//! Hand-built instead of generated (e.g. with the `schemars` crate) because (1) we want
//! descriptions written for LLMs, not copied Rust doc comments, (2) `Value` and the
//! untagged `EntityRef` would need custom impls anyway, and (3) it is one small,
//! readable file. The tests below keep it honest: for every op, a sample built from the
//! schema (all properties, and only the required ones) must deserialize as a `Command`.

use serde_json::{Value as J, json};

use crate::command::Command;

/// Every `op`, in the order they are documented.
pub const OPS: &[&str] = &[
    "spawn",
    "despawn",
    "rename",
    "add_component",
    "set_component",
    "set_field",
    "remove_component",
    "batch",
    "import_scene",
    "duplicate",
    "transform_entities",
    "set_resource",
    "instantiate_prefab",
    "create_prefab_from_entities",
    "apply_overrides_to_prefab",
    "revert_override",
    "unpack_prefab",
    "save_prefab",
    "undo",
    "redo",
    "list_entities",
    "get_entity",
    "get_field",
    "list_component_types",
    "describe_type",
    "export_scene",
    "list_resources",
    "get_resource",
    "get_prefab",
    "get_instance",
    "list_prefabs",
];

/// Compile-time reminder: adding a `Command` variant breaks this match until it is
/// listed here, which is the moment to add its schema to [`op_params`] and [`OPS`].
#[allow(dead_code)]
fn every_variant_has_a_schema(c: &Command) {
    match c {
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
        | Command::Undo
        | Command::Redo
        | Command::ListEntities { .. }
        | Command::GetEntity { .. }
        | Command::GetField { .. }
        | Command::ListComponentTypes
        | Command::DescribeType { .. }
        | Command::ExportScene { .. }
        | Command::ListResources
        | Command::GetResource { .. }
        | Command::InstantiatePrefab { .. }
        | Command::CreatePrefabFromEntities { .. }
        | Command::ApplyOverridesToPrefab { .. }
        | Command::RevertOverride { .. }
        | Command::UnpackPrefab { .. }
        | Command::SavePrefab { .. }
        | Command::GetPrefab { .. }
        | Command::GetInstance { .. }
        | Command::ListPrefabs => {}
    }
}

fn entity() -> J {
    json!({
        "anyOf": [{"type": "integer", "minimum": 0}, {"type": "string"}],
        "description": "The entity: its stable id (number) or its unique name (string)."
    })
}

fn component() -> J {
    json!({"type": "string", "description":
        "Component type name, e.g. \"Transform\" (list_component_types shows all)."})
}

fn path(what: &str) -> J {
    json!({"type": "string", "description": format!(
        "Field path inside the {what}, e.g. \"translation.x\" or \"items[2].name\"; \"\" or omitted = the whole {what}."
    )})
}

fn any_value(desc: &str) -> J {
    // No "type": any JSON value is allowed; the component's own schema (describe_type)
    // decides what fits, and the error message says what was expected.
    json!({ "description": desc })
}

/// Schema of an [`EntityFilter`](crate::EntityFilter).
#[must_use]
pub fn filter_schema() -> J {
    json!({
        "type": "object",
        "description": "Which entities to select; all conditions must hold. {} or omitted = all.",
        "properties": {
            "name": {"type": "string", "description": "Exact name."},
            "name_contains": {"type": "string", "description": "Case-insensitive substring of the name."},
            "with": {"type": "array", "items": {"type": "string"}, "description": "Must have all of these component types."},
            "without": {"type": "array", "items": {"type": "string"}, "description": "Must have none of these component types."},
            "where": {
                "type": "array",
                "description": "Field conditions, e.g. {\"component\": \"Transform\", \"path\": \"translation.y\", \"op\": \"gt\", \"value\": 1}.",
                "items": {
                    "type": "object",
                    "properties": {
                        "component": {"type": "string"},
                        "path": {"type": "string"},
                        "op": {"type": "string", "enum": ["eq", "ne", "lt", "le", "gt", "ge"]},
                        "value": {}
                    },
                    "required": ["component", "op", "value"],
                    "additionalProperties": false
                }
            },
            "limit": {"type": "integer", "minimum": 0, "description": "Return at most this many (in id order)."}
        },
        "additionalProperties": false
    })
}

/// Schema of a [`Scene`](crate::Scene) document.
#[must_use]
pub fn scene_schema() -> J {
    json!({
        "type": "object",
        "description": "A scene document, as export_scene returns it.",
        "properties": {
            "format": {"const": crate::scene::SCENE_FORMAT},
            "format_version": {"type": "integer", "minimum": 1, "maximum": crate::scene::SCENE_FORMAT_VERSION,
                "description": "Format version; older versions are migrated (current: the maximum)."},
            "version": {"type": "integer", "description": "Format version 1 files used this key instead of format_version (still accepted)."},
            "entities": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "integer", "minimum": 0},
                        "name": {"type": "string"},
                        "components": {"type": "object", "description": "Component type name -> value."}
                    },
                    "required": ["id"],
                    "additionalProperties": false
                }
            },
            "instances": {"type": "array", "items": instance_schema(),
                "description": "Prefab instances (expanded into entities on import)."},
            "resources": {"type": "object", "description": "Scene resources by name, e.g. {\"Environment\": {...}}."},
            "mesh_libraries": {"type": "array", "items": {"type": "string"}, "description": "Extra glTF files providing meshes."}
        },
        "required": ["format", "entities"],
        "additionalProperties": false
    })
}

/// Schema of a prefab instance record (in scenes and prefabs).
#[must_use]
pub fn instance_schema() -> J {
    json!({
        "type": "object",
        "description": "A placed prefab: file, placement and per-instance overrides (prefab space).",
        "properties": {
            "id": {"type": "integer", "minimum": 1, "description": "Id of the instance root; other entities derive theirs."},
            "name": {"type": "string"},
            "prefab": {"type": "string", "description": "Prefab file, e.g. \"prefabs/pillar.prefab.json\"."},
            "transform": {"type": "object", "description": "Placement (Transform value)."},
            "overrides": {"type": "array", "items": {"type": "object", "properties": {
                "entity": {"type": "integer", "description": "Prefab entity key."},
                "component": {"type": "string"}, "path": {"type": "string"}, "value": {}},
                "required": ["entity", "component", "value"], "additionalProperties": false}},
            "added": {"type": "array", "items": {"type": "object"}},
            "removed": {"type": "array", "items": {"type": "object"}},
            "removed_entities": {"type": "array", "items": {"type": "integer"}}
        },
        "required": ["id", "prefab"],
        "additionalProperties": false
    })
}

/// Schema of a prefab document.
#[must_use]
pub fn prefab_schema() -> J {
    json!({
        "type": "object",
        "description": "A prefab document: entities in prefab space (the first one, the root, needs a Transform; ids 1, 2, ...), plus nested prefab instances.",
        "properties": {
            "format": {"const": crate::prefab::PREFAB_FORMAT},
            "format_version": {"const": crate::prefab::PREFAB_FORMAT_VERSION},
            "entities": {"type": "array", "items": {"type": "object", "properties": {
                "id": {"type": "integer", "minimum": 1},
                "name": {"type": "string"},
                "components": {"type": "object", "description": "Component type name -> value."}},
                "required": ["id"], "additionalProperties": false}},
            "instances": {"type": "array", "items": instance_schema()}
        },
        "required": ["format", "format_version", "entities"],
        "additionalProperties": false
    })
}

fn entities() -> J {
    json!({"type": "array", "items": entity(), "minItems": 1,
           "description": "The entities, by id or unique name."})
}

fn prefab_path() -> J {
    json!({"type": "string", "description": "Prefab file, project-relative, ending in .prefab.json (e.g. \"prefabs/pillar.prefab.json\")."})
}

/// `(description, properties, required)` of one op. `command` is the schema to use for
/// nested commands (`batch`), which differs between a standalone tool schema and the
/// self-referencing full schema.
fn op_params(op: &str, command: &J) -> Option<(&'static str, J, Vec<&'static str>)> {
    let p = |props: J, req: &[&'static str]| (props, req.to_vec());
    let (desc, (props, req)) = match op {
        "spawn" => (
            "Create an entity, optionally named, with components. Returns its id. Undoable.",
            p(
                json!({
                    "name": {"type": "string", "description": "Unique name (optional)."},
                    "id": {"type": "integer", "minimum": 1, "description": "Explicit stable id; normally omitted."},
                    "components": {"type": "object", "description":
                        "Component type name -> value, e.g. {\"Transform\": {\"translation\": [0, 1, 0]}}. Types marked partial accept incomplete objects (missing fields = defaults)."}
                }),
                &[],
            ),
        ),
        "despawn" => (
            "Delete an entity. Undoable (reflected components are restored).",
            p(json!({"entity": entity()}), &["entity"]),
        ),
        "rename" => (
            "Set (or with null, clear) an entity's unique name. Undoable.",
            p(
                json!({"entity": entity(), "name": {"type": ["string", "null"], "description": "New unique name, or null to remove it."}}),
                &["entity", "name"],
            ),
        ),
        "add_component" => (
            "Add a component the entity does not have yet. Undoable.",
            p(
                json!({"entity": entity(), "component": component(),
                       "value": any_value("The component value (see describe_type); omitted = {} (defaults for partial types).")}),
                &["entity", "component"],
            ),
        ),
        "set_component" => (
            "Update a component the entity has, with a partial value: only the given fields change. Undoable.",
            p(
                json!({"entity": entity(), "component": component(),
                       "value": any_value("Partial value, e.g. {\"translation\": {\"y\": 2}} changes only y.")}),
                &["entity", "component", "value"],
            ),
        ),
        "set_field" => (
            "Set one field of a component by path. Undoable.",
            p(
                json!({"entity": entity(), "component": component(), "path": path("component"),
                       "value": any_value("New value for that field. Rotations also accept {\"yaw_pitch_roll_deg\": [yaw, pitch, roll]}.")}),
                &["entity", "component", "path", "value"],
            ),
        ),
        "remove_component" => (
            "Remove a component from an entity. Undoable.",
            p(
                json!({"entity": entity(), "component": component()}),
                &["entity", "component"],
            ),
        ),
        "batch" => (
            "Run several commands as one all-or-nothing step: if one fails, the earlier ones are rolled back; one undo reverts all.",
            p(
                json!({"commands": {"type": "array", "items": command, "description": "Commands, each an object with an \"op\"."}}),
                &["commands"],
            ),
        ),
        "import_scene" => (
            "Spawn every entity of a scene document (one undo step).",
            p(
                json!({"scene": scene_schema(),
                       "keep_ids": {"type": "boolean", "default": true, "description": "Keep the scene's ids (fails if taken); false assigns fresh ids."}}),
                &["scene"],
            ),
        ),
        "duplicate" => (
            "Copy entities in one undoable step: plain entities with all their components, prefab instances as new instances that KEEP their overrides. Copies get free names (crate -> crate_2) and move by offset (default: in place). Returns the copies' ids (duplicated.ids), in the order of the originals.",
            p(
                json!({"entities": entities(),
                       "offset": any_value("World-space move of the copies, [x, y, z] meters, e.g. [2, 0, 0]. Default [0, 0, 0].")}),
                &["entities"],
            ),
        ),
        "transform_entities" => (
            "Move, rotate and/or scale several entities together around a pivot, in one undoable step (what the editor's gizmo does to a multi-selection). Order: scale, rotate, translate. Prefab instance roots carry their members (listing a member too changes nothing).",
            p(
                json!({"entities": entities(),
                       "translate": any_value("World-space move, [x, y, z] meters."),
                       "rotate": any_value("Rotation about the pivot, e.g. {\"yaw_pitch_roll_deg\": [90, 0, 0]} (or a quaternion {x, y, z, w})."),
                       "scale": any_value("Scale factors along the world axes, e.g. [2, 2, 2]; positions spread from the pivot too."),
                       "pivot": {"anyOf": [
                           {"type": "string", "enum": ["center", "first", "individual"]},
                           {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3}],
                           "default": "center",
                           "description": "center: the middle of the entities' positions; first: the first entity; individual: each entity around itself; or a world point [x, y, z]."}}),
                &["entities"],
            ),
        ),
        "set_resource" => (
            "Change a resource (a world-wide setting such as MoveConfig): one field by path, or a partial patch without path. Undoable.",
            p(
                json!({"resource": {"type": "string", "description": "Resource type name (list_resources shows all)."},
                       "path": path("resource"),
                       "value": any_value("New field value, or a partial object when path is empty.")}),
                &["resource", "value"],
            ),
        ),
        "instantiate_prefab" => (
            "Place an instance of a prefab file. Its entities get stable ids and names \"<name>/<prefab entity name>\". Moving the instance root (set_field Transform) moves the whole instance. Returns the root id and member ids. Undoable.",
            p(
                json!({"prefab": prefab_path(),
                       "name": {"type": "string", "description": "Instance name; default \"<file stem>_<n>\" (first free)."},
                       "id": {"type": "integer", "minimum": 1, "description": "Explicit root id; normally omitted."},
                       "transform": any_value("Placement, a partial Transform, e.g. {\"translation\": [4, 0, 2], \"rotation\": {\"yaw_pitch_roll_deg\": [90, 0, 0]}}. Default: identity.")}),
                &["prefab"],
            ),
        ),
        "create_prefab_from_entities" => (
            "Save entities as a NEW prefab file and replace them with an instance of it. The first entity becomes the root (needs a Transform; prefab space is centered on it). Instance roots in the list become nested prefabs. Undoable (the file stays).",
            p(
                json!({"entities": {"type": "array", "items": entity(), "description": "Entities to include; the first is the root."},
                       "path": prefab_path(),
                       "name": {"type": "string", "description": "Instance name; default the root's name."}}),
                &["entities", "path"],
            ),
        ),
        "apply_overrides_to_prefab" => (
            "Write an instance's changes (overridden fields, added/removed components, deleted entities) into its prefab file. Every other instance updates and keeps its own overrides. Undoable.",
            p(json!({"entity": entity()}), &["entity"]),
        ),
        "revert_override" => (
            "Put an instance entity's field/component back to the prefab's value. Without component: every override of that entity; on the instance root: the whole instance (deleted entities come back). Undoable.",
            p(
                json!({"entity": entity(), "component": component(), "path": path("component")}),
                &["entity"],
            ),
        ),
        "unpack_prefab" => (
            "Turn a prefab instance into plain entities (same ids and names, no link to the prefab). Undoable.",
            p(json!({"entity": entity()}), &["entity"]),
        ),
        "save_prefab" => (
            "Create or replace a prefab file with a whole document; every instance updates and keeps its overrides. Use get_prefab, change it, save_prefab to edit a prefab. Undoable (a new file is not deleted).",
            p(
                json!({"path": prefab_path(), "prefab": prefab_schema()}),
                &["path", "prefab"],
            ),
        ),
        "undo" => ("Undo the last change.", p(json!({}), &[])),
        "redo" => ("Redo the last undone change.", p(json!({}), &[])),
        "list_entities" => (
            "List entities (id, name, component names), optionally filtered and with component values.",
            p(
                json!({"filter": filter_schema(),
                       "include_values": {"type": "boolean", "default": false, "description": "Also return each entity's component values."}}),
                &[],
            ),
        ),
        "get_entity" => (
            "One entity with all its component values.",
            p(json!({"entity": entity()}), &["entity"]),
        ),
        "get_field" => (
            "Read one field of a component (or the whole component with path \"\").",
            p(
                json!({"entity": entity(), "component": component(), "path": path("component")}),
                &["entity", "component"],
            ),
        ),
        "list_component_types" => (
            "Every registered component type with its docs and JSON Schema.",
            p(json!({}), &[]),
        ),
        "describe_type" => (
            "The JSON Schema of one component type, or of a field inside it.",
            p(
                json!({"component": component(), "path": path("component")}),
                &["component"],
            ),
        ),
        "export_scene" => (
            "The matching entities as a scene document (what save_scene writes).",
            p(json!({"filter": filter_schema()}), &[]),
        ),
        "list_resources" => (
            "Every registered resource type, whether the world has it, and its JSON Schema.",
            p(json!({}), &[]),
        ),
        "get_resource" => (
            "Read a resource (or one field of it).",
            p(
                json!({"resource": {"type": "string", "description": "Resource type name, e.g. \"MoveConfig\"."},
                       "path": path("resource")}),
                &["resource"],
            ),
        ),
        "get_prefab" => (
            "Read a prefab document (entities in prefab space, nested instances).",
            p(json!({"path": prefab_path()}), &["path"]),
        ),
        "get_instance" => (
            "The prefab instance an entity belongs to: prefab path, placement, overrides (entity = prefab entity key), and its entities' ids, names and keys.",
            p(json!({"entity": entity()}), &["entity"]),
        ),
        "list_prefabs" => (
            "Prefab files of the project and how many instances of each this world has.",
            p(json!({}), &[]),
        ),
        _ => return None,
    };
    Some((desc, props, req))
}

/// One-line description of an op, `None` if unknown.
#[must_use]
pub fn op_description(op: &str) -> Option<&'static str> {
    op_params(op, &json!({})).map(|(d, _, _)| d)
}

/// Input schema of one op *without* the `op` field: what an MCP tool named after the op
/// takes. Nested commands (`batch`) are described as objects with an `op`.
#[must_use]
pub fn op_params_schema(op: &str) -> Option<J> {
    let nested = json!({
        "type": "object",
        "required": ["op"],
        "properties": {"op": {"type": "string", "enum": OPS}},
        "description": "A command object, e.g. {\"op\": \"set_field\", \"entity\": \"Crate\", \"component\": \"Transform\", \"path\": \"translation.y\", \"value\": 2}."
    });
    let (desc, props, req) = op_params(op, &nested)?;
    Some(json!({
        "type": "object",
        "description": desc,
        "properties": props,
        "required": req,
        "additionalProperties": false
    }))
}

/// The full JSON Schema (draft 2020-12) of a [`Command`]: one `oneOf` branch per op, each
/// with `"op": {"const": ...}`. `batch` refers back to the root (`"$ref": "#"`).
#[must_use]
pub fn command_json_schema() -> J {
    let root = json!({"$ref": "#"});
    let branches: Vec<J> = OPS
        .iter()
        .filter_map(|op| {
            let (desc, props, req) = op_params(op, &root)?;
            let mut properties = serde_json::Map::new();
            properties.insert("op".into(), json!({"const": op}));
            if let J::Object(p) = props {
                properties.extend(p);
            }
            let mut required = vec!["op"];
            required.extend(req);
            Some(json!({
                "title": op,
                "description": desc,
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            }))
        })
        .collect();
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "LightGo Command",
        "description": "One command of the LightGo Command API: an object whose \"op\" names the operation.",
        "oneOf": branches
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sample value that fits a (simple) property schema.
    fn sample(name: &str, schema: &J) -> J {
        if name == "scene" {
            return json!({"format": "lightgo.scene", "version": 1, "entities": []});
        }
        if name == "prefab" && schema.get("properties").is_some() {
            return json!({"format": "lightgo.prefab", "format_version": 1, "entities": []});
        }
        if name == "entities" {
            return json!([1]);
        }
        if name == "pivot" {
            return json!("first");
        }
        if let Some(c) = schema.get("const") {
            return c.clone();
        }
        if schema.get("anyOf").is_some() {
            return json!(3); // entity: an id
        }
        match schema.get("type") {
            Some(J::String(t)) => match t.as_str() {
                "boolean" => json!(true),
                "integer" => json!(1),
                "string" => json!("Transform"),
                "array" => json!([]),
                "object" => json!({}),
                other => panic!("unexpected type {other}"),
            },
            Some(J::Array(_)) => json!("Crate"), // ["string", "null"]
            _ => json!(1),                       // any value
        }
    }

    #[test]
    fn every_op_schema_deserializes_with_all_and_with_required_properties() {
        for op in OPS {
            let schema = op_params_schema(op).unwrap();
            let props = schema["properties"].as_object().unwrap();
            let required: Vec<&str> = schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            for only_required in [false, true] {
                let mut cmd = serde_json::Map::new();
                cmd.insert("op".into(), json!(op));
                for (name, s) in props {
                    if !only_required || required.contains(&name.as_str()) {
                        cmd.insert(name.clone(), sample(name, s));
                    }
                }
                let parsed: Result<Command, _> = serde_json::from_value(J::Object(cmd.clone()));
                assert!(
                    parsed.is_ok(),
                    "{op} (only required: {only_required}): {cmd:?}: {:?}",
                    parsed.err()
                );
                assert_eq!(parsed.unwrap().op(), *op);
            }
        }
    }

    #[test]
    fn full_schema_has_one_branch_per_op() {
        let s = command_json_schema();
        let branches = s["oneOf"].as_array().unwrap();
        assert_eq!(branches.len(), OPS.len());
        assert_eq!(branches[7]["properties"]["commands"]["items"]["$ref"], "#");
        assert_eq!(OPS[7], "batch");
        // Declaration order is kept (serde_json `preserve_order`).
        let keys: Vec<&String> = branches[5]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(keys, ["op", "entity", "component", "path", "value"]);
        assert!(op_params_schema("nope").is_none());
    }
}
