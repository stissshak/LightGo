//! [`History`]: the undo/redo stacks (and the event queue) around [`execute`](crate::execute).
//!
//! ```text
//! execute(cmd)  -> run cmd,      push its inverse on `undo`, clear `redo`
//! undo()        -> pop `undo`,   run it, push *its* inverse on `redo`
//! redo()        -> pop `redo`,   run it, push its inverse on `undo`
//! ```
//!
//! A new edit clears `redo` because the redo steps were computed against a world state
//! that no longer exists after the new edit (that is what every editor does).
//!
//! ## Merging continuous edits (one drag = one undo step)
//!
//! Dragging a number in the editor's inspector, or a gizmo handle, changes the value every
//! frame: 60 `set_field`s per second. Undo should revert the whole drag at once, not one
//! frame of it. [`History::execute_merge`] does that: if the newest undo step is an *open*
//! edit of the same thing (same entity, component and field path), the new command is
//! applied but no new step is pushed. The open step keeps its original revert command,
//! which holds the value from *before the drag* (the inverse of the first frame), so one
//! undo jumps all the way back. [`History::end_merge`] closes the open step (the editor
//! calls it when the mouse button is released); the next edit starts a fresh step.
//!
//! ```text
//! drag frame 1: set x=1.1  -> push step {revert: x=1.0, open}
//! drag frame 2: set x=1.4  -> same field, step open: keep {revert: x=1.0}
//! drag frame 3: set x=2.0  -> same field, step open: keep {revert: x=1.0}
//! mouse up:     end_merge  -> step closed
//! undo                      -> x=1.0
//! ```
//!
//! Anything else that pushes a step (any `execute`, an MCP command arriving between two
//! drag frames) and undo/redo close the open step first, so a merge can never swallow an
//! unrelated change.

use lg_ecs::World;
use lg_reflect::{ReflectWorldExt, path, rotation};
use serde::Deserialize;

use crate::command::{Command, Response};
use crate::error::CommandError;
use crate::event::ChangeEvent;
use crate::exec::apply;

/// One undoable step: the command that reverts it, and the op name for display.
#[derive(Debug, Clone)]
struct Step {
    op: &'static str,
    revert: Command,
    /// Still accepting merges from [`History::execute_merge`] (see the module docs).
    open: bool,
}

impl Step {
    fn closed(op: &'static str, revert: Command) -> Self {
        Self {
            op,
            revert,
            open: false,
        }
    }
}

/// Do two revert commands restore the same thing? Only then may the second edit be merged
/// into the first's undo step: keeping the first revert must undo the second edit too.
fn same_target(a: &Command, b: &Command) -> bool {
    match (a, b) {
        (
            Command::SetField {
                entity: e1,
                component: c1,
                path: p1,
                ..
            },
            Command::SetField {
                entity: e2,
                component: c2,
                path: p2,
                ..
            },
        ) => e1 == e2 && c1 == c2 && p1 == p2,
        // A set_component revert holds the *whole* old component, so it restores any
        // sequence of patches of that component.
        (
            Command::SetComponent {
                entity: e1,
                component: c1,
                ..
            },
            Command::SetComponent {
                entity: e2,
                component: c2,
                ..
            },
        ) => e1 == e2 && c1 == c2,
        (
            Command::SetResource {
                resource: r1,
                path: p1,
                ..
            },
            Command::SetResource {
                resource: r2,
                path: p2,
                ..
            },
        ) => r1 == r2 && p1 == p2,
        // A multi-selection drag: one batch of per-entity edits every frame. Same
        // entities, same fields, same order: the first batch's revert restores them all.
        (Command::Batch { commands: a }, Command::Batch { commands: b }) => {
            !a.is_empty() && a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_target(x, y))
        }
        _ => false,
    }
}

