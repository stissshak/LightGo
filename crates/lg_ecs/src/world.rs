//! The `World`: owns all entities, their components (in archetypes) and resources.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::mem::{ManuallyDrop, MaybeUninit};

use crate::archetype::{Archetype, get_two_mut};
use crate::bundle::Bundle;
use crate::column::Column;
use crate::component::{Component, ComponentInfo, Components};
use crate::entity::{ArchetypeId, Entities, Entity, EntityLocation};
use crate::query::{QueryData, QueryIter, ReadOnlyQueryData};
use crate::resource::Resources;

/// Container for all ECS state. Single-threaded access through `&`/`&mut`; the
/// borrow checker is our scheduler for now.
///
/// Snapshot/rollback note: all simulation state lives in `archetypes` (component
/// data, in plain arrays) plus `entities` (generations + locations) plus
/// `resources`. A snapshot is "copy those"; nothing is hidden in pointers between
/// objects. That is the main reason an ECS is a good fit for netcode (see
/// `docs/learn/02-ecs.md`). A per-world `change_tick: Tick` counter would also live
/// here once change detection is added, bumped once per simulation tick.
pub struct World {
    entities: Entities,
    /// Index = `ArchetypeId`. Archetypes are never removed, so ids stay valid.
    /// Index 0 is the empty archetype (entities with no components).
    archetypes: Vec<Archetype>,
    /// Sorted component type list -> archetype. The canonical "which table holds
    /// exactly this set?" lookup, used when creating archetypes.
    archetype_by_types: HashMap<Box<[TypeId]>, ArchetypeId>,
    /// Bundle type -> archetype, so repeated `spawn((A, B))` skips sorting/hashing.
    archetype_by_bundle: HashMap<TypeId, ArchetypeId>,
    components: Components,
    resources: Resources,
}

impl Default for World {
    fn default() -> Self {
        Self::new()
    }
}

impl World {
    #[must_use]
    pub fn new() -> Self {
        let mut archetype_by_types = HashMap::new();
        archetype_by_types.insert(Box::<[TypeId]>::default(), ArchetypeId::EMPTY);
        Self {
            entities: Entities::default(),
            archetypes: vec![Archetype::new(ArchetypeId::EMPTY, &[])],
            archetype_by_types,
            archetype_by_bundle: HashMap::new(),
            components: Components::default(),
            resources: Resources::default(),
        }
    }

    // ---- entities ------------------------------------------------------------

    /// Create an entity with the given components, e.g. `world.spawn((Pos(..), Vel(..)))`.
    /// Use `()` for an entity with no components, `(x,)` for a single one.
    ///
    /// # Panics
    /// If the bundle contains the same component type twice.
    pub fn spawn<B: Bundle>(&mut self, bundle: B) -> Entity {
        let archetype_id = self.bundle_archetype::<B>();
        let entity = self.entities.alloc();
        let archetype = &mut self.archetypes[archetype_id.index()];
        // Reserve first: after this, pushing cannot panic, so either all columns get
        // the new row or (if reserve panicked) none do.
        archetype.reserve_one();
        bundle.take(&mut |type_id, ptr| {
            let col = archetype
                .column_index(type_id)
                .expect("bundle component not in its archetype (lg_ecs bug)");
            // SAFETY: `ptr` is a valid value of `type_id` handed over by `Bundle::take`
            // (ownership moves to the column); the column stores that type; capacity
            // was reserved above, and each column receives exactly one push because
            // bundles with duplicate types were rejected in `bundle_archetype`.
            unsafe { archetype.column_mut(col).push_unchecked(ptr) };
        });
        let row = archetype.push_entity(entity);
        self.entities.set_location(
            entity,
            EntityLocation {
                archetype: archetype_id,
                row,
            },
        );
        entity
    }

    /// Destroy an entity and drop its components. Returns `false` if it was already
    /// dead (stale handle), which is not an error: in netcode, "despawn twice"
    /// happens naturally (e.g. the server and a local timer both kill a projectile).
    pub fn despawn(&mut self, entity: Entity) -> bool {
        let Some(loc) = self.entities.free(entity) else {
            return false;
        };
        let archetype = &mut self.archetypes[loc.archetype.index()];

        // A component whose `Drop` panics halfway through this loop would leave the
        // columns with different lengths, and later row accesses could go out of
        // bounds (UB). Rather than carry complicated recovery code, abort the process
        // in that (buggy, rare) case. `mem::forget` disarms the guard on success.
        let guard = AbortOnUnwind;
        let swapped = archetype.despawn_row(loc.row as usize);
        std::mem::forget(guard);

        if let Some(swapped) = swapped {
            // The last entity of the archetype was moved into the freed row.
            self.entities.set_location(swapped, loc);
        }
        true
    }

