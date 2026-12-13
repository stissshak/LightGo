//! Lights in the editor: creating them, drawing them in the viewport, picking them.
//!
//! A light has no triangles, so the renderer cannot show it and the CPU picker (which
//! raycasts mesh boxes) cannot hit it. The editor therefore draws every light as a small
//! 2D **icon** with the egui painter, at its position projected onto the viewport, and
//! picks lights by clicking their icon: a test in *screen space* (pixels from the mouse),
//! not a 3D raycast. Why screen space? An icon has the same size on screen whatever its
//! distance, so "within 10 points of the cursor" matches what the user sees; a 3D sphere
//! would be tiny far away and huge up close.
//!
//! The selected light also shows its extent as a wireframe: a point light's range sphere
//! (three circles), a spot light's cone, a directional light's direction arrow.

use std::collections::HashSet;
use std::f32::consts::TAU;

use egui::{Color32, Pos2, Stroke};
use lg_command::{Command, EntityId};
use lg_ecs::World;
use lg_engine::lights::rotation_looking_along;
use lg_engine::{DirectionalLight, PointLight, SpotLight};
use lg_math::{Transform, Vec2, Vec3};
use lg_reflect::{Map, Reflect};

use crate::camera::ViewCamera;

/// Click distance (points) within which an icon counts as hit.
pub const ICON_PICK_RADIUS: f32 = 11.0;
/// Icon radius in points.
const ICON_RADIUS: f32 = 7.0;

/// Which kind of light (for icons and the Create menu).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Directional,
    Point,
    Spot,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Directional, Kind::Point, Kind::Spot];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Kind::Directional => "Directional Light",
            Kind::Point => "Point Light",
            Kind::Spot => "Spot Light",
        }
    }
}

/// One light as the viewport shows it this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Icon {
    pub id: u64,
    pub kind: Kind,
    /// Position in viewport points.
    pub screen: Vec2,
    /// Distance from the camera (meters, along its view axis): nearer icons win clicks.
    pub depth: f32,
    /// The light's linear color, for the icon fill.
    pub color: Vec3,
}

/// Every light entity in front of the camera, projected. `to_screen` maps NDC to viewport
/// points (as for every other viewport overlay).
pub fn icons(world: &World, view: &ViewCamera, to_screen: impl Fn(Vec2) -> Vec2) -> Vec<Icon> {
    let mut out = Vec::new();
    for (id, t, d, p, s) in world.query_ref::<(
        &EntityId,
        &Transform,
        Option<&DirectionalLight>,
        Option<&PointLight>,
        Option<&SpotLight>,
    )>() {
        let (kind, color) = match (d, p, s) {
            (_, _, Some(s)) => (Kind::Spot, s.color),
            (_, Some(p), _) => (Kind::Point, p.color),
            (Some(d), _, _) => (Kind::Directional, d.color),
            _ => continue,
        };
        let depth = -view.camera_space(t.translation).z;
        // A zero-length segment projects the point itself (None behind the near plane).
        if let Some((ndc, _)) = view.project_segment(t.translation, t.translation) {
            out.push(Icon {
                id: id.0,
                kind,
                screen: to_screen(ndc),
                depth,
                color,
            });
        }
    }
    out
}

/// The icon under `pointer` (within `radius` points): the nearest to the cursor, and on
/// a tie (overlapping icons) the one nearest to the camera, then the lower id.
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

/// Draw the icons: a disc in the light's color with a white or orange (selected) ring,
/// plus a kind marker (sun rays, a cone tick, nothing for a bulb).
pub fn draw_icons(painter: &egui::Painter, icons: &[Icon], selected: Option<u64>, accent: Color32) {
    for icon in icons {
        let c = egui::pos2(icon.screen.x, icon.screen.y);
        let ring = if Some(icon.id) == selected {
            accent
        } else {
            Color32::from_white_alpha(220)
        };
        // Linear color -> sRGB for display (egui colors are sRGB), clamped.
        let fill = egui::Rgba::from_rgb(
            icon.color.x.clamp(0.0, 1.0),
            icon.color.y.clamp(0.0, 1.0),
            icon.color.z.clamp(0.0, 1.0),
        );
        painter.circle(c, ICON_RADIUS, Color32::from(fill), Stroke::new(2.0, ring));
        match icon.kind {
            Kind::Directional => {
                for i in 0..8 {
                    let a = i as f32 / 8.0 * TAU;
                    let dir = egui::vec2(a.cos(), a.sin());
                    painter.line_segment(
                        [c + dir * (ICON_RADIUS + 2.0), c + dir * (ICON_RADIUS + 6.0)],
                        Stroke::new(1.5, ring),
                    );
                }
            }
            Kind::Spot => {
                painter.line_segment(
                    [
                        c + egui::vec2(-ICON_RADIUS, ICON_RADIUS + 4.0),
                        c + egui::vec2(ICON_RADIUS, ICON_RADIUS + 4.0),
                    ],
                    Stroke::new(2.0, ring),
                );
            }
            Kind::Point => {}
        }
    }
}

