//! The tool catalogue: names, descriptions written for an LLM, and input schemas.
//!
//! An LLM picks and fills tools from exactly three things: the name, the description and
//! the JSON Schema of the arguments. So descriptions say *when* to use a tool and what
//! comes back, and schemas are precise (they come from `lg_command::schema`, the same
//! source the Command API is checked against).

use lg_command::schema::{OPS, filter_schema, op_params_schema};
use serde_json::{Value, json};

/// What a tool does when called.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Run this Command API `op` with the tool arguments as the command's fields.
    Command(&'static str),
    Status,
    Connect,
    Disconnect,
    SaveScene,
    LoadScene,
    Screenshot,
    Logs,
    Play,
    Pause,
    Step,
    Stop,
    ExecuteCommand,
    GetGameData,
    SetGameData,
    /// The live editor's `editor` method with this `action` (selection, prefab document).
    Editor(&'static str),
    PackageGame,
    PackageStatus,
}

/// One tool.
#[derive(Debug, Clone)]
pub struct Tool {
    pub name: &'static str,
    pub title: &'static str,
    pub description: String,
    pub input_schema: Value,
    /// No side effects (MCP `readOnlyHint`): clients may run these without asking.
    pub read_only: bool,
    pub action: Action,
}

impl Tool {
    /// The `tools/list` entry.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": self.input_schema,
            "annotations": {
                "title": self.title,
                "readOnlyHint": self.read_only,
                "destructiveHint": !self.read_only && matches!(self.action, Action::Command("despawn" | "remove_component") | Action::LoadScene),
                "openWorldHint": false,
            },
        })
    }
}

fn object(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
}

const ENTITY_NOTE: &str = " Entities are named by stable id (number) or unique name (string).";

