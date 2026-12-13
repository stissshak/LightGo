//! Archetypes: tables of all entities that have *exactly* the same component set.
//!
//! ```text
//! Archetype {Position, Velocity}
//!   entities:  [ e3 , e7 , e1 ]
//!   Position:  [ p3 , p7 , p1 ]   <- one Column, densely packed
//!   Velocity:  [ v3 , v7 , v1 ]   <- another Column, same row order
//! ```
//!
//! Why group by exact component set? A query like `(&Position, &Velocity)` then
//! decides *once per archetype* whether it matches, and inside a matching archetype
//! every row is guaranteed to have both components: no per-entity "does it have X?"
//! checks, no hash lookups, just walking arrays. The price is that adding/removing a
//! component moves the entity to another archetype (copying its other components),
//! which is why "add a component every frame" is an ECS anti-pattern.

use std::any::TypeId;
use std::collections::HashMap;

use crate::column::Column;
use crate::component::ComponentInfo;
use crate::entity::{ArchetypeId, Entity};

pub struct Archetype {
    id: ArchetypeId,
    /// Component types, sorted by `TypeId`. Sorting gives every component *set* one
    /// canonical key (so `(A, B)` and `(B, A)` share an archetype) and lets us find
    /// a column by binary search.
    type_ids: Box<[TypeId]>,
    /// `columns[i]` stores the component `type_ids[i]`.
    columns: Box<[Column]>,
    /// `entities[row]` is the entity whose components sit at `row` in every column.
    /// Needed to answer "which entity is this?" in queries, and to fix up the
    /// location of the entity that gets swapped into a hole on removal.
    entities: Vec<Entity>,
    /// Cache of archetype graph edges: "this set + T" and "this set - T". Avoids
    /// re-sorting and hashing a type list every time `insert`/`remove` is called.
    insert_edges: HashMap<TypeId, ArchetypeId>,
    remove_edges: HashMap<TypeId, ArchetypeId>,
}

impl Archetype {
    /// `infos` must be sorted by type id and free of duplicates.
    pub(crate) fn new(id: ArchetypeId, infos: &[ComponentInfo]) -> Self {
        debug_assert!(infos.windows(2).all(|w| w[0].type_id() < w[1].type_id()));
        Self {
            id,
            type_ids: infos.iter().map(ComponentInfo::type_id).collect(),
            columns: infos.iter().map(|i| Column::new(*i)).collect(),
            entities: Vec::new(),
            insert_edges: HashMap::new(),
            remove_edges: HashMap::new(),
        }
    }

    /// Number of entities stored here.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entities.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entities.is_empty()
    }

    /// The entities in row order.
    #[must_use]
    pub fn entities(&self) -> &[Entity] {
        &self.entities
    }

    /// The component types stored here (sorted by `TypeId`, i.e. arbitrary but stable
    /// within one build).
    pub fn component_infos(&self) -> impl Iterator<Item = &ComponentInfo> {
        self.columns.iter().map(Column::info)
    }

    /// Does this archetype store component `id`?
    #[must_use]
    pub fn has(&self, id: TypeId) -> bool {
        self.column_index(id).is_some()
    }

    /// Typed read-only view of one component's column, in the same row order as
    /// [`Archetype::entities`]. This is the building block for snapshots: a snapshot
    /// writer can walk archetypes and copy these slices wholesale.
    #[must_use]
    pub fn column_slice<T: 'static>(&self) -> Option<&[T]> {
        let col = &self.columns[self.column_index(TypeId::of::<T>())?];
        // SAFETY: the column stores `T` (looked up by `TypeId::of::<T>()`), rows
        // `0..len` are initialized, and the data pointer is non-null and aligned for
        // `T` (dangling-aligned when empty or for ZSTs, which is allowed for slices).
        Some(unsafe { std::slice::from_raw_parts(col.data_ptr().cast::<T>(), col.len()) })
    }

    pub(crate) fn id(&self) -> ArchetypeId {
        self.id
    }

    pub(crate) fn type_ids(&self) -> &[TypeId] {
        &self.type_ids
    }

    pub(crate) fn column_index(&self, id: TypeId) -> Option<usize> {
        self.type_ids.binary_search(&id).ok()
    }

    pub(crate) fn column(&self, index: usize) -> &Column {
        &self.columns[index]
    }

    pub(crate) fn column_mut(&mut self, index: usize) -> &mut Column {
        &mut self.columns[index]
    }

    pub(crate) fn insert_edge(&self, id: TypeId) -> Option<ArchetypeId> {
        self.insert_edges.get(&id).copied()
    }

    pub(crate) fn set_insert_edge(&mut self, id: TypeId, target: ArchetypeId) {
        self.insert_edges.insert(id, target);
    }

    pub(crate) fn remove_edge(&self, id: TypeId) -> Option<ArchetypeId> {
        self.remove_edges.get(&id).copied()
    }

    pub(crate) fn set_remove_edge(&mut self, id: TypeId, target: ArchetypeId) {
        self.remove_edges.insert(id, target);
    }

    /// Reserve room for one more row in every column (call before pushing, so that
    /// pushing a row is all-or-nothing and cannot panic halfway).
    pub(crate) fn reserve_one(&mut self) {
        self.entities.reserve(1);
        for col in &mut self.columns {
            col.reserve(1);
        }
    }

    /// Record the entity for a row whose components were just pushed into every column.
    /// Returns the new row index.
    pub(crate) fn push_entity(&mut self, e: Entity) -> u32 {
        self.entities.push(e);
        debug_assert!(self.columns.iter().all(|c| c.len() == self.entities.len()));
        u32::try_from(self.entities.len() - 1).expect("more than u32::MAX rows in one archetype")
    }

    /// Remove `row` from the entity list (swap-remove, mirroring the columns).
    /// Returns the entity that got moved into `row`, if any, so the caller can update
    /// its location.
    pub(crate) fn swap_remove_entity(&mut self, row: usize) -> Option<Entity> {
        self.entities.swap_remove(row);
        self.entities.get(row).copied()
    }

    /// Drop all components of `row` and remove it. Returns the entity swapped into `row`.
    pub(crate) fn despawn_row(&mut self, row: usize) -> Option<Entity> {
        for col in &mut self.columns {
            // SAFETY: `row` is a live row of this archetype (the caller got it from the
            // entity's location), so it is in bounds of every column.
            unsafe { col.swap_remove_and_drop(row) };
        }
        self.swap_remove_entity(row)
    }
}

/// Borrow two different archetypes mutably at once (`src` and `dst` of a move).
/// The borrow checker can't prove `a != b` for `v[a]` and `v[b]`, so we use
/// `split_at_mut`, which is the safe standard trick for this.
pub(crate) fn get_two_mut(
    archetypes: &mut [Archetype],
    a: ArchetypeId,
    b: ArchetypeId,
) -> (&mut Archetype, &mut Archetype) {
    let (a, b) = (a.index(), b.index());
    assert_ne!(a, b, "cannot borrow the same archetype twice");
    if a < b {
        let (lo, hi) = archetypes.split_at_mut(b);
        (&mut lo[a], &mut hi[0])
    } else {
        let (lo, hi) = archetypes.split_at_mut(a);
        (&mut hi[0], &mut lo[b])
    }
}
