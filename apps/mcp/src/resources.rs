//! MCP *resources* (documents the client can read) and *prompts* (ready-made task
//! templates the user can pick), next to the tools.
//!
//! - A **resource** is addressed by a URI. `resources/list` shows what exists,
//!   `resources/read {uri}` returns the text. Clients typically let the user attach one to
//!   the conversation, and a model that was told about it (see `INSTRUCTIONS`) can read it
//!   itself. Ours: the LLM operating manual, the level-building cheat sheet, and the type
//!   catalog (generated at read time from the registry the tools work on, so it is never
//!   out of date).
//! - A **prompt** is a named message template with arguments: `prompts/get {name,
//!   arguments}` returns the messages to start a conversation with. Claude Code shows them
//!   as slash commands (`/mcp__lightgo__build_level`).
//!
//! The markdown files live in `docs/llm/` and are compiled in with `include_str!`, so the
//! binary serves exactly the docs of the commit it was built from.

use serde_json::{Value, json};

/// The operating manual (`docs/llm/mcp-guide.md`).
pub const GUIDE: &str = include_str!("../../../docs/llm/mcp-guide.md");
/// World numbers and level-building rules (`docs/llm/level-conventions.md`).
pub const LEVEL_CONVENTIONS: &str = include_str!("../../../docs/llm/level-conventions.md");

pub const GUIDE_URI: &str = "lightgo://guide";
pub const CATALOG_URI: &str = "lightgo://catalog";
pub const CONVENTIONS_URI: &str = "lightgo://level-conventions";

/// The `resources/list` result.
#[must_use]
pub fn list() -> Value {
    json!({"resources": [
        {
            "uri": GUIDE_URI,
            "name": "guide",
            "title": "LightGo MCP operating manual",
            "description": "Read first: mental model (entities, components, resources, ids vs \
                            names, live vs offline, undo), world conventions, level-building \
                            rules, step-by-step recipes with exact tool calls, troubleshooting.",
            "mimeType": "text/markdown",
            "size": GUIDE.len(),
        },
        {
            "uri": CONVENTIONS_URI,
            "name": "level-conventions",
            "title": "Level conventions (numbers and rules)",
            "description": "Short cheat sheet: units and axes, player size, step/jump/gap \
                            limits computed from MoveConfig defaults, mesh names, the rules \
                            a playable level must follow.",
            "mimeType": "text/markdown",
            "size": LEVEL_CONVENTIONS.len(),
        },
        {
            "uri": CATALOG_URI,
            "name": "catalog",
            "title": "Component and resource catalog",
            "description": "Every component and resource type the current world (live app or \
                            offline) knows, with docs, JSON Schema, a minimal example value \
                            and the complete default value; plus the loaded mesh names.",
            "mimeType": "application/json",
        },
    ]})
}

/// A static resource's text, if `uri` names one.
#[must_use]
pub fn static_text(uri: &str) -> Option<&'static str> {
    match uri {
        GUIDE_URI => Some(GUIDE),
        CONVENTIONS_URI => Some(LEVEL_CONVENTIONS),
        _ => None,
    }
}

/// One `resources/read` content block.
#[must_use]
pub fn contents(uri: &str, mime: &str, text: String) -> Value {
    json!({"contents": [{"uri": uri, "mimeType": mime, "text": text}]})
}

/// A prompt: name, description, arguments `(name, description, required)`.
struct Prompt {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    arguments: &'static [(&'static str, &'static str, bool)],
}

const PROMPTS: &[Prompt] = &[
    Prompt {
        name: "build_level",
        title: "Build a level",
        description: "Build a playable level from a description (offline or in the live \
                      client), verify it and save it as a scene file.",
        arguments: &[(
            "description",
            "What to build, e.g. \"a 20 x 20 m arena with a raised platform reachable by stairs\".",
            true,
        )],
    },
    Prompt {
        name: "inspect_and_fix",
        title: "Inspect and fix a problem",
        description: "Investigate a problem in the world (logs, entities, screenshot), make \
                      the smallest fix and verify it.",
        arguments: &[(
            "problem",
            "What is wrong, e.g. \"I fall through the new platform\".",
            true,
        )],
    },
    Prompt {
        name: "tour_level",
        title: "Tour the level",
        description: "Describe the current level and check it against the level rules, \
                      without changing anything.",
        arguments: &[],
    },
];

/// The `prompts/list` result.
#[must_use]
pub fn prompts_list() -> Value {
    let prompts: Vec<Value> = PROMPTS
        .iter()
        .map(|p| {
            let args: Vec<Value> = p
                .arguments
                .iter()
                .map(|(n, d, r)| json!({"name": n, "description": d, "required": r}))
                .collect();
            json!({"name": p.name, "title": p.title, "description": p.description, "arguments": args})
        })
        .collect();
    json!({"prompts": prompts})
}

