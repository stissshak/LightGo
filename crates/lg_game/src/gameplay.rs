//! Gameplay volumes (jump pads, teleporters, triggers) built from the level, the same
//! way for the offline game, the editor's play mode, the online client and the server.
//!
//! The components and the per-tick rule live in `lg_engine::gameplay`; this module adds
//! what needs `lg_command` (entity names for teleporter destinations) and the level
//! files:
//!
//! - [`volumes_from_world`]: [`GameplayVolumes`] from level entities;
//! - [`gameplay_volumes_system`]: keep the [`GameplayVolumes`] resource in sync with
//!   the entities (offline / editor: a tool may move a pad while you play);
//! - [`level_simulation`]: collision + volumes for a [`LoadedLevel`], what the server and
//!   the online client both call, so they agree by construction.

use lg_ecs::World;
use lg_engine::{
    AabbWorld, GameplayVolumes, PickupItems, collision_boxes, reflect::register_world_types,
};
use lg_math::Transform;

use crate::level::{LoadedLevel, collision_from_scene, spawn_level};

/// Find the `Transform` of the entity named `name` (the first one if several share it).
#[must_use]
pub fn find_named_transform(world: &World, name: &str) -> Option<Transform> {
    lg_command::identity::find_by_name(world, name)
        .into_iter()
        .min()
        .and_then(|e| world.get::<Transform>(e).copied())
}

/// [`GameplayVolumes`] of every `TriggerVolume` entity in `world`, teleporter
/// destinations resolved by entity name.
#[must_use]
pub fn volumes_from_world(world: &World) -> GameplayVolumes {
    GameplayVolumes::from_world(world, &find_named_transform)
}

/// System: rebuild the [`GameplayVolumes`] resource when the level's volumes changed
/// (same "recompute and compare" approach as `lg_engine::sync_level_collision`: a few
/// volumes, microseconds, and no event can be missed). Add it to FixedUpdate *before*
/// the movement system.
pub fn gameplay_volumes_system(world: &mut World) {
    let volumes = volumes_from_world(world);
    if world.resource::<GameplayVolumes>() == Some(&volumes) {
        return;
    }
    for (e, name) in &volumes.unresolved {
        log::warn!("Teleporter {e:?}: no entity named {name:?}; it does nothing");
    }
    log::debug!("Gameplay volumes rebuilt: {}", volumes.volumes.len());
    world.insert_resource(volumes);
}

/// The simulation half of a level: its collision world and its gameplay volumes.
///
/// - glTF level: collision from the nodes ([`collision_from_scene`], unchanged), no
///   volumes (glTF files carry no gameplay components).
/// - Scene-file level: the entities are spawned into a scratch [`World`] and collision
///   comes from their `BoxCollider`s ([`collision_boxes`], entity order), volumes from
///   their `TriggerVolume`s. Exactly what the offline game builds from the same file.
///
/// Server and online client both call this with the same file, which is what makes
/// prediction agree with the server around pads and teleporters.
///
/// # Errors
/// If a scene level fails to spawn (bad component values, unknown mesh).
pub fn level_simulation(level: &LoadedLevel) -> anyhow::Result<(AabbWorld, GameplayVolumes)> {
    if !level.is_scene_file() {
        return Ok((
            collision_from_scene(&level.meshes),
            GameplayVolumes::default(),
        ));
    }
    let mut world = World::new();
    register_world_types(&mut world);
    spawn_level(&mut world, level)?;
    let collision = AabbWorld::from_aabbs(collision_boxes(&world));
    let volumes = volumes_from_world(&world);
    for (e, name) in &volumes.unresolved {
        log::warn!(
            "{}: teleporter {e:?} names a missing destination {name:?}",
            level.path.display()
        );
    }
    Ok((collision, volumes))
}

/// The pickup items of a level (see `lg_engine::pickup`), numbered in entity order. The
/// server and the online client both call this with the same file, so item `i` is the
/// same item everywhere (only indices go over the wire). glTF levels have none.
///
/// # Errors
/// If a scene level fails to spawn.
pub fn level_pickups(level: &LoadedLevel) -> anyhow::Result<PickupItems> {
    if !level.is_scene_file() {
        return Ok(PickupItems::default());
    }
    let mut world = World::new();
    register_world_types(&mut world);
    spawn_level(&mut world, level)?;
    Ok(PickupItems::from_world(&world, crate::TICK_RATE_HZ))
}

/// The `Name`s of a level's gameplay-volume entities (entity -> name), for the server's
/// `on_trigger` hook ([`crate::TriggerEvent::name`]). The entities are those of
/// [`level_simulation`]'s scratch world: spawning the same file gives the same entities.
///
/// # Errors
/// If a scene level fails to spawn.
pub fn level_volume_names(
    level: &LoadedLevel,
) -> anyhow::Result<std::collections::BTreeMap<lg_ecs::Entity, String>> {
    let mut out = std::collections::BTreeMap::new();
    if !level.is_scene_file() {
        return Ok(out);
    }
    let mut world = World::new();
    register_world_types(&mut world);
    spawn_level(&mut world, level)?;
    let volumes: Vec<lg_ecs::Entity> = world
        .query_ref::<(lg_ecs::Entity, &lg_engine::TriggerVolume)>()
        .map(|(e, _)| e)
        .collect();
    for e in volumes {
        if let Some(name) = lg_command::identity::name_of(&world, e) {
            out.insert(e, name);
        }
    }
    Ok(out)
}
