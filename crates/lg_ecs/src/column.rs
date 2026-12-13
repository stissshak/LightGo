//! `Column`: a type-erased `Vec<T>`.
//!
//! This is the only place in the crate that allocates and frees component memory,
//! which keeps the `unsafe` surface small and reviewable.
//!
//! A column is a contiguous array of one component type. Row `i` of every column in
//! an archetype belongs to the same entity, so iterating `Position` and `Velocity`
//! for all entities is two linear walks through memory: the CPU prefetcher loves it.
//!
//! Future change detection (not implemented yet): add a `changed: Vec<Tick>` next
//! to `data`, kept the same length, written whenever a `&mut T` is handed out. The
//! snapshot/delta code can then skip rows not changed since the last acked tick.
//! Every operation below that moves rows (`push`, `swap_remove_*`) would move the
//! tick alongside the value.

use std::alloc::{self, Layout};
use std::ptr::{self, NonNull};

use crate::component::ComponentInfo;

pub(crate) struct Column {
    info: ComponentInfo,
    /// Start of the buffer. For zero-sized types, or while `capacity == 0`, this is a
    /// dangling but correctly aligned pointer: never dereferenced for non-ZSTs, and
    /// zero-sized reads/writes through it are allowed.
    data: NonNull<u8>,
    len: usize,
    capacity: usize,
}

// SAFETY: a `Column` owns values of a type that is `Send + Sync` (enforced by the
// `Component` bound at every entry point that creates a `ComponentInfo`), and the raw
// pointer is a uniquely owned heap buffer, exactly like `Vec<T>`. So sending or sharing
// the column is as safe as sending or sharing a `Vec<T>` of a `Send + Sync` `T`.
unsafe impl Send for Column {}
// SAFETY: see `Send` above; `&Column` only allows reads (or writes through `&mut`
// handed out by the query layer, which requires `&mut World`).
unsafe impl Sync for Column {}

impl Column {
    pub(crate) fn new(info: ComponentInfo) -> Self {
        let align = info.layout().align();
        let is_zst = info.layout().size() == 0;
        Self {
            info,
            // A dangling pointer with the right alignment and no provenance: valid for
            // zero-sized accesses, and a placeholder until the first allocation otherwise.
            data: NonNull::new(ptr::without_provenance_mut(align)).expect("align is never 0"),
            len: 0,
            // ZSTs never need memory, so pretend we have infinite room.
            capacity: if is_zst { usize::MAX } else { 0 },
        }
    }

