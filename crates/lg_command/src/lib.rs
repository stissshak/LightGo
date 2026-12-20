//! LightGo Command API: the one way tools change a world.
//!
//! The editor (egui, later) and the LLM interface (an MCP server) are two *front-ends*
//! over this crate. Both send [`Command`]s, plain serde data such as
//!
//! ```json
//! {"op": "set_field", "entity": "Crate", "component": "Transform",
//!  "path": "translation.y", "value": 2.5}
//! ```
//!
//! and get a [`Response`] or a [`CommandError`] whose message says how to fix the call.
//! Because commands are data, the same thing can be typed by an LLM, produced by a
//! button, stored in the undo stack, sent over a socket or replayed from a log.
//!
//! - [`identity`]: stable [`EntityId`]s and unique [`Name`]s (raw `lg_ecs::Entity`
//!   handles are meaningless outside the process and change on undo/reload).
//! - [`execute`]: run one command (all-or-nothing). [`History`]: the same with
//!   undo/redo (each mutation records its inverse command) and [`ChangeEvent`]s.
//! - [`scene`]: JSON scene files with a format version and migrations; loading = a batch
//!   of spawns.
//! - [`multi`]: several entities at once (top-level selection, copies with overrides,
//!   group transforms around a pivot): `duplicate`, `transform_entities`, the editor's
//!   multi-select.
//! - [`prefab`]: prefab files, instances with overrides, nested prefabs, refresh on edit.
//!   [`ScenePaths`] confines file access by tools to allowed project folders.
//! - [`schema`]: JSON Schema of every command (tool input schemas for the MCP server).
//! - [`catalog`]: every registered type with its schema and example values (read-only).
//! - [`History::execute_value`]: the JSON-in/JSON-out entry point used by tools.
//!
//! Component types come from the world's [`TypeRegistry`](lg_reflect::TypeRegistry)
//! (see `lg_reflect`); register yours (and `lg_engine::reflect::register_types`) first.
//!
//! Why a separate crate and not part of `lg_reflect`? Reflection is about *types* and is
//! useful on its own (netcode snapshots, debug views). Commands add *policy*: identity,
//! name uniqueness, undo, events, scene format. Keeping them apart keeps `lg_reflect`
//! small and lets the policy evolve with the editor without touching the type layer.
//!
//! ```
//! use lg_command::History;
//! use lg_ecs::World;
//! use serde_json::json;
//!
//! let mut world = World::new();
//! lg_engine::reflect::register_world_types(&mut world); // Transform, StaticMesh, ...
//! let mut history = History::new();
//! let spawned = history
//!     .execute_value(&mut world, &json!({"op": "spawn", "name": "Crate",
//!         "components": {"Transform": {"translation": [0, 0.5, 0]}}}))
//!     .unwrap();
//! assert_eq!(spawned["name"], "Crate");
//! history
//!     .execute_value(&mut world, &json!({"op": "set_field", "entity": "Crate",
//!         "component": "Transform", "path": "translation.y", "value": 2.5}))
//!     .unwrap();
//! history.execute_value(&mut world, &json!({"op": "undo"})).unwrap();
//! let y = history
//!     .execute_value(&mut world, &json!({"op": "get_field", "entity": "Crate",
//!         "component": "Transform", "path": "translation.y"}))
//!     .unwrap();
//! assert_eq!(y["value"], 0.5);
//! ```
//!
//! Walkthrough: `docs/learn/09-reflection-and-commands.md`. Try it:
//! `cargo run -p lg_command --example cli`.

pub mod catalog;
mod command;
mod error;
mod event;
mod exec;
mod history;
pub mod identity;
pub mod multi;
pub mod prefab;
pub mod scene;
pub mod schema;

#[cfg(test)]
mod prefab_tests;
#[cfg(test)]
mod tests;

pub use command::{
    Command, CompareOp, ComponentTypeInfo, EntityFilter, EntityInfo, EntityRef, FieldCondition,
    MemberInfo, Outcome, PrefabInfo, ResourceInfo, Response,
};
pub use error::CommandError;
pub use event::ChangeEvent;
pub use exec::{execute, execute_with_events};
pub use history::History;
pub use identity::{EntityId, Name};
pub use prefab::{InstanceRecord, Prefab, PrefabInstance, PrefabLibrary, PrefabMember};
pub use scene::{MeshLibraries, Scene, SceneEntity, ScenePaths, load_scene, save_scene};
