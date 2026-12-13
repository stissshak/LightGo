//! Click-to-select: which entity is under the mouse?
//!
//! A *CPU raycast*: shoot the ray through the clicked pixel (`camera::ViewCamera::ray`) and
//! intersect it with every pickable entity's world-space box, keeping the nearest hit.
//! Boxes come from `BoxCollider` (the same boxes the player collides with), or, for an
//! entity with a mesh but no collider, from the mesh's bounds.
//!
//! Why not ask the GPU (which already traced that very pixel)? Reading back "which
//! instance did pixel (x, y) hit" needs an extra output image, a copy and a frame of
//! latency. A few dozen ray/box tests on the CPU take microseconds and give the answer in
//! the same frame. For the box-only test level the boxes *are* the shapes; with real
//! meshes this would pick by bounding box (good enough for an editor; per-triangle picking
//! is a follow-up).

use std::collections::HashMap;

use lg_command::EntityId;
use lg_ecs::World;
use lg_engine::{Aabb, BoxCollider, StaticMesh};
use lg_math::{Transform, Vec3};

/// Where a ray first enters `aabb`, as the distance along the (unit) ray; `None` if it
/// misses or the box is behind the origin. A ray starting inside the box hits at 0.
///
/// The *slab test*: a box is the overlap of three slabs (x between min.x and max.x, ...).
/// For each axis compute where the ray enters and leaves that slab; the ray is inside the
/// box between the *latest* entry and the *earliest* exit. If that interval is empty, it
/// missed. Division by a zero direction component gives +-infinity, which the min/max
/// handle correctly (a ray parallel to a slab is either always or never inside it).
#[must_use]
pub fn ray_aabb(origin: Vec3, dir: Vec3, aabb: &Aabb) -> Option<f32> {
    let inv = dir.recip();
    let t1 = (aabb.min - origin) * inv;
    let t2 = (aabb.max - origin) * inv;
    let t_enter = t1.min(t2).max_element();
    let t_exit = t1.max(t2).min_element();
    // NaN (0 * inf, origin exactly on a slab plane parallel to the ray) fails both tests.
    if t_exit >= t_enter.max(0.0) {
        Some(t_enter.max(0.0))
    } else {
        None
    }
}

/// The world box used to pick (and to outline) an entity: its collider's, or its mesh's
/// bounds placed by its Transform. `mesh_bounds` maps mesh names to local bounds.
#[must_use]
pub fn entity_box(
    world: &World,
    e: lg_ecs::Entity,
    mesh_bounds: &HashMap<String, Aabb>,
) -> Option<Aabb> {
    let t = world.get::<Transform>(e)?;
    if let Some(c) = world.get::<BoxCollider>(e) {
        return Some(c.world_aabb(t));
    }
    let local = mesh_bounds.get(&world.get::<StaticMesh>(e)?.mesh)?;
    let collider = BoxCollider {
        center: (local.min + local.max) * 0.5,
        half_extents: (local.max - local.min) * 0.5,
    };
    Some(collider.world_aabb(t))
}

/// The nearest entity whose box the ray hits: `(EntityId, distance)`.
#[must_use]
pub fn pick(
    world: &World,
    origin: Vec3,
    dir: Vec3,
    mesh_bounds: &HashMap<String, Aabb>,
) -> Option<(u64, f32)> {
    world
        .query_ref::<(lg_ecs::Entity, &EntityId)>()
        .filter_map(|(e, id)| {
            let aabb = entity_box(world, e, mesh_bounds)?;
            ray_aabb(origin, dir, &aabb).map(|t| (id.0, t))
        })
        // Ties (touching boxes): the lower id, so the result does not depend on the
        // ECS's iteration order.
        .min_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_command::Name;

    fn unit_box(center: Vec3) -> Aabb {
        Aabb::new(center - Vec3::splat(0.5), center + Vec3::splat(0.5))
    }

    #[test]
    fn slab_test() {
        let b = unit_box(Vec3::new(0.0, 0.0, -5.0));
        assert_eq!(ray_aabb(Vec3::ZERO, Vec3::NEG_Z, &b), Some(4.5));
        assert_eq!(ray_aabb(Vec3::ZERO, Vec3::Z, &b), None, "behind");
        assert_eq!(
            ray_aabb(Vec3::new(2.0, 0.0, 0.0), Vec3::NEG_Z, &b),
            None,
            "beside"
        );
        // Starting inside: hit at 0.
        assert_eq!(ray_aabb(Vec3::new(0.0, 0.0, -5.0), Vec3::X, &b), Some(0.0));
        // Diagonal.
        let d = Vec3::new(1.0, 0.0, -1.0).normalize();
        let t = ray_aabb(Vec3::new(-5.0, 0.0, 0.0), d, &b).unwrap();
        assert!((t - 4.5 * 2f32.sqrt()).abs() < 1e-4, "{t}");
    }

    #[test]
    fn picks_the_nearest_box_with_mesh_bounds_fallback() {
        let mut world = World::new();
        let spawn = |w: &mut World, id: u64, z: f32, collider: bool| {
            let e = w.spawn((
                EntityId(id),
                Name(format!("e{id}")),
                Transform::from_translation(Vec3::new(0.0, 0.0, z)),
                StaticMesh {
                    mesh: "cube".into(),
                },
            ));
            if collider {
                w.insert(e, BoxCollider::default());
            }
        };
        spawn(&mut world, 1, -10.0, true);
        spawn(&mut world, 2, -5.0, true);
        spawn(&mut world, 3, -2.0, false); // no collider: mesh bounds (if known)
        let none = HashMap::new();
        assert_eq!(pick(&world, Vec3::ZERO, Vec3::NEG_Z, &none), Some((2, 4.5)));
        let bounds = HashMap::from([("cube".to_owned(), unit_box(Vec3::ZERO))]);
        assert_eq!(
            pick(&world, Vec3::ZERO, Vec3::NEG_Z, &bounds),
            Some((3, 1.5))
        );
        assert_eq!(pick(&world, Vec3::ZERO, Vec3::Y, &bounds), None);
    }
}
