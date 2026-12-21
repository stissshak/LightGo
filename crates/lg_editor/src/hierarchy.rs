//! The Hierarchy panel: every entity by name, with search, selection, inline rename,
//! duplicate and delete. Like the inspector it only *reads* the World and returns
//! actions; every change is a command (`main.rs` runs it through the shared history).
//!
//! The list is rebuilt from the World every frame. That is the immediate-mode way, and it
//! is what makes the panel "refresh on any change regardless of source": an entity an LLM
//! spawned through MCP shows up in the very next frame, with no event wiring. (Change
//! events are still used, for things that need *memory*, like dropping a selection whose
//! entity was deleted; see `main.rs`.)

use std::collections::HashSet;

use lg_command::{Command, EntityId, EntityRef, Name};
use lg_ecs::World;
use lg_math::{Transform, Vec3};
use lg_reflect::{Map, Reflect, Value};

use crate::selection::{ClickMode, Selection};

/// One row of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: u64,
    pub name: Option<String>,
}

impl Row {
    #[must_use]
    pub fn label(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| format!("(unnamed #{})", self.id))
    }
}

/// The entities to list: those matching `search` (case-insensitive substring of the name,
/// or the id), sorted by name (unnamed last), then id.
#[must_use]
pub fn rows(world: &World, search: &str) -> Vec<Row> {
    let needle = search.trim().to_lowercase();
    let mut rows: Vec<Row> = world
        .query_ref::<(&EntityId, Option<&Name>)>()
        .map(|(id, name)| Row {
            id: id.0,
            name: name.map(|n| n.0.clone()),
        })
        .filter(|r| {
            needle.is_empty()
                || r.label().to_lowercase().contains(&needle)
                || r.id.to_string() == needle
        })
        .collect();
    rows.sort_by(|a, b| {
        (
            a.name.is_none(),
            a.name.as_deref().map(str::to_lowercase),
            a.id,
        )
            .cmp(&(
                b.name.is_none(),
                b.name.as_deref().map(str::to_lowercase),
                b.id,
            ))
    });
    rows
}

/// `base` if free, else `base_2`, `base_3`, ... (see `lg_command::multi::unique_name`;
/// the command layer owns it because `duplicate` names copies the same way).
#[must_use]
pub fn unique_name(base: &str, taken: &HashSet<String>) -> String {
    lg_command::multi::unique_name(base, taken)
}

/// All names in use.
#[must_use]
pub fn taken_names(world: &World) -> HashSet<String> {
    lg_command::identity::all_names(world).into_iter().collect()
}

/// Ctrl+D: a `duplicate` of `ids` moved 1 m along +X, so the copies are visible next
/// to the originals (and clickable). Prefab instances keep their overrides (the
/// command layer copies the instance record, see `lg_command::multi`).
#[must_use]
pub fn duplicate_command(ids: &[u64]) -> Command {
    Command::Duplicate {
        entities: ids.iter().map(|id| EntityRef::Id(*id)).collect(),
        offset: Some(Vec3::X.to_value()),
    }
}

/// Rename `ids` to `base`, `base_2`, `base_3`, ... in one batch (one undo step). Names
/// are picked against every name in the world *except* the renamed entities' own, so
/// renaming `crate`, `crate_2` to `crate` gives them back their names. To avoid two
/// entities briefly wanting the same name inside the batch, the entities first lose
/// their names, then get the new ones. (Instance roots rename their members along:
/// `pillar_1/cap` follows `pillar_1`; members of a renamed root are left to it.)
#[must_use]
pub fn group_rename_command(world: &World, ids: &[u64], base: &str) -> Option<Command> {
    let base = base.trim();
    if base.is_empty() || ids.is_empty() {
        return None;
    }
    let own: HashSet<String> = ids
        .iter()
        .filter_map(|id| lg_command::identity::find_by_id(world, *id))
        .filter_map(|e| lg_command::identity::name_of(world, e))
        .collect();
    let mut taken: HashSet<String> = taken_names(world)
        .into_iter()
        .filter(|n| !own.contains(n))
        .collect();
    let mut commands = Vec::new();
    let mut second = Vec::new();
    for id in ids {
        let name = unique_name(base, &taken);
        taken.insert(name.clone());
        let entity = EntityRef::Id(*id);
        // Plain entities: clear first (frees the name for a sibling). Instance roots keep
        // their old name until the rename, so their members are renamed with them.
        let is_root = lg_command::identity::find_by_id(world, *id)
            .is_some_and(|e| world.contains::<lg_command::PrefabInstance>(e));
        if !is_root {
            commands.push(Command::Rename {
                entity: entity.clone(),
                name: None,
            });
        }
        second.push(Command::Rename {
            entity,
            name: Some(name),
        });
    }
    commands.extend(second);
    Some(Command::Batch { commands })
}

