//! Queries: "give me `(&Position, &mut Velocity)` for every entity that has both".
//!
//! How iteration works:
//! 1. For each archetype, ask the query whether it [`matches`](QueryData::matches)
//!    (decided from the archetype's type list, once per archetype, not per entity).
//! 2. For a matching archetype, [`fetch`](QueryData::fetch) grabs the raw column
//!    base pointers once.
//! 3. For each row, [`item`](QueryData::item) is just `base.add(row)`: walking
//!    the columns linearly, which is what makes ECS iteration cache-friendly.

use std::any::TypeId;
use std::marker::PhantomData;

use crate::archetype::Archetype;
use crate::component::Component;
use crate::entity::Entity;

/// One component access a query performs. Used to reject aliasing queries.
#[derive(Clone, Copy, Debug)]
pub struct Access {
    pub type_id: TypeId,
    pub type_name: &'static str,
    pub mutable: bool,
}

/// Something that can appear in a query: `&T`, `&mut T`, [`Entity`], `Option<Q>`,
/// or a tuple of those (up to 8).
///
/// # Safety
/// - `access` must report every component `item` reads (as non-mutable) or writes
///   (as mutable). The world relies on it to reject aliasing like `(&mut A, &A)`.
/// - `fetch` may only be called on an archetype for which `matches` returned true.
pub unsafe trait QueryData {
    /// What the iterator yields per entity, borrowing the world for `'w`.
    type Item<'w>;
    /// Per-archetype state (usually column base pointers).
    type Fetch<'w>;

    fn access(out: &mut Vec<Access>);
    fn matches(archetype: &Archetype) -> bool;

    /// # Safety
    /// `matches(archetype)` must be true.
    unsafe fn fetch<'w>(archetype: &'w Archetype) -> Self::Fetch<'w>;

    /// # Safety
    /// - `row < archetype.len()` for the archetype `fetch` was built from.
    /// - for mutable queries, each row is passed at most once while the produced
    ///   items are alive (otherwise we would hand out two `&mut` to one value), and
    ///   nothing else accesses the world for `'w`.
    unsafe fn item<'w>(fetch: &mut Self::Fetch<'w>, row: usize) -> Self::Item<'w>;
}

/// Marker for queries that never write. Those can run on `&World` (see
/// [`World::query_ref`](crate::World::query_ref)), so several can be alive at once.
///
/// # Safety
/// `access` of the implementor must report only non-mutable accesses.
pub unsafe trait ReadOnlyQueryData: QueryData {}

// ---- &T ----------------------------------------------------------------------

// SAFETY: reports its single read; `fetch` only called on archetypes containing T.
unsafe impl<T: Component> QueryData for &T {
    type Item<'w> = &'w T;
    type Fetch<'w> = *const T;

    fn access(out: &mut Vec<Access>) {
        out.push(Access {
            type_id: TypeId::of::<T>(),
            type_name: std::any::type_name::<T>(),
            mutable: false,
        });
    }

    fn matches(archetype: &Archetype) -> bool {
        archetype.has(TypeId::of::<T>())
    }

    unsafe fn fetch(archetype: &Archetype) -> *const T {
        let index = archetype.column_index(TypeId::of::<T>());
        // Cannot fail: `matches` returned true (caller contract), so the column exists.
        let column = archetype.column(index.expect("fetch on non-matching archetype"));
        column.data_ptr().cast::<T>().cast_const()
    }

    unsafe fn item<'w>(fetch: &mut *const T, row: usize) -> &'w T {
        // SAFETY: `row` is in bounds (caller contract), so `fetch + row` points to an
        // initialized `T`. No `&mut` to it can exist: aliasing queries are rejected
        // and the world is borrowed for `'w`.
        unsafe { &*fetch.add(row) }
    }
}
// SAFETY: only reads.
unsafe impl<T: Component> ReadOnlyQueryData for &T {}

// ---- &mut T ------------------------------------------------------------------

// SAFETY: reports its single write; `fetch` only on archetypes containing T.
unsafe impl<T: Component> QueryData for &mut T {
    type Item<'w> = &'w mut T;
    type Fetch<'w> = *mut T;

    fn access(out: &mut Vec<Access>) {
        out.push(Access {
            type_id: TypeId::of::<T>(),
            type_name: std::any::type_name::<T>(),
            mutable: true,
        });
    }

