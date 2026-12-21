//! The transform gizmo: handles drawn over the selected entity that move (W), rotate (E)
//! or scale (R) it with the mouse, like Unity's and Godot's. X toggles world/local space.
//!
//! The math is plain functions and small drag structs (tested below without a window);
//! [`GizmoState::viewport_ui`] wires them to egui: drawing, hover, drag, cancel.
//!
//! ## Translate: dragging along an axis, in 3D
//!
//! The mouse moves in 2D, the entity must move along a 3D line. The naive approach
//! ("project the mouse movement onto the arrow's screen direction, scale by some factor")
//! drifts: the factor depends on depth and perspective. The exact approach used here:
//!
//! 1. The axis is a 3D line: `P(t) = start + t * axis`.
//! 2. The mouse is a 3D ray from the eye through the cursor: `Q(s) = eye + s * dir`.
//! 3. Find the point on the axis line *closest* to the mouse ray: its `t`.
//!
//! At drag start we remember `t0`; each frame the entity is placed at
//! `start + (t - t0) * axis`. So the point of the arrow you grabbed stays under the
//! cursor, at any distance and angle. (If the axis points straight at the camera, the two
//! lines are parallel and there is no unique closest point: the drag pauses.)
//!
//! Closest points of two lines (`u` = axis, `v` = ray direction, `w0 = start - eye`):
//!
//! ```text
//! a = u.u   b = u.v   c = v.v   d = u.w0   e = v.w0
//! t = (b e - c d) / (a c - b^2)        (denominator 0 <=> parallel)
//! ```
//!
//! ## Rotate: the angle between two screen vectors
//!
//! Each axis gets a ring: the circle around the entity in the plane perpendicular to that
//! axis, projected to the screen (an ellipse). Grab a ring and drag around the entity's
//! projected center `c`: the rotation angle is the angle swept by the vector from `c` to
//! the cursor, `a = press - c` to `b = cursor - c`:
//!
//! ```text
//! angle = atan2(a x b, a . b)      (a x b = a.x b.y - a.y b.x, the 2D cross product)
//! ```
//!
//! `atan2` of the sine-like cross and cosine-like dot gives the *signed* angle in
//! (-180°, 180°]; summing it frame by frame lets a drag go round more than once. Screen
//! y points down, so a positive angle is clockwise on screen. Which way that turns the
//! entity depends on where the axis points: seen from the tip of an axis, a positive
//! rotation about it (right-hand rule) is counter-clockwise. So if the axis points
//! *towards* the camera we negate the angle, if it points away we keep it.
//!
//! ## Scale: along a local axis
//!
//! A `Transform` applies scale first, in the entity's own (local) frame: `world = T * R *
//! S * local`. So `scale.x` always stretches along the entity's *own* X axis, wherever it
//! points after rotation, and the scale handles always follow the local axes (the space
//! toggle does not apply). Dragging an axis handle uses the translate math on the local
//! axis line: the grabbed point was `t0` from the center, it is now `t`, so the scale is
//! multiplied by `t / t0`: drag the tip twice as far out, the scale doubles. The center
//! handle scales uniformly by `2^(pixels dragged right-and-up / 120)`: exponential, so
//! equal mouse moves feel equal at any size, and it can never reach zero or flip.
//!
//! ## Local vs world space
//!
//! World space uses the world axes; local space the entity's rotated axes
//! (`rotation * X`, ...). For translate only the line changes. For rotate, the formulas
//! coincide: rotating by `R(a, θ)` about a *world* axis `a` is `q' = R(a, θ) q`; about the
//! entity's *local* axis `e` it is `q' = q R(e, θ)`, and since `q R(e, θ) q⁻¹ =
//! R(q e, θ)`, that equals `R(q e, θ) q`. So both are "pre-multiply by a rotation about
//! the axis as seen in the world": only which axis we pass differs.
//!
//! ## Snapping (Ctrl), undo, cancel
//!
//! Ctrl rounds: world-space translate rounds the coordinate to the grid, local-space
//! translate the distance moved (a rotated object has no grid of its own); rotate rounds
//! the angle turned; scale rounds the scale value (axis) or the multiplier (uniform).
//! Steps come from View > Snapping (`settings.rs`).
//!
//! Every frame of a drag is a `set_field` through `Doc::execute_merge`, so the whole drag
//! is *one* undo step (see `lg_command::history`). Escape mid-drag cancels it:
//! `History::cancel_merge` reverts that open step and removes it, as if the drag never
//! happened.
//!
//! The handles are drawn with egui's painter, in 2D, over the ray-traced image: a gizmo
//! must always be visible, never hidden behind the geometry it moves.
//!
//! ## Several entities: a virtual pivot
//!
//! With a multi-selection the gizmo sits on a **pivot**: the center of the selection or
//! the active entity (toolbar), oriented like the active entity. The drag math above
//! runs unchanged on that pivot transform; each frame the change of the pivot
//! (`lg_command::multi::GroupDelta::between(start, now)`) is applied to every selected
//! entity's *start* transform (`apply_group_delta`): rotation swings positions around the
//! pivot and turns the entities, scale spreads positions out from it. Always from the
//! start transforms, never incrementally, so no rounding error accumulates over a long
//! drag. Each frame is one `batch` of `set_component`s, and `History` merges a batch with
//! the same entities into the same open step: still one undo step per drag. "Individual"
//! pivot = every entity rotates and scales about its own origin.

use egui::{Color32, CursorIcon, Pos2, Stroke};
use lg_command::multi::{GroupDelta, apply_group_delta};
use lg_command::{Command, EntityRef};
use lg_math::{Quat, Transform, Vec2, Vec3};
use lg_reflect::{Reflect, Value};

use crate::camera::ViewCamera;
use crate::doc::Doc;
use crate::settings::SnapSettings;

/// Handle length as a fraction of the distance to the camera, so the gizmo has the same
/// size on screen however far away the entity is.
pub const SCREEN_SIZE: f32 = 0.18;
/// How close (in points) the cursor must be to a handle to grab it.
pub const GRAB_DISTANCE: f32 = 9.0;
/// Radius (points) of the uniform-scale handle's grab area.
pub const CENTER_GRAB: f32 = 11.0;
/// Uniform scale: dragging this many points right (or up) doubles the size.
pub const UNIFORM_SCALE_PX: f32 = 120.0;
/// The scale handles never go below this (zero would collapse the entity and its collider
/// for good: no handle can grow it back by a ratio).
pub const MIN_SCALE: f32 = 0.01;
/// Line segments per rotation ring.
const RING_SEGMENTS: usize = 64;

/// The world axes, in X, Y, Z order (index = axis number).
pub const AXES: [Vec3; 3] = [Vec3::X, Vec3::Y, Vec3::Z];
const AXIS_NAMES: [&str; 3] = ["X", "Y", "Z"];
const AXIS_COLORS: [Color32; 3] = [
    Color32::from_rgb(235, 75, 75),
    Color32::from_rgb(110, 210, 80),
    Color32::from_rgb(80, 140, 255),
];
const HOT_COLOR: Color32 = Color32::from_rgb(255, 240, 120);

/// What dragging the handles does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GizmoMode {
    #[default]
    Translate,
    Rotate,
    Scale,
}

impl GizmoMode {
    pub const ALL: [Self; 3] = [Self::Translate, Self::Rotate, Self::Scale];

    /// From `translate` / `rotate` / `scale` (also `move`, `w`, `e`, `r`), any case: for
    /// `LIGHTGO_EDITOR_GIZMO`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "translate" | "move" | "w" => Some(Self::Translate),
            "rotate" | "e" => Some(Self::Rotate),
            "scale" | "r" => Some(Self::Scale),
            _ => None,
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Translate => "Move",
            Self::Rotate => "Rotate",
            Self::Scale => "Scale",
        }
    }

    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Translate => "W",
            Self::Rotate => "E",
            Self::Scale => "R",
        }
    }

    /// The `Transform` field this mode edits.
    #[must_use]
    pub fn field(self) -> &'static str {
        match self {
            Self::Translate => "translation",
            Self::Rotate => "rotation",
            Self::Scale => "scale",
        }
    }
}

