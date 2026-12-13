//! The level as ECS entities: what a static object looks like ([`StaticMesh`],
//! [`MaterialOverride`]) and what it collides as ([`BoxCollider`]).
//!
//! ## Why entities, not a frozen node list?
//!
//! Before, the level was the glTF file: the renderer got the node list once and the
//! collision world was built once. Nothing could move. Making every placed object an
//! entity with ordinary components means everything that works on entities now works on
//! the level too: the Command API (and so the LLM tools and, later, the editor) can move,
//! add, recolor and delete level pieces with undo, scene files save and load them, and
//! the game reads the *current* state every frame.
//!
//! A level entity is `(Name, Transform, StaticMesh, BoxCollider, [MaterialOverride])`.
//! `lg_game::level` builds them from a glTF file or a scene file; this module only
//! defines the components and derives collision from them, because `lg_engine` must not
//! depend on `lg_assets` (the components are plain data and do not need it).
//!
//! ## Collision follows the entities
//!
//! [`sync_level_collision`] rebuilds the [`SharedCollision`] resource from every
//! `(Transform, BoxCollider)` whenever that list changes. How it notices: each run it
//! recomputes the world-space boxes (a few dozen, microseconds) and compares them with
//! the last list. Why not the command layer's change events? Those only cover edits made
//! *through commands*; a gameplay system moving a platform, an undo, a scene load or a
//! test poking the World directly would be missed. A full compare is cheap at level sizes
//! and catches every source of change, so there is no "forgot to send the event" bug.

use lg_ecs::{Entity, World};
use lg_math::{Mat4, Transform, Vec3, Vec4};

use crate::movement::{Aabb, AabbWorld};
use crate::player::SharedCollision;

/// Draw this entity with one of the meshes loaded from the level's mesh library (the
/// glTF file), placed by the entity's `Transform`.
///
/// The mesh is referenced by **name** (e.g. `"crate_cube/0"`: glTF mesh name, then the
/// primitive number), not by index. Why: an index silently points at another mesh when
/// the glTF file is re-exported with a different order, while a name either still matches
/// or fails loudly with a list of valid names. Names are also what a person or an LLM can
/// read in a scene file. The cost is a hash lookup per entity per frame (nothing at level
/// sizes).
#[derive(Debug, Clone, PartialEq, Eq, Default, lg_reflect::Reflect)]
#[reflect(default)]
pub struct StaticMesh {
    /// Name of a mesh in the loaded mesh library, e.g. `"crate_cube/0"`. Only meshes the
    /// renderer already uploaded are valid (the app rejects others with the list).
    pub mesh: String,
}

/// A solid box for player movement, in the entity's **local** space: it is moved,
/// rotated and scaled with the entity's `Transform`.
///
/// Limitations (the collision world only knows axis-aligned boxes):
/// - with a rotated `Transform` the collider becomes the axis-aligned box *around* the
///   rotated box: correct for 90° turns, too fat for other angles;
/// - it is a box, whatever the mesh looks like (fine for the box-only test level).
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct BoxCollider {
    /// Box center in local space (the mesh's bounds center; `0` for meshes built around
    /// their origin, like the test level's unit cube).
    pub center: Vec3,
    /// Half the box size along each local axis, before the `Transform`'s scale. The test
    /// level's unit cube has `0.5, 0.5, 0.5`; its node scale makes the real size.
    pub half_extents: Vec3,
}

impl Default for BoxCollider {
    /// A unit cube around the origin, like the test level's shared mesh.
    fn default() -> Self {
        Self {
            center: Vec3::ZERO,
            half_extents: Vec3::splat(0.5),
        }
    }
}

impl BoxCollider {
    /// The world-space axis-aligned box of this collider placed by `transform`: the 8
    /// corners transformed, then their bounds. Exact for translation + (non-uniform)
    /// scale, conservative under rotation (see the type docs).
    #[must_use]
    pub fn world_aabb(&self, transform: &Transform) -> Aabb {
        let m: Mat4 = transform.to_matrix();
        let (lo, hi) = (
            self.center - self.half_extents,
            self.center + self.half_extents,
        );
        let mut min = Vec3::INFINITY;
        let mut max = Vec3::NEG_INFINITY;
        for i in 0..8u32 {
            let pick = |bit: u32, a: f32, b: f32| if i & bit == 0 { a } else { b };
            let p = m.transform_point3(Vec3::new(
                pick(1, lo.x, hi.x),
                pick(2, lo.y, hi.y),
                pick(4, lo.z, hi.z),
            ));
            min = min.min(p);
            max = max.max(p);
        }
        Aabb::new(min, max)
    }
}

/// Change the mesh material's look for this one entity (other entities sharing the mesh
/// keep theirs). Rendering only; no gameplay effect.
///
/// Every field but `base_color` is optional (`null` = keep the material's value), so
/// scene files written before they existed load unchanged.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct MaterialOverride {
    /// Replaces the material's base color *factor*: linear RGBA (glTF convention: `0.5`
    /// is half the light, not mid-grey on screen). A base color texture still multiplies
    /// it, so a recolored tiled floor keeps its tiles. Alpha = how much it replaces the
    /// material's color: 1 fully, 0 not at all (to override only roughness, say).
    pub base_color: Vec4,
    /// Replaces the material's roughness (0 = mirror, 1 = matte; clamped to that range
    /// when drawn), after its texture.
    pub roughness: Option<f32>,
    /// Replaces the material's metalness (0 = dielectric, 1 = metal; clamped).
    pub metallic: Option<f32>,
    /// Replaces the material's emission: linear RGB light the surface gives off (may
    /// exceed 1 for a glow; does not light other objects).
    pub emissive: Option<Vec3>,
}

