//! [`ChangeEvent`]: what a command changed, so a UI (editor panels, an MCP client
//! watching the scene) can refresh just that, instead of re-reading the whole world.
//!
//! Events are produced by the command layer, not by the ECS: changes made directly by
//! game systems (movement every tick) do not show up here. That is deliberate: an
//! inspector polls live values anyway; events are about *edits*.

use serde::Serialize;

/// One change made by a command (also by undo/redo, which are commands too).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ChangeEvent {
    EntitySpawned { id: u64 },
    EntityDespawned { id: u64 },
    EntityRenamed { id: u64, name: Option<String> },
    ComponentAdded { id: u64, component: String },
    ComponentChanged { id: u64, component: String },
    ComponentRemoved { id: u64, component: String },
    ResourceChanged { resource: String },
}