    fn matches(archetype: &Archetype) -> bool {
        archetype.has(TypeId::of::<T>())
    }

    unsafe fn fetch(archetype: &Archetype) -> *mut T {
        let index = archetype.column_index(TypeId::of::<T>());
        let column = archetype.column(index.expect("fetch on non-matching archetype"));
        // The pointer is read out of the column; it points into the column's own heap
        // buffer, not into the `&Archetype` we were given, so writing through it does
        // not mutate through a shared reference. Exclusivity comes from the caller
        // holding `&mut World` (mutable queries are only built from `&mut World`).
        //
        // Change detection would hook in here later: mark the column (or each row
        // handed out in `item`) as changed at the current tick.
        column.data_ptr().cast::<T>()
    }

    unsafe fn item<'w>(fetch: &mut *mut T, row: usize) -> &'w mut T {
        // SAFETY: in-bounds row (caller contract); each row is yielded once and the
        // query holds `&mut World`, and `(&mut T, &T)`-style aliasing is rejected, so
        // this is the only reference to this value.
        unsafe { &mut *fetch.add(row) }
    }
}

// ---- Entity ------------------------------------------------------------------

// SAFETY: reads no components.
unsafe impl QueryData for Entity {
    type Item<'w> = Entity;
    type Fetch<'w> = &'w [Entity];

    fn access(_out: &mut Vec<Access>) {}

    fn matches(_archetype: &Archetype) -> bool {
        true
    }

    unsafe fn fetch(archetype: &Archetype) -> &[Entity] {
        archetype.entities()
    }

    unsafe fn item<'w>(fetch: &mut Self::Fetch<'w>, row: usize) -> Self::Item<'w> {
        fetch[row]
    }
}
// SAFETY: reads no components.
unsafe impl ReadOnlyQueryData for Entity {}

// ---- Option<Q> ---------------------------------------------------------------

// SAFETY: forwards `access` of the inner query; only calls the inner `fetch` when
// the inner query matches.
unsafe impl<Q: QueryData> QueryData for Option<Q> {
    type Item<'w> = Option<Q::Item<'w>>;
    type Fetch<'w> = Option<Q::Fetch<'w>>;

    fn access(out: &mut Vec<Access>) {
        // Even if the component is absent in some archetypes, it is accessed in
        // others, so it counts for aliasing purposes.
        Q::access(out);
    }

    fn matches(_archetype: &Archetype) -> bool {
        true // Option matches everything; that's the point.
    }

    unsafe fn fetch<'w>(archetype: &'w Archetype) -> Self::Fetch<'w> {
        // SAFETY: guarded by `Q::matches`.
        Q::matches(archetype).then(|| unsafe { Q::fetch(archetype) })
    }

    unsafe fn item<'w>(fetch: &mut Self::Fetch<'w>, row: usize) -> Self::Item<'w> {
        // SAFETY: same contract as ours, forwarded.
        fetch.as_mut().map(|f| unsafe { Q::item(f, row) })
    }
}
// SAFETY: read-only if the inner query is.
unsafe impl<Q: ReadOnlyQueryData> ReadOnlyQueryData for Option<Q> {}

// ---- tuples ------------------------------------------------------------------

macro_rules! impl_query_tuple {
    ($($name:ident),*) => {
        // SAFETY: a tuple's accesses are the union of its elements'; it matches only
        // if all elements match, so each element's `fetch` precondition holds.
        // `unused_unsafe`: for the empty tuple `()` the unsafe blocks contain no calls.
        #[allow(non_snake_case, unused_unsafe, clippy::unused_unit)]
        unsafe impl<$($name: QueryData),*> QueryData for ($($name,)*) {
            type Item<'w> = ($($name::Item<'w>,)*);
            type Fetch<'w> = ($($name::Fetch<'w>,)*);

            fn access(_out: &mut Vec<Access>) {
                $( $name::access(_out); )*
            }

            fn matches(_archetype: &Archetype) -> bool {
                true $(&& $name::matches(_archetype))*
            }

            unsafe fn fetch<'w>(_archetype: &'w Archetype) -> Self::Fetch<'w> {
                // SAFETY: the tuple matched, so every element matched.
                unsafe { ($($name::fetch(_archetype),)*) }
            }

            unsafe fn item<'w>(fetch: &mut Self::Fetch<'w>, _row: usize) -> Self::Item<'w> {
                let ($($name,)*) = fetch;
                // SAFETY: contract forwarded to each element.
                unsafe { ($($name::item($name, _row),)*) }
            }
        }
        // SAFETY: all elements are read-only.
        unsafe impl<$($name: ReadOnlyQueryData),*> ReadOnlyQueryData for ($($name,)*) {}
    };
}

