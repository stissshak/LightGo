//! Example editor plugin (API v0): the "Spawn points" panel.
//!
//! Lists the level's spawn markers (entities named `spawn*`, a naming convention: the
//! arena's server still uses its built-in ring of spawn spots), with "Go to" buttons;
//! adds "Plugins > Spawn points > Add spawn point here"; draws a ring with a facing arrow
//! over each marker in the viewport; and adds a "Go to exit" button to the inspector of
//! every `Teleporter`.
//!
//! It lives in the editor *launcher*, not in the arena crate, on purpose: the arena crate
//! is also linked into the dedicated server, and Cargo features are unified per build, so
//! an arena that depended on `lg_editor` would pull egui into the server
//! (`apps/server/tests/headless_deps.rs` forbids that). A game project does the same:
//! editor plugins go next to the code that calls `run_editor`.
//!
//! Every change goes through `cx.run(command)`: undoable, and the same thing an LLM
//! could do over MCP.

use lg_command::{Command, EntityId, Name};
use lg_ecs::World;
use lg_editor::{EditorPlugin, PluginCx, egui};
use lg_engine::Teleporter;
use lg_math::{Quat, Transform, Vec3};

/// The names this plugin treats as spawn points: `spawn`, `spawn_2`, `Spawn A`, ...
fn is_spawn(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("spawn")
}

#[derive(Default)]
pub struct SpawnPoints;

impl SpawnPoints {
    /// (id, name, transform) of every spawn marker, by name.
    fn spawns(world: &World) -> Vec<(u64, String, Transform)> {
        let mut out: Vec<(u64, String, Transform)> = world
            .query_ref::<(&EntityId, &Name, &Transform)>()
            .filter(|(_, n, _)| is_spawn(&n.0))
            .map(|(id, n, t)| (id.0, n.0.clone(), *t))
            .collect();
        out.sort_by(|a, b| a.1.cmp(&b.1));
        out
    }

    /// A new marker at the point the camera looks at (on the ground), facing the
    /// level's center: a `spawn` command, undoable.
    fn add_command(world: &World, at: Vec3) -> Command {
        let taken: std::collections::HashSet<String> =
            world.query_ref::<&Name>().map(|n| n.0.clone()).collect();
        let name = lg_command::multi::unique_name("spawn", &taken);
        let at = Vec3::new(at.x, 0.0, at.z);
        // Face the origin: -Z (forward) toward it.
        let yaw = at.x.atan2(at.z);
        let t = Transform {
            translation: at,
            rotation: Quat::from_rotation_y(yaw),
            scale: Vec3::ONE,
        };
        let mut components = lg_reflect::Map::new();
        components.insert("Transform", lg_reflect::Reflect::to_value(&t));
        Command::Spawn {
            name: Some(name),
            id: None,
            components,
        }
    }
}

impl EditorPlugin for SpawnPoints {
    fn name(&self) -> &str {
        "Spawn points"
    }

    fn has_panel(&self) -> bool {
        true
    }

    fn panel_ui(&mut self, ui: &mut egui::Ui, cx: &mut PluginCx<'_>) {
        let spawns = Self::spawns(cx.world);
        ui.horizontal(|ui| {
            ui.label(format!("{} spawn point(s)", spawns.len()));
            if ui
                .button("Add here")
                .on_hover_text("A new spawn marker where the camera looks (undoable)")
                .clicked()
            {
                cx.run(Self::add_command(cx.world, cx.view_target));
            }
            if ui.button("Select all").clicked() {
                cx.select(spawns.iter().map(|s| s.0));
            }
        });
        ui.label(
            egui::RichText::new(
                "Entities named spawn*. (Example plugin: apps/editor/spawn_points.rs)",
            )
            .weak()
            .small(),
        );
        ui.separator();
        egui::Grid::new("spawn_points")
            .striped(true)
            .show(ui, |ui| {
                for (id, name, t) in &spawns {
                    let selected = cx.selection.contains(id);
                    if ui.selectable_label(selected, name).clicked() {
                        cx.select([*id]);
                    }
                    let p = t.translation;
                    ui.label(format!("({:.1}, {:.1}, {:.1})", p.x, p.y, p.z));
                    if ui.small_button("Go to").clicked() {
                        cx.select([*id]);
                        cx.focus(*id);
                    }
                    ui.end_row();
                }
            });
    }

