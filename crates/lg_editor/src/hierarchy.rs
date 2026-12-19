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
use lg_ecs::{Entity, World};
use lg_math::{Transform, Vec3};
use lg_reflect::{Map, Reflect, ReflectWorldExt, Value};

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

/// `base` if free, else `base_2`, `base_3`, ... (an existing `_N` suffix is replaced, so
/// duplicating `crate_2` gives `crate_3`, not `crate_2_2`).
#[must_use]
pub fn unique_name(base: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(base) {
        return base.to_owned();
    }
    let stem = match base.rsplit_once('_') {
        Some((stem, n)) if !stem.is_empty() && n.parse::<u32>().is_ok() => stem,
        _ => base,
    };
    (2..)
        .map(|n| format!("{stem}_{n}"))
        .find(|candidate| !taken.contains(candidate))
        .expect("an unused name exists")
}

/// All names in use.
#[must_use]
pub fn taken_names(world: &World) -> HashSet<String> {
    lg_command::identity::all_names(world).into_iter().collect()
}

/// A `spawn` that copies entity `e` (every reflected component), with a unique name and
/// moved 1 m along +X so the copy is visible next to the original (and clickable).
#[must_use]
pub fn duplicate_command(world: &World, e: Entity) -> Option<Command> {
    // An instance root duplicates as a new instance of the same prefab, 1 m along +X
    // (its overrides are not copied: Apply them to the prefab first to share them).
    if let (Some(inst), Some(t)) = (
        world.get::<lg_command::PrefabInstance>(e),
        world.get::<Transform>(e),
    ) {
        let moved = Transform {
            translation: t.translation + Vec3::X,
            ..*t
        };
        return Some(Command::InstantiatePrefab {
            prefab: inst.prefab.clone(),
            name: None,
            id: None,
            transform: Some(moved.to_value()),
        });
    }
    let registry = world.registry()?;
    let mut components: Map = registry.components_of(world, e)?.into_iter().collect();
    // A member of an instance duplicates as a plain entity.
    for b in lg_command::prefab::BOOKKEEPING {
        components.remove(b);
    }
    if let Some(t) = world.get::<Transform>(e) {
        let moved = Transform {
            translation: t.translation + Vec3::X,
            ..*t
        };
        components.insert("Transform", moved.to_value());
    }
    let name =
        lg_command::identity::name_of(world, e).map(|n| unique_name(&n, &taken_names(world)));
    Some(Command::Spawn {
        name,
        id: None,
        components,
    })
}

/// What the user did in the panel.
#[derive(Debug, Clone, PartialEq)]
pub enum HierarchyAction {
    Select(Option<u64>),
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
}

pub fn hierarchy_ui(
    ui: &mut egui::Ui,
    world: &World,
    selected: Option<u64>,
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
    ui.label(
        egui::RichText::new(format!("{} entit(y/ies)", rows.len()))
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
                let is_selected = selected == Some(row.id);
                let r = ui.selectable_label(is_selected, row.label());
                if is_selected && scroll_to {
                    r.scroll_to_me(Some(egui::Align::Center));
                }
                if r.clicked() {
                    actions.push(HierarchyAction::Select(Some(row.id)));
                }
                if r.double_clicked() {
                    actions.push(HierarchyAction::Focus(row.id));
                }
                r.context_menu(|ui| {
                    actions.push(HierarchyAction::Select(Some(row.id)));
                    if ui.button("Rename").clicked() {
                        state.renaming = Some((row.id, row.name.clone().unwrap_or_default()));
                        ui.close();
                    }
                    if ui.button("Duplicate    Ctrl+D").clicked() {
                        if let Some(e) = lg_command::identity::find_by_id(world, row.id)
                            && let Some(command) = duplicate_command(world, e)
                        {
                            actions.push(HierarchyAction::Command {
                                command,
                                select_result: true,
                            });
                        }
                        ui.close();
                    }
                    if ui.button("Delete    Del").clicked() {
                        actions.push(HierarchyAction::Command {
                            command: Command::Despawn {
                                entity: EntityRef::Id(row.id),
                            },
                            select_result: false,
                        });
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
                actions.push(HierarchyAction::Select(None));
            }
        });
    // F2 renames the selection (when no text field has the keyboard).
    if let Some(id) = selected
        && !ui.ctx().egui_wants_keyboard_input()
        && ui.input(|i| i.key_pressed(egui::Key::F2))
    {
        let name = lg_command::identity::find_by_id(world, id)
            .and_then(|e| lg_command::identity::name_of(world, e));
        state.renaming = Some((id, name.unwrap_or_default()));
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
    fn duplicate_copies_components_with_a_new_name_and_offset() {
        let mut w = world();
        let e = lg_command::identity::find_by_name(&w, "crate_b")[0];
        let cmd = duplicate_command(&w, e).unwrap();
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
