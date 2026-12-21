//! The editor's fly camera, and the math that connects the 3D scene with the 2D viewport:
//! a ray through a pixel (for picking and gizmo drags) and a world point projected to the
//! screen (for drawing selection boxes and gizmo handles on top of the image).
//!
//! Conventions are the engine's (see `lg_render::FrameParams`): meters, +Y up, the camera
//! looks down its local -Z, +X is to its right. Screen coordinates have +y pointing *down*.
//!
//! We use *NDC* (normalized device coordinates) as the bridge: x and y from -1 to +1 across
//! the viewport, (-1, -1) at the top-left. A pixel becomes NDC by scaling with the viewport
//! size, NDC becomes a camera-space direction with the field of view:
//!
//! ```text
//!          camera space                     NDC
//!   x_cam = ndc.x * tan(fov_y / 2) * aspect     (aspect = width / height)
//!   y_cam = -ndc.y * tan(fov_y / 2)             (screen y down, camera y up)
//!   z_cam = -1                                  (looking down -Z)
//! ```
//!
//! This is exactly the inverse of the projection the ray tracer uses (`inv_proj` in
//! `rt_scene.comp`), so a click lands on what is drawn under the cursor.

use lg_math::{EulerRot, Quat, Transform, Vec2, Vec3};

/// Closest distance (meters) at which points are projected; nearer ones (or behind the
/// camera) are clipped away. Same role as the renderer's near plane.
pub const NEAR: f32 = 0.05;

/// The editor's free camera: position, yaw and pitch (no roll), and a flying speed.
///
/// Controls (see `main.rs`): hold the right mouse button in the viewport to look around,
/// WASD to move, Q/E down/up, Shift to go 4x faster, mouse wheel to change the speed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlyCamera {
    pub position: Vec3,
    /// Radians, 0 = looking down -Z, positive = turned left (counter-clockwise from above).
    pub yaw: f32,
    /// Radians, positive = looking up. Kept inside +-89 degrees (straight up/down would
    /// make "forward" and "up" the same direction, and yaw meaningless).
    pub pitch: f32,
    /// Meters per second.
    pub speed: f32,
    /// Vertical field of view, radians.
    pub fov_y: f32,
}

impl Default for FlyCamera {
    /// Above and behind the test level's spawn area, looking down at it.
    fn default() -> Self {
        Self {
            position: Vec3::new(0.0, 7.0, 14.0),
            yaw: 0.0,
            pitch: -28f32.to_radians(),
            speed: 8.0,
            fov_y: 70f32.to_radians(),
        }
    }
}

/// What the keyboard asks the camera to do this frame (each -1, 0 or +1).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FlyInput {
    pub forward: f32,
    pub right: f32,
    pub up: f32,
    pub fast: bool,
}

impl FlyCamera {
    const MAX_PITCH: f32 = 89.0 * std::f32::consts::PI / 180.0;

    #[must_use]
    pub fn rotation(&self) -> Quat {
        Quat::from_euler(EulerRot::YXZ, self.yaw, self.pitch, 0.0)
    }

    #[must_use]
    pub fn transform(&self) -> Transform {
        Transform {
            translation: self.position,
            rotation: self.rotation(),
            scale: Vec3::ONE,
        }
    }

    #[must_use]
    pub fn forward(&self) -> Vec3 {
        self.rotation() * Vec3::NEG_Z
    }

    /// Turn by a mouse movement: `radians_per_px` per pixel, right/down positive (like the
    /// game: moving the mouse right turns right, i.e. *decreases* yaw).
    pub fn look(&mut self, delta_px: Vec2, radians_per_px: f32) {
        self.yaw -= delta_px.x * radians_per_px;
        self.pitch =
            (self.pitch - delta_px.y * radians_per_px).clamp(-Self::MAX_PITCH, Self::MAX_PITCH);
        // Keep yaw in -pi..pi so it never loses float precision after hours of spinning.
        self.yaw = (self.yaw + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU)
            - std::f32::consts::PI;
    }

    /// Fly: move along the view direction (forward/right) and world up. Editor time is
    /// wall-clock time on purpose: this is a tool camera, not simulation.
    pub fn fly(&mut self, input: FlyInput, dt: f32) {
        let rot = self.rotation();
        let dir =
            rot * Vec3::NEG_Z * input.forward + rot * Vec3::X * input.right + Vec3::Y * input.up;
        if dir.length_squared() > 0.0 {
            let speed = self.speed * if input.fast { 4.0 } else { 1.0 };
            self.position += dir.normalize() * speed * dt;
        }
    }