/// Can this revert command be the open step of a merge? Single-field edits, and batches
/// made only of them (a group drag).
fn mergeable(revert: &Command) -> bool {
    match revert {
        Command::SetField { .. } | Command::SetComponent { .. } | Command::SetResource { .. } => {
            true
        }
        Command::Batch { commands } => !commands.is_empty() && commands.iter().all(mergeable),
        _ => false,
    }
}

/// Undo/redo history plus pending change events. Owned by whoever drives the world
/// through commands (the editor, the MCP server); one per world.
#[derive(Debug, Default)]
pub struct History {
    undo: Vec<Step>,
    redo: Vec<Step>,
    events: Vec<ChangeEvent>,
}

impl History {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Run any command, including `undo` / `redo`. Mutations become one undo step each
    /// (a `batch` too). Queries leave the history alone.
    ///
    /// # Errors
    /// If the command fails (then the world and the history are unchanged).
    pub fn execute(&mut self, world: &mut World, cmd: &Command) -> Result<Response, CommandError> {
        self.execute_checked(world, cmd, &mut |_| Ok(()))
    }

    /// Like [`History::execute`], plus an app-specific check of the *result*.
    ///
    /// The command layer only knows types: it accepts any string for a `StaticMesh`'s mesh
    /// name, because which meshes exist is the renderer's business. So the app passes
    /// `check`, which looks at the world *after* a mutation; if it returns `Err(reason)`
    /// the mutation is reverted (with its own inverse, the same one undo would use) and
    /// the call fails with [`CommandError::Rejected`]. The history is left exactly as
    /// before (the redo stack too), so a rejected edit leaves no trace.
    ///
    /// `check` is not called for queries, nor for `undo`/`redo`: those restore states
    /// that were already accepted.
    ///
    /// # Errors
    /// If the command fails or `check` rejects it (then the world and history are
    /// unchanged).
    pub fn execute_checked(
        &mut self,
        world: &mut World,
        cmd: &Command,
        check: &mut dyn FnMut(&World) -> Result<(), String>,
    ) -> Result<Response, CommandError> {
        self.run(world, cmd, check, false)
    }

    /// Like [`History::execute_checked`], but a continuous edit: if the newest undo step is
    /// an open edit of the same field (or component, or resource field), this command
    /// joins it instead of pushing a new step. See "Merging continuous edits" in the
    /// module docs. Call [`History::end_merge`] when the gesture ends.
    ///
    /// Only `set_field`, `set_component`, `set_resource` and batches of them (a group
    /// drag: the same edits of the same entities every frame) merge; any other command
    /// behaves exactly like `execute_checked`.
    ///
    /// # Errors
    /// See [`History::execute_checked`].
    pub fn execute_merge(
        &mut self,
        world: &mut World,
        cmd: &Command,
        check: &mut dyn FnMut(&World) -> Result<(), String>,
    ) -> Result<Response, CommandError> {
        self.run(world, cmd, check, true)
    }

    /// Close the open merge step (if any): the next [`History::execute_merge`] starts a new
    /// undo step. Cheap; the editor calls it whenever no drag is in progress.
    pub fn end_merge(&mut self) {
        if let Some(top) = self.undo.last_mut() {
            top.open = false;
        }
    }

    /// Abort the gesture in progress: revert the open merge step (the world goes back to
    /// the value from before the drag) and drop it, so it leaves no undo entry. Nothing
    /// happens if no step is open. The editor calls it when Escape is pressed mid-drag.
    ///
    /// Why not just `undo`? Undo would push the drag onto the *redo* stack, so Ctrl+Y
    /// would bring back a drag the user explicitly cancelled. (The redo stack the drag's
    /// first frame cleared stays cleared: any edit clears it, cancelled or not.)
    ///
    /// Returns whether a step was cancelled.
    ///
    /// # Errors
    /// If the revert fails (game code removed the entity mid-drag); the step is dropped
    /// anyway, like [`History::undo`] does.
    pub fn cancel_merge(&mut self, world: &mut World) -> Result<bool, CommandError> {
        if !self.is_merging() {
            return Ok(false);
        }
        let Some(step) = self.undo.pop() else {
            return Ok(false);
        };
        let applied = apply(world, &step.revert)?;
        self.events.extend(applied.events);
        Ok(true)
    }