impl_query_tuple!();
impl_query_tuple!(A);
impl_query_tuple!(A, B);
impl_query_tuple!(A, B, C);
impl_query_tuple!(A, B, C, D);
impl_query_tuple!(A, B, C, D, E);
impl_query_tuple!(A, B, C, D, E, F);
impl_query_tuple!(A, B, C, D, E, F, G);
impl_query_tuple!(A, B, C, D, E, F, G, H);

/// Panic if the query would create aliasing references (`(&mut A, &A)`,
/// `(&mut A, &mut A)`). `(&A, &A)` is fine: two shared borrows never conflict.
///
/// This is a runtime check because Rust's type system can't easily express
/// "these N type parameters are pairwise distinct". It runs once per `query()` call
/// over a handful of entries, so it's effectively free.
pub(crate) fn assert_no_aliasing<Q: QueryData>() {
    let mut accesses = Vec::new();
    Q::access(&mut accesses);
    for (i, a) in accesses.iter().enumerate() {
        for b in &accesses[i + 1..] {
            if a.type_id == b.type_id && (a.mutable || b.mutable) {
                panic!(
                    "query `{}` accesses component `{}` mutably and also another time; \
                     this would alias a `&mut`. Each component may appear once if mutable.",
                    std::any::type_name::<Q>(),
                    a.type_name,
                );
            }
        }
    }
}

/// Iterator over a query's results. Created by [`World::query`](crate::World::query)
/// or [`World::query_ref`](crate::World::query_ref).
pub struct QueryIter<'w, Q: QueryData> {
    archetypes: std::slice::Iter<'w, Archetype>,
    /// State for the archetype currently being walked.
    current: Option<Q::Fetch<'w>>,
    row: usize,
    len: usize,
    /// Rows not yet yielded across all *matching* archetypes, for `size_hint`.
    remaining: usize,
    _marker: PhantomData<Q>,
}

impl<'w, Q: QueryData> QueryIter<'w, Q> {
    /// # Safety
    /// If `Q` is not read-only, the caller must hold exclusive access to these
    /// archetypes for `'w` (i.e. the slice came from `&'w mut World`).
    pub(crate) unsafe fn new(archetypes: &'w [Archetype]) -> Self {
        assert_no_aliasing::<Q>();
        let remaining = archetypes
            .iter()
            .filter(|a| Q::matches(a))
            .map(Archetype::len)
            .sum();
        Self {
            archetypes: archetypes.iter(),
            current: None,
            row: 0,
            len: 0,
            remaining,
            _marker: PhantomData,
        }
    }
}

impl<'w, Q: QueryData> Iterator for QueryIter<'w, Q> {
    type Item = Q::Item<'w>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            // Hot path: next row of the current archetype.
            // (A tuple pattern rather than an `if let` chain: let chains need
            // Rust 1.88 and the workspace declares 1.85 as minimum.)
            if let (Some(fetch), true) = (&mut self.current, self.row < self.len) {
                let row = self.row;
                self.row += 1;
                self.remaining -= 1;
                // SAFETY: `row < len` of the archetype `fetch` came from; each row
                // is yielded once; exclusivity guaranteed by `QueryIter::new`'s caller.
                return Some(unsafe { Q::item(fetch, row) });
            }
            // Current archetype exhausted (or none yet): find the next matching,
            // non-empty one. This is the only per-archetype work.
            let archetype = self.archetypes.next()?;
            if archetype.is_empty() || !Q::matches(archetype) {
                continue;
            }
            // SAFETY: `matches` returned true.
            self.current = Some(unsafe { Q::fetch(archetype) });
            self.row = 0;
            self.len = archetype.len();
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<Q: QueryData> ExactSizeIterator for QueryIter<'_, Q> {}
