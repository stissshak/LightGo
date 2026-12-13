//! Entity handles and the allocator that hands them out.
//!
//! An [`Entity`] is *just an id*. It owns no data: components live in archetype
//! columns (see `archetype.rs`), and the world keeps a side table telling us in
//! which archetype and row each live entity currently sits.

use std::fmt;

/// A handle to an entity in a [`World`](crate::World).
///
/// It is two `u32`s:
/// - `index`: a slot in the world's entity table. Slots are reused after despawn,
///   so the table stays dense and small.
/// - `generation`: bumped every time the slot is freed. A handle whose generation
///   does not match the slot's current generation is *stale* (the entity it named
///   was despawned, and the slot may now hold a different entity).
///
/// Why not a plain counter? Reusing slots keeps the location table compact (no
/// unbounded growth on a server that spawns/despawns bullets for hours), and the
/// generation makes reuse safe: an old handle held by e.g. a "homing target"
/// component cannot accidentally point at the new occupant of the slot.
///
/// The handle is `Copy` + `Hash` + `Eq` so it can be stored freely in components,
/// maps and network messages (see [`Entity::to_bits`]).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Entity {
    index: u32,
    generation: u32,
}

impl Entity {
    /// Slot index in the world's entity table.
    #[must_use]
    pub const fn index(self) -> u32 {
        self.index
    }

    /// How many times this slot had been freed when this handle was created.
    #[must_use]
    pub const fn generation(self) -> u32 {
        self.generation
    }

    /// Pack into one `u64` (generation in the high half). Handy for the wire format
    /// and for using entities as keys in plain-integer containers.
    #[must_use]
    pub const fn to_bits(self) -> u64 {
        ((self.generation as u64) << 32) | self.index as u64
    }

    /// Inverse of [`Entity::to_bits`]. The result may of course be stale.
    #[must_use]
    pub const fn from_bits(bits: u64) -> Self {
        Self {
            index: bits as u32,
            generation: (bits >> 32) as u32,
        }
    }
}

impl fmt::Debug for Entity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // "3v1" = index 3, generation 1. Short and readable in logs.
        write!(f, "Entity({}v{})", self.index, self.generation)
    }
}

/// Index into `World::archetypes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ArchetypeId(pub(crate) u32);

impl ArchetypeId {
    /// The archetype with no components. Always exists (created by `World::new`).
    pub(crate) const EMPTY: ArchetypeId = ArchetypeId(0);

    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

/// Where a live entity's components are stored: archetype + row in its columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EntityLocation {
    pub(crate) archetype: ArchetypeId,
    pub(crate) row: u32,
}

/// One slot of the entity table.
#[derive(Clone, Copy, Debug)]
struct EntityMeta {
    generation: u32,
    /// `None` while the slot is free.
    location: Option<EntityLocation>,
}

/// Allocates entity handles and maps them to their storage location.
#[derive(Default)]
pub(crate) struct Entities {
    meta: Vec<EntityMeta>,
    /// Free slot indices, used LIFO. LIFO reuse keeps recently-touched (cache-warm)
    /// slots hot; the generation check makes the reuse safe.
    free: Vec<u32>,
    alive: u32,
}

impl Entities {
    /// Reserve a handle. The caller must call [`Entities::set_location`] before
    /// anyone can observe the entity as alive.
    pub(crate) fn alloc(&mut self) -> Entity {
        self.alive += 1;
        if let Some(index) = self.free.pop() {
            let generation = self.meta[index as usize].generation;
            Entity { index, generation }
        } else {
            let index = u32::try_from(self.meta.len()).expect("more than u32::MAX entities");
            self.meta.push(EntityMeta {
                generation: 0,
                location: None,
            });
            Entity {
                index,
                generation: 0,
            }
        }
    }

    /// Free a live entity's slot. Returns its last location, or `None` if the
    /// handle was stale / already freed.
    pub(crate) fn free(&mut self, e: Entity) -> Option<EntityLocation> {
        let meta = self.meta.get_mut(e.index as usize)?;
        if meta.generation != e.generation {
            return None;
        }
        let loc = meta.location.take()?;
        // Bump the generation so every outstanding copy of `e` becomes stale.
        // `wrapping_add`: after 2^32 reuses of a single slot an ancient handle could
        // alias again. That is ~4 billion despawns of the *same slot*; accepted for now
        // (a fix would be to retire the slot instead of reusing it).
        meta.generation = meta.generation.wrapping_add(1);
        self.free.push(e.index);
        self.alive -= 1;
        Some(loc)
    }

    pub(crate) fn location(&self, e: Entity) -> Option<EntityLocation> {
        let meta = self.meta.get(e.index as usize)?;
        if meta.generation == e.generation {
            meta.location
        } else {
            None
        }
    }

    /// Record where `e` now lives. `e` must be a handle returned by `alloc` that
    /// has not been freed.
    pub(crate) fn set_location(&mut self, e: Entity, loc: EntityLocation) {
        let meta = &mut self.meta[e.index as usize];
        debug_assert_eq!(
            meta.generation, e.generation,
            "set_location on stale entity"
        );
        meta.location = Some(loc);
    }

    pub(crate) fn len(&self) -> u32 {
        self.alive
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_roundtrip() {
        let e = Entity {
            index: 7,
            generation: 42,
        };
        assert_eq!(Entity::from_bits(e.to_bits()), e);
        assert_eq!(format!("{e:?}"), "Entity(7v42)");
    }

    #[test]
    fn free_bumps_generation_and_reuses_slot() {
        let mut ents = Entities::default();
        let loc = EntityLocation {
            archetype: ArchetypeId::EMPTY,
            row: 0,
        };
        let a = ents.alloc();
        ents.set_location(a, loc);
        assert_eq!(ents.free(a), Some(loc));
        assert_eq!(ents.free(a), None, "double free must be rejected");
        let b = ents.alloc();
        assert_eq!(b.index(), a.index());
        assert_eq!(b.generation(), a.generation() + 1);
        assert_eq!(ents.location(a), None);
    }
}