/// Tools that map 1:1 to a Command API op: (op, title, description, read-only).
const COMMAND_TOOLS: &[(&str, &str, &str, bool)] = &[
    (
        "list_entities",
        "List entities",
        "List entities in the world: id, name and component type names. Filter by name, \
      components (with/without) or field conditions (where); set include_values to also get \
      every component's values. Start here to find what to edit.",
        true,
    ),
    (
        "get_entity",
        "Get entity",
        "One entity with all its component values. Rotations include a read-only euler_deg \
      [yaw, pitch, roll] helper.",
        true,
    ),
    (
        "get_field",
        "Get field",
        "Read one field of a component by path (e.g. Transform, \"translation.y\").",
        true,
    ),
    (
        "list_component_types",
        "List component types",
        "Every component type that can be added or edited, with docs and full JSON Schema. Use \
      it (or describe_type) before spawn/add_component to learn the value shapes.",
        true,
    ),
    (
        "describe_type",
        "Describe type",
        "The JSON Schema of one component type, or of one field inside it (path). Shows docs, \
      ranges and read-only fields.",
        true,
    ),
    (
        "spawn",
        "Spawn entity",
        "Create an entity with optional unique name and components, e.g. \
      {\"name\": \"Box\", \"components\": {\"Transform\": {\"translation\": [0, 1, 0]}}}. \
      Returns the new id. Undoable.",
        false,
    ),
    (
        "set_field",
        "Set field",
        "Set one field of a component by path, e.g. component \"Transform\", path \
      \"translation.y\", value 2.5. Vectors accept [x, y, z]; rotations accept \
      {\"yaw_pitch_roll_deg\": [yaw, pitch, roll]}. Values are type- and range-checked. \
      Undoable.",
        false,
    ),
    (
        "set_component",
        "Set component",
        "Update several fields of a component at once with a partial value: only the given \
      fields change, e.g. {\"translation\": {\"y\": 2}, \"scale\": [2, 2, 2]}. Undoable.",
        false,
    ),
    (
        "add_component",
        "Add component",
        "Add a component the entity does not have yet (use set_component to change an existing \
      one). Partial types fill missing fields with defaults. Undoable.",
        false,
    ),
    (
        "remove_component",
        "Remove component",
        "Remove a component from an entity. Undoable.",
        false,
    ),
    (
        "despawn",
        "Despawn entity",
        "Delete an entity. Undoable (its reflected components are restored by undo).",
        false,
    ),
    (
        "rename",
        "Rename entity",
        "Set an entity's unique name, or remove it with null. Undoable.",
        false,
    ),
    (
        "batch",
        "Batch",
        "Run several commands as one all-or-nothing step (if one fails, nothing changes) that a \
      single undo reverts. Each command is an object with \"op\" and that op's fields (the \
      same fields as the tool of that name).",
        false,
    ),
    (
        "undo",
        "Undo",
        "Undo the last change (any tool edit, batch or scene import).",
        false,
    ),
    ("redo", "Redo", "Redo the last undone change.", false),
    (
        "list_resources",
        "List resources",
        "World-wide settings that can be tuned (e.g. MoveConfig: player speed, gravity, jump \
      height), whether present, with JSON Schema.",
        true,
    ),
    (
        "get_resource",
        "Get resource",
        "Read a resource, or one field of it by path.",
        true,
    ),
    (
        "set_resource",
        "Set resource",
        "Change a resource: one field by path (e.g. resource \"MoveConfig\", path \"gravity\", \
      value 15), or a partial object without path. In a live app this takes effect on the \
      next tick. Undoable.",
        false,
    ),
    (
        "export_scene",
        "Export scene",
        "The world (or the entities matching filter) as a scene document (JSON), as save_scene \
      would write it.",
        true,
    ),
    (
        "import_scene",
        "Import scene",
        "Spawn every entity of a scene document given inline (one undo step). keep_ids=false \
      assigns fresh ids, to import the same scene twice.",
        false,
    ),
    (
        "duplicate",
        "Duplicate entities",
        "Copy several entities at once (one undo step): each copy gets a free name (crate -> \
      crate_2) and is moved by offset (default none). Prefab instances are copied as instances \
      with all their overrides; members of a selected instance come along with it. Returns the \
      new ids (same order).",
        false,
    ),
    (
        "transform_entities",
        "Move/rotate/scale a group",
        "Move, rotate and/or scale several entities together, as one undo step, like the \
      editor's gizmo on a multi-selection: translate [x,y,z] (meters), rotate \
      ({\"yaw_pitch_roll_deg\": [90, 0, 0]} or a quaternion {x, y, z, w}), scale [x,y,z] factors, around pivot: \
      \"center\" (middle of the group, default), \"first\" (the first entity), \"individual\" \
      (each around itself) or a point [x,y,z].",
        false,
    ),
    (
        "instantiate_prefab",
        "Place a prefab",
        "Place an instance of a prefab file (prefabs/*.prefab.json) at transform (the root's \
      world placement). Its entities are spawned with derived ids and names \
      \"<instance>/<member>\"; move/rotate the instance by setting the root's Transform. Edit \
      members like any entity: differences from the prefab are saved as overrides. Undoable.",
        false,
    ),
    (
        "create_prefab_from_entities",
        "Create a prefab",
        "Write entities as a new prefab file (the first one is the root; prefab space = its \
      position and rotation) and replace them by an instance of it. Use it once you built \
      one copy of a repeated thing (pillar, crate stack, doorway), then instantiate_prefab \
      the rest. Undoable (the entities come back; the file stays).",
        false,
    ),
    (
        "apply_overrides_to_prefab",
        "Apply overrides to prefab",
        "Write an instance's overrides into its prefab file: every other instance updates \
      (keeping its own overrides). This is how to edit a prefab: change one instance, then \
      apply. Undoable (the old file comes back).",
        false,
    ),
    (
        "revert_override",
        "Revert override",
        "Put an instance entity back to the prefab: one field (component + path), a whole \
      component, or everything (no component; on the root: the whole instance, deleted \
      members included). The root's placement is not an override. Undoable.",
        false,
    ),
    (
        "unpack_prefab",
        "Unpack prefab instance",
        "Turn an instance into plain entities (same ids, names and values, no link to the \
      prefab file any more). Undoable.",
        false,
    ),
    (
        "save_prefab",
        "Write a prefab file",
        "Write a whole prefab document to path (create or replace); every instance of it in the \
      world updates, keeping its overrides. Prefer create_prefab_from_entities + \
      apply_overrides_to_prefab; use this for prefabs built from JSON. Undoable.",
        false,
    ),
    (
        "get_prefab",
        "Read a prefab",
        "A prefab file's document: its entities (prefab-local ids, root first) and nested \
      prefab instances.",
        true,
    ),
    (
        "get_instance",
        "Inspect a prefab instance",
        "An instance (any of its entities) as saved: prefab path, placement, overrides, \
      added/removed components, removed members, plus its entities' ids and names.",
        true,
    ),
    (
        "list_prefabs",
        "List prefabs",
        "Every prefab file in the allowed folders, with how many instances the world has.",
        true,
    ),
];