    /// Is the newest undo step still open for merging (a drag in progress)?
    #[must_use]
    pub fn is_merging(&self) -> bool {
        self.undo.last().is_some_and(|s| s.open)
    }

    fn run(
        &mut self,
        world: &mut World,
        cmd: &Command,
        check: &mut dyn FnMut(&World) -> Result<(), String>,
        merge: bool,
    ) -> Result<Response, CommandError> {
        match cmd {
            Command::Undo => self.undo(world),
            Command::Redo => self.redo(world),
            _ => {
                let applied = apply(world, cmd)?;
                if let Some(inverse) = &applied.inverse {
                    if let Err(reason) = check(world) {
                        // Put the world back. The inverse of a just-applied command always
                        // applies (it is computed from the state it restores); if it did
                        // not, we still report the rejection, plus that failure.
                        return Err(match apply(world, inverse) {
                            Ok(_) => CommandError::Rejected {
                                op: cmd.op(),
                                reason,
                            },
                            Err(e) => CommandError::Rejected {
                                op: cmd.op(),
                                reason: format!("{reason} (and the rollback failed: {e})"),
                            },
                        });
                    }
                }
                if let Some(revert) = applied.inverse {
                    let mergeable = mergeable(&revert);
                    let joins_open_step = merge
                        && mergeable
                        && self
                            .undo
                            .last()
                            .is_some_and(|top| top.open && same_target(&top.revert, &revert));
                    if !joins_open_step {
                        // A new step: whatever was open is finished now.
                        self.end_merge();
                        self.undo.push(Step {
                            op: cmd.op(),
                            revert,
                            open: merge && mergeable,
                        });
                    }
                    // Joining: the open step keeps its first revert (the value from before
                    // the gesture); this command's inverse is dropped on purpose.
                    self.redo.clear();
                }
                self.events.extend(applied.events);
                Ok(applied.response)
            }
        }
    }

    /// Parse a JSON command, run it, and return the JSON reply (pretty-printed): the
    /// response, or `{"error": {"kind", "message"}}`. The one-call entry point for text
    /// front-ends (the CLI example, an MCP server).
    ///
    /// Field order is declaration order (`translation, rotation, scale`; `x, y, z`): the
    /// workspace enables serde_json's `preserve_order`, so even `serde_json::Value` keeps
    /// it. See [`History::execute_value`] for the structured variant used by tools.
    pub fn execute_json(&mut self, world: &mut World, text: &str) -> String {
        let result = Command::from_json(text).and_then(|cmd| self.execute(world, &cmd));
        let json = match result {
            Ok(response) => serde_json::to_string_pretty(&response),
            Err(e) => serde_json::to_string_pretty(&e),
        };
        json.unwrap_or_default()
    }

    /// The structured entry point for tools (the remote endpoint, the MCP server): take
    /// a command as a JSON value, run it, and return the response as a JSON value.
    ///
    /// Compared to [`History::execute_json`] the output is meant for tools: every `Quat`
    /// in entity values (and in `get_field` results) gets a read-only
    /// `"euler_deg": [yaw, pitch, roll]` helper (see `lg_reflect::rotation`), because
    /// nobody can read a rotation from `x, y, z, w`. Input accepts and ignores it, so a
    /// value read here can be sent back unchanged. Scene exports stay clean (files must
    /// not carry derived data).
    ///
    /// # Errors
    /// If the JSON is not a valid command or the command fails (nothing changed).
    pub fn execute_value(
        &mut self,
        world: &mut World,
        json: &serde_json::Value,
    ) -> Result<serde_json::Value, CommandError> {
        self.execute_value_checked(world, json, &mut |_| Ok(()))
    }