    pub(crate) fn info(&self) -> &ComponentInfo {
        &self.info
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    fn item_size(&self) -> usize {
        self.info.layout().size()
    }

    /// Pointer to row `row`. Does not check bounds (callers do).
    fn ptr_at(&self, row: usize) -> *mut u8 {
        // `wrapping_add` keeps this a safe operation: for ZSTs size is 0 so the result is
        // `data` itself; otherwise callers only use in-bounds rows.
        self.data.as_ptr().wrapping_add(row * self.item_size())
    }

    /// Pointer to the start of the element array, for building typed slices.
    pub(crate) fn data_ptr(&self) -> *mut u8 {
        self.data.as_ptr()
    }

    /// Make room for at least `additional` more elements.
    pub(crate) fn reserve(&mut self, additional: usize) {
        let needed = self
            .len
            .checked_add(additional)
            .expect("column capacity overflow");
        if needed <= self.capacity {
            return; // also always true for ZSTs (capacity == usize::MAX)
        }
        // Amortized doubling, like `Vec`, so pushing N elements costs O(N) total.
        let new_cap = needed.max(self.capacity * 2).max(4);
        let new_layout = array_layout(self.info.layout(), new_cap);
        let new_ptr = if self.capacity == 0 {
            // SAFETY: `new_layout` has non-zero size: the type is not a ZST (ZSTs
            // returned above) and `new_cap >= 4`.
            unsafe { alloc::alloc(new_layout) }
        } else {
            let old_layout = array_layout(self.info.layout(), self.capacity);
            // SAFETY: `data` was allocated by us with `old_layout` (same align as
            // `new_layout`), and `new_layout.size()` is non-zero and did not overflow
            // `isize` (checked by `array_layout`).
            unsafe { alloc::realloc(self.data.as_ptr(), old_layout, new_layout.size()) }
        };
        self.data = NonNull::new(new_ptr).unwrap_or_else(|| alloc::handle_alloc_error(new_layout));
        self.capacity = new_cap;
    }

    /// Append the value at `src`, taking ownership of it (it is *moved*: the caller
    /// must not drop or use `*src` afterwards).
    ///
    /// # Safety
    /// - `src` points to a valid, initialized value of this column's component type.
    /// - there is spare capacity (`reserve` was called): this function does not grow.
    pub(crate) unsafe fn push_unchecked(&mut self, src: *const u8) {
        debug_assert!(self.len < self.capacity, "push_unchecked without reserve");
        let dst = self.ptr_at(self.len);
        // SAFETY: `src` is a valid value of our type (caller contract); `dst` is the
        // first uninitialized slot, inside the allocation thanks to the capacity
        // check (or a zero-sized copy for ZSTs). They cannot overlap because `dst` is
        // in our private buffer, which is not yet initialized at that slot.
        unsafe { ptr::copy_nonoverlapping(src, dst, self.item_size()) };
        self.len += 1;
    }

    /// Remove row `row`, moving its value to `dst` (the caller now owns it), and fill
    /// the hole with the last row ("swap remove": O(1), keeps the array dense, but
    /// changes the order — fine, because rows have no meaning besides "which entity").
    ///
    /// # Safety
    /// - `row < self.len()`.
    /// - `dst` is valid for writes of one value of this column's type and does not
    ///   overlap this column's buffer.
    pub(crate) unsafe fn swap_remove_into(&mut self, row: usize, dst: *mut u8) {
        debug_assert!(row < self.len);
        let size = self.item_size();
        let last = self.len - 1;
        // SAFETY: `row` is in bounds (contract), `dst` valid and non-overlapping
        // (contract). The value is bitwise-moved out; from now on slot `row` is
        // logically uninitialized.
        unsafe { ptr::copy_nonoverlapping(self.ptr_at(row), dst, size) };
        if row != last {
            // SAFETY: both slots are in bounds and distinct (`row != last`), so the
            // ranges do not overlap. Moves the last value into the hole.
            unsafe { ptr::copy_nonoverlapping(self.ptr_at(last), self.ptr_at(row), size) };
        }
        // Shrinking `len` "forgets" the old last slot, which now is either moved into
        // `row` or was `row` itself. No double drop possible.
        self.len -= 1;
    }

    /// Like [`Column::swap_remove_into`], but moves the value straight into another
    /// column of the same type (used when an entity changes archetype).
    ///
    /// # Safety
    /// - `row < self.len()`.
    /// - `other` stores the same component type and has spare capacity.
    pub(crate) unsafe fn swap_remove_move_to(&mut self, row: usize, other: &mut Column) {
        debug_assert_eq!(self.info.type_id(), other.info.type_id());
        debug_assert!(other.len < other.capacity);
        let dst = other.ptr_at(other.len);
        // SAFETY: `dst` is the first free slot of `other` (spare capacity per
        // contract) and `other` is a different column (we hold `&mut` to both), so
        // the buffers don't overlap. Row bounds are the caller's contract.
        unsafe { self.swap_remove_into(row, dst) };
        other.len += 1;
    }

    /// Remove row `row` and drop its value.
    ///
    /// # Safety
    /// `row < self.len()`.
    pub(crate) unsafe fn swap_remove_and_drop(&mut self, row: usize) {
        debug_assert!(row < self.len);
        let size = self.item_size();
        let last = self.len - 1;
        let drop_fn = self.info.drop_fn();
        // Update bookkeeping *before* running user `Drop` code: if that code panics,
        // the column is still consistent (at worst the value leaks; it is never
        // dropped twice).
        let row_ptr = self.ptr_at(row);
        self.len -= 1;
        // Moves the last value into the hole when it goes out of scope. Because it is
        // a `Drop` guard, it also runs while unwinding if the user's `Drop` panics,
        // so the column never ends up with a dropped value inside `0..len`.
        let _fill_hole = (row != last).then(|| FillHole {
            src: self.ptr_at(last),
            dst: row_ptr,
            size,
        });
        if let Some(drop_fn) = drop_fn {
            // SAFETY: `row_ptr` points to an initialized value we own (row was in
            // bounds); it is dropped exactly once, then overwritten by `_fill_hole`.
            unsafe { drop_fn(row_ptr) };
        }
    }

    /// Typed pointer to row `row`.
    ///
    /// # Safety
    /// `T` must be this column's component type.
    pub(crate) unsafe fn get_ptr<T: 'static>(&self, row: usize) -> Option<*mut T> {
        debug_assert_eq!(self.info.type_id(), std::any::TypeId::of::<T>());
        (row < self.len).then(|| self.ptr_at(row).cast::<T>())
    }

