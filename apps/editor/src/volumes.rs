//! Gameplay volumes in the editor: trigger boxes, jump pads, teleporters.
//!
//! Like lights (see `lights.rs`), a [`TriggerVolume`] has no triangles: the renderer
//! does not draw it and the mesh picker cannot hit it. So the editor shows each volume
//! as a 2D **icon** at the center of its world box (picked in screen space, same reason
//! as for lights: an icon has a constant size on screen), plus:
//!
//! - a wireframe of the trigger's world box (always, dimmed; brighter when selected), so
//!   the designer sees exactly where a player starts being affected,
//! - for a selected [`Teleporter`], a line to its destination entity (resolved by
//!   `Name`, the same lookup the game does),
//! - an icon for every teleporter **exit**: an exit marker is usually an empty entity
//!   (Name + Transform), which would otherwise be invisible and unclickable.
//!
//! Everything is drawn with the egui painter on top of the 3D view (no renderer changes).

use std::collections::HashSet;

use egui::{Color32, Pos2, Stroke};
use lg_command::{Command, EntityId};
use lg_ecs::World;
use lg_engine::{Aabb, BoxCollider, JumpPad, MaterialOverride, Teleporter, TriggerVolume};
use lg_math::{Transform, Vec2, Vec3, Vec4};
use lg_reflect::{Map, Reflect, Value};

use crate::camera::ViewCamera;

/// Click distance (points) within which an icon counts as hit (as for lights).
pub const ICON_PICK_RADIUS: f32 = 11.0;
/// Half the icon's square size in points.
const ICON_HALF: f32 = 6.0;

/// Display colors (sRGB, egui): green pads, violet teleporters, yellow plain triggers.
const PAD_COLOR: Color32 = Color32::from_rgb(80, 230, 120);
const TELEPORT_COLOR: Color32 = Color32::from_rgb(190, 110, 255);
const TRIGGER_COLOR: Color32 = Color32::from_rgb(240, 210, 70);

/// What a volume entity does (for icons, colors and the Create menu).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    JumpPad,
    Teleporter,
    Trigger,
    /// Not a volume: an entity some teleporter sends players to.
    Exit,
}

impl Kind {
    /// The kinds the Create menu offers (an exit is created with its teleporter).
    pub const CREATABLE: [Kind; 3] = [Kind::JumpPad, Kind::Teleporter, Kind::Trigger];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Kind::JumpPad => "Jump Pad",
            Kind::Teleporter => "Teleporter",
            Kind::Trigger => "Trigger Volume",
            Kind::Exit => "Teleporter Exit",
        }
    }

    #[must_use]
    pub fn hover(self) -> &'static str {
        match self {
            Kind::JumpPad => "A flat pad that launches players (JumpPad + TriggerVolume)",
            Kind::Teleporter => "A pad that teleports players, plus its exit marker",
            Kind::Trigger => "A bare trigger box (TriggerVolume), for future rules",
            Kind::Exit => "",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Kind::JumpPad => PAD_COLOR,
            Kind::Teleporter | Kind::Exit => TELEPORT_COLOR,
            Kind::Trigger => TRIGGER_COLOR,
        }
    }
}

/// One volume (or exit) as the viewport shows it this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Icon {
    pub id: u64,
    pub kind: Kind,
    /// Position in viewport points.
    pub screen: Vec2,
    /// Distance from the camera along its view axis: nearer icons win clicks.
    pub depth: f32,
}

/// Where a volume entity's icon sits: the center of its trigger box (that is where the
/// effect is), or its position when it has no `TriggerVolume` (an exit marker).
fn anchor(t: &Transform, trigger: Option<&TriggerVolume>) -> Vec3 {
    trigger.map_or(t.translation, |v| {
        let b = v.world_aabb(t);
        (b.min + b.max) * 0.5
    })
}