    /// Is this handle still valid (not despawned, not stale)?
    #[must_use]
    pub fn is_alive(&self, entity: Entity) -> bool {
        self.entities.location(entity).is_some()
    }

    /// Number of live entities.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entities.len() as usize
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // ---- components ----------------------------------------------------------

    /// Add `component` to `entity`, replacing (and dropping) the old value if it already
    /// has one. If the type is new for this entity, the entity moves to the archetype
    /// with one more component, and its other components are moved along.
    ///
    /// Returns `false` (and drops `component`) if `entity` is dead.
    pub fn insert<T: Component>(&mut self, entity: Entity, component: T) -> bool {
        let Some(loc) = self.entities.location(entity) else {
            return false;
        };
        let type_id = TypeId::of::<T>();
        let row = loc.row as usize;

        // Fast path: already has T -> overwrite in place, no archetype move.
        let src = &mut self.archetypes[loc.archetype.index()];
        if let Some(col) = src.column_index(type_id) {
            // SAFETY: column `col` stores `T` (found by `TypeId::of::<T>()`).
            let ptr = unsafe { src.column(col).get_ptr::<T>(row) }.expect("row in bounds");
            // SAFETY: `ptr` points to a live `T` we have exclusive access to (`&mut self`).
            // `replace` writes the new value first and returns the old one, which is then
            // dropped *outside* storage: even if its `Drop` panics, the slot is valid.
            let old = unsafe { std::ptr::replace(ptr, component) };
            drop(old);
            return true;
        }

        let dst_id = self.insert_target(loc.archetype, ComponentInfo::of::<T>());
        let (src, dst) = get_two_mut(&mut self.archetypes, loc.archetype, dst_id);
        dst.reserve_one();
        // SAFETY: `row` is `entity`'s live row in `src`; `dst` = src's types + T, so
        // every column of `src` has a counterpart and `on_missing` is never called;
        // `dst` has reserved capacity.
        unsafe {
            move_row(src, row, dst, |_, _| {
                unreachable!("dst is a superset of src")
            });
        }
        let col = dst.column_index(type_id).expect("dst stores T");
        let component = ManuallyDrop::new(component);
        // SAFETY: column stores `T`; capacity reserved; `ManuallyDrop` ensures the value
        // is only owned by the column from now on.
        unsafe {
            dst.column_mut(col)
                .push_unchecked((&raw const *component).cast())
        };
        self.finish_move(entity, loc, dst_id);
        true
    }

    /// Remove component `T` from `entity` and return it. The entity moves to the
    /// archetype with one fewer component. `None` if dead or it had no `T`.
    pub fn remove<T: Component>(&mut self, entity: Entity) -> Option<T> {
        let loc = self.entities.location(entity)?;
        let type_id = TypeId::of::<T>();
        if !self.archetypes[loc.archetype.index()].has(type_id) {
            return None;
        }
        let row = loc.row as usize;
        let dst_id = self.remove_target(loc.archetype, type_id);
        let (src, dst) = get_two_mut(&mut self.archetypes, loc.archetype, dst_id);
        dst.reserve_one();

        let mut out = MaybeUninit::<T>::uninit();
        let mut took = false;
        let take_t = |column: &mut Column, row: usize| {
            debug_assert_eq!(column.info().type_id(), type_id);
            // SAFETY: the only column without a counterpart in `dst` stores `T`
            // (dst = src's types - T), `row` is live, and `out` is a valid,
            // non-overlapping destination for one `T`.
            unsafe { column.swap_remove_into(row, out.as_mut_ptr().cast()) };
            took = true;
        };
        // SAFETY: `row` is live in `src`; capacity in `dst` reserved above.
        unsafe { move_row(src, row, dst, take_t) };
        assert!(took, "T column not visited (lg_ecs bug)");
        self.finish_move(entity, loc, dst_id);
        // SAFETY: `swap_remove_into` wrote a valid `T` into `out` (checked by `took`),
        // and the column no longer owns it.
        Some(unsafe { out.assume_init() })
    }

    /// Shared reference to `entity`'s `T`, if it is alive and has one.
    #[must_use]
    pub fn get<T: Component>(&self, entity: Entity) -> Option<&T> {
        let ptr = self.component_ptr::<T>(entity)?;
        // SAFETY: points to a live `T`; `&self` prevents mutation for the borrow's life.
        Some(unsafe { &*ptr })
    }