/// The `prompts/get` result, or an error message (unknown prompt, missing argument).
///
/// # Errors
/// If the prompt does not exist or a required argument is missing or not a string.
pub fn prompt_get(name: &str, args: &Value) -> Result<Value, String> {
    let prompt = PROMPTS.iter().find(|p| p.name == name).ok_or_else(|| {
        let names: Vec<&str> = PROMPTS.iter().map(|p| p.name).collect();
        format!("unknown prompt {name:?}; prompts: {}", names.join(", "))
    })?;
    let get = |arg: &str| -> Result<String, String> {
        match args.get(arg).and_then(Value::as_str).map(str::trim) {
            Some(s) if !s.is_empty() => Ok(s.to_owned()),
            _ => Err(format!("prompt {name:?} needs the string argument {arg:?}")),
        }
    };
    let (text, embed_conventions) = match name {
        "build_level" => (build_level(&get("description")?), true),
        "inspect_and_fix" => (inspect_and_fix(&get("problem")?), false),
        _ => (TOUR_LEVEL.to_owned(), true),
    };
    let mut messages = vec![json!({"role": "user", "content": {"type": "text", "text": text}})];
    if embed_conventions {
        // The numbers the model must respect, inline: no extra read round trip.
        messages.push(
            json!({"role": "user", "content": {"type": "resource", "resource": {
            "uri": CONVENTIONS_URI, "mimeType": "text/markdown", "text": LEVEL_CONVENTIONS}}}),
        );
    }
    Ok(json!({"description": prompt.description, "messages": messages}))
}

fn build_level(description: &str) -> String {
    format!(
        "Build this level in LightGo with the lightgo tools: {description}

Work like this (details and exact tool-call JSON: resource lightgo://guide, section \
\"Recipes\"; numbers and rules: lightgo://level-conventions, attached below):

1. Call `status`. Live (the game client with --remote): edits appear in the game at once. \
Offline: you edit an in-memory world and must save_scene at the end. Use only mesh names \
that `status` lists (live), or the names in the conventions (offline).
2. Plan before calling tools: write down every box as min/max corners in meters. Check: \
floor top at y = 0 covering the play area, everything inside x/z -20..20, the spawn area \
(radius 5 m around the origin, y 0..2) clear, steps at most 0.45 m high, jumps at most \
1.0 m up and 5.2 m across (design for 0.9 m and 4 m).
3. Create each group of boxes with one `batch` (all-or-nothing, one undo). Every solid \
piece gets Transform (translation = box center, scale = box size), StaticMesh and \
BoxCollider {{}} (the default unit-cube collider then matches the scaled unit-cube mesh). \
Give pieces readable unique names.
4. Verify: `list_entities` (counts and names), `get_entity` on a few pieces; live: \
`screenshot` and `get_logs` {{\"level\": \"warn\"}}.
5. Save with `save_scene` {{\"path\": \"scenes/<short_name>.json\"}} and tell the user how \
to play it: LIGHTGO_LEVEL=scenes/<short_name>.json cargo run --release -p client

If a call fails, read the error: it says what is wrong and what would be valid. Use \
`undo` to revert a bad step."
    )
}

fn inspect_and_fix(problem: &str) -> String {
    format!(
        "Problem reported in the LightGo world: {problem}

Investigate before changing anything (manual: resource lightgo://guide, section \
\"Troubleshooting\"):

1. `status`: live or offline? Online client = read-only (you can look, not edit).
2. Evidence: live: `get_logs` {{\"level\": \"warn\"}} and `screenshot`; always: \
`list_entities` with a filter (name_contains, with/without components, where conditions) \
and `get_entity` on the suspects. Compare Transform, BoxCollider and StaticMesh: a piece \
without BoxCollider is walk-through, a collider that does not match the scaled mesh blocks \
air or lets you sink, a piece without StaticMesh is invisible.
3. State the cause in one sentence, then make the smallest edit that fixes it (prefer \
set_field / set_component over despawn + spawn; use batch for multi-step fixes).
4. Verify the fix the same way you found the problem. If it made things worse, `undo`.
5. Report: cause, what you changed (entity names and values), how you verified it."
    )
}

const TOUR_LEVEL: &str = "Give me a tour of the current LightGo level without changing anything \
(read-only tools only).

1. `status` (live or offline, loaded meshes), then `list_entities` {\"include_values\": true}.
2. Group the pieces (floor, walls, platforms, stairs, crates, other) and compute each \
piece's world box from Transform and BoxCollider: center = translation + center * scale, \
half size = half_extents * scale (no rotation in our levels; with rotation the collider is \
the axis-aligned box around it).
3. Describe the layout: size of the play area, notable structures and where they are \
(use compass words: -Z is north/forward at yaw 0, +X is east), heights, and how a player \
gets onto each raised area (stairs, jump, unreachable).
4. Check the level rules (attached below) and list every violation with the entity name: \
floor top not at y = 0, pieces outside -20..20, blocked spawn area, steps higher than \
0.45 m, gaps wider than 5.2 m, ledges higher than 1.0 m without stairs, colliders that do \
not match the mesh, missing BoxCollider or StaticMesh.
5. Live: take a `screenshot` and describe what the player sees.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docs_are_embedded_and_reference_each_other() {
        assert!(GUIDE.contains(CONVENTIONS_URI) && GUIDE.contains(CATALOG_URI));
        assert!(LEVEL_CONVENTIONS.contains("0.45"));
        for uri in [GUIDE_URI, CONVENTIONS_URI] {
            assert!(static_text(uri).is_some());
        }
        assert!(static_text(CATALOG_URI).is_none(), "generated, not static");
    }
}