/// Which axes translate and rotate use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Space {
    #[default]
    World,
    Local,
}

impl Space {
    #[must_use]
    pub fn toggled(self) -> Self {
        match self {
            Self::World => Self::Local,
            Self::Local => Self::World,
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::World => "World",
            Self::Local => "Local",
        }
    }
}

/// The three handle directions (unit vectors, world space) for an entity with this
/// rotation: the world axes, or the entity's own axes.
#[must_use]
pub fn axis_dirs(rotation: Quat, space: Space) -> [Vec3; 3] {
    match space {
        Space::World => AXES,
        Space::Local => {
            let q = rotation.normalize();
            AXES.map(|a| (q * a).normalize())
        }
    }
}

/// Round `value` to a multiple of `step` (no-op for a non-positive step).
#[must_use]
pub fn snap_to(value: f32, step: f32) -> f32 {
    if step > 0.0 {
        (value / step).round() * step
    } else {
        value
    }
}

/// The parameter `t` of the point on the line `origin + t * axis` closest to the ray
/// `ray_origin + s * ray_dir`. `None` when the two are (nearly) parallel.
#[must_use]
pub fn closest_axis_param(
    origin: Vec3,
    axis: Vec3,
    ray_origin: Vec3,
    ray_dir: Vec3,
) -> Option<f32> {
    let w0 = origin - ray_origin;
    let (a, b, c) = (axis.dot(axis), axis.dot(ray_dir), ray_dir.dot(ray_dir));
    let (d, e) = (axis.dot(w0), ray_dir.dot(w0));
    let denom = a * c - b * b;
    // Relative threshold: about 1.5 degrees between the axis and the view ray.
    if denom.abs() < 1e-3 * a * c {
        return None;
    }
    Some((b * e - c * d) / denom)
}

/// Signed angle (radians) from screen vector `a` to `b`, in (-pi, pi]. Screen y points
/// down, so positive = clockwise on screen.
#[must_use]
pub fn screen_angle(a: Vec2, b: Vec2) -> f32 {
    a.perp_dot(b).atan2(a.dot(b))
}

// ---- translate -------------------------------------------------------------------------

/// A translate drag: the axis line, where the entity started and where on the axis it was
/// grabbed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AxisDrag {
    pub axis: usize,
    /// Unit direction of the axis in world space (a world axis, or a local one).
    pub dir: Vec3,
    pub space: Space,
    pub start: Vec3,
    pub grab_t: f32,
}

impl AxisDrag {
    /// Start dragging along `dir` (handle number `axis`) from `start`, grabbed by the mouse
    /// ray. `None` if the axis points at the camera.
    #[must_use]
    pub fn begin(
        axis: usize,
        dir: Vec3,
        space: Space,
        start: Vec3,
        ray: (Vec3, Vec3),
    ) -> Option<Self> {
        let grab_t = closest_axis_param(start, dir, ray.0, ray.1)?;
        Some(Self {
            axis,
            dir,
            space,
            start,
            grab_t,
        })
    }

    /// The entity's position for the current mouse ray, `snap` = grid step while Ctrl is
    /// held (see the module docs). `None` while the axis is parallel to the ray.
    #[must_use]
    pub fn position(&self, ray: (Vec3, Vec3), snap: Option<f32>) -> Option<Vec3> {
        let t = closest_axis_param(self.start, self.dir, ray.0, ray.1)?;
        // Clamp: with the axis almost parallel to the ray, `t` can shoot off to
        // kilometers in one frame.
        let mut delta = (t - self.grab_t).clamp(-10_000.0, 10_000.0);
        let step = snap.filter(|s| *s > 0.0);
        if let (Some(step), Space::Local) = (step, self.space) {
            // A rotated object has no grid: snap the distance moved instead.
            delta = snap_to(delta, step);
        }
        let mut p = self.start + self.dir * delta;
        if let (Some(step), Space::World) = (step, self.space) {
            p[self.axis] = snap_to(p[self.axis], step);
        }
        Some(p)
    }
}

// ---- rotate ----------------------------------------------------------------------------

/// A rotate drag: the axis, the rotation at the start, and the angle swept so far by the
/// cursor around the projected center.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RotateDrag {
    pub axis: usize,
    /// Unit rotation axis in world space.
    pub dir: Vec3,
    pub start: Quat,
    /// The entity's center on screen (points).
    pub center: Vec2,
    /// `-1` if the axis points towards the camera (screen clockwise = negative rotation),
    /// `+1` if away. See the module docs.
    pub sign: f32,
    /// Cursor vector from `center` at the last update.
    last: Vec2,
    /// Radians swept since the press, unsnapped.
    pub angle: f32,
}

impl RotateDrag {
    /// Below this distance (points) from the center the cursor's direction is noise.
    const DEAD_ZONE: f32 = 2.0;

    /// Start at screen point `press`. `to_eye` = camera position - entity position.
    /// `None` if the press is right on the center (no direction to measure from).
    #[must_use]
    pub fn begin(
        axis: usize,
        dir: Vec3,
        start: Quat,
        center: Vec2,
        press: Vec2,
        to_eye: Vec3,
    ) -> Option<Self> {
        let last = press - center;
        if last.length() < Self::DEAD_ZONE {
            return None;
        }
        Some(Self {
            axis,
            dir: dir.normalize(),
            start,
            center,
            sign: if dir.dot(to_eye) > 0.0 { -1.0 } else { 1.0 },
            last,
            angle: 0.0,
        })
    }

    /// Follow the cursor (screen points): add the angle swept since the last update.
    /// Returns the total angle (radians, positive = right-handed about `dir`).
    pub fn update(&mut self, cursor: Vec2) -> f32 {
        let v = cursor - self.center;
        if v.length() >= Self::DEAD_ZONE {
            // Small steps, summed: a drag may go round several times.
            self.angle += self.sign * screen_angle(self.last, v);
            self.last = v;
        }
        self.angle
    }

    /// The angle to apply: the swept angle, rounded to `snap_deg` degrees if snapping.
    #[must_use]
    pub fn snapped_angle(&self, snap_deg: Option<f32>) -> f32 {
        match snap_deg {
            Some(step) => snap_to(self.angle, step.to_radians()),
            None => self.angle,
        }
    }

    /// The entity's rotation after turning `angle` radians about the axis.
    #[must_use]
    pub fn rotation(&self, angle: f32) -> Quat {
        rotate_about(self.start, self.dir, angle)
    }
}

/// `start` turned by `angle` radians about the world-space axis `dir`. For a local axis,
/// pass `start * local_axis` (see "Local vs world space" in the module docs).
#[must_use]
pub fn rotate_about(start: Quat, dir: Vec3, angle: f32) -> Quat {
    (Quat::from_axis_angle(dir.normalize(), angle) * start).normalize()
}

// ---- scale -----------------------------------------------------------------------------

/// Which part of the scale gizmo is dragged.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScaleKind {
    /// One local axis: `dir` is it in world space, `grab_t` where it was grabbed.
    Axis { axis: usize, dir: Vec3, grab_t: f32 },
    /// The center: all three components by the same factor; `press` in screen points.
    Uniform { press: Vec2 },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScaleDrag {
    pub kind: ScaleKind,
    /// The entity's position (the axis lines go through it).
    pub origin: Vec3,
    /// The scale at the press.
    pub start: Vec3,
}

/// The uniform-scale multiplier for a cursor offset from the press (screen points).
#[must_use]
pub fn uniform_factor(offset: Vec2) -> f32 {
    // Right or up (screen y is down) grows.
    2f32.powf((offset.x - offset.y) / UNIFORM_SCALE_PX)
}

impl ScaleDrag {
    /// Grab local axis `axis` (world direction `dir`) with the mouse ray. `None` if the
    /// axis points at the camera or the grab is (almost) at the center, where a ratio of
    /// distances means nothing.
    #[must_use]
    pub fn begin_axis(
        axis: usize,
        dir: Vec3,
        origin: Vec3,
        start: Vec3,
        ray: (Vec3, Vec3),
    ) -> Option<Self> {
        let grab_t = closest_axis_param(origin, dir, ray.0, ray.1)?;
        if grab_t.abs() < 1e-3 {
            return None;
        }
        Some(Self {
            kind: ScaleKind::Axis { axis, dir, grab_t },
            origin,
            start,
        })
    }