    /// Mutable reference to `entity`'s `T`, if it is alive and has one.
    #[must_use]
    pub fn get_mut<T: Component>(&mut self, entity: Entity) -> Option<&mut T> {
        let ptr = self.component_ptr::<T>(entity)?;
        // SAFETY: points to a live `T`; `&mut self` guarantees exclusivity.
        Some(unsafe { &mut *ptr })
    }

    /// Does `entity` have a `T`? (`false` if dead.)
    #[must_use]
    pub fn contains<T: Component>(&self, entity: Entity) -> bool {
        self.entities
            .location(entity)
            .is_some_and(|loc| self.archetypes[loc.archetype.index()].has(TypeId::of::<T>()))
    }

    // ---- queries -------------------------------------------------------------

    /// Iterate all entities matching `Q`, e.g.
    /// `for (pos, vel) in world.query::<(&mut Position, &Velocity)>() { .. }`.
    ///
    /// Takes `&mut self` because `Q` may hand out `&mut` components. For read-only
    /// queries that should coexist with other borrows, use [`World::query_ref`].
    ///
    /// # Panics
    /// If `Q` aliases, e.g. `(&mut A, &A)`.
    pub fn query<Q: QueryData>(&mut self) -> QueryIter<'_, Q> {
        // SAFETY: we hold `&mut self` for the iterator's whole lifetime, so it has
        // exclusive access to all archetypes.
        unsafe { QueryIter::new(&self.archetypes) }
    }

    /// Read-only query on `&self`. Several can be alive at once.
    ///
    /// # Panics
    /// Never for aliasing reasons (read-only queries can't alias), but the same check runs.
    pub fn query_ref<Q: ReadOnlyQueryData>(&self) -> QueryIter<'_, Q> {
        // SAFETY: `Q` is read-only, so shared access to the archetypes suffices.
        unsafe { QueryIter::new(&self.archetypes) }
    }

    // ---- resources -----------------------------------------------------------

    /// Insert a singleton resource, returning the previous value of that type.
    pub fn insert_resource<R: Any + Send + Sync>(&mut self, resource: R) -> Option<R> {
        self.resources.insert(resource)
    }

    #[must_use]
    pub fn resource<R: Any + Send + Sync>(&self) -> Option<&R> {
        self.resources.get()
    }

    #[must_use]
    pub fn resource_mut<R: Any + Send + Sync>(&mut self) -> Option<&mut R> {
        self.resources.get_mut()
    }

    pub fn remove_resource<R: Any + Send + Sync>(&mut self) -> Option<R> {
        self.resources.remove()
    }

    // ---- introspection (foundation for snapshots / debugging) ---------------

    /// All archetypes, including empty ones. A snapshot writer can walk these and
    /// copy [`Archetype::entities`] plus the [`Archetype::column_slice`]s it replicates.
    pub fn archetypes(&self) -> impl Iterator<Item = &Archetype> {
        self.archetypes.iter()
    }

    /// The component types `entity` currently has (`None` if it is dead), in archetype
    /// order (sorted by `TypeId`: arbitrary, but stable within one build).
    ///
    /// Why this exists: tools that look at the world *from outside* (the reflection
    /// registry, scene saving, the editor/LLM command API in `lg_command`) need to ask
    /// "what is on this entity?" without knowing the types at compile time. The answer
    /// is simply the component set of the entity's archetype.
    pub fn component_infos_of(
        &self,
        entity: Entity,
    ) -> Option<impl Iterator<Item = &ComponentInfo>> {
        let loc = self.entities.location(entity)?;
        Some(self.archetypes[loc.archetype.index()].component_infos())
    }

    // ---- internals -----------------------------------------------------------

    fn component_ptr<T: Component>(&self, entity: Entity) -> Option<*mut T> {
        let loc = self.entities.location(entity)?;
        let archetype = &self.archetypes[loc.archetype.index()];
        let col = archetype.column_index(TypeId::of::<T>())?;
        // SAFETY: column `col` stores `T`.
        unsafe { archetype.column(col).get_ptr::<T>(loc.row as usize) }
    }

    /// Archetype for bundle type `B` (cached per bundle type).
    fn bundle_archetype<B: Bundle>(&mut self) -> ArchetypeId {
        if let Some(&id) = self.archetype_by_bundle.get(&TypeId::of::<B>()) {
            return id;
        }
        let mut infos = Vec::new();
        B::component_infos(&mut infos);
        infos.sort_unstable_by_key(ComponentInfo::type_id);
        if let Some(w) = infos.windows(2).find(|w| w[0].type_id() == w[1].type_id()) {
            panic!(
                "bundle `{}` contains component `{}` more than once",
                std::any::type_name::<B>(),
                w[0].name()
            );
        }
        let id = self.archetype_for(&infos);
        self.archetype_by_bundle.insert(TypeId::of::<B>(), id);
        id
    }

    /// Find or create the archetype for exactly these components (sorted, unique).
    fn archetype_for(&mut self, infos: &[ComponentInfo]) -> ArchetypeId {
        let key: Box<[TypeId]> = infos.iter().map(ComponentInfo::type_id).collect();
        if let Some(&id) = self.archetype_by_types.get(&key) {
            return id;
        }
        for info in infos {
            self.components.register(*info);
        }
        let id = ArchetypeId(u32::try_from(self.archetypes.len()).expect("too many archetypes"));
        self.archetypes.push(Archetype::new(id, infos));
        self.archetype_by_types.insert(key, id);
        id
    }

    /// Archetype reached from `src` by adding component `info`.
    fn insert_target(&mut self, src: ArchetypeId, info: ComponentInfo) -> ArchetypeId {
        if let Some(id) = self.archetypes[src.index()].insert_edge(info.type_id()) {
            return id;
        }
        self.components.register(info);
        let mut infos: Vec<ComponentInfo> = self.archetypes[src.index()]
            .type_ids()
            .iter()
            .map(|t| *self.components.get(*t))
            .collect();
        infos.push(info);
        infos.sort_unstable_by_key(ComponentInfo::type_id);
        let id = self.archetype_for(&infos);
        self.archetypes[src.index()].set_insert_edge(info.type_id(), id);
        id
    }

    /// Archetype reached from `src` by removing component `type_id`.
    fn remove_target(&mut self, src: ArchetypeId, type_id: TypeId) -> ArchetypeId {
        if let Some(id) = self.archetypes[src.index()].remove_edge(type_id) {
            return id;
        }
        let infos: Vec<ComponentInfo> = self.archetypes[src.index()]
            .type_ids()
            .iter()
            .filter(|t| **t != type_id)
            .map(|t| *self.components.get(*t))
            .collect();
        let id = self.archetype_for(&infos);
        self.archetypes[src.index()].set_remove_edge(type_id, id);
        id
    }

    /// Bookkeeping after `move_row`: drop `entity` from `src`'s entity list, append it
    /// to `dst`'s, and fix up both affected locations.
    fn finish_move(&mut self, entity: Entity, old: EntityLocation, dst_id: ArchetypeId) {
        let (src, dst) = get_two_mut(&mut self.archetypes, old.archetype, dst_id);
        if let Some(swapped) = src.swap_remove_entity(old.row as usize) {
            self.entities.set_location(swapped, old);
        }
        let row = dst.push_entity(entity);
        debug_assert_eq!(dst.id(), dst_id);
        self.entities.set_location(
            entity,
            EntityLocation {
                archetype: dst_id,
                row,
            },
        );
    }
}