/// What the user did in the panel.
#[derive(Debug, Clone, PartialEq)]
pub enum HierarchyAction {
    /// A row was clicked with these modifiers (see `selection.rs`).
    Click {
        id: u64,
        mode: ClickMode,
    },
    /// Click on empty space: nothing selected.
    ClearSelection,
    /// Context menu on the selection.
    DuplicateSelection,
    DeleteSelection,
    /// Rename several entities at once (opens the group-rename dialog).
    RenameSelection,
    /// Run this command (rename, delete, duplicate). `select_result`: select the spawned
    /// entity afterwards (duplicate).
    Command {
        command: Command,
        select_result: bool,
    },
    /// Move the camera to look at this entity.
    Focus(u64),
}

/// Panel state between frames.
#[derive(Debug, Default)]
pub struct HierarchyState {
    pub search: String,
    /// Entity being renamed inline, and the text typed so far.
    renaming: Option<(u64, String)>,
    /// Scroll the selected row into view next frame (selection changed elsewhere).
    pub scroll_to_selected: bool,
    /// The ids of the rows shown last frame, top to bottom: Shift+click ranges follow
    /// this order (what the user sees, search filter included).
    pub order: Vec<u64>,
}

pub fn hierarchy_ui(
    ui: &mut egui::Ui,
    world: &World,
    selection: &Selection,
    state: &mut HierarchyState,
) -> Vec<HierarchyAction> {
    let mut actions = Vec::new();
    ui.horizontal(|ui| {
        ui.label("Search");
        ui.add(egui::TextEdit::singleline(&mut state.search).hint_text("name or id"));
        if !state.search.is_empty() && ui.small_button("x").clicked() {
            state.search.clear();
        }
    });
    let rows = rows(world, &state.search);
    state.order = rows.iter().map(|r| r.id).collect();
    let n_sel = selection.len();
    ui.label(
        egui::RichText::new(if n_sel > 1 {
            format!("{} entit(y/ies), {n_sel} selected", rows.len())
        } else {
            format!("{} entit(y/ies)", rows.len())
        })
        .weak()
        .small(),
    );
    ui.separator();
    let scroll_to = std::mem::take(&mut state.scroll_to_selected);
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for row in &rows {
                if let Some((id, text)) = &mut state.renaming
                    && *id == row.id
                {
                    let r = ui.add(egui::TextEdit::singleline(text));
                    r.request_focus();
                    let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let escape = ui.input(|i| i.key_pressed(egui::Key::Escape));
                    if escape {
                        state.renaming = None;
                    } else if enter || r.lost_focus() {
                        let new = text.trim().to_owned();
                        if Some(&new) != row.name.as_ref() {
                            actions.push(HierarchyAction::Command {
                                command: Command::Rename {
                                    entity: EntityRef::Id(row.id),
                                    name: (!new.is_empty()).then_some(new),
                                },
                                select_result: false,
                            });
                        }
                        state.renaming = None;
                    }
                    continue;
                }
                let is_selected = selection.contains(row.id);
                let is_active = selection.active() == Some(row.id);
                let text = if is_active && n_sel > 1 {
                    // The active entity (gizmo orientation, pivot "Active"): bold.
                    egui::RichText::new(row.label()).strong()
                } else {
                    egui::RichText::new(row.label())
                };
                let r = ui.selectable_label(is_selected, text);
                if is_active && scroll_to {
                    r.scroll_to_me(Some(egui::Align::Center));
                }
                if r.clicked() {
                    let mode = ClickMode::from_modifiers(ui.input(|i| i.modifiers), true);
                    actions.push(HierarchyAction::Click { id: row.id, mode });
                }
                if r.double_clicked() {
                    actions.push(HierarchyAction::Focus(row.id));
                }
                r.context_menu(|ui| {
                    // Right-click outside the selection selects that row first; inside
                    // it, the menu acts on the whole selection.
                    if !is_selected {
                        actions.push(HierarchyAction::Click {
                            id: row.id,
                            mode: ClickMode::Replace,
                        });
                    }
                    let many = is_selected && n_sel > 1;
                    if ui
                        .button(if many {
                            "Rename selection…"
                        } else {
                            "Rename"
                        })
                        .clicked()
                    {
                        if many {
                            actions.push(HierarchyAction::RenameSelection);
                        } else {
                            state.renaming = Some((row.id, row.name.clone().unwrap_or_default()));
                        }
                        ui.close();
                    }
                    if ui.button("Duplicate    Ctrl+D").clicked() {
                        actions.push(HierarchyAction::DuplicateSelection);
                        ui.close();
                    }
                    if ui.button("Delete    Del").clicked() {
                        actions.push(HierarchyAction::DeleteSelection);
                        ui.close();
                    }
                    if ui.button("Focus    F").clicked() {
                        actions.push(HierarchyAction::Focus(row.id));
                        ui.close();
                    }
                });
            }
            // Clicking empty space clears the selection.
            let rest = ui.allocate_response(
                ui.available_size().max(egui::vec2(0.0, 20.0)),
                egui::Sense::click(),
            );
            if rest.clicked() {
                actions.push(HierarchyAction::ClearSelection);
            }
        });
    // F2 renames the selection (when no text field has the keyboard): inline for one
    // entity, the group-rename dialog for several.
    if let Some(id) = selection.active()
        && !ui.ctx().egui_wants_keyboard_input()
        && ui.input(|i| i.key_pressed(egui::Key::F2))
    {
        if selection.len() > 1 {
            actions.push(HierarchyAction::RenameSelection);
        } else {
            let name = lg_command::identity::find_by_id(world, id)
                .and_then(|e| lg_command::identity::name_of(world, e));
            state.renaming = Some((id, name.unwrap_or_default()));
        }
    }
    actions
}