impl Default for MaterialOverride {
    fn default() -> Self {
        Self {
            base_color: Vec4::ONE,
            roughness: None,
            metallic: None,
            emissive: None,
        }
    }
}

/// Every collider's world box, ordered by entity (so the order does not change when an
/// entity moves between archetypes, e.g. when a `MaterialOverride` is added: on exact
/// ties the first box wins inside a sweep, so the order is part of the result).
#[must_use]
pub fn collision_boxes(world: &World) -> Vec<Aabb> {
    let mut boxes: Vec<(Entity, Aabb)> = world
        .query_ref::<(Entity, &Transform, &BoxCollider)>()
        .map(|(e, t, c)| (e, c.world_aabb(t)))
        .collect();
    boxes.sort_by_key(|(e, _)| *e);
    boxes.into_iter().map(|(_, b)| b).collect()
}

/// Resource: the boxes the current [`SharedCollision`] was built from, so
/// [`sync_level_collision`] can tell whether anything changed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LevelCollision {
    pub boxes: Vec<Aabb>,
    /// How many times the collision world was rebuilt (tests, diagnostics).
    pub rebuilds: u32,
}

/// Rebuild [`SharedCollision`] from the level entities if their boxes changed. Returns
/// whether it rebuilt. Run it before movement (the client adds it to FixedUpdate ahead
/// of the movement system), so a box moved by a tool blocks the player on the very next
/// tick.
///
/// Uses an *exact* float compare on purpose: any change at all must rebuild.
pub fn sync_level_collision(world: &mut World) -> bool {
    let boxes = collision_boxes(world);
    let state = world
        .resource::<LevelCollision>()
        .cloned()
        .unwrap_or_default();
    // The first run always builds (`rebuilds == 0`), even for an empty level.
    if state.rebuilds > 0 && state.boxes == boxes {
        return false;
    }
    world.insert_resource(SharedCollision::new(AabbWorld::from_aabbs(
        boxes.iter().copied(),
    )));
    world.insert_resource(LevelCollision {
        boxes,
        rebuilds: state.rebuilds + 1,
    });
    true
}

/// System form of [`sync_level_collision`] for `App::add_system`.
pub fn level_collision_system(world: &mut World) {
    if sync_level_collision(world) {
        let n = world
            .resource::<LevelCollision>()
            .map_or(0, |l| l.boxes.len());
        log::debug!("Level collision rebuilt: {n} box(es)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(world: &mut World, translation: Vec3, scale: Vec3) -> Entity {
        world.spawn((
            Transform {
                translation,
                rotation: lg_math::Quat::IDENTITY,
                scale,
            },
            BoxCollider::default(),
        ))
    }

    #[test]
    fn world_aabb_applies_translation_and_non_uniform_scale() {
        let t = Transform {
            translation: Vec3::new(1.0, 2.0, 3.0),
            rotation: lg_math::Quat::IDENTITY,
            scale: Vec3::new(4.0, 1.0, 2.0),
        };
        let b = BoxCollider::default().world_aabb(&t);
        assert_eq!(b.min, Vec3::new(-1.0, 1.5, 2.0));
        assert_eq!(b.max, Vec3::new(3.0, 2.5, 4.0));
        // An off-center collider moves with the scale too.
        let off = BoxCollider {
            center: Vec3::new(0.0, 0.5, 0.0),
            half_extents: Vec3::splat(0.5),
        };
        let b = off.world_aabb(&Transform::IDENTITY);
        assert_eq!((b.min.y, b.max.y), (0.0, 1.0));
    }

    #[test]
    fn rebuilds_only_when_boxes_change() {
        let mut world = World::new();
        let a = boxed(&mut world, Vec3::ZERO, Vec3::ONE);
        boxed(&mut world, Vec3::X * 5.0, Vec3::ONE);
        assert!(sync_level_collision(&mut world));
        assert!(!sync_level_collision(&mut world), "nothing changed");
        // Adding an unrelated component (archetype move) keeps the order: no rebuild.
        world.insert(a, MaterialOverride::default());
        assert!(!sync_level_collision(&mut world));

        world.get_mut::<Transform>(a).unwrap().translation.y = 3.0;
        assert!(sync_level_collision(&mut world));
        let col = world.resource::<SharedCollision>().unwrap().clone();
        // A box sweeping down onto the moved box stops at its top (y = 3.5).
        let hit = col.0.sweep_aabb(
            Vec3::new(0.0, 10.0, 0.0),
            Vec3::splat(0.1),
            Vec3::new(0.0, -20.0, 0.0),
        );
        let hit = hit.expect("hits the moved box");
        let stop_y = 10.0 + -20.0 * hit.toi;
        assert!((stop_y - 3.6).abs() < 0.01, "stopped at {stop_y}");

        world.despawn(a);
        assert!(sync_level_collision(&mut world));
        assert_eq!(world.resource::<LevelCollision>().unwrap().boxes.len(), 1);
        assert_eq!(world.resource::<LevelCollision>().unwrap().rebuilds, 3);
    }
}