/// Every volume entity and teleporter exit in front of the camera, projected.
pub fn icons(world: &World, view: &ViewCamera, to_screen: impl Fn(Vec2) -> Vec2) -> Vec<Icon> {
    // Names teleporters point at: those entities get an exit icon.
    let destinations: HashSet<&str> = world
        .query_ref::<&Teleporter>()
        .map(|t| t.destination.as_str())
        .filter(|d| !d.is_empty())
        .collect();
    let mut out = Vec::new();
    for (e, id, t, trigger, pad, tele) in world.query_ref::<(
        lg_ecs::Entity,
        &EntityId,
        &Transform,
        Option<&TriggerVolume>,
        Option<&JumpPad>,
        Option<&Teleporter>,
    )>() {
        let kind = match (trigger, pad, tele) {
            (_, Some(_), _) => Kind::JumpPad,
            (_, _, Some(_)) => Kind::Teleporter,
            (Some(_), _, _) => Kind::Trigger,
            _ => {
                let is_exit = world
                    .get::<lg_command::Name>(e)
                    .is_some_and(|n| destinations.contains(n.0.as_str()));
                if !is_exit {
                    continue;
                }
                Kind::Exit
            }
        };
        let p = anchor(t, trigger);
        let depth = -view.camera_space(p).z;
        // A zero-length segment projects the point itself (None behind the near plane).
        if let Some((ndc, _)) = view.project_segment(p, p) {
            out.push(Icon {
                id: id.0,
                kind,
                screen: to_screen(ndc),
                depth,
            });
        }
    }
    out
}

/// The icon under `pointer` (within `radius` points): nearest to the cursor, then
/// nearest to the camera, then lowest id (same rule as `lights::pick_icon`).
#[must_use]
pub fn pick_icon(icons: &[Icon], pointer: Vec2, radius: f32) -> Option<u64> {
    icons
        .iter()
        .map(|i| (i, (i.screen - pointer).length()))
        .filter(|(_, d)| *d <= radius)
        .min_by(|(a, da), (b, db)| {
            da.total_cmp(db)
                .then(a.depth.total_cmp(&b.depth))
                .then(a.id.cmp(&b.id))
        })
        .map(|(i, _)| i.id)
}

/// Draw the icons: a rounded square in the kind's color with a white or accent ring and
/// a kind marker (an up arrow for pads, a ring for teleporters, an "X" for exits).
pub fn draw_icons(painter: &egui::Painter, icons: &[Icon], selected: Option<u64>, accent: Color32) {
    for icon in icons {
        let c = egui::pos2(icon.screen.x, icon.screen.y);
        let ring = if Some(icon.id) == selected {
            accent
        } else {
            Color32::from_white_alpha(220)
        };
        let rect = egui::Rect::from_center_size(c, egui::vec2(ICON_HALF, ICON_HALF) * 2.0);
        painter.rect(
            rect,
            2.0,
            icon.kind.color(),
            Stroke::new(2.0, ring),
            egui::StrokeKind::Outside,
        );
        let ink = Stroke::new(1.5, Color32::BLACK);
        match icon.kind {
            Kind::JumpPad => {
                let top = c + egui::vec2(0.0, -4.0);
                painter.line_segment([c + egui::vec2(0.0, 4.0), top], ink);
                painter.line_segment([top, top + egui::vec2(-3.0, 3.0)], ink);
                painter.line_segment([top, top + egui::vec2(3.0, 3.0)], ink);
            }
            Kind::Teleporter => {
                painter.circle_stroke(c, 3.5, ink);
            }
            Kind::Exit => {
                painter.line_segment([c + egui::vec2(-3.0, -3.0), c + egui::vec2(3.0, 3.0)], ink);
                painter.line_segment([c + egui::vec2(-3.0, 3.0), c + egui::vec2(3.0, -3.0)], ink);
            }
            Kind::Trigger => {}
        }
    }
}

/// The 12 edges of a world box as segments.
#[must_use]
pub fn box_edges(b: &Aabb) -> Vec<(Vec3, Vec3)> {
    let corner = |i: u32| {
        Vec3::new(
            if i & 1 == 0 { b.min.x } else { b.max.x },
            if i & 2 == 0 { b.min.y } else { b.max.y },
            if i & 4 == 0 { b.min.z } else { b.max.z },
        )
    };
    let mut out = Vec::with_capacity(12);
    // Two corners share an edge when their indices differ in exactly one bit.
    for i in 0..8u32 {
        for bit in [1u32, 2, 4] {
            if i & bit == 0 {
                out.push((corner(i), corner(i | bit)));
            }
        }
    }
    out
}

