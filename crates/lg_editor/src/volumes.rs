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
//! - an icon for every [`Pickup`] item spawner (no mesh in the scene either: the game
//!   client draws items itself, spinning, and hides taken ones), colored by kind.
//! - an icon for every [`GiVolume`] (the global illumination probe grid, docs/learn/20),
//!   and its box when selected (always-on boxes the size of the level would clutter the
//!   view). The probes themselves show with View > Global illumination > Show probes.
//! - an icon for every [`ExposureZone`] (auto exposure limits by camera position,
//!   docs/learn/30), and when selected its box plus, dimmed, the box where its blend ends.
//!
//! Everything is drawn with the egui painter on top of the 3D view (no renderer changes).

use std::collections::HashSet;

use egui::{Color32, Pos2, Stroke};
use lg_command::{Command, EntityId};
use lg_ecs::World;
use lg_engine::{
    Aabb, BoxCollider, ExposureZone, GiVolume, JumpPad, MaterialOverride, Pickup, PickupKind,
    Teleporter, TriggerVolume,
};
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
    /// Not a volume either: an item spawner ([`Pickup`]). Created from the Create >
    /// Pickup submenu ([`PICKUP_PRESETS`]), not from [`Kind::CREATABLE`].
    Pickup,
    /// Not a trigger: the global illumination probe volume ([`GiVolume`]).
    GiVolume,
    /// Not a trigger: auto exposure limits while the camera is inside ([`ExposureZone`]).
    ExposureZone,
}

impl Kind {
    /// The kinds the Create menu offers (an exit is created with its teleporter).
    pub const CREATABLE: [Kind; 5] = [
        Kind::JumpPad,
        Kind::Teleporter,
        Kind::Trigger,
        Kind::GiVolume,
        Kind::ExposureZone,
    ];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Kind::JumpPad => "Jump Pad",
            Kind::Teleporter => "Teleporter",
            Kind::Trigger => "Trigger Volume",
            Kind::Exit => "Teleporter Exit",
            Kind::Pickup => "Pickup",
            Kind::GiVolume => "GI Volume",
            Kind::ExposureZone => "Exposure Zone",
        }
    }

    #[must_use]
    pub fn hover(self) -> &'static str {
        match self {
            Kind::JumpPad => "A flat pad that launches players (JumpPad + TriggerVolume)",
            Kind::Teleporter => "A pad that teleports players, plus its exit marker",
            Kind::Trigger => "A bare trigger box (TriggerVolume), for future rules",
            Kind::GiVolume => {
                "Where global illumination probes go (GiVolume); without one the level \
                 gets an automatic volume around everything"
            }
            Kind::ExposureZone => {
                "Auto exposure limits while the camera is inside (ExposureZone): lock a \
                 corridor's exposure, let a cave adapt further. Needs Environment \
                 exposure_mode Auto"
            }
            Kind::Exit | Kind::Pickup => "",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Kind::JumpPad => PAD_COLOR,
            Kind::Teleporter | Kind::Exit => TELEPORT_COLOR,
            Kind::Trigger => TRIGGER_COLOR,
            Kind::Pickup => PICKUP_COLOR,
            Kind::GiVolume => GI_COLOR,
            Kind::ExposureZone => EXPOSURE_COLOR,
        }
    }
}

/// Exposure zone icon and box color (warm orange: "camera", distinct from GI's cyan).
const EXPOSURE_COLOR: Color32 = Color32::from_rgb(255, 160, 60);

/// GI volume icon and box color (cyan: "light", distinct from the trigger colors).
const GI_COLOR: Color32 = Color32::from_rgb(90, 220, 235);

/// Icon color of pickups (the icon's marker shows the kind's own color).
const PICKUP_COLOR: Color32 = Color32::from_rgb(235, 235, 235);

/// The Create > Pickup submenu: label, hover text and the item it creates. Values are
/// Quake-ish defaults; tune them in the inspector afterwards.
pub const PICKUP_PRESETS: [(&str, &str, PickupKind, f32); 6] = [
    (
        "Health (+25)",
        "Small health pack: +25 up to 100, back after 20 s",
        PickupKind::Health {
            amount: 25,
            overheal: false,
        },
        20.0,
    ),
    (
        "Mega Health (+100)",
        "+100 up to 200 (overheal decays 1/s), back after 35 s",
        PickupKind::Health {
            amount: 100,
            overheal: true,
        },
        35.0,
    ),
    (
        "Armor (+50)",
        "+50 armor up to 100 (absorbs 2/3 of damage), back after 25 s",
        PickupKind::Armor { amount: 50 },
        25.0,
    ),
    (
        "Rocket Launcher",
        "The launcher (or 6 rockets if already owned), back after 15 s",
        PickupKind::Weapon { slot: 1 },
        15.0,
    ),
    (
        "Rifle Ammo (+60)",
        "60 reserve rifle rounds, back after 30 s",
        PickupKind::Ammo {
            weapon: 0,
            amount: 60,
        },
        30.0,
    ),
    (
        "Rockets (+5)",
        "5 reserve rockets, back after 30 s",
        PickupKind::Ammo {
            weapon: 1,
            amount: 5,
        },
        30.0,
    ),
];