/// World-space line segments outlining light `t`'s reach (see the module docs).
#[must_use]
pub fn wireframe(
    t: &Transform,
    dir: Option<&DirectionalLight>,
    point: Option<&PointLight>,
    spot: Option<&SpotLight>,
) -> Vec<(Vec3, Vec3)> {
    const SEGMENTS: usize = 48;
    let rot = t.rotation.normalize();
    let forward = rot * Vec3::NEG_Z;
    let (right, up) = (rot * Vec3::X, rot * Vec3::Y);
    let p = t.translation;
    // A circle of `radius` around `center` in the plane spanned by `a` and `b`.
    let circle = |center: Vec3, a: Vec3, b: Vec3, radius: f32, out: &mut Vec<(Vec3, Vec3)>| {
        let at = |i: usize| {
            let ang = i as f32 / SEGMENTS as f32 * TAU;
            center + (a * ang.cos() + b * ang.sin()) * radius
        };
        for i in 0..SEGMENTS {
            out.push((at(i), at(i + 1)));
        }
    };
    let mut lines = Vec::new();
    if let Some(s) = spot {
        let outer = s.outer_angle_deg.clamp(0.1, 89.9).to_radians();
        // The cone's end cap: where the axis reaches `range`, of radius range * tan.
        let length = s.range;
        let cap = p + forward * length;
        let r = length * outer.tan();
        circle(cap, right, up, r, &mut lines);
        for k in 0..4 {
            let a = k as f32 / 4.0 * TAU;
            lines.push((p, cap + (right * a.cos() + up * a.sin()) * r));
        }
        lines.push((p, cap));
    } else if let Some(pl) = point {
        // The range sphere as three great circles.
        circle(p, Vec3::X, Vec3::Y, pl.range, &mut lines);
        circle(p, Vec3::X, Vec3::Z, pl.range, &mut lines);
        circle(p, Vec3::Y, Vec3::Z, pl.range, &mut lines);
    } else if dir.is_some() {
        // Parallel rays: an arrow from the icon along the light, and four companions.
        let length = 3.0;
        lines.push((p, p + forward * length));
        let head = p + forward * length;
        lines.push((head, head - forward * 0.5 + right * 0.25));
        lines.push((head, head - forward * 0.5 - right * 0.25));
        for k in 0..4 {
            let a = k as f32 / 4.0 * TAU;
            let o = (right * a.cos() + up * a.sin()) * 0.6;
            lines.push((p + o, p + o + forward * length * 0.7));
        }
    }
    lines
}

/// Draw [`wireframe`] for entity `e`, if it is a light.
pub fn draw_wireframe(
    painter: &egui::Painter,
    view: &ViewCamera,
    world: &World,
    e: lg_ecs::Entity,
    stroke: Stroke,
    to_screen: impl Fn(Vec2) -> Pos2,
) {
    let Some(t) = world.get::<Transform>(e) else {
        return;
    };
    let lines = wireframe(
        t,
        world.get::<DirectionalLight>(e),
        world.get::<PointLight>(e),
        world.get::<SpotLight>(e),
    );
    for (a, b) in lines {
        if let Some((a, b)) = view.project_segment(a, b) {
            painter.line_segment([to_screen(a), to_screen(b)], stroke);
        }
    }
}

/// How much of the scene "focus" (F) should frame around light `e`: half its range for
/// point and spot lights, 2 m for a directional light; `None` if `e` is not a light.
#[must_use]
pub fn focus_radius(world: &World, e: lg_ecs::Entity) -> Option<f32> {
    if let Some(p) = world.get::<PointLight>(e) {
        return Some((p.range * 0.5).max(1.0));
    }
    if let Some(s) = world.get::<SpotLight>(e) {
        return Some((s.range * 0.5).max(1.0));
    }
    world.get::<DirectionalLight>(e).map(|_| 2.0)
}

/// A `spawn` for a new light of `kind` at `position`, named like the kind ("Point Light",
/// "Point Light_2"...). Directional lights look down at 50 degrees; spot lights straight
/// down.
#[must_use]
pub fn create_command(kind: Kind, position: Vec3, taken: &HashSet<String>) -> Command {
    let rotation = match kind {
        Kind::Directional => rotation_looking_along(Vec3::new(0.45, -1.2, -0.55)),
        Kind::Spot => rotation_looking_along(Vec3::NEG_Y),
        Kind::Point => lg_math::Quat::IDENTITY,
    };
    let mut components = Map::new();
    components.insert(
        "Transform",
        Transform {
            translation: position,
            rotation,
            scale: Vec3::ONE,
        }
        .to_value(),
    );
    let (name, value) = match kind {
        Kind::Directional => ("DirectionalLight", DirectionalLight::default().to_value()),
        Kind::Point => ("PointLight", PointLight::default().to_value()),
        Kind::Spot => ("SpotLight", SpotLight::default().to_value()),
    };
    components.insert(name, value);
    Command::Spawn {
        name: Some(crate::hierarchy::unique_name(kind.label(), taken)),
        id: None,
        components,
    }
}