/// `"Spawn at camera"` from the Assets panel: an entity with the mesh, a `BoxCollider`
/// fitting the mesh's bounds, placed at `position`. Named after the mesh (`crate_cube/0`
/// -> `crate_cube`, made unique).
#[must_use]
pub fn spawn_mesh_command(
    mesh: &str,
    bounds: Option<&lg_engine::Aabb>,
    position: Vec3,
    taken: &HashSet<String>,
) -> Command {
    let base = mesh.split('/').next().unwrap_or(mesh);
    let mut components = Map::new();
    components.insert(
        "Transform",
        Transform::from_translation(position).to_value(),
    );
    let mut mesh_value = Map::new();
    mesh_value.insert("mesh", Value::String(mesh.to_owned()));
    components.insert("StaticMesh", Value::Map(mesh_value));
    let collider = bounds.map_or_else(lg_engine::BoxCollider::default, |b| {
        lg_engine::BoxCollider {
            center: (b.min + b.max) * 0.5,
            half_extents: (b.max - b.min) * 0.5,
        }
    });
    components.insert("BoxCollider", collider.to_value());
    Command::Spawn {
        name: Some(unique_name(base, taken)),
        id: None,
        components,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_command::History;
    use lg_engine::reflect::register_world_types;

    fn world() -> World {
        let mut w = World::new();
        register_world_types(&mut w);
        let mut h = History::new();
        for json in [
            r#"{"op": "spawn", "name": "crate_b", "components": {"Transform": {"translation": [1, 0, 0]}, "BoxCollider": {}}}"#,
            r#"{"op": "spawn", "name": "Crate_a", "components": {"Transform": {}}}"#,
            r#"{"op": "spawn", "components": {"Transform": {}}}"#,
        ] {
            h.execute(&mut w, &Command::from_json(json).unwrap())
                .unwrap();
        }
        w
    }

    #[test]
    fn rows_sorted_and_filtered() {
        let w = world();
        let labels: Vec<String> = rows(&w, "").iter().map(Row::label).collect();
        assert_eq!(labels, ["Crate_a", "crate_b", "(unnamed #3)"]);
        assert_eq!(rows(&w, "CRATE").len(), 2);
        assert_eq!(rows(&w, "3").len(), 1, "by id");
        assert!(rows(&w, "zzz").is_empty());
    }

    #[test]
    fn unique_names() {
        let taken: HashSet<String> = ["crate", "crate_2", "wall_7"].map(String::from).into();
        assert_eq!(unique_name("door", &taken), "door");
        assert_eq!(unique_name("crate", &taken), "crate_3");
        assert_eq!(unique_name("crate_2", &taken), "crate_3");
        assert_eq!(unique_name("wall_7", &taken), "wall_2");
        assert_eq!(unique_name("_1", &["_1".to_owned()].into()), "_1_2");
    }

    #[test]
    fn group_rename_gives_unique_names_in_one_step() {
        let mut w = world();
        let mut h = History::new();
        let ids: Vec<u64> = rows(&w, "").iter().map(|r| r.id).collect();
        let cmd = group_rename_command(&w, &ids, "box").unwrap();
        h.execute(&mut w, &cmd).unwrap();
        let mut names: Vec<String> = rows(&w, "").iter().map(Row::label).collect();
        names.sort();
        assert_eq!(names, ["box", "box_2", "box_3"]);
        // Renaming to a name they already hold is fine (own names are free).
        let cmd = group_rename_command(&w, &ids, "box").unwrap();
        h.execute(&mut w, &cmd).unwrap();
        h.undo(&mut w).unwrap();
        h.undo(&mut w).unwrap();
        assert_eq!(rows(&w, "crate_b").len(), 1, "one undo per group rename");
        assert!(group_rename_command(&w, &ids, "  ").is_none());
    }

    #[test]
    fn duplicate_copies_components_with_a_new_name_and_offset() {
        let mut w = world();
        let e = lg_command::identity::find_by_name(&w, "crate_b")[0];
        let id = lg_command::identity::id_of(&w, e).unwrap();
        let cmd = duplicate_command(&[id]);
        History::new().execute(&mut w, &cmd).unwrap();
        let copy = lg_command::identity::find_by_name(&w, "crate_b_2")[0];
        assert_eq!(
            w.get::<Transform>(copy).unwrap().translation,
            Vec3::new(2.0, 0.0, 0.0)
        );
        assert!(w.get::<lg_engine::BoxCollider>(copy).is_some());
        assert_ne!(
            lg_command::identity::id_of(&w, copy),
            lg_command::identity::id_of(&w, e)
        );
    }

    #[test]
    fn spawn_mesh_fits_the_collider_to_the_bounds() {
        let mut w = world();
        let bounds = lg_engine::Aabb::new(Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 2.0, 1.0));
        let cmd = spawn_mesh_command(
            "pillar/0",
            Some(&bounds),
            Vec3::new(0.0, 0.0, -5.0),
            &taken_names(&w),
        );
        History::new().execute(&mut w, &cmd).unwrap();
        let e = lg_command::identity::find_by_name(&w, "pillar")[0];
        let c = w.get::<lg_engine::BoxCollider>(e).unwrap();
        assert_eq!((c.center, c.half_extents), (Vec3::Y, Vec3::ONE));
        assert_eq!(w.get::<Transform>(e).unwrap().translation.z, -5.0);
    }
}