fn draw_lines(
    painter: &egui::Painter,
    view: &ViewCamera,
    lines: &[(Vec3, Vec3)],
    stroke: Stroke,
    to_screen: &impl Fn(Vec2) -> Pos2,
) {
    for &(a, b) in lines {
        // `project_segment` clips against the near plane, so boxes the camera stands in
        // still draw correctly (no lines flipped from behind the eye).
        if let Some((a, b)) = view.project_segment(a, b) {
            painter.line_segment([to_screen(a), to_screen(b)], stroke);
        }
    }
}

/// Draw every trigger box (thin, in its kind's color), the selected one bolder, and for
/// a selected teleporter the line to its destination plus a short arrow along the exit's
/// facing (-Z), which is the direction the player will look.
pub fn draw_overlays(
    painter: &egui::Painter,
    view: &ViewCamera,
    world: &World,
    selected: Option<lg_ecs::Entity>,
    to_screen: impl Fn(Vec2) -> Pos2,
) {
    for (e, t, v, pad, tele) in world.query_ref::<(
        lg_ecs::Entity,
        &Transform,
        &TriggerVolume,
        Option<&JumpPad>,
        Option<&Teleporter>,
    )>() {
        let kind = match (pad, tele) {
            (Some(_), _) => Kind::JumpPad,
            (_, Some(_)) => Kind::Teleporter,
            _ => Kind::Trigger,
        };
        let is_sel = Some(e) == selected;
        let color = kind.color();
        let stroke = if is_sel {
            Stroke::new(2.0, color)
        } else {
            Stroke::new(1.0, color.gamma_multiply(0.6))
        };
        draw_lines(
            painter,
            view,
            &box_edges(&v.world_aabb(t)),
            stroke,
            &to_screen,
        );
        if is_sel && let Some(p) = pad {
            // Preview of the launch: the first 0.5 s of velocity as a straight line.
            let from = anchor(t, Some(v));
            draw_lines(
                painter,
                view,
                &[(from, from + p.launch_velocity * 0.5)],
                Stroke::new(1.5, color),
                &to_screen,
            );
        }
    }
    let Some(sel) = selected else {
        return;
    };
    let (Some(tele), Some(t)) = (world.get::<Teleporter>(sel), world.get::<Transform>(sel)) else {
        return;
    };
    let from = anchor(t, world.get::<TriggerVolume>(sel));
    let targets = lg_command::identity::find_by_name(world, &tele.destination);
    let dest = targets
        .first()
        .and_then(|&d| world.get::<Transform>(d).copied());
    let Some(dest) = dest else {
        // Unresolved destination: a short red stub so the problem is visible.
        draw_lines(
            painter,
            view,
            &[(from, from + Vec3::Y * 1.5)],
            Stroke::new(2.0, Color32::RED),
            &to_screen,
        );
        return;
    };
    let mut lines = vec![(from, dest.translation)];
    let forward = dest.rotation.normalize() * Vec3::NEG_Z;
    let head = dest.translation + forward * 1.0;
    let right = dest.rotation.normalize() * Vec3::X;
    lines.push((dest.translation, head));
    lines.push((head, head - forward * 0.3 + right * 0.2));
    lines.push((head, head - forward * 0.3 - right * 0.2));
    draw_lines(
        painter,
        view,
        &lines,
        Stroke::new(1.5, TELEPORT_COLOR),
        &to_screen,
    );
}

/// The mesh new pads use: a unit cube from the loaded library. Why a lookup: the editor
/// has no built-in primitives, so we reuse the test level's cube (`crate_cube/0`), or
/// any mesh with "cube" in its name. `None` (no such mesh): the pad gets no mesh, only
/// its collider and trigger (still works in play mode, just invisible in the render).
#[must_use]
pub fn cube_mesh(names: &[String]) -> Option<String> {
    names
        .iter()
        .find(|n| n.as_str() == "crate_cube/0")
        .or_else(|| names.iter().find(|n| n.to_lowercase().contains("cube")))
        .cloned()
}