    #[must_use]
    pub fn begin_uniform(origin: Vec3, start: Vec3, press: Vec2) -> Self {
        Self {
            kind: ScaleKind::Uniform { press },
            origin,
            start,
        }
    }

    /// The new scale for this frame's mouse ray and cursor (points); `snap` = step while
    /// Ctrl is held. `None` while an axis is parallel to the view ray.
    #[must_use]
    pub fn scale(&self, ray: (Vec3, Vec3), cursor: Vec2, snap: Option<f32>) -> Option<Vec3> {
        let snap = snap.filter(|s| *s > 0.0);
        match self.kind {
            ScaleKind::Axis { axis, dir, grab_t } => {
                let t = closest_axis_param(self.origin, dir, ray.0, ray.1)?;
                let factor = (t / grab_t).clamp(-1_000.0, 1_000.0);
                let mut s = self.start;
                let mut v = self.start[axis] * factor;
                if let Some(step) = snap {
                    v = snap_to(v, step);
                }
                // Not below MIN_SCALE: dragging through the center would otherwise flip
                // the entity inside out (a negative scale mirrors it).
                s[axis] = v.max(MIN_SCALE);
                Some(s)
            }
            ScaleKind::Uniform { press } => {
                let mut factor = uniform_factor(cursor - press);
                if let Some(step) = snap {
                    factor = snap_to(factor, step).max(step);
                }
                Some((self.start * factor).max(Vec3::splat(MIN_SCALE)))
            }
        }
    }
}

// ---- the drag in progress --------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DragKind {
    Translate(AxisDrag),
    Rotate(RotateDrag),
    Scale(ScaleDrag),
}

/// What the gizmo moves: one entity, or a group around a pivot.
#[derive(Debug, Clone, PartialEq)]
pub struct GizmoTarget {
    /// The (top-level) entities and their transforms now.
    pub entities: Vec<(u64, Transform)>,
    /// Where the gizmo sits. For one entity: exactly its transform (the classic
    /// single-entity gizmo). For a group: the pivot point, the active entity's rotation,
    /// unit scale.
    pub pivot: Transform,
    /// Group only: rotate and scale each entity about its own origin.
    pub individual: bool,
}

impl GizmoTarget {
    /// The gizmo for one entity.
    #[must_use]
    pub fn single(id: u64, t: Transform) -> Self {
        Self {
            entities: vec![(id, t)],
            pivot: t,
            individual: false,
        }
    }

    fn same_entities(&self, other: &[(u64, Transform)]) -> bool {
        self.entities.len() == other.len()
            && self.entities.iter().zip(other).all(|(a, b)| a.0 == b.0)
    }
}

/// A drag of the gizmo: the entities' and the pivot's transforms when it started, and
/// the handle math.
#[derive(Debug, Clone, PartialEq)]
pub struct Drag {
    /// The target as it was when the drag started.
    pub start: GizmoTarget,
    pub kind: DragKind,
}

/// One frame of mouse input during a drag.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DragInput {
    /// World ray through the cursor.
    pub ray: (Vec3, Vec3),
    /// Cursor in screen points.
    pub cursor: Vec2,
    /// Ctrl held.
    pub snap: bool,
}

impl Drag {
    #[must_use]
    pub fn mode(&self) -> GizmoMode {
        match self.kind {
            DragKind::Translate(_) => GizmoMode::Translate,
            DragKind::Rotate(_) => GizmoMode::Rotate,
            DragKind::Scale(_) => GizmoMode::Scale,
        }
    }

    /// The handle being dragged.
    #[must_use]
    pub fn handle(&self) -> Handle {
        match self.kind {
            DragKind::Translate(d) => Handle::Axis(d.axis),
            DragKind::Rotate(d) => Handle::Axis(d.axis),
            DragKind::Scale(ScaleDrag {
                kind: ScaleKind::Axis { axis, .. },
                ..
            }) => Handle::Axis(axis),
            DragKind::Scale(_) => Handle::Center,
        }
    }

    /// The new field value for this frame (`None`: nothing to apply this frame).
    pub fn value(&mut self, input: &DragInput, snaps: &SnapSettings) -> Option<Value> {
        match &mut self.kind {
            DragKind::Translate(d) => d
                .position(input.ray, input.snap.then_some(snaps.translate))
                .map(|p| p.to_value()),
            DragKind::Rotate(d) => {
                d.update(input.cursor);
                let angle = d.snapped_angle(input.snap.then_some(snaps.rotate_deg));
                Some(d.rotation(angle).to_value())
            }
            DragKind::Scale(d) => d
                .scale(input.ray, input.cursor, input.snap.then_some(snaps.scale))
                .map(|s| s.to_value()),
        }
    }

    /// The command that puts `value` (the pivot's new translation, rotation or scale)
    /// into effect: one entity's `set_field` (exactly the single-entity gizmo), or for a
    /// group a `batch` of `set_component`s computed from the start transforms (see the
    /// module docs).
    #[must_use]
    pub fn command(&self, value: Value) -> Command {
        let start = &self.start;
        if let [(id, _)] = start.entities.as_slice() {
            return Command::SetField {
                entity: EntityRef::Id(*id),
                component: "Transform".into(),
                path: self.mode().field().into(),
                value,
            };
        }
        let mut now = start.pivot;
        match self.mode() {
            GizmoMode::Translate => {
                now.translation = Vec3::from_value(&value).unwrap_or(now.translation);
            }
            GizmoMode::Rotate => now.rotation = Quat::from_value(&value).unwrap_or(now.rotation),
            GizmoMode::Scale => now.scale = Vec3::from_value(&value).unwrap_or(now.scale),
        }
        let delta = GroupDelta::between(&start.pivot, &now);
        Command::Batch {
            commands: start
                .entities
                .iter()
                .map(|(id, t)| {
                    let pivot = if start.individual {
                        t.translation
                    } else {
                        start.pivot.translation
                    };
                    Command::SetComponent {
                        entity: EntityRef::Id(*id),
                        component: "Transform".into(),
                        value: apply_group_delta(t, pivot, &delta).to_value(),
                    }
                })
                .collect(),
        }
    }
}

// ---- handles on screen -----------------------------------------------------------------

/// A grabbable part of the gizmo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    /// Arrow (translate), ring (rotate) or cube-tipped line (scale) of axis 0, 1, 2.
    Axis(usize),
    /// The uniform-scale handle at the center.
    Center,
}

/// One segment of a projected rotation ring. `front`: on the camera's side of the entity
/// (only that half is grabbable, so the ring you see is the ring you get).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RingSegment {
    pub a: Vec2,
    pub b: Vec2,
    pub front: bool,
}

/// The gizmo projected to the screen (points), for drawing and hit-testing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Shapes {
    /// The entity's position on screen.
    pub center: Option<Vec2>,
    /// Translate arrows / scale lines: start and end on screen.
    pub axes: [Option<(Vec2, Vec2)>; 3],
    /// Rotation rings.
    pub rings: [Vec<RingSegment>; 3],
}

/// Handle size in world units for an entity at `origin`: constant on screen.
#[must_use]
pub fn world_size(view: &ViewCamera, origin: Vec3) -> f32 {
    (origin - view.transform.translation).length().max(0.1) * SCREEN_SIZE
}