    /// Drop every element and set `len` to 0 (keeps the allocation).
    pub(crate) fn clear(&mut self) {
        let len = self.len;
        // Set len first: if a Drop panics, remaining elements leak instead of being
        // dropped twice by our own `Drop` impl later.
        self.len = 0;
        if let Some(drop_fn) = self.info.drop_fn() {
            for row in 0..len {
                // SAFETY: rows `0..len` were initialized, and each is dropped once.
                unsafe { drop_fn(self.ptr_at(row)) };
            }
        }
    }
}

impl Drop for Column {
    fn drop(&mut self) {
        self.clear();
        if self.item_size() != 0 && self.capacity != 0 {
            // SAFETY: we allocated `data` with exactly this layout in `reserve`.
            unsafe {
                alloc::dealloc(
                    self.data.as_ptr(),
                    array_layout(self.info.layout(), self.capacity),
                )
            };
        }
    }
}

/// Layout of `[T; n]` given `T`'s layout. Rust guarantees `size` is a multiple of
/// `align`, so the array layout is just `size * n` with the same alignment.
fn array_layout(item: Layout, n: usize) -> Layout {
    let size = item
        .size()
        .checked_mul(n)
        .expect("column capacity overflow");
    Layout::from_size_align(size, item.align()).expect("column capacity overflow")
}

/// Drop guard used by `swap_remove_and_drop`: bitwise-moves one element from `src`
/// to `dst` when dropped.
struct FillHole {
    src: *const u8,
    dst: *mut u8,
    size: usize,
}

impl Drop for FillHole {
    fn drop(&mut self) {
        // SAFETY: constructed only in `swap_remove_and_drop` with two distinct
        // in-bounds slots of the same column (`row != last`), so both are valid
        // and non-overlapping; `src` (the old last slot) is outside `len` now, so
        // moving out of it cannot cause a double drop.
        unsafe { ptr::copy_nonoverlapping(self.src, self.dst, self.size) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::ManuallyDrop;

    fn push<T: 'static + Send + Sync>(col: &mut Column, value: T) {
        col.reserve(1);
        let value = ManuallyDrop::new(value);
        // SAFETY: `value` is a valid T, column stores T, capacity reserved; wrapped in
        // ManuallyDrop so ownership really moves into the column.
        unsafe { col.push_unchecked((&raw const *value).cast()) };
    }

    #[test]
    fn push_grow_and_read() {
        let mut col = Column::new(ComponentInfo::of::<u64>());
        for i in 0..100u64 {
            push(&mut col, i * 3);
        }
        assert_eq!(col.len(), 100);
        // SAFETY: column type is u64.
        let v = unsafe { *col.get_ptr::<u64>(57).unwrap() };
        assert_eq!(v, 171);
    }

    #[test]
    fn swap_remove_drops_exactly_once() {
        use std::sync::Arc;
        let marker = Arc::new(());
        let mut col = Column::new(ComponentInfo::of::<Arc<()>>());
        for _ in 0..5 {
            push(&mut col, marker.clone());
        }
        assert_eq!(Arc::strong_count(&marker), 6);
        // SAFETY: rows in bounds.
        unsafe {
            col.swap_remove_and_drop(0);
            col.swap_remove_and_drop(3); // last row
        }
        assert_eq!(Arc::strong_count(&marker), 4);
        drop(col);
        assert_eq!(Arc::strong_count(&marker), 1);
    }

    #[test]
    fn over_aligned_type() {
        #[derive(Clone, Copy, PartialEq, Debug)]
        #[repr(align(64))]
        struct Big(u8);
        let mut col = Column::new(ComponentInfo::of::<Big>());
        for i in 0..10 {
            push(&mut col, Big(i));
        }
        // SAFETY: column type is Big.
        let p = unsafe { col.get_ptr::<Big>(9).unwrap() };
        assert_eq!(p as usize % 64, 0);
        // SAFETY: in bounds, initialized.
        assert_eq!(unsafe { *p }, Big(9));
    }
}