/// Pad scale: a flat 2 x 0.2 x 2 m slab (the cube mesh is 1 m).
const PAD_SCALE: Vec3 = Vec3::new(2.0, 0.2, 2.0);
/// Pad trigger in the pad's local space: centered 0.75 local units up, so with the 0.2
/// height scale it is a 0.2 m thick box sitting on the pad's top face. Why not the
/// pad's own box: the player's feet rest *on* the top face, so a trigger flush with it
/// might never overlap; slightly above it catches anyone standing on or walking over it.
const PAD_TRIGGER: TriggerVolume = TriggerVolume {
    center: Vec3::new(0.0, 0.75, 0.0),
    half_extents: Vec3::splat(0.5),
};
/// Where a new teleporter's exit goes relative to its pad: 6 m to the side, so it is
/// outside the pad's trigger (otherwise players would bounce straight back).
const EXIT_OFFSET: Vec3 = Vec3::new(6.0, 0.0, 0.0);

/// The world box a new entity of `kind` occupies at the origin (to rest it on the
/// ground with `ui::spawn_position`).
#[must_use]
pub fn local_bounds(kind: Kind) -> Aabb {
    match kind {
        Kind::JumpPad | Kind::Teleporter => Aabb::new(PAD_SCALE * -0.5, PAD_SCALE * 0.5),
        Kind::Trigger | Kind::Exit => Aabb::new(Vec3::splat(-0.5), Vec3::splat(0.5)),
    }
}

/// A flat pad: Name + Transform + StaticMesh (if any cube) + BoxCollider +
/// MaterialOverride (a glowing color, so pads read as "special" in the render) +
/// TriggerVolume.
fn pad_components(position: Vec3, mesh: Option<&str>, color: Vec3) -> Map {
    let mut c = Map::new();
    c.insert(
        "Transform",
        Transform {
            translation: position,
            rotation: lg_math::Quat::IDENTITY,
            scale: PAD_SCALE,
        }
        .to_value(),
    );
    if let Some(mesh) = mesh {
        let mut m = Map::new();
        m.insert("mesh", Value::String(mesh.to_owned()));
        c.insert("StaticMesh", Value::Map(m));
    }
    c.insert("BoxCollider", BoxCollider::default().to_value());
    c.insert(
        "MaterialOverride",
        MaterialOverride {
            base_color: Vec4::new(color.x, color.y, color.z, 1.0),
            emissive: Some(color * 2.0),
            ..MaterialOverride::default()
        }
        .to_value(),
    );
    c.insert("TriggerVolume", PAD_TRIGGER.to_value());
    c
}