/// The full catalogue, in the order `tools/list` shows it.
#[must_use]
pub fn tools() -> Vec<Tool> {
    let mut out = vec![
        Tool {
            name: "status",
            title: "Connection status",
            description: "Where the tools operate: a live running LightGo app (with its name, \
                          tick, mode, fps, pause state) or the offline in-memory world (scene \
                          files). Call this first."
                .into(),
            input_schema: object(json!({}), &[]),
            read_only: true,
            action: Action::Status,
        },
        Tool {
            name: "connect",
            title: "Connect to a live app",
            description: "Connect to a running LightGo app (client, editor or headless host) on \
                          this machine. After connecting, every world tool edits the live game. \
                          Fails with a hint if no app is listening."
                .into(),
            input_schema: object(
                json!({
                    "port": {"type": "integer", "minimum": 1, "maximum": 65535,
                             "description": "TCP port on 127.0.0.1 (default 27016 or LIGHTGO_REMOTE_PORT)."},
                    "token": {"type": "string", "description": "Shared token if the app requires one (default: LIGHTGO_REMOTE_TOKEN)."}
                }),
                &[],
            ),
            read_only: false,
            action: Action::Connect,
        },
        Tool {
            name: "disconnect",
            title: "Disconnect",
            description: "Leave the live app and go back to the offline world.".into(),
            input_schema: object(json!({}), &[]),
            read_only: false,
            action: Action::Disconnect,
        },
    ];
    for (op, title, desc, read_only) in COMMAND_TOOLS {
        let mut schema = op_params_schema(op).expect("every listed op has a schema");
        if let Some(obj) = schema.as_object_mut() {
            obj.remove("description");
        }
        let mentions_entity = schema["properties"].get("entity").is_some();
        out.push(Tool {
            name: op,
            title,
            description: format!("{desc}{}", if mentions_entity { ENTITY_NOTE } else { "" }),
            input_schema: schema,
            read_only: *read_only,
            action: Action::Command(op),
        });
    }
    out.extend([
        Tool {
            name: "save_scene",
            title: "Save scene file",
            description: "Write the world (or the entities matching filter) to a scene file. \
                          path is project-relative and must be a .json file inside an allowed \
                          folder (scenes/ or assets/ by default), e.g. \"scenes/arena.json\"."
                .into(),
            input_schema: object(
                json!({
                    "path": {"type": "string", "description": "Project-relative .json path, e.g. \"scenes/arena.json\"."},
                    "filter": filter_schema()
                }),
                &["path"],
            ),
            read_only: false,
            action: Action::SaveScene,
        },
        Tool {
            name: "load_scene",
            title: "Load scene file",
            description: "Load a scene file (project-relative .json inside scenes/ or assets/). \
                          By default its entities are added to the world as one undoable step. \
                          replace=true (offline only) first clears the world and the undo \
                          history, like opening a file."
                .into(),
            input_schema: object(
                json!({
                    "path": {"type": "string", "description": "Project-relative .json path, e.g. \"scenes/arena.json\"."},
                    "replace": {"type": "boolean", "default": false, "description": "Offline only: replace the whole world."},
                    "keep_ids": {"type": "boolean", "default": true, "description": "Keep the file's entity ids (fails if one is taken); false assigns fresh ids."}
                }),
                &["path"],
            ),
            read_only: false,
            action: Action::LoadScene,
        },
        Tool {
            name: "screenshot",
            title: "Screenshot",
            description: "Capture what the live app currently shows, as a PNG image. Live mode \
                          only."
                .into(),
            input_schema: object(json!({}), &[]),
            read_only: true,
            action: Action::Screenshot,
        },
        Tool {
            name: "get_logs",
            title: "Get logs",
            description: "Recent log lines of the live app (last 2000 kept), oldest first. \
                          Filter by minimum level, target prefix (e.g. \"lg_render\") or text. \
                          Use after to get only lines newer than a previous call's next_seq."
                .into(),
            input_schema: object(
                json!({
                    "level": {"type": "string", "enum": ["error", "warn", "info", "debug", "trace"],
                              "description": "Least severe level to include (warn = warnings and errors)."},
                    "target": {"type": "string", "description": "Only targets starting with this, e.g. \"lg_net\"."},
                    "contains": {"type": "string", "description": "Only lines containing this text (case-insensitive)."},
                    "lines": {"type": "integer", "minimum": 1, "maximum": 2000, "default": 100,
                              "description": "At most this many (the most recent)."},
                    "after": {"type": "integer", "minimum": 0, "description": "Only lines with seq greater than this."}
                }),
                &[],
            ),
            read_only: true,
            action: Action::Logs,
        },
        Tool {
            name: "play",
            title: "Play",
            description: "Resume the live app's simulation. In the editor this enters play \
                          mode (the game runs in a copy of the scene) or resumes a paused \
                          play session; stop leaves it."
                .into(),
            input_schema: object(json!({}), &[]),
            read_only: false,
            action: Action::Play,
        },
        Tool {
            name: "pause",
            title: "Pause",
            description: "Pause the live app's simulation (rendering and these tools keep \
                          working). Use step to advance tick by tick."
                .into(),
            input_schema: object(json!({}), &[]),
            read_only: false,
            action: Action::Pause,
        },
        Tool {
            name: "step",
            title: "Step ticks",
            description: "While paused, advance the live simulation by exactly this many ticks \
                          (64 ticks = 1 second at 64 Hz)."
                .into(),
            input_schema: object(
                json!({"ticks": {"type": "integer", "minimum": 1, "maximum": 100000, "default": 1}}),
                &[],
            ),
            read_only: false,
            action: Action::Step,
        },
        Tool {
            name: "stop",
            title: "Stop play mode",
            description: "Leave play mode in the live app, like the editor's Stop button: the \
                          play copy is dropped and the scene is back to exactly how it was \
                          before play (edits made while playing are discarded; the edit \
                          undo history comes back). Calling it while already editing is \
                          fine. Apps without a play mode answer unsupported (the game \
                          client) or just pause (the headless demo host)."
                .into(),
            input_schema: object(json!({}), &[]),
            read_only: false,
            action: Action::Stop,
        },
        Tool {
            name: "get_selection",
            title: "Editor selection",
            description: "The live editor's selected entity ids (the active one last), their \
                          names, and which document is open (the scene, or a prefab in \
                          isolation)."
                .into(),
            input_schema: object(json!({}), &[]),
            read_only: true,
            action: Action::Editor("get_selection"),
        },
        Tool {
            name: "select_entities",
            title: "Select in the editor",
            description: "Set the live editor's selection (what the human sees highlighted; \
                          [] clears it). Use it to show the user what you changed or mean."
                .into(),
            input_schema: object(
                json!({"ids": {"type": "array", "items": {"type": "integer"}, "description": "entity ids, the last becomes the active one"}}),
                &["ids"],
            ),
            read_only: false,
            action: Action::Editor("select"),
        },
        Tool {
            name: "open_prefab",
            title: "Open prefab document",
            description: "Open a prefab file in the live editor in isolation: the editor's \
                          world becomes the prefab's own entities (in prefab space, root \
                          first, own undo history) until close_prefab. Every command (spawn, \
                          set_field, ...) then edits the prefab, not the scene."
                .into(),
            input_schema: object(
                json!({"path": {"type": "string", "description": "e.g. prefabs/pillar.prefab.json"}}),
                &["path"],
            ),
            read_only: false,
            action: Action::Editor("open_prefab"),
        },
        Tool {
            name: "close_prefab",
            title: "Close prefab document",
            description: "Back from the prefab document to the scene. save=true writes the \
                          prefab file first and rebuilds every instance in the scene (one \
                          scene undo step); save=false drops unsaved prefab edits."
                .into(),
            input_schema: object(json!({"save": {"type": "boolean", "default": false}}), &[]),
            read_only: false,
            action: Action::Editor("close_prefab"),
        },
        Tool {
            name: "execute_command",
            title: "Execute command",
            description: format!(
                "Run any LightGo Command API command given as JSON, for anything the other \
                 tools do not cover. The command is an object with \"op\" and that op's \
                 fields; the tool of the same name documents them. ops: {}.",
                OPS.join(", ")
            ),
            input_schema: object(
                json!({"command": {
                    "type": "object",
                    "required": ["op"],
                    "properties": {"op": {"type": "string", "enum": OPS}},
                    "description": "e.g. {\"op\": \"get_field\", \"entity\": \"Crate\", \"component\": \"Transform\", \"path\": \"translation\"}"
                }}),
                &["command"],
            ),
            read_only: false,
            action: Action::ExecuteCommand,
        },
        Tool {
            name: "get_game_data",
            title: "Get game data",
            description: "Read one of the game's rule files with its JSON Schema: kind \
                          \"weapons\" (weapons.json: every weapon's damage, fire rate, \
                          spread/recoil, projectile, ammo, sound) or \"mode\" (mode.json: score \
                          limit, time limit, warmup, respawn delay, teams). Works without a live \
                          app. A missing file shows the engine defaults."
                .into(),
            input_schema: object(
                json!({
                    "kind": {"type": "string", "enum": ["weapons", "mode"]},
                    "file": {"type": "string", "description": "Project-relative path; default: <root>/weapons.json or games/*/weapons.json (same for mode.json)."}
                }),
                &["kind"],
            ),
            read_only: true,
            action: Action::GetGameData,
        },
        Tool {
            name: "set_game_data",
            title: "Set game data",
            description: "Replace one of the game's rule files (kind \"weapons\" or \"mode\") \
                          with `data`, the whole file as JSON (start from get_game_data's \
                          data). Checked with the engine's own parser first (types, ranges, \
                          weapon count 1..=7, positive fire rates); nothing is written if it \
                          fails. The server uses it from its next start."
                .into(),
            input_schema: object(
                json!({
                    "kind": {"type": "string", "enum": ["weapons", "mode"]},
                    "data": {"type": "object"},
                    "file": {"type": "string", "description": "Project-relative path (see get_game_data)."}
                }),
                &["kind", "data"],
            ),
            read_only: false,
            action: Action::SetGameData,
        },
        Tool {
            name: "package_game",
            title: "Package game",
            description: "Build the game for players (like `lightgo package`): release build \
                          without the editor, plus the data files its scenes use, written to \
                          <project>/<out>/<Game>/ with a README, default settings.json and \
                          license notices. Takes minutes, so it starts a background job and \
                          returns {job} at once: then call package_status {job, wait_secs: 30} \
                          until state is \"done\" (folder, files, warnings about missing \
                          files) or \"failed\" (error). Works without a live app; one job at \
                          a time."
                .into(),
            input_schema: object(
                json!({
                    "target": {"type": "string", "enum": ["linux", "windows"], "description": "Default: this machine's OS. Another OS needs a cross toolchain (the error says what is missing)."},
                    "server": {"type": "boolean", "description": "Also build the headless dedicated server (default false)."},
                    "all_assets": {"type": "boolean", "description": "Ship every file of assets/, scenes/, prefabs/ instead of only the referenced ones (default false)."},
                    "archive": {"type": "string", "enum": ["none", "zip", "tar.gz"], "description": "Also write an archive of the folder (default none)."},
                    "out": {"type": "string", "description": "Output folder inside the project (default \"dist\")."}
                }),
                &[],
            ),
            read_only: false,
            action: Action::PackageGame,
        },
        Tool {
            name: "package_status",
            title: "Packaging status",
            description: "The state of a package_game job: step, seconds, the newest build \
                          lines, warnings, and when done the folder, size and files (or the \
                          error). wait_secs (0..50) waits that long for the job to finish \
                          before answering."
                .into(),
            input_schema: object(
                json!({
                    "job": {"type": "integer", "description": "From package_game; default: the latest job."},
                    "wait_secs": {"type": "number", "description": "Wait up to this long (max 50) for the job to finish."}
                }),
                &[],
            ),
            read_only: true,
            action: Action::PackageStatus,
        },
    ]);
    out
}