/// Where a new light goes: `ground` (the "spawn at camera" point on the floor) lifted
/// 2.5 m for point and spot lights (so they light the floor around it), 8 m for a
/// directional light (its position does not matter; up there its icon is out of the way).
#[must_use]
pub fn create_position(kind: Kind, ground: Vec3) -> Vec3 {
    ground
        + Vec3::Y
            * match kind {
                Kind::Directional => 8.0,
                Kind::Point | Kind::Spot => 2.5,
            }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_engine::reflect::register_world_types;

    fn icon(id: u64, x: f32, y: f32, depth: f32) -> Icon {
        Icon {
            id,
            kind: Kind::Point,
            screen: Vec2::new(x, y),
            depth,
            color: Vec3::ONE,
        }
    }

    #[test]
    fn icon_picking_in_screen_space() {
        let icons = [icon(1, 100.0, 100.0, 5.0), icon(2, 108.0, 100.0, 2.0)];
        // Nearest to the cursor wins.
        assert_eq!(pick_icon(&icons, Vec2::new(101.0, 100.0), 11.0), Some(1));
        assert_eq!(pick_icon(&icons, Vec2::new(107.0, 101.0), 11.0), Some(2));
        // Equal distance: nearer to the camera wins.
        assert_eq!(pick_icon(&icons, Vec2::new(104.0, 100.0), 11.0), Some(2));
        // Too far from both.
        assert_eq!(pick_icon(&icons, Vec2::new(130.0, 100.0), 11.0), None);
        assert_eq!(pick_icon(&[], Vec2::ZERO, 11.0), None);
    }

    #[test]
    fn lights_project_to_icons_in_front_of_the_camera() {
        let mut w = World::new();
        register_world_types(&mut w);
        let mut ids = HashSet::new();
        for (kind, pos) in [
            (Kind::Point, Vec3::new(0.0, 0.0, -10.0)), // straight ahead
            (Kind::Spot, Vec3::new(0.0, 0.0, 10.0)),   // behind: no icon
        ] {
            let cmd = create_command(kind, pos, &ids);
            ids.insert(kind.label().to_owned());
            lg_command::execute(&mut w, &cmd).unwrap();
        }
        let view = ViewCamera {
            transform: Transform::IDENTITY, // at the origin looking down -Z
            fov_y: 1.0,
            aspect: 1.0,
        };
        // NDC -> a 200 x 200 viewport.
        let icons = icons(&w, &view, |ndc| (ndc + Vec2::ONE) * 100.0);
        assert_eq!(icons.len(), 1);
        let i = icons[0];
        assert_eq!(i.kind, Kind::Point);
        assert!((i.screen - Vec2::splat(100.0)).length() < 1e-3, "{i:?}");
        assert!((i.depth - 10.0).abs() < 1e-4);
        assert_eq!(
            pick_icon(&icons, Vec2::new(105.0, 95.0), ICON_PICK_RADIUS),
            Some(i.id)
        );
    }

    #[test]
    fn create_commands_spawn_named_aimed_lights() {
        let mut w = World::new();
        register_world_types(&mut w);
        let taken: HashSet<String> = ["Spot Light".to_owned()].into();
        let cmd = create_command(Kind::Spot, Vec3::new(1.0, 2.5, 3.0), &taken);
        lg_command::execute(&mut w, &cmd).unwrap();
        let e = lg_command::identity::find_by_name(&w, "Spot Light_2")[0];
        let t = w.get::<Transform>(e).unwrap();
        assert!(
            (t.rotation * Vec3::NEG_Z - Vec3::NEG_Y).length() < 1e-5,
            "points down"
        );
        assert_eq!(w.get::<SpotLight>(e), Some(&SpotLight::default()));
        assert_eq!(
            create_position(Kind::Point, Vec3::new(1.0, 0.0, 2.0)),
            Vec3::new(1.0, 2.5, 2.0)
        );
    }

    #[test]
    fn wireframes_outline_the_reach() {
        let t = Transform::from_translation(Vec3::new(0.0, 3.0, 0.0));
        let point = PointLight {
            range: 4.0,
            ..PointLight::default()
        };
        let lines = wireframe(&t, None, Some(&point), None);
        assert_eq!(lines.len(), 3 * 48);
        assert!(
            lines
                .iter()
                .all(|(a, _)| ((*a - t.translation).length() - 4.0).abs() < 1e-4),
            "every point on the range sphere"
        );
        // A spot pointing down (-Z turned to -Y): its cap is `range` below the light.
        let down = Transform {
            rotation: rotation_looking_along(Vec3::NEG_Y),
            ..t
        };
        let spot = SpotLight {
            range: 5.0,
            outer_angle_deg: 45.0,
            ..SpotLight::default()
        };
        let lines = wireframe(&down, None, None, Some(&spot));
        let axis = lines.last().unwrap();
        assert!(
            (axis.1 - Vec3::new(0.0, -2.0, 0.0)).length() < 1e-4,
            "{axis:?}"
        );
        // tan(45 deg) = 1: the cap circle has radius 5.
        assert!(((lines[0].0 - axis.1).length() - 5.0).abs() < 1e-3);
        assert!(!wireframe(&t, Some(&DirectionalLight::default()), None, None).is_empty());
        assert!(wireframe(&t, None, None, None).is_empty());
    }
}