/// The command that creates a `kind` at `position` (one undo step). The teleporter is a
/// `batch` of two spawns: the pad, and its exit marker `<name>_exit` (Name + Transform),
/// which the pad's `destination` names. The first spawn is the one to select.
#[must_use]
pub fn create_command(
    kind: Kind,
    position: Vec3,
    mesh: Option<&str>,
    taken: &HashSet<String>,
) -> Command {
    let name = crate::hierarchy::unique_name(kind.label(), taken);
    match kind {
        Kind::JumpPad => {
            let mut c = pad_components(position, mesh, Vec3::new(0.1, 0.8, 0.25));
            c.insert("JumpPad", JumpPad::default().to_value());
            Command::Spawn {
                name: Some(name),
                id: None,
                components: c,
            }
        }
        Kind::Teleporter => {
            let mut taken = taken.clone();
            taken.insert(name.clone());
            let exit = crate::hierarchy::unique_name(&format!("{name}_exit"), &taken);
            let mut c = pad_components(position, mesh, Vec3::new(0.5, 0.15, 0.9));
            c.insert(
                "Teleporter",
                Teleporter {
                    destination: exit.clone(),
                    ..Teleporter::default()
                }
                .to_value(),
            );
            let mut e = Map::new();
            // The exit's feet position: on the ground beside the pad, facing -Z.
            let ground = Vec3::new(position.x, 0.0, position.z) + EXIT_OFFSET;
            e.insert("Transform", Transform::from_translation(ground).to_value());
            Command::Batch {
                commands: vec![
                    Command::Spawn {
                        name: Some(name),
                        id: None,
                        components: c,
                    },
                    Command::Spawn {
                        name: Some(exit),
                        id: None,
                        components: e,
                    },
                ],
            }
        }
        Kind::Trigger | Kind::Exit => {
            let mut c = Map::new();
            c.insert(
                "Transform",
                Transform::from_translation(position).to_value(),
            );
            c.insert("TriggerVolume", TriggerVolume::default().to_value());
            Command::Spawn {
                name: Some(name),
                id: None,
                components: c,
            }
        }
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
        w
    }

    #[test]
    fn teleporter_create_spawns_pad_and_named_exit_in_one_step() {
        let mut w = world();
        let mut h = History::new();
        let cmd = create_command(
            Kind::Teleporter,
            Vec3::new(1.0, 0.1, 2.0),
            Some("crate_cube/0"),
            &HashSet::new(),
        );
        h.execute(&mut w, &cmd).unwrap();
        let pads = lg_command::identity::find_by_name(&w, "Teleporter");
        let exits = lg_command::identity::find_by_name(&w, "Teleporter_exit");
        assert_eq!((pads.len(), exits.len()), (1, 1));
        let t = w.get::<Teleporter>(pads[0]).unwrap();
        assert_eq!(t.destination, "Teleporter_exit");
        // The exit is outside the pad's trigger.
        let pad_t = w.get::<Transform>(pads[0]).unwrap();
        let trig = w.get::<TriggerVolume>(pads[0]).unwrap().world_aabb(pad_t);
        let exit_p = w.get::<Transform>(exits[0]).unwrap().translation;
        assert!(exit_p.x > trig.max.x, "exit {exit_p} inside {trig:?}");
        // One undo removes both.
        h.undo(&mut w).unwrap();
        assert!(lg_command::identity::find_by_name(&w, "Teleporter").is_empty());
        assert!(lg_command::identity::find_by_name(&w, "Teleporter_exit").is_empty());
    }

    #[test]
    fn pad_trigger_sits_on_the_pad_top() {
        let mut w = world();
        let mut h = History::new();
        let cmd = create_command(
            Kind::JumpPad,
            Vec3::new(0.0, 0.1, 0.0),
            None,
            &HashSet::new(),
        );
        h.execute(&mut w, &cmd).unwrap();
        let e = lg_command::identity::find_by_name(&w, "Jump Pad")[0];
        let t = w.get::<Transform>(e).unwrap();
        let pad = w.get::<BoxCollider>(e).unwrap().world_aabb(t);
        let trig = w.get::<TriggerVolume>(e).unwrap().world_aabb(t);
        assert!(w.get::<JumpPad>(e).is_some());
        assert!((trig.min.y - pad.max.y).abs() < 0.06, "{trig:?} vs {pad:?}");
        assert!(trig.max.y > pad.max.y);
    }

    #[test]
    fn cube_mesh_prefers_the_test_level_cube() {
        let names = vec![
            "a/0".to_owned(),
            "corridor_cube/0".into(),
            "crate_cube/0".into(),
        ];
        assert_eq!(cube_mesh(&names).as_deref(), Some("crate_cube/0"));
        assert_eq!(cube_mesh(&names[..2]).as_deref(), Some("corridor_cube/0"));
        assert_eq!(cube_mesh(&names[..1]), None);
    }

    #[test]
    fn box_has_twelve_edges() {
        let b = Aabb::new(Vec3::ZERO, Vec3::ONE);
        let e = box_edges(&b);
        assert_eq!(e.len(), 12);
        for (a, c) in e {
            assert!(((a - c).length() - 1.0).abs() < 1e-6);
        }
    }
}