/// Project the gizmo of `mode` with axis directions `dirs` at `origin`. `to_screen` maps
/// NDC to screen points.
#[must_use]
pub fn shapes(
    mode: GizmoMode,
    dirs: [Vec3; 3],
    view: &ViewCamera,
    origin: Vec3,
    to_screen: impl Fn(Vec2) -> Vec2,
) -> Shapes {
    let size = world_size(view, origin);
    let seg = |a: Vec3, b: Vec3| {
        view.project_segment(a, b)
            .map(|(a, b)| (to_screen(a), to_screen(b)))
    };
    let mut out = Shapes {
        center: seg(origin, origin).map(|(a, _)| a),
        ..Shapes::default()
    };
    match mode {
        GizmoMode::Translate | GizmoMode::Scale => {
            out.axes = dirs.map(|d| seg(origin, origin + d * size));
        }
        GizmoMode::Rotate => {
            let to_eye = view.transform.translation - origin;
            for (i, d) in dirs.iter().enumerate() {
                // Two unit vectors spanning the ring's plane (perpendicular to the axis).
                let (u, v) = d.any_orthonormal_pair();
                let point = |k: usize| {
                    let a = k as f32 / RING_SEGMENTS as f32 * std::f32::consts::TAU;
                    origin + (u * a.cos() + v * a.sin()) * size
                };
                out.rings[i] = (0..RING_SEGMENTS)
                    .filter_map(|k| {
                        let (p, q) = (point(k), point(k + 1));
                        let front = ((p + q) * 0.5 - origin).dot(to_eye) >= -1e-4 * size;
                        seg(p, q).map(|(a, b)| RingSegment { a, b, front })
                    })
                    .collect();
            }
        }
    }
    out
}

/// Distance from point `p` to the segment `a..b` (2D).
#[must_use]
pub fn distance_to_segment(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    let ab = b - a;
    let t = if ab.length_squared() > 0.0 {
        ((p - a).dot(ab) / ab.length_squared()).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (a + ab * t - p).length()
}

/// Which segment (if any) is under the cursor: the nearest within `max_distance`.
#[must_use]
pub fn hovered_axis(
    cursor: Vec2,
    arrows: &[Option<(Vec2, Vec2)>; 3],
    max_distance: f32,
) -> Option<usize> {
    arrows
        .iter()
        .enumerate()
        .filter_map(|(i, seg)| seg.map(|(a, b)| (i, distance_to_segment(cursor, a, b))))
        .filter(|(_, d)| *d <= max_distance)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

/// The handle under the cursor (screen points), if any.
#[must_use]
pub fn hit_test(mode: GizmoMode, shapes: &Shapes, cursor: Vec2) -> Option<Handle> {
    match mode {
        GizmoMode::Translate => hovered_axis(cursor, &shapes.axes, GRAB_DISTANCE).map(Handle::Axis),
        GizmoMode::Scale => {
            if shapes
                .center
                .is_some_and(|c| (c - cursor).length() <= CENTER_GRAB)
            {
                return Some(Handle::Center);
            }
            // The cube tips are a little easier to hit than the lines.
            let tip = shapes
                .axes
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.map(|(_, b)| (i, (b - cursor).length())))
                .filter(|(_, d)| *d <= GRAB_DISTANCE + 3.0)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(i, _)| i);
            tip.or_else(|| hovered_axis(cursor, &shapes.axes, GRAB_DISTANCE))
                .map(Handle::Axis)
        }
        GizmoMode::Rotate => shapes
            .rings
            .iter()
            .enumerate()
            .filter_map(|(i, ring)| {
                ring.iter()
                    .filter(|s| s.front)
                    .map(|s| distance_to_segment(cursor, s.a, s.b))
                    .min_by(f32::total_cmp)
                    .map(|d| (i, d))
            })
            .filter(|(_, d)| *d <= GRAB_DISTANCE)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| Handle::Axis(i)),
    }
}

// ---- the gizmo in the viewport ---------------------------------------------------------

/// The gizmo's state: mode, space and the drag in progress.
#[derive(Debug, Clone, Default)]
pub struct GizmoState {
    pub mode: GizmoMode,
    pub space: Space,
    pub drag: Option<Drag>,
}

/// What [`GizmoState::viewport_ui`] tells the viewport.
#[derive(Debug, Clone, Default)]
pub struct GizmoOutput {
    /// The pointer is on a handle or dragging one: clicks are not picks.
    pub busy: bool,
    /// For the status bar.
    pub error: Option<String>,
    /// For the status bar.
    pub info: Option<String>,
}

/// Everything about the viewport the gizmo needs this frame.
pub struct ViewportCtx<'a> {
    pub response: &'a egui::Response,
    pub painter: &'a egui::Painter,
    pub view: &'a ViewCamera,
    /// NDC -> screen points.
    pub to_screen: &'a dyn Fn(Vec2) -> Pos2,
    /// Screen points -> world ray.
    pub ray_at: &'a dyn Fn(Pos2) -> (Vec3, Vec3),
}