    /// [`History::execute_value`] with a result check (see [`History::execute_checked`]).
    ///
    /// # Errors
    /// If the JSON is not a valid command, the command fails, or `check` rejects it.
    pub fn execute_value_checked(
        &mut self,
        world: &mut World,
        json: &serde_json::Value,
        check: &mut dyn FnMut(&World) -> Result<(), String>,
    ) -> Result<serde_json::Value, CommandError> {
        let cmd: Command =
            Command::deserialize(json).map_err(|e| CommandError::InvalidCommand(e.to_string()))?;
        let mut response = self.execute_checked(world, &cmd, check)?;
        add_euler_helpers(world, &cmd, &mut response);
        // Serializing our own types cannot fail (no non-string map keys, no I/O).
        Ok(serde_json::to_value(&response).unwrap_or(serde_json::Value::Null))
    }

    /// Revert the last step.
    ///
    /// If the revert fails (game code changed the world underneath, e.g. despawned the
    /// edited entity), the step is dropped and the error returned, so the history never
    /// gets stuck on an impossible step.
    ///
    /// # Errors
    /// `NothingToUndo`, or the revert's own error.
    pub fn undo(&mut self, world: &mut World) -> Result<Response, CommandError> {
        self.end_merge();
        let step = self.undo.pop().ok_or(CommandError::NothingToUndo)?;
        let applied = apply(world, &step.revert)?;
        self.events.extend(applied.events);
        if let Some(revert) = applied.inverse {
            self.redo.push(Step::closed(step.op, revert));
        }
        Ok(Response::Undone {
            op: step.op.to_owned(),
        })
    }

    /// Re-apply the last undone step.
    ///
    /// # Errors
    /// `NothingToRedo`, or the step's own error (the step is then dropped).
    pub fn redo(&mut self, world: &mut World) -> Result<Response, CommandError> {
        self.end_merge();
        let step = self.redo.pop().ok_or(CommandError::NothingToRedo)?;
        let applied = apply(world, &step.revert)?;
        self.events.extend(applied.events);
        if let Some(revert) = applied.inverse {
            self.undo.push(Step::closed(step.op, revert));
        }
        Ok(Response::Redone {
            op: step.op.to_owned(),
        })
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Op names of the undo stack, oldest first (for an editor's history panel).
    pub fn undo_labels(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.undo.iter().map(|s| s.op)
    }

    /// Take the change events produced since the last call.
    pub fn drain_events(&mut self) -> Vec<ChangeEvent> {
        std::mem::take(&mut self.events)
    }

    /// Forget all steps (e.g. after loading a new level).
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }
}

/// See [`History::execute_value`].
fn add_euler_helpers(world: &World, cmd: &Command, response: &mut Response) {
    let Some(reg) = world.registry() else {
        return;
    };
    let annotate_values = |values: &mut lg_reflect::Map| {
        let names: Vec<String> = values.keys().map(str::to_owned).collect();
        for name in names {
            if let (Some(r), Some(v)) = (reg.get(&name), values.get_mut(&name)) {
                rotation::add_euler_helpers(r.schema(), v);
            }
        }
    };
    match (cmd, response) {
        (_, Response::Entity { entity }) => {
            if let Some(values) = entity.values.as_mut() {
                annotate_values(values);
            }
        }
        (_, Response::Entities { entities, .. }) => {
            for values in entities.iter_mut().filter_map(|e| e.values.as_mut()) {
                annotate_values(values);
            }
        }
        (
            Command::GetField {
                component, path: p, ..
            },
            Response::Value { value },
        ) => {
            // (No `if let .. && let ..` chains: they need Rust 1.88, our MSRV is 1.87.)
            let schema = reg
                .get(component)
                .and_then(|r| path::schema_at(r.schema(), p).ok().map(|(s, _)| s.clone()));
            if let Some(schema) = schema {
                rotation::add_euler_helpers(&schema, value);
            }
        }
        _ => {}
    }
}
