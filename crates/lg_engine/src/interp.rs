//! Interpolation and render extraction.
//!
//! The simulation only produces a new state 64 times per second, but the screen refreshes
//! at 144 Hz or more. If we drew the latest tick as-is, objects would visibly "stutter":
//! some frames show the same tick twice, others skip ahead. Instead we keep the *previous*
//! tick's transform too and draw a blend of the two:
//!
//! ```text
//! drawn = lerp(previous, current, alpha)     // alpha = time since last tick / tick length
//! ```
//!
//! This renders the world up to one tick (~15.6 ms at 64 Hz) in the past, which is the
//! price for perfectly smooth motion. Competitive games accept it; the local player's
//! *view angles* will later bypass it (applied from the newest mouse input every frame).

use lg_ecs::{Entity, World};
use lg_math::{Transform, Vec3};

use crate::app::FrameAlpha;

/// The entity's [`Transform`] at the end of the previous tick. The App copies
/// `Transform -> PreviousTransform` at the start of every fixed tick for entities that have
/// both. Give an entity this component if it moves and should be drawn smoothly.
///
/// When you teleport an entity (respawn), set both to the same value, or the renderer will
/// draw it sliding across the map for one tick.
#[derive(Debug, Clone, Copy, PartialEq, Default, lg_reflect::Reflect)]
pub struct PreviousTransform(pub Transform);

/// Marks the entity the scene is viewed from. The view is placed `eye_height` above the
/// entity's (interpolated) Transform origin and tilted by `pitch` around the entity's local
/// X axis; yaw comes from the entity's rotation.
///
/// `eye_height` and `pitch` are not interpolated (they are set once per tick by e.g. the
/// movement system). Crouching already smooths `eye_height` inside the simulation.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct Camera {
    /// Vertical field of view in radians.
    #[reflect(range(0.1, 3.0))]
    pub fov_y: f32,
    /// Meters above the Transform origin (for a player: above the feet).
    pub eye_height: f32,
    /// Radians, positive = looking up.
    pub pitch: f32,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            fov_y: 70f32.to_radians(),
            eye_height: 0.0,
            pitch: 0.0,
        }
    }
}

/// What the renderer needs to draw one frame, as plain data.
///
/// It holds *copies*, never references into the [`World`]: the renderer may run on another
/// thread (or, for a replay/debug viewer, another process) while the simulation moves on.
/// This type will likely move to a small shared crate (e.g. `lg_scene`) that both
/// `lg_engine` and `lg_render` depend on, so neither has to depend on the other.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RenderSnapshot {
    pub camera: CameraSnapshot,
    pub objects: Vec<RenderObject>,
}

/// Interpolated camera for this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraSnapshot {
    /// World-space eye position and orientation (looks down its local -Z, +Y up).
    pub transform: Transform,
    /// Vertical field of view in radians.
    pub fov_y: f32,
}

impl Default for CameraSnapshot {
    fn default() -> Self {
        Self {
            transform: Transform::IDENTITY,
            fov_y: Camera::default().fov_y,
        }
    }
}

/// One drawable thing. `entity` is just an id (two integers), handy for picking/debugging
/// and for matching objects across frames; it is not a reference.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderObject {
    pub entity: Entity,
    pub transform: Transform,
}

/// Blend previous -> current. Entities without `PreviousTransform` are drawn at their
/// current transform.
fn interpolate(current: &Transform, previous: Option<&PreviousTransform>, alpha: f32) -> Transform {
    match previous {
        Some(prev) => prev.0.lerp(current, alpha),
        None => *current,
    }
}

/// Built-in Extract system (added by `App::new`): rebuilds the [`RenderSnapshot`] resource.
pub(crate) fn extract_render_snapshot(world: &mut World) {
    let alpha = world.resource::<FrameAlpha>().map_or(1.0, |a| a.0);

    // Reuse last frame's Vec allocation: take it out of the resource, refill, put it back.
    // (We cannot hold `&mut RenderSnapshot` while also querying the world: both borrow
    // `world`. Taking the value out sidesteps that.)
    let mut snapshot = world
        .remove_resource::<RenderSnapshot>()
        .unwrap_or_default();
    snapshot.objects.clear();
    snapshot.camera = CameraSnapshot::default();

    for (entity, transform, previous) in
        world.query_ref::<(Entity, &Transform, Option<&PreviousTransform>)>()
    {
        snapshot.objects.push(RenderObject {
            entity,
            transform: interpolate(transform, previous, alpha),
        });
    }

    // First camera found wins (there is normally exactly one: the local player's).
    if let Some((transform, previous, camera)) = world
        .query_ref::<(&Transform, Option<&PreviousTransform>, &Camera)>()
        .next()
    {
        let body = interpolate(transform, previous, alpha);
        snapshot.camera = CameraSnapshot {
            transform: Transform {
                translation: body.translation + Vec3::Y * camera.eye_height,
                rotation: body.rotation * crate::sim_math::quat_from_rotation_x(camera.pitch),
                scale: Vec3::ONE,
            },
            fov_y: camera.fov_y,
        };
    }

    world.insert_resource(snapshot);
}