impl GizmoState {
    /// W / E / R pick the mode, X toggles world/local. The caller skips this while text
    /// fields have the keyboard or the fly camera uses WASD/QE.
    pub fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.drag.is_some() {
            return; // Switching mode mid-drag would leave the drag half-applied.
        }
        let key = |k| ctx.input(|i| i.key_pressed(k) && i.modifiers.is_none());
        if key(egui::Key::W) {
            self.mode = GizmoMode::Translate;
        }
        if key(egui::Key::E) {
            self.mode = GizmoMode::Rotate;
        }
        if key(egui::Key::R) {
            self.mode = GizmoMode::Scale;
        }
        if key(egui::Key::X) {
            self.space = self.space.toggled();
        }
    }

    /// Toolbar buttons: the three modes and the space toggle.
    pub fn toolbar_ui(&mut self, ui: &mut egui::Ui) {
        for mode in GizmoMode::ALL {
            ui.selectable_value(
                &mut self.mode,
                mode,
                format!("{} ({})", mode.label(), mode.key()),
            )
            .on_hover_text(match mode {
                GizmoMode::Translate => "Move along an axis (drag an arrow)",
                GizmoMode::Rotate => "Rotate about an axis (drag a ring around the center)",
                GizmoMode::Scale => {
                    "Scale along a local axis (drag a cube), or uniformly (drag the center)"
                }
            });
        }
        let scale = self.mode == GizmoMode::Scale;
        let hint = if scale {
            "Scale always works along the entity's own (local) axes"
        } else {
            "World: handles along the world axes. Local: along the entity's rotated axes (X)"
        };
        if ui
            .add_enabled(
                !scale,
                egui::Button::new(format!("{} (X)", self.space.label())),
            )
            .on_hover_text(hint)
            .on_disabled_hover_text(hint)
            .clicked()
        {
            self.space = self.space.toggled();
        }
    }

    /// Apply one frame of a drag (merged into the drag's undo step).
    ///
    /// # Errors
    /// The command's error; the drag is then dropped.
    pub fn drag_frame(
        &mut self,
        doc: &mut Doc,
        input: &DragInput,
        snaps: &SnapSettings,
    ) -> Result<(), String> {
        let Some(drag) = &mut self.drag else {
            return Ok(());
        };
        let Some(value) = drag.value(input, snaps) else {
            return Ok(());
        };
        let cmd = drag.command(value);
        if let Err(e) = doc.execute_merge(&cmd) {
            self.drag = None;
            doc.end_merge();
            return Err(format!("gizmo: {e}"));
        }
        Ok(())
    }

    /// Mouse released: the drag's undo step is complete.
    pub fn finish(&mut self, doc: &mut Doc) {
        if self.drag.take().is_some() {
            doc.end_merge();
        }
    }

    /// Escape: put the value back as it was before the drag, without an undo entry.
    ///
    /// # Errors
    /// If the revert fails (the entity was removed mid-drag).
    pub fn cancel(&mut self, doc: &mut Doc) -> Result<(), String> {
        if self.drag.take().is_some() {
            doc.cancel_merge().map_err(|e| format!("cancel: {e}"))?;
        }
        Ok(())
    }

    /// Draw the gizmo for the selected entity and handle hover, drag and cancel.
    pub fn viewport_ui(
        &mut self,
        ui: &egui::Ui,
        cx: &ViewportCtx<'_>,
        doc: &mut Doc,
        target: Option<&GizmoTarget>,
        snaps: &SnapSettings,
    ) -> GizmoOutput {
        let mut out = GizmoOutput::default();
        let Some(target) = target else {
            self.drag = None;
            return out;
        };
        // The selection changed under the drag (an MCP edit, undo): drop it.
        if self
            .drag
            .as_ref()
            .is_some_and(|d| !d.start.same_entities(&target.entities))
        {
            self.drag = None;
        }
        let t = target.pivot;
        let pt = |p: Pos2| Vec2::new(p.x, p.y);
        let to_screen = |ndc: Vec2| pt((cx.to_screen)(ndc));
        // Scale is always along the local axes (see the module docs).
        let space = if self.mode == GizmoMode::Scale {
            Space::Local
        } else {
            self.space
        };
        // While dragging, draw the handles where the drag started: a rotation would
        // otherwise spin the local axes (and its own ring) under the cursor.
        let rotation = match self.drag.as_ref().map(|d| d.kind) {
            Some(DragKind::Rotate(r)) => r.start,
            _ => t.rotation,
        };
        let dirs = axis_dirs(rotation, space);
        let shapes = shapes(self.mode, dirs, cx.view, t.translation, to_screen);

        let rect = cx.response.rect;
        let hover = cx
            .response
            .hover_pos()
            .filter(|_| self.drag.is_none())
            .and_then(|p| hit_test(self.mode, &shapes, pt(p)));
        out.busy = hover.is_some() || self.drag.is_some();

        // ---- start a drag ----
        if self.drag.is_none() && cx.response.drag_started_by(egui::PointerButton::Primary) {
            let press = ui.input(|i| i.pointer.press_origin());
            if let Some(press) = press
                && let Some(handle) = hit_test(self.mode, &shapes, pt(press))
            {
                let ray = (cx.ray_at)(press);
                let kind = match (self.mode, handle) {
                    (GizmoMode::Translate, Handle::Axis(i)) => {
                        AxisDrag::begin(i, dirs[i], space, t.translation, ray)
                            .map(DragKind::Translate)
                    }
                    (GizmoMode::Rotate, Handle::Axis(i)) => shapes.center.and_then(|c| {
                        RotateDrag::begin(
                            i,
                            dirs[i],
                            t.rotation,
                            c,
                            pt(press),
                            cx.view.transform.translation - t.translation,
                        )
                        .map(DragKind::Rotate)
                    }),
                    (GizmoMode::Scale, Handle::Axis(i)) => {
                        ScaleDrag::begin_axis(i, dirs[i], t.translation, t.scale, ray)
                            .map(DragKind::Scale)
                    }
                    (GizmoMode::Scale, Handle::Center) => Some(DragKind::Scale(
                        ScaleDrag::begin_uniform(t.translation, t.scale, pt(press)),
                    )),
                    _ => None,
                };
                self.drag = kind.map(|kind| Drag {
                    start: target.clone(),
                    kind,
                });
                out.busy = true;
            }
        }

        // ---- continue, finish or cancel ----
        if self.drag.is_some() {
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                match self.cancel(doc) {
                    Ok(()) => out.info = Some("Drag cancelled".into()),
                    Err(e) => out.error = Some(e),
                }
            } else if cx.response.dragged_by(egui::PointerButton::Primary)
                && let Some(p) = cx.response.interact_pointer_pos()
            {
                // Keep the cursor inside the viewport for the math: off the window (or
                // behind a panel) the ray would leave the camera's view and the result
                // jump. egui keeps reporting the drag wherever the mouse goes.
                let p = rect.clamp(p);
                let input = DragInput {
                    ray: (cx.ray_at)(p),
                    cursor: pt(p),
                    snap: ui.input(|i| i.modifiers.command),
                };
                if let Err(e) = self.drag_frame(doc, &input, snaps) {
                    out.error = Some(e);
                }
            }
            if self.drag.is_some()
                && (cx.response.drag_stopped() || !ui.input(|i| i.pointer.primary_down()))
            {
                self.finish(doc);
            }
        }

        // ---- draw ----
        let active = self.drag.as_ref().map(Drag::handle);
        draw(cx.painter, self.mode, &shapes, hover, active);
        if let Some(Drag {
            kind: DragKind::Rotate(r),
            ..
        }) = self.drag.as_ref()
            && let Some(p) = cx.response.interact_pointer_pos()
        {
            // The vector being measured, and the angle so far.
            let c = Pos2::new(r.center.x, r.center.y);
            let p = rect.clamp(p);
            cx.painter
                .line_segment([c, p], Stroke::new(1.0, Color32::from_white_alpha(140)));
            let snap = ui
                .input(|i| i.modifiers.command)
                .then_some(snaps.rotate_deg);
            cx.painter.text(
                p + egui::vec2(14.0, -14.0),
                egui::Align2::LEFT_BOTTOM,
                format!("{:.1}°", r.snapped_angle(snap).to_degrees()),
                egui::FontId::proportional(14.0),
                HOT_COLOR,
            );
        }
        if self.drag.is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        } else if hover.is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::Grab);
        }
        out
    }
}

fn to_pos(v: Vec2) -> Pos2 {
    Pos2::new(v.x, v.y)
}

