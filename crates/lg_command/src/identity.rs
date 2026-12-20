//! Stable entity identity for tools: [`EntityId`] and [`Name`].
//!
//! Why not just use `lg_ecs::Entity`? An `Entity` is `index + generation`, an address in
//! *this* world *right now*. It changes when you save and reload a scene, when an undo
//! re-creates a deleted entity (new slot or new generation), and it means nothing to a
//! process on the other side of a socket. An LLM that was told "the crate is
//! Entity(5v2)" would point at the wrong thing after one undo.
//!
//! So tools address entities by:
//! - [`EntityId`]: a `u64` handed out once and never reused within a world. Saved in
//!   scene files and restored on load and undo.
//! - [`Name`]: an optional human/LLM-friendly label ("Crate", "Player1"). The command
//!   API keeps names unique so a name is as good as an id in commands.
//!
//! Entities spawned by game code (not through commands) get an id lazily, the first
//! time a command runs ([`ensure_ids`]).

use lg_ecs::{Entity, World};
use serde::{Deserialize, Serialize};

/// Stable id of an entity for tools, scene files and undo. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EntityId(pub u64);

/// Optional unique name of an entity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Name(pub String);

/// Resource: the next id to hand out. Ids start at 1 (0 is easy to mistake for "unset").
#[derive(Debug, Clone, Copy)]
pub struct IdAllocator {
    next: u64,
}

impl Default for IdAllocator {
    fn default() -> Self {
        Self { next: 1 }
    }
}

impl IdAllocator {
    /// A fresh id.
    pub fn alloc(&mut self) -> EntityId {
        let id = EntityId(self.next);
        self.next += 1;
        id
    }

    /// Record that `id` is in use (loaded from a file, restored by undo), so `alloc`
    /// never hands it out again.
    ///
    /// A derived prefab member id (`instance << 32 | key`, see `crate::prefab`) reserves
    /// its *instance* id instead: derived ids never come from the allocator, but the
    /// instance id they encode must never be handed out to another entity.
    pub fn reserve(&mut self, id: EntityId) {
        let plain = if id.0 >= crate::prefab::DERIVED_ID_START {
            id.0 >> 32
        } else {
            id.0
        };
        self.next = self.next.max(plain + 1);
    }
}

fn allocator(world: &mut World) -> &mut IdAllocator {
    if world.resource::<IdAllocator>().is_none() {
        world.insert_resource(IdAllocator::default());
    }
    world.resource_mut::<IdAllocator>().expect("just inserted")
}

/// Give every entity without an [`EntityId`] a fresh one.
pub fn ensure_ids(world: &mut World) {
    // Make sure ids already in the world (e.g. spawned with explicit ids by game code)
    // are never handed out again.
    let ids: Vec<EntityId> = world.query_ref::<&EntityId>().copied().collect();
    let alloc = allocator(world);
    for id in ids {
        alloc.reserve(id);
    }
    // Collect first, then insert: inserting moves entities between archetypes, which we
    // can't do while a query is iterating over them.
    let missing: Vec<Entity> = world
        .query_ref::<(Entity, Option<&EntityId>)>()
        .filter(|(_, id)| id.is_none())
        .map(|(e, _)| e)
        .collect();
    for e in missing {
        let id = allocator(world).alloc();
        world.insert(e, id);
    }
}

/// Allocate a fresh id, or reserve the given one.
pub(crate) fn take_id(world: &mut World, wanted: Option<u64>) -> EntityId {
    let alloc = allocator(world);
    match wanted {
        Some(id) => {
            alloc.reserve(EntityId(id));
            EntityId(id)
        }
        None => alloc.alloc(),
    }
}

/// The entity with this id, if any. A linear scan: fine for editor-sized worlds (the
/// command API runs a few times per second, not per frame). An index resource can
/// replace it if profiling ever says so.
#[must_use]
pub fn find_by_id(world: &World, id: u64) -> Option<Entity> {
    world
        .query_ref::<(Entity, &EntityId)>()
        .find(|(_, eid)| eid.0 == id)
        .map(|(e, _)| e)
}

/// All entities with exactly this name (normally 0 or 1).
#[must_use]
pub fn find_by_name(world: &World, name: &str) -> Vec<Entity> {
    world
        .query_ref::<(Entity, &Name)>()
        .filter(|(_, n)| n.0 == name)
        .map(|(e, _)| e)
        .collect()
}

#[must_use]
pub fn id_of(world: &World, e: Entity) -> Option<u64> {
    world.get::<EntityId>(e).map(|id| id.0)
}

#[must_use]
pub fn name_of(world: &World, e: Entity) -> Option<String> {
    world.get::<Name>(e).map(|n| n.0.clone())
}

/// Every name in the world (for "did you mean" suggestions).
#[must_use]
pub fn all_names(world: &World) -> Vec<String> {
    world.query_ref::<&Name>().map(|n| n.0.clone()).collect()
}
