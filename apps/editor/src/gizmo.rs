//! The translate gizmo: three arrows (X red, Y green, Z blue) drawn over the selected
//! entity; drag one to move the entity along that axis.
//!
//! ## Dragging along an axis, in 3D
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
//! Holding Ctrl snaps the moved coordinate to a grid ([`SNAP_STEP`] meters).
//!
//! The handles are drawn with egui's painter, in 2D, over the ray-traced image: a gizmo
//! must always be visible, never hidden behind the geometry it moves.

use lg_math::{Vec2, Vec3};

use crate::camera::ViewCamera;

/// Ctrl-snapping grid, meters.
pub const SNAP_STEP: f32 = 0.5;
/// Arrow length as a fraction of the distance to the camera, so the gizmo has the same
/// size on screen however far away the entity is.
pub const SCREEN_SIZE: f32 = 0.18;
/// How close (in points) the cursor must be to an arrow to grab it.
pub const GRAB_DISTANCE: f32 = 9.0;

/// The world axes, in X, Y, Z order (index = axis number).
pub const AXES: [Vec3; 3] = [Vec3::X, Vec3::Y, Vec3::Z];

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

/// An active drag: which axis, where the entity started and where on the axis it was
/// grabbed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AxisDrag {
    pub entity: u64,
    pub axis: usize,
    pub start: Vec3,
    pub grab_t: f32,
}

impl AxisDrag {
    /// Start dragging `axis` of an entity at `start`, grabbed by the mouse ray. `None` if
    /// the axis points at the camera.
    #[must_use]
    pub fn begin(entity: u64, axis: usize, start: Vec3, ray: (Vec3, Vec3)) -> Option<Self> {
        let grab_t = closest_axis_param(start, AXES[axis], ray.0, ray.1)?;
        Some(Self {
            entity,
            axis,
            start,
            grab_t,
        })
    }

    /// The entity's position for the current mouse ray; `snap` rounds the dragged
    /// coordinate to that grid. `None` while the axis is parallel to the ray.
    #[must_use]
    pub fn position(&self, ray: (Vec3, Vec3), snap: Option<f32>) -> Option<Vec3> {
        let t = closest_axis_param(self.start, AXES[self.axis], ray.0, ray.1)?;
        // Clamp: with the axis almost parallel to the ray, `t` can shoot off to
        // kilometers in one frame.
        let delta = (t - self.grab_t).clamp(-10_000.0, 10_000.0);
        let mut p = self.start + AXES[self.axis] * delta;
        if let Some(step) = snap.filter(|s| *s > 0.0) {
            p[self.axis] = (p[self.axis] / step).round() * step;
        }
        Some(p)
    }
}

/// Screen-space arrows of the gizmo for an entity at `origin`, in NDC: for each axis, the
/// start and end point (`None` if that arrow is behind the camera).
#[must_use]
pub fn handles(view: &ViewCamera, origin: Vec3) -> [Option<(Vec2, Vec2)>; 3] {
    let distance = (origin - view.transform.translation).length().max(0.1);
    let length = distance * SCREEN_SIZE;
    AXES.map(|axis| view.project_segment(origin, origin + axis * length))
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

/// Which arrow (if any) is under the cursor: the nearest one within `max_distance`.
/// All inputs in the same 2D units (screen points).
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::FlyCamera;

    fn approx(a: Vec3, b: Vec3) -> bool {
        (a - b).length() < 1e-3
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
        let drag = AxisDrag::begin(7, 0, entity_pos, cam.ray(ndc)).unwrap();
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
        let drag = AxisDrag::begin(1, 0, start, cam.ray(cam.project(start).unwrap())).unwrap();
        let ndc = cam.project(start + Vec3::X * 1.1).unwrap();
        let p = drag.position(cam.ray(ndc), Some(SNAP_STEP)).unwrap();
        assert!((p.x - 1.5).abs() < 1e-5, "1.4 snaps to 1.5, got {}", p.x);
        assert_eq!((p.y, p.z), (0.0, 0.0), "other axes are left alone");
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
    }

    #[test]
    fn handles_have_constant_screen_size() {
        let cam = FlyCamera::default();
        let view = cam.view(1.0);
        let near = cam.position + cam.forward() * 5.0;
        let far = cam.position + cam.forward() * 50.0;
        let len = |o| {
            let (a, b) = handles(&view, o)[0].unwrap();
            (b - a).length()
        };
        assert!((len(near) - len(far)).abs() < 1e-3);
    }
}