/// Paint the gizmo: `hover` and `active` handles in the highlight color.
fn draw(
    painter: &egui::Painter,
    mode: GizmoMode,
    shapes: &Shapes,
    hover: Option<Handle>,
    active: Option<Handle>,
) {
    let hot = |h: Handle| hover == Some(h) || active == Some(h);
    let color = |i: usize| {
        if hot(Handle::Axis(i)) {
            HOT_COLOR
        } else {
            AXIS_COLORS[i]
        }
    };
    let label = |i: usize, at: Pos2| {
        painter.text(
            at + egui::vec2(8.0, -8.0),
            egui::Align2::LEFT_BOTTOM,
            AXIS_NAMES[i],
            egui::FontId::proportional(13.0),
            color(i),
        );
    };
    match mode {
        GizmoMode::Translate | GizmoMode::Scale => {
            for (i, seg) in shapes.axes.iter().enumerate() {
                let Some((a, b)) = seg else { continue };
                let (a, b) = (to_pos(*a), to_pos(*b));
                let h = hot(Handle::Axis(i));
                painter.line_segment([a, b], Stroke::new(if h { 4.0 } else { 3.0 }, color(i)));
                if mode == GizmoMode::Translate {
                    painter.circle_filled(b, if h { 6.5 } else { 5.0 }, color(i));
                } else {
                    let r = if h { 6.5 } else { 5.0 };
                    painter.rect_filled(
                        egui::Rect::from_center_size(b, egui::vec2(2.0 * r, 2.0 * r)),
                        1.0,
                        color(i),
                    );
                }
                label(i, b);
            }
            if mode == GizmoMode::Scale
                && let Some(c) = shapes.center
            {
                let h = hot(Handle::Center);
                let r = if h { 7.5 } else { 6.0 };
                let fill = if h {
                    HOT_COLOR
                } else {
                    Color32::from_gray(225)
                };
                painter.rect_filled(
                    egui::Rect::from_center_size(to_pos(c), egui::vec2(2.0 * r, 2.0 * r)),
                    1.5,
                    fill,
                );
            }
        }
        GizmoMode::Rotate => {
            for (i, ring) in shapes.rings.iter().enumerate() {
                let h = hot(Handle::Axis(i));
                let c = color(i);
                // The far half is drawn faint and thin: it is behind the entity, and
                // not grabbable.
                let back = Stroke::new(1.0, c.gamma_multiply(0.35));
                let front = Stroke::new(if h { 4.0 } else { 2.5 }, c);
                for s in ring.iter().filter(|s| !s.front) {
                    painter.line_segment([to_pos(s.a), to_pos(s.b)], back);
                }
                for s in ring.iter().filter(|s| s.front) {
                    painter.line_segment([to_pos(s.a), to_pos(s.b)], front);
                }
                // Label the ring at its front point farthest from the center on screen:
                // off the other rings, even for a ring seen edge-on (a line through the
                // center).
                let far = shapes.center.and_then(|c| {
                    ring.iter()
                        .filter(|s| s.front)
                        .map(|s| s.b)
                        .max_by(|a, b| (*a - c).length().total_cmp(&(*b - c).length()))
                });
                if let Some(p) = far {
                    label(i, to_pos(p));
                }
            }
            if let Some(c) = shapes.center {
                painter.circle_filled(to_pos(c), 2.5, Color32::from_gray(225));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::FlyCamera;
    use lg_command::{History, ScenePaths};
    use lg_ecs::World;

    fn approx(a: Vec3, b: Vec3) -> bool {
        (a - b).length() < 1e-3
    }

    fn quat_approx(a: Quat, b: Quat) -> bool {
        // q and -q are the same rotation.
        a.dot(b).abs() > 1.0 - 1e-5
    }

    #[test]
    fn closest_point_between_lines() {
        // Axis X through the origin, ray straight down from (3, 5, 0): closest t = 3.
        let t = closest_axis_param(Vec3::ZERO, Vec3::X, Vec3::new(3.0, 5.0, 0.0), Vec3::NEG_Y);
        assert!((t.unwrap() - 3.0).abs() < 1e-5);
        // Skew lines: the ray passes 2 m in front of the axis; still t = 3.
        let t = closest_axis_param(Vec3::ZERO, Vec3::X, Vec3::new(3.0, 5.0, 2.0), Vec3::NEG_Y);
        assert!((t.unwrap() - 3.0).abs() < 1e-5);
        // Parallel: no answer.
        assert!(closest_axis_param(Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::X).is_none());
    }

    /// Simulates a drag with the real camera: the grabbed point follows the cursor.
    #[test]
    fn axis_drag_follows_the_cursor() {
        let cam = FlyCamera::default().view(16.0 / 9.0);
        let entity_pos = Vec3::new(1.0, 0.5, 0.0);
        // Grab the X arrow halfway along.
        let grab_point = entity_pos + Vec3::X * 1.0;
        let ndc = cam.project(grab_point).unwrap();
        let drag = AxisDrag::begin(0, Vec3::X, Space::World, entity_pos, cam.ray(ndc)).unwrap();
        // Move the cursor to where the point 2.5 m further along X is drawn.
        let target_ndc = cam.project(grab_point + Vec3::X * 2.5).unwrap();
        let p = drag.position(cam.ray(target_ndc), None).unwrap();
        assert!(approx(p, entity_pos + Vec3::X * 2.5), "{p}");
        // Only X changed, whatever the cursor does off-axis.
        let off_axis = cam.ray(target_ndc + Vec2::new(0.0, 0.3));
        let p = drag.position(off_axis, None).unwrap();
        assert!((p.y - entity_pos.y).abs() < 1e-6 && (p.z - entity_pos.z).abs() < 1e-6);
    }

    #[test]
    fn ctrl_snaps_the_dragged_coordinate() {
        let cam = FlyCamera::default().view(1.0);
        let start = Vec3::new(0.3, 0.0, 0.0);
        let ray = cam.ray(cam.project(start).unwrap());
        let drag = AxisDrag::begin(0, Vec3::X, Space::World, start, ray).unwrap();
        let ndc = cam.project(start + Vec3::X * 1.1).unwrap();
        let p = drag.position(cam.ray(ndc), Some(0.5)).unwrap();
        assert!((p.x - 1.5).abs() < 1e-5, "1.4 snaps to 1.5, got {}", p.x);
        assert_eq!((p.y, p.z), (0.0, 0.0), "other axes are left alone");
    }

    /// Local space: the entity moves along its own (rotated) axis, and snapping rounds
    /// the distance moved, not the world coordinate.
    #[test]
    fn local_translate_moves_along_the_rotated_axis() {
        let rot = Quat::from_rotation_y(45f32.to_radians());
        let dirs = axis_dirs(rot, Space::Local);
        let s = std::f32::consts::FRAC_1_SQRT_2;
        assert!(approx(dirs[0], Vec3::new(s, 0.0, -s)), "{}", dirs[0]);
        assert!(approx(dirs[1], Vec3::Y));
        assert_eq!(axis_dirs(rot, Space::World), AXES);

        let cam = FlyCamera::default().view(1.0);
        let start = Vec3::new(0.2, 0.5, -1.0);
        let grab = start + dirs[0] * 0.5;
        let drag = AxisDrag::begin(
            0,
            dirs[0],
            Space::Local,
            start,
            cam.ray(cam.project(grab).unwrap()),
        )
        .unwrap();
        let target = cam.ray(cam.project(grab + dirs[0] * 1.3).unwrap());
        let p = drag.position(target, None).unwrap();
        assert!(approx(p, start + dirs[0] * 1.3), "{p}");
        let p = drag.position(target, Some(0.5)).unwrap();
        assert!(
            approx(p, start + dirs[0] * 1.5),
            "1.3 m snaps to 1.5 m: {p}"
        );
    }

    #[test]
    fn screen_angle_is_signed_clockwise_positive() {
        let right = Vec2::X;
        let down = Vec2::Y; // screen y points down
        assert!((screen_angle(right, down) - std::f32::consts::FRAC_PI_2).abs() < 1e-6);
        assert!((screen_angle(down, right) + std::f32::consts::FRAC_PI_2).abs() < 1e-6);
        assert!((screen_angle(right, -right).abs() - std::f32::consts::PI).abs() < 1e-6);
        assert!(screen_angle(right, right * 3.0).abs() < 1e-6);
    }

    /// Sweep the ring point `u` of `axis` (through `origin`) by `degrees` in small steps,
    /// as the frames of a drag would, and return the angle the drag measured (degrees).
    fn sweep(view: &ViewCamera, origin: Vec3, axis: Vec3, degrees: f32) -> f32 {
        // NDC -> points like `camera::from_ndc` for a 16:9 viewport 500 points high (NDC
        // stretches x by the aspect ratio; the screen must not, or circles turn oval).
        let to_screen = |p: Vec3| {
            let ndc = view.project(p).unwrap();
            Vec2::new(ndc.x * view.aspect, ndc.y) * 250.0
        };
        let (u, _) = axis.any_orthonormal_pair();
        let mut drag = RotateDrag::begin(
            1,
            axis,
            Quat::IDENTITY,
            to_screen(origin),
            to_screen(origin + u),
            view.transform.translation - origin,
        )
        .unwrap();
        let steps = (degrees.abs() / 3.0).ceil() as u32;
        let mut angle = 0.0;
        for k in 1..=steps {
            let q = Quat::from_axis_angle(axis, (degrees * k as f32 / steps as f32).to_radians());
            angle = drag.update(to_screen(origin + q * u));
        }
        // The applied rotation is "angle about the axis".
        let expected = Quat::from_axis_angle(axis, angle);
        assert!(quat_approx(drag.rotation(angle), expected));
        angle.to_degrees()
    }

    /// The real camera: turn a point of the ring about the axis, project it, and the drag
    /// measures the same angle, with the right sign whether the axis points towards the
    /// camera or away from it.
    #[test]
    fn rotate_drag_matches_the_rotation_seen_on_screen() {
        // A ring facing the camera: the screen angle *is* the 3D angle.
        let level = FlyCamera {
            pitch: 0.0,
            ..FlyCamera::default()
        };
        let view = level.view(16.0 / 9.0);
        let origin = level.position + level.forward() * 6.0;
        for axis in [Vec3::Z, Vec3::NEG_Z] {
            let a = sweep(&view, origin, axis, 30.0);
            assert!((a - 30.0).abs() < 0.01, "axis {axis}: {a} degrees");
            let a = sweep(&view, origin, axis, -50.0);
            assert!((a + 50.0).abs() < 0.01, "axis {axis}: {a} degrees");
        }
        // A tilted ring (seen at an angle, an ellipse on screen): the screen angle is
        // foreshortened, so part of a turn is not exactly the 3D angle, but the direction
        // is right and a full turn is a full turn.
        let view = FlyCamera::default().view(16.0 / 9.0);
        let origin = Vec3::new(0.5, 0.5, -1.0);
        for axis in [Vec3::Y, Vec3::NEG_Y] {
            let a = sweep(&view, origin, axis, 30.0);
            assert!((10.0..50.0).contains(&a), "axis {axis}: {a} degrees");
            let a = sweep(&view, origin, axis, 360.0);
            assert!((a - 360.0).abs() < 0.1, "axis {axis}: {a} degrees");
        }
    }

    #[test]
    fn rotate_snaps_and_goes_round_more_than_once() {
        let mut drag = RotateDrag::begin(
            1,
            Vec3::Y,
            Quat::IDENTITY,
            Vec2::ZERO,
            Vec2::new(100.0, 0.0),
            Vec3::new(0.0, 0.0, -5.0), // axis perpendicular to the view: sign +1
        )
        .unwrap();
        // 1.25 turns clockwise on screen.
        let mut a = 0.0;
        for k in 1..=45 {
            let t = (10.0 * k as f32).to_radians();
            a = drag.update(Vec2::new(t.cos(), t.sin()) * 100.0);
        }
        assert!((a.to_degrees() - 450.0).abs() < 1e-2, "{}", a.to_degrees());
        // Snapping: 37 degrees -> 30 (15-degree steps), 38 -> 45.
        drag.angle = 37f32.to_radians();
        assert!((drag.snapped_angle(Some(15.0)).to_degrees() - 30.0).abs() < 1e-4);
        drag.angle = 38f32.to_radians();
        assert!((drag.snapped_angle(Some(15.0)).to_degrees() - 45.0).abs() < 1e-4);
        assert_eq!(drag.snapped_angle(None), drag.angle);
        // Too close to the center: no direction to measure.
        assert!(
            RotateDrag::begin(
                0,
                Vec3::X,
                Quat::IDENTITY,
                Vec2::ZERO,
                Vec2::ONE * 0.5,
                Vec3::Z
            )
            .is_none()
        );
    }

    /// Local vs world rotation: the same formula with the axis as seen in the world.
    #[test]
    fn local_rotation_is_rotation_about_the_rotated_axis() {
        let start = Quat::from_rotation_y(40f32.to_radians());
        let angle = 25f32.to_radians();
        // Local X (pitch the already-yawed entity) == start * R(X, angle).
        let local_x = axis_dirs(start, Space::Local)[0];
        let local = rotate_about(start, local_x, angle);
        assert!(quat_approx(local, start * Quat::from_rotation_x(angle)));
        // World X == R(X, angle) * start, which is a different rotation here.
        let world = rotate_about(start, Vec3::X, angle);
        assert!(quat_approx(world, Quat::from_rotation_x(angle) * start));
        assert!(!quat_approx(local, world));
    }

    #[test]
    fn scale_along_an_axis_is_the_ratio_of_distances() {
        let cam = FlyCamera::default().view(1.0);
        let origin = Vec3::new(0.0, 0.5, -2.0);
        let rot = Quat::from_rotation_y(30f32.to_radians());
        let dir = axis_dirs(rot, Space::Local)[0];
        let start = Vec3::new(2.0, 1.0, 3.0);
        let tip = origin + dir * 1.0;
        let drag = ScaleDrag::begin_axis(0, dir, origin, start, cam.ray(cam.project(tip).unwrap()))
            .unwrap();
        let ray_at = |p: Vec3| cam.ray(cam.project(p).unwrap());
        // Tip dragged to 1.5x its distance: scale.x 2 -> 3; y and z untouched.
        let s = drag
            .scale(ray_at(origin + dir * 1.5), Vec2::ZERO, None)
            .unwrap();
        assert!(approx(s, Vec3::new(3.0, 1.0, 3.0)), "{s}");
        // Snap to 0.1: 1.26x -> 2.52 -> 2.5.
        let s = drag
            .scale(ray_at(origin + dir * 1.26), Vec2::ZERO, Some(0.1))
            .unwrap();
        assert!((s.x - 2.5).abs() < 1e-4, "{s}");
        // Through the center: clamped, never negative.
        let s = drag
            .scale(ray_at(origin - dir * 0.5), Vec2::ZERO, None)
            .unwrap();
        assert_eq!(s.x, MIN_SCALE);
    }

    #[test]
    fn uniform_scale_from_the_center() {
        let start = Vec3::new(1.0, 2.0, 0.5);
        let drag = ScaleDrag::begin_uniform(Vec3::ZERO, start, Vec2::new(300.0, 200.0));
        let ray = (Vec3::ZERO, Vec3::NEG_Z);
        // Right by UNIFORM_SCALE_PX: doubled; up by the same: doubled too; left: halved.
        let s = drag
            .scale(ray, Vec2::new(300.0 + UNIFORM_SCALE_PX, 200.0), None)
            .unwrap();
        assert!(approx(s, start * 2.0), "{s}");
        let s = drag
            .scale(ray, Vec2::new(300.0, 200.0 - UNIFORM_SCALE_PX), None)
            .unwrap();
        assert!(approx(s, start * 2.0), "{s}");
        let s = drag
            .scale(ray, Vec2::new(300.0 - UNIFORM_SCALE_PX, 200.0), None)
            .unwrap();
        assert!(approx(s, start * 0.5), "{s}");
        // Snapping rounds the factor (keeps the proportions): 2^(30/120) = 1.19 -> 1.2.
        let s = drag.scale(ray, Vec2::new(330.0, 200.0), Some(0.1)).unwrap();
        assert!(approx(s, start * 1.2), "{s}");
    }

    #[test]
    fn handle_hover() {
        let arrows = [
            Some((Vec2::new(0.0, 0.0), Vec2::new(100.0, 0.0))),
            Some((Vec2::new(0.0, 0.0), Vec2::new(0.0, -100.0))),
            None,
        ];
        assert_eq!(hovered_axis(Vec2::new(50.0, 4.0), &arrows, 9.0), Some(0));
        assert_eq!(hovered_axis(Vec2::new(3.0, -60.0), &arrows, 9.0), Some(1));
        assert_eq!(hovered_axis(Vec2::new(50.0, 50.0), &arrows, 9.0), None);
        assert!(
            (distance_to_segment(Vec2::new(150.0, 0.0), Vec2::ZERO, Vec2::X * 100.0) - 50.0).abs()
                < 1e-5
        );
        // Scale: the center wins near the middle, the cube tip near the end.
        let shapes = Shapes {
            center: Some(Vec2::ZERO),
            axes: arrows,
            ..Shapes::default()
        };
        assert_eq!(
            hit_test(GizmoMode::Scale, &shapes, Vec2::new(4.0, 4.0)),
            Some(Handle::Center)
        );
        assert_eq!(
            hit_test(GizmoMode::Scale, &shapes, Vec2::new(110.0, 5.0)),
            Some(Handle::Axis(0))
        );
        assert_eq!(
            hit_test(GizmoMode::Translate, &shapes, Vec2::new(4.0, 4.0))
                .map(|h| h != Handle::Center),
            Some(true)
        );
    }

    /// Rotate rings: only the half facing the camera can be grabbed.
    #[test]
    fn ring_hover_uses_the_front_half() {
        // The default camera looks down at the entity from +Z: the Y ring (horizontal) is
        // an ellipse whose +Z half is in front and -Z half behind.
        let view = FlyCamera::default().view(1.0);
        let origin = Vec3::new(0.0, 0.5, 0.0);
        let to_screen = |ndc: Vec2| ndc * 400.0;
        let mut s = shapes(GizmoMode::Rotate, AXES, &view, origin, to_screen);
        let r = world_size(&view, origin);
        let screen = |p: Vec3| to_screen(view.project(p).unwrap());
        // The Z ring (facing the camera) at 45 degrees, where no other ring is.
        let diag = (Vec3::X + Vec3::Y).normalize() * r;
        assert_eq!(
            hit_test(GizmoMode::Rotate, &s, screen(origin + diag)),
            Some(Handle::Axis(2))
        );
        // Only the Y ring left: near side grabbable, far side not.
        s.rings[0].clear();
        s.rings[2].clear();
        assert_eq!(
            hit_test(GizmoMode::Rotate, &s, screen(origin + Vec3::Z * r)),
            Some(Handle::Axis(1))
        );
        assert_eq!(
            hit_test(GizmoMode::Rotate, &s, screen(origin - Vec3::Z * r)),
            None
        );
    }

    #[test]
    fn handles_have_constant_screen_size() {
        let cam = FlyCamera::default();
        let view = cam.view(1.0);
        let near = cam.position + cam.forward() * 5.0;
        let far = cam.position + cam.forward() * 50.0;
        let len = |o| {
            let (a, b) = shapes(GizmoMode::Translate, AXES, &view, o, |v| v).axes[0].unwrap();
            (b - a).length()
        };
        assert!((len(near) - len(far)).abs() < 1e-3);
    }

    // ---- drags through the document: undo and cancel ----

    fn doc_with_crate() -> (Doc, u64) {
        let mut w = World::new();
        lg_engine::reflect::register_world_types(&mut w);
        let mut h = History::new();
        h.execute(
            &mut w,
            &Command::from_json(
                r#"{"op": "spawn", "name": "crate", "components": {
                "Transform": {"translation": [1, 0.5, -2], "scale": [1, 2, 1]},
                "BoxCollider": {}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        let e = lg_command::identity::find_by_name(&w, "crate")[0];
        let id = lg_command::identity::id_of(&w, e).unwrap();
        let doc = Doc::new(
            w,
            lg_game::MeshLibrary::default(),
            std::collections::HashMap::new(),
            ScenePaths::new(std::env::temp_dir()),
            "test".into(),
        );
        (doc, id)
    }

    fn transform(doc: &Doc, id: u64) -> Transform {
        let e = lg_command::identity::find_by_id(doc.world(), id).unwrap();
        *doc.world().get::<Transform>(e).unwrap()
    }

    /// Simulate a uniform-scale drag of `frames` frames, moving right.
    fn scale_drag(gizmo: &mut GizmoState, doc: &mut Doc, id: u64, frames: u32) {
        let start = transform(doc, id);
        gizmo.drag = Some(Drag {
            start: GizmoTarget::single(id, start),
            kind: DragKind::Scale(ScaleDrag::begin_uniform(
                start.translation,
                start.scale,
                Vec2::ZERO,
            )),
        });
        for f in 1..=frames {
            let input = DragInput {
                ray: (Vec3::ZERO, Vec3::NEG_Z),
                cursor: Vec2::new(f as f32 * 12.0, 0.0),
                snap: false,
            };
            gizmo
                .drag_frame(doc, &input, &SnapSettings::default())
                .unwrap();
        }
    }

    #[test]
    fn one_drag_is_one_undo_step() {
        let (mut doc, id) = doc_with_crate();
        let before = transform(&doc, id);
        let steps = doc.history().undo_labels().count();
        let mut gizmo = GizmoState::default();
        scale_drag(&mut gizmo, &mut doc, id, 10);
        gizmo.finish(&mut doc);
        let after = transform(&doc, id);
        assert!(approx(after.scale, before.scale * 2.0), "{}", after.scale);
        assert_eq!(doc.history().undo_labels().count(), steps + 1);
        doc.undo().unwrap();
        assert_eq!(
            transform(&doc, id),
            before,
            "one undo reverts the whole drag"
        );
        doc.redo().unwrap();
        assert_eq!(transform(&doc, id), after);

        // A rotate drag right after is its own step.
        gizmo.drag = Some(Drag {
            start: GizmoTarget::single(id, after),
            kind: DragKind::Rotate(
                RotateDrag::begin(
                    1,
                    Vec3::Y,
                    after.rotation,
                    Vec2::ZERO,
                    Vec2::X * 50.0,
                    Vec3::Z,
                )
                .unwrap(),
            ),
        });
        for k in 1..=6 {
            let t = (10.0 * k as f32).to_radians();
            let input = DragInput {
                ray: (Vec3::ZERO, Vec3::NEG_Z),
                cursor: Vec2::new(t.cos(), t.sin()) * 50.0,
                snap: true,
            };
            gizmo
                .drag_frame(&mut doc, &input, &SnapSettings::default())
                .unwrap();
        }
        gizmo.finish(&mut doc);
        assert_eq!(doc.history().undo_labels().count(), steps + 2);
        let rotated = transform(&doc, id).rotation;
        // Axis Y towards the camera (to_eye = +Z is perpendicular: sign +1), 60 degrees
        // clockwise on screen, snapped to 15-degree steps: exactly 60 degrees.
        assert!(quat_approx(
            rotated,
            Quat::from_rotation_y(60f32.to_radians()) * after.rotation
        ));
        doc.undo().unwrap();
        assert_eq!(transform(&doc, id), after);
    }

    #[test]
    fn escape_cancels_without_an_undo_entry() {
        let (mut doc, id) = doc_with_crate();
        let before = transform(&doc, id);
        let steps = doc.history().undo_labels().count();
        let mut gizmo = GizmoState::default();
        scale_drag(&mut gizmo, &mut doc, id, 7);
        assert_ne!(transform(&doc, id), before, "the drag changed it");
        gizmo.cancel(&mut doc).unwrap();
        assert!(gizmo.drag.is_none());
        assert_eq!(transform(&doc, id), before, "back to the start value");
        assert_eq!(doc.history().undo_labels().count(), steps, "no undo entry");
        assert!(!doc.history().can_redo());
        // Cancelling a drag that has not moved yet is fine too.
        scale_drag(&mut gizmo, &mut doc, id, 0);
        gizmo.cancel(&mut doc).unwrap();
        assert_eq!(transform(&doc, id), before);
    }

    /// A group drag around the selection's center: positions spread out from the pivot,
    /// every entity scales, one undo step for the lot.
    #[test]
    fn group_drag_scales_around_the_pivot_in_one_undo_step() {
        let (mut doc, a) = doc_with_crate();
        doc.execute(
            &Command::from_json(
                r#"{"op": "spawn", "name": "crate_b", "components": {
                "Transform": {"translation": [5, 0.5, -2]}, "BoxCollider": {}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        let b = lg_command::identity::id_of(
            doc.world(),
            lg_command::identity::find_by_name(doc.world(), "crate_b")[0],
        )
        .unwrap();
        let (ta, tb) = (transform(&doc, a), transform(&doc, b));
        let center = (ta.translation + tb.translation) * 0.5;
        let target = GizmoTarget {
            entities: vec![(a, ta), (b, tb)],
            pivot: Transform::from_translation(center),
            individual: false,
        };
        let steps = doc.history().undo_labels().count();
        let mut gizmo = GizmoState {
            drag: Some(Drag {
                start: target,
                kind: DragKind::Scale(ScaleDrag::begin_uniform(center, Vec3::ONE, Vec2::ZERO)),
            }),
            ..GizmoState::default()
        };
        for f in 1..=10 {
            let input = DragInput {
                ray: (Vec3::ZERO, Vec3::NEG_Z),
                cursor: Vec2::new(f as f32 * 12.0, 0.0),
                snap: false,
            };
            gizmo
                .drag_frame(&mut doc, &input, &SnapSettings::default())
                .unwrap();
        }
        gizmo.finish(&mut doc);
        let (na, nb) = (transform(&doc, a), transform(&doc, b));
        // x2 around the center: 4 m apart -> 8 m apart, sizes doubled.
        assert!(approx(
            nb.translation - na.translation,
            Vec3::new(8.0, 0.0, 0.0)
        ));
        assert!(approx(na.scale, ta.scale * 2.0), "{}", na.scale);
        assert!(approx((na.translation + nb.translation) * 0.5, center));
        assert_eq!(doc.history().undo_labels().count(), steps + 1);
        doc.undo().unwrap();
        assert_eq!(transform(&doc, a), ta);
        assert_eq!(transform(&doc, b), tb);
    }

    /// `BoxCollider` is in local space: scaling the Transform with the gizmo scales the
    /// collision box with it (picking box and the player's collision alike), no collider
    /// edit needed.
    #[test]
    fn collider_follows_the_scale() {
        let (mut doc, id) = doc_with_crate();
        let world_box = |doc: &Doc| {
            let e = lg_command::identity::find_by_id(doc.world(), id).unwrap();
            let t = doc.world().get::<Transform>(e).unwrap();
            doc.world()
                .get::<lg_engine::BoxCollider>(e)
                .unwrap()
                .world_aabb(t)
        };
        let before = world_box(&doc);
        assert!(approx(before.max - before.min, Vec3::new(1.0, 2.0, 1.0)));
        let mut gizmo = GizmoState::default();
        scale_drag(&mut gizmo, &mut doc, id, 10); // x2
        gizmo.finish(&mut doc);
        let after = world_box(&doc);
        assert!(
            approx(after.max - after.min, Vec3::new(2.0, 4.0, 2.0)),
            "{after:?}"
        );
        // Same center: scaling happens about the entity's origin.
        assert!(approx(
            (after.min + after.max) * 0.5,
            (before.min + before.max) * 0.5
        ));
    }
}