    /// Mouse wheel: each notch makes the camera 20% faster or slower (multiplying, so it
    /// feels the same at 1 m/s and at 100 m/s).
    pub fn scroll_speed(&mut self, notches: f32) {
        self.speed = (self.speed * 1.2f32.powf(notches)).clamp(0.25, 200.0);
    }

    /// Move back from `target` so a thing of radius `radius` fills the view, keeping the
    /// viewing direction ("frame selected", the F key).
    pub fn focus(&mut self, target: Vec3, radius: f32) {
        let distance = (radius.max(0.25) / (self.fov_y * 0.5).tan()) * 2.6;
        self.position = target - self.forward() * distance;
    }

    #[must_use]
    pub fn view(&self, aspect: f32) -> ViewCamera {
        ViewCamera {
            transform: self.transform(),
            fov_y: self.fov_y,
            aspect,
        }
    }
}

/// A camera as the renderer sees it this frame, with the viewport's aspect ratio. Used for
/// rays (pixel -> world) and projection (world -> pixel).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewCamera {
    pub transform: Transform,
    pub fov_y: f32,
    /// Viewport width / height.
    pub aspect: f32,
}

impl ViewCamera {
    fn tan_half(&self) -> f32 {
        (self.fov_y * 0.5).tan()
    }

    /// The ray through a point of the viewport given in NDC: origin (the eye) and unit
    /// direction, in world space.
    #[must_use]
    pub fn ray(&self, ndc: Vec2) -> (Vec3, Vec3) {
        let t = self.tan_half();
        let dir_cam = Vec3::new(ndc.x * t * self.aspect, -ndc.y * t, -1.0).normalize();
        let rot = self.transform.rotation.normalize();
        (self.transform.translation, rot * dir_cam)
    }

    /// Camera-space position of a world point (x right, y up, -z forward).
    #[must_use]
    pub fn camera_space(&self, p: Vec3) -> Vec3 {
        self.transform.rotation.normalize().inverse() * (p - self.transform.translation)
    }

    /// Camera space -> NDC. `None` if the point is not in front of the near plane.
    #[must_use]
    pub fn camera_to_ndc(&self, c: Vec3) -> Option<Vec2> {
        if -c.z < NEAR {
            return None;
        }
        Some(self.camera_to_ndc_unchecked(c))
    }

    /// Camera space -> NDC for a point known to be in front (depth clamped to the near
    /// plane, so a clipped point that rounding put a hair behind it still projects).
    fn camera_to_ndc_unchecked(&self, c: Vec3) -> Vec2 {
        let depth = (-c.z).max(NEAR);
        let t = self.tan_half();
        Vec2::new(c.x / (depth * t * self.aspect), -c.y / (depth * t))
    }

    /// World point -> NDC, `None` behind the camera.
    /// (Lines use [`ViewCamera::project_segment`], which clips at the near plane; points:
    /// box selection, plugin overlays.)
    #[must_use]
    pub fn project(&self, p: Vec3) -> Option<Vec2> {
        self.camera_to_ndc(self.camera_space(p))
    }

    /// A world-space line segment as an NDC segment, cut at the near plane if it passes
    /// behind the camera. `None` if all of it is behind. (Projecting an endpoint behind
    /// the camera without cutting would flip it to the wrong side of the screen.)
    #[must_use]
    pub fn project_segment(&self, a: Vec3, b: Vec3) -> Option<(Vec2, Vec2)> {
        let (mut ca, mut cb) = (self.camera_space(a), self.camera_space(b));
        let (da, db) = (-ca.z, -cb.z);
        if da < NEAR && db < NEAR {
            return None;
        }
        // Move the endpoint behind the near plane onto it, along the segment.
        if da < NEAR {
            ca = ca + (cb - ca) * ((NEAR - da) / (db - da));
        } else if db < NEAR {
            cb = cb + (ca - cb) * ((NEAR - db) / (da - db));
        }
        Some((
            self.camera_to_ndc_unchecked(ca),
            self.camera_to_ndc_unchecked(cb),
        ))
    }
}

/// A position inside a viewport rectangle (`min` = top-left, `size`, both in the same
/// units, e.g. egui points) -> NDC.
#[must_use]
pub fn to_ndc(pos: Vec2, min: Vec2, size: Vec2) -> Vec2 {
    (pos - min) / size.max(Vec2::splat(1e-6)) * 2.0 - Vec2::ONE
}