/// Item height above the ground for a new pickup (m): the item floats at waist height
/// of the bob animation, and the default radius (0.6) reaches a standing player's feet.
const PICKUP_HEIGHT: f32 = 0.5;

/// The command that creates a pickup of `kind` resting at `ground` (one undo step):
/// Name + Transform + [`Pickup`]. No mesh: the game draws items itself.
#[must_use]
pub fn create_pickup_command(
    label: &str,
    kind: PickupKind,
    respawn_secs: f32,
    ground: Vec3,
    taken: &HashSet<String>,
) -> Command {
    let name = crate::hierarchy::unique_name(label, taken);
    let mut c = Map::new();
    c.insert(
        "Transform",
        Transform::from_translation(Vec3::new(ground.x, ground.y + PICKUP_HEIGHT, ground.z))
            .to_value(),
    );
    c.insert(
        "Pickup",
        Pickup {
            kind,
            respawn_secs,
            ..Pickup::default()
        }
        .to_value(),
    );
    Command::Spawn {
        name: Some(name),
        id: None,
        components: c,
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
    /// For [`Kind::Pickup`]: the item's display color (linear RGB); unused otherwise.
    pub pickup_color: [f32; 3],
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
    let mut push = |id: u64, kind: Kind, p: Vec3, pickup_color: [f32; 3]| {
        let depth = -view.camera_space(p).z;
        // A zero-length segment projects the point itself (None behind the near plane).
        if let Some((ndc, _)) = view.project_segment(p, p) {
            out.push(Icon {
                id,
                kind,
                screen: to_screen(ndc),
                depth,
                pickup_color,
            });
        }
    };
    for (id, t, _) in world.query_ref::<(&EntityId, &Transform, &GiVolume)>() {
        push(id.0, Kind::GiVolume, t.translation, [1.0; 3]);
    }
    for (id, t, _) in world.query_ref::<(&EntityId, &Transform, &ExposureZone)>() {
        push(id.0, Kind::ExposureZone, t.translation, [1.0; 3]);
    }
    for (e, id, t, trigger, pad, tele, pickup) in world.query_ref::<(
        lg_ecs::Entity,
        &EntityId,
        &Transform,
        Option<&TriggerVolume>,
        Option<&JumpPad>,
        Option<&Teleporter>,
        Option<&Pickup>,
    )>() {
        let kind = match (trigger, pad, tele, pickup) {
            (_, Some(_), _, _) => Kind::JumpPad,
            (_, _, Some(_), _) => Kind::Teleporter,
            (Some(_), _, _, _) => Kind::Trigger,
            (_, _, _, Some(_)) => Kind::Pickup,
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
        push(
            id.0,
            kind,
            anchor(t, trigger),
            pickup.map_or([1.0; 3], |p| p.kind.color()),
        );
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
pub fn draw_icons(painter: &egui::Painter, icons: &[Icon], selected: &[u64], accent: Color32) {
    for icon in icons {
        let c = egui::pos2(icon.screen.x, icon.screen.y);
        let ring = if selected.contains(&icon.id) {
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
            Kind::GiVolume => {
                // A small "sun": a dot with a ring (light bouncing around).
                painter.circle_filled(c, 1.5, Color32::BLACK);
                painter.circle_stroke(c, 4.0, ink);
            }
            Kind::ExposureZone => {
                // An "aperture": a ring with a bar across (a camera's exposure).
                painter.circle_stroke(c, 4.0, ink);
                painter.line_segment([c + egui::vec2(-4.0, 0.0), c + egui::vec2(4.0, 0.0)], ink);
            }
            Kind::Pickup => {
                // A "+" in the item's own color (green health, blue armor, ...).
                let [r, g, b] = icon.pickup_color;
                let srgb = |x: f32| (x.clamp(0.0, 1.0).powf(1.0 / 2.2) * 255.0) as u8;
                let ink = Stroke::new(2.5, Color32::from_rgb(srgb(r), srgb(g), srgb(b)));
                painter.line_segment([c + egui::vec2(-4.0, 0.0), c + egui::vec2(4.0, 0.0)], ink);
                painter.line_segment([c + egui::vec2(0.0, -4.0), c + egui::vec2(0.0, 4.0)], ink);
            }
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
    if let (Some(gi), Some(t)) = (world.get::<GiVolume>(sel), world.get::<Transform>(sel)) {
        // The probe box: probes sit on its corners and in a grid inside it.
        let b = Aabb::new(
            t.translation - gi.half_extents,
            t.translation + gi.half_extents,
        );
        draw_lines(
            painter,
            view,
            &box_edges(&b),
            Stroke::new(1.5, GI_COLOR),
            &to_screen,
        );
    }
    if let (Some(zone), Some(t)) = (world.get::<ExposureZone>(sel), world.get::<Transform>(sel)) {
        // Where the zone is fully in effect, and (dimmed) where its blend fades out.
        let half = zone.half_extents.abs();
        let inner = Aabb::new(t.translation - half, t.translation + half);
        draw_lines(
            painter,
            view,
            &box_edges(&inner),
            Stroke::new(1.5, EXPOSURE_COLOR),
            &to_screen,
        );
        let blend = zone.blend_distance.max(0.0);
        if blend > 0.0 {
            let outer = Aabb::new(
                inner.min - Vec3::splat(blend),
                inner.max + Vec3::splat(blend),
            );
            draw_lines(
                painter,
                view,
                &box_edges(&outer),
                Stroke::new(1.0, EXPOSURE_COLOR.gamma_multiply(0.4)),
                &to_screen,
            );
        }
    }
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
        Kind::Trigger | Kind::Exit | Kind::Pickup => Aabb::new(Vec3::splat(-0.5), Vec3::splat(0.5)),
        Kind::GiVolume => {
            let half = GiVolume::default().half_extents;
            Aabb::new(-half, half)
        }
        Kind::ExposureZone => {
            let half = ExposureZone::default().half_extents;
            Aabb::new(-half, half)
        }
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
        Kind::GiVolume => {
            // Resting on the ground like the other volumes (`position` is the center);
            // default size 20 x 8 x 20 m, 2 m probe spacing: resize it in the inspector.
            let mut c = Map::new();
            c.insert(
                "Transform",
                Transform::from_translation(position).to_value(),
            );
            c.insert("GiVolume", GiVolume::default().to_value());
            Command::Spawn {
                name: Some(name),
                id: None,
                components: c,
            }
        }
        Kind::ExposureZone => {
            // Resting on the ground like the others; default 8 x 4 x 8 m with a 2 m blend
            // and the Environment's default limits: tune them in the inspector.
            let mut c = Map::new();
            c.insert(
                "Transform",
                Transform::from_translation(position).to_value(),
            );
            c.insert("ExposureZone", ExposureZone::default().to_value());
            Command::Spawn {
                name: Some(name),
                id: None,
                components: c,
            }
        }
        Kind::Trigger | Kind::Exit | Kind::Pickup => {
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
    fn create_gi_volume_spawns_a_default_probe_volume() {
        let mut w = world();
        let mut h = History::new();
        let cmd = create_command(
            Kind::GiVolume,
            Vec3::new(1.0, 4.0, 2.0),
            None,
            &HashSet::new(),
        );
        h.execute(&mut w, &cmd).unwrap();
        let e = lg_command::identity::find_by_name(&w, "GI Volume")[0];
        assert_eq!(*w.get::<GiVolume>(e).unwrap(), GiVolume::default());
        assert_eq!(
            w.get::<Transform>(e).unwrap().translation,
            Vec3::new(1.0, 4.0, 2.0)
        );
        // It is the volume GI uses now (not the automatic one).
        assert!(matches!(
            lg_engine::gi_source(&w, None),
            lg_engine::GiSource::Volume(..)
        ));
        // Resting on the ground: its local box reaches half its height down.
        assert_eq!(
            local_bounds(Kind::GiVolume).min.y,
            -GiVolume::default().half_extents.y
        );
    }

    #[test]
    fn create_exposure_zone_spawns_a_default_zone() {
        let mut w = world();
        let mut h = History::new();
        let cmd = create_command(
            Kind::ExposureZone,
            Vec3::new(3.0, 2.0, -1.0),
            None,
            &HashSet::new(),
        );
        h.execute(&mut w, &cmd).unwrap();
        let e = lg_command::identity::find_by_name(&w, "Exposure Zone")[0];
        assert_eq!(*w.get::<ExposureZone>(e).unwrap(), ExposureZone::default());
        // The camera inside it gets its limits.
        let p = lg_engine::world_exposure(&w, Vec3::new(3.0, 2.0, -1.0));
        assert_eq!(p.min_ev, ExposureZone::default().min_ev);
        assert!(Kind::CREATABLE.contains(&Kind::ExposureZone));
        // An icon for it, seen from a camera 10 m behind it (looking down -Z).
        let view = ViewCamera {
            transform: Transform::from_translation(Vec3::new(3.0, 2.0, 9.0)),
            fov_y: 1.2,
            aspect: 1.5,
        };
        let kinds: Vec<Kind> = icons(&w, &view, |p| p).iter().map(|i| i.kind).collect();
        assert_eq!(kinds, [Kind::ExposureZone]);
    }

    #[test]
    fn every_pickup_preset_creates_a_valid_item() {
        let mut w = world();
        let mut h = History::new();
        for (label, _, kind, respawn) in PICKUP_PRESETS {
            let cmd = create_pickup_command(
                label,
                kind,
                respawn,
                Vec3::new(2.0, 0.0, -3.0),
                &HashSet::new(),
            );
            h.execute(&mut w, &cmd).unwrap();
            let e = lg_command::identity::find_by_name(&w, label)[0];
            let p = w.get::<Pickup>(e).unwrap();
            assert_eq!((p.kind, p.respawn_secs), (kind, respawn));
            assert!((w.get::<Transform>(e).unwrap().translation.y - 0.5).abs() < 1e-6);
        }
        let items = lg_engine::PickupItems::from_world(&w, 64);
        assert_eq!(items.len(), PICKUP_PRESETS.len());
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