    fn has_menu(&self) -> bool {
        true
    }

    fn menu_ui(&mut self, ui: &mut egui::Ui, cx: &mut PluginCx<'_>) {
        if ui.button("Add spawn point here").clicked() {
            cx.run(Self::add_command(cx.world, cx.view_target));
            ui.close();
        }
        if ui.button("Select all spawn points").clicked() {
            cx.select(Self::spawns(cx.world).into_iter().map(|s| s.0));
            ui.close();
        }
    }

    fn inspector_components(&self) -> &[&str] {
        &["Teleporter"]
    }

    fn inspector_ui(&mut self, ui: &mut egui::Ui, cx: &mut PluginCx<'_>, entity: u64, _c: &str) {
        let world = cx.world;
        let Some(e) = lg_command::identity::find_by_id(world, entity) else {
            return;
        };
        let Some(tp) = world.get::<Teleporter>(e) else {
            return;
        };
        let exit = lg_command::identity::find_by_name(world, &tp.destination)
            .first()
            .and_then(|e| lg_command::identity::id_of(world, *e));
        ui.horizontal(|ui| match exit {
            Some(id) => {
                if ui.button("Go to exit").clicked() {
                    cx.select([id]);
                    cx.focus(id);
                }
            }
            None => {
                ui.colored_label(
                    egui::Color32::from_rgb(240, 120, 90),
                    format!("no entity named {:?}", tp.destination),
                );
            }
        });
    }

    fn viewport_ui(&mut self, painter: &egui::Painter, cx: &mut PluginCx<'_>) {
        let Some(project) = cx.project else { return };
        let color = egui::Color32::from_rgb(90, 220, 140);
        for (id, name, t) in Self::spawns(cx.world) {
            let p = t.translation;
            // A ring of 16 points on the ground, radius 0.5 m.
            let ring: Vec<egui::Pos2> = (0..=16)
                .filter_map(|i| {
                    let a = i as f32 / 16.0 * std::f32::consts::TAU;
                    project(p + Vec3::new(a.cos() * 0.5, 0.02, a.sin() * 0.5))
                })
                .collect();
            let width = if cx.selection.contains(&id) { 2.5 } else { 1.5 };
            if ring.len() == 17 {
                painter.add(egui::Shape::line(ring, egui::Stroke::new(width, color)));
            }
            // The facing direction (-Z of the marker).
            let fwd = t.rotation * Vec3::NEG_Z;
            if let (Some(a), Some(b)) = (
                project(p + Vec3::Y * 0.02),
                project(p + fwd + Vec3::Y * 0.02),
            ) {
                painter.arrow(a, b - a, egui::Stroke::new(width, color));
            }
            // The name below the ring (the arrow points away from the camera's side).
            if let Some(label) = project(p - fwd * 0.6) {
                painter.text(
                    label,
                    egui::Align2::CENTER_TOP,
                    name,
                    egui::FontId::proportional(12.0),
                    color,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_names_and_the_add_command() {
        assert!(is_spawn("spawn") && is_spawn("Spawn_A") && !is_spawn("respawn_pad"));
        let mut world = World::new();
        lg_engine::reflect::register_world_types(&mut world);
        let cmd = SpawnPoints::add_command(&world, Vec3::new(3.0, 5.0, 0.0));
        let mut history = lg_command::History::new();
        history.execute(&mut world, &cmd).unwrap();
        let second = SpawnPoints::add_command(&world, Vec3::new(-3.0, 0.0, 0.0));
        history.execute(&mut world, &second).unwrap();
        let spawns = SpawnPoints::spawns(&world);
        assert_eq!(spawns.len(), 2);
        assert_eq!(spawns[0].1, "spawn");
        assert_eq!(spawns[1].1, "spawn_2");
        assert_eq!(spawns[0].2.translation.y, 0.0, "on the ground");
        // Faces the origin: forward (-Z) points from (3,0,0) toward -X.
        let fwd = spawns[0].2.rotation * Vec3::NEG_Z;
        assert!(fwd.x < -0.99, "{fwd}");
    }
}