/// Move one entity's components from `src` (row `row`) into new rows of `dst`.
/// Components that `dst` doesn't store are handed to `on_missing(column, row)`, which
/// must swap-remove that row from the column (by moving it out or dropping it).
/// Does not touch the entity lists (see `World::finish_move`).
///
/// # Safety
/// - `row` is a live row of `src`.
/// - `dst` has spare capacity in every column (`reserve_one`).
unsafe fn move_row(
    src: &mut Archetype,
    row: usize,
    dst: &mut Archetype,
    mut on_missing: impl FnMut(&mut Column, usize),
) {
    for i in 0..src.type_ids().len() {
        let type_id = src.type_ids()[i];
        let column = src.column_mut(i);
        match dst.column_index(type_id) {
            // SAFETY: same component type in both columns; row live; capacity reserved.
            Some(j) => unsafe { column.swap_remove_move_to(row, dst.column_mut(j)) },
            None => on_missing(column, row),
        }
    }
}

/// Aborts the process if dropped during a panic. See `World::despawn`.
struct AbortOnUnwind;

impl Drop for AbortOnUnwind {
    fn drop(&mut self) {
        // Only reachable when unwinding (the success path `mem::forget`s us).
        eprintln!("lg_ecs: a component's Drop panicked during despawn; aborting");
        std::process::abort();
    }
}