/// NDC -> a position inside the viewport rectangle.
#[must_use]
pub fn from_ndc(ndc: Vec2, min: Vec2, size: Vec2) -> Vec2 {
    min + (ndc + Vec2::ONE) * 0.5 * size
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: Vec3, b: Vec3) -> bool {
        (a - b).length() < 1e-4
    }

    #[test]
    fn center_ray_is_the_view_direction() {
        let cam = FlyCamera {
            yaw: 0.7,
            pitch: -0.3,
            ..FlyCamera::default()
        };
        let (o, d) = cam.view(16.0 / 9.0).ray(Vec2::ZERO);
        assert_eq!(o, cam.position);
        assert!(approx(d, cam.forward()), "{d} vs {}", cam.forward());
    }

    #[test]
    fn project_inverts_ray() {
        let cam = FlyCamera::default().view(1.5);
        for ndc in [Vec2::new(0.3, -0.6), Vec2::new(-0.9, 0.9), Vec2::ZERO] {
            let (o, d) = cam.ray(ndc);
            let p = o + d * 7.0;
            let back = cam.project(p).unwrap();
            assert!((back - ndc).length() < 1e-4, "{ndc} -> {back}");
        }
        // Behind the camera: not projected.
        assert!(
            cam.project(cam.transform.translation - FlyCamera::default().forward())
                .is_none()
        );
    }

    #[test]
    fn screen_corners_match_the_image() {
        // Top-left of the screen is up and to the left: +y and -x in camera space.
        let cam = ViewCamera {
            transform: Transform::IDENTITY,
            fov_y: 90f32.to_radians(),
            aspect: 2.0,
        };
        let (_, d) = cam.ray(Vec2::new(-1.0, -1.0));
        assert!(d.x < 0.0 && d.y > 0.0 && d.z < 0.0, "{d}");
        // fov 90: the top edge is 45 degrees up; aspect 2: the left edge at x = -2 * z.
        let d = d / -d.z;
        assert!(approx(d, Vec3::new(-2.0, 1.0, -1.0)), "{d}");
    }

    #[test]
    fn segment_crossing_the_near_plane_is_cut() {
        let cam = ViewCamera {
            transform: Transform::IDENTITY,
            fov_y: 90f32.to_radians(),
            aspect: 1.0,
        };
        // From 2 m in front to 2 m behind, 1 m to the right.
        let (a, b) = cam
            .project_segment(Vec3::new(1.0, 0.0, -2.0), Vec3::new(1.0, 0.0, 2.0))
            .unwrap();
        assert!((a.x - 0.5).abs() < 1e-5);
        // The cut point is at the near plane: far to the right, not flipped to the left.
        assert!(b.x > 10.0, "{b}");
        assert!(
            cam.project_segment(Vec3::new(0.0, 0.0, 1.0), Vec3::new(0.0, 1.0, 1.0))
                .is_none()
        );
    }

    #[test]
    fn mouse_right_turns_right_and_pitch_is_clamped() {
        let mut cam = FlyCamera::default();
        let before = cam.forward();
        cam.look(Vec2::new(100.0, 0.0), 0.005);
        assert!(cam.forward().x > before.x + 0.1, "turned right");
        cam.look(Vec2::new(0.0, -100_000.0), 0.005);
        assert!(cam.pitch <= 89f32.to_radians() + 1e-6);
    }

    #[test]
    fn fly_and_focus() {
        let mut cam = FlyCamera {
            yaw: 0.0,
            pitch: 0.0,
            ..FlyCamera::default()
        };
        let start = cam.position;
        cam.fly(
            FlyInput {
                forward: 1.0,
                ..FlyInput::default()
            },
            0.5,
        );
        assert!(approx(cam.position, start + Vec3::NEG_Z * cam.speed * 0.5));
        cam.focus(Vec3::new(5.0, 1.0, 0.0), 1.0);
        let (o, d) = cam.view(1.0).ray(Vec2::ZERO);
        let to_target = (Vec3::new(5.0, 1.0, 0.0) - o).normalize();
        assert!(approx(d, to_target));
        cam.scroll_speed(1.0);
        assert!(cam.speed > 8.0);
    }

    #[test]
    fn ndc_round_trip() {
        let (min, size) = (Vec2::new(200.0, 30.0), Vec2::new(800.0, 600.0));
        assert_eq!(to_ndc(min, min, size), Vec2::new(-1.0, -1.0));
        assert_eq!(to_ndc(min + size, min, size), Vec2::ONE);
        let p = Vec2::new(321.0, 456.0);
        assert!((from_ndc(to_ndc(p, min, size), min, size) - p).length() < 1e-3);
    }
}
