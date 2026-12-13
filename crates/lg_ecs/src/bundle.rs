//! Bundles: a group of components spawned together, e.g. `(Position, Velocity)`.
//!
//! Spawning a whole bundle at once (instead of `spawn()` + N × `insert`) lets us
//! pick the final archetype up front and write each component exactly once,
//! instead of moving the entity through N intermediate archetypes.

use std::any::TypeId;
use std::mem::ManuallyDrop;

use crate::component::{Component, ComponentInfo};

/// A tuple of components. Implemented for `()` and tuples of up to 8 components.
///
/// # Safety
/// Implementors must call `f` exactly once per entry reported by
/// `component_infos`, with a pointer to a valid value of that type, and must not
/// drop or use those values afterwards (ownership moves to the world).
/// `unsafe` because the world trusts this contract when copying raw bytes.
pub unsafe trait Bundle: Send + Sync + 'static {
    /// Push one [`ComponentInfo`] per component, in tuple order.
    fn component_infos(out: &mut Vec<ComponentInfo>);

    /// Move each component out: `f(type_id, pointer_to_value)`. After `f` returns
    /// the callee owns the value (it bitwise-copied it).
    fn take(self, f: &mut dyn FnMut(TypeId, *mut u8));
}

macro_rules! impl_bundle {
    ($($name:ident),*) => {
        // SAFETY: `take` hands out every field exactly once, in the same order as
        // `component_infos`, and wraps each in `ManuallyDrop` so it is never dropped
        // here after the world has taken ownership.
        unsafe impl<$($name: Component),*> Bundle for ($($name,)*) {
            fn component_infos(_out: &mut Vec<ComponentInfo>) {
                $( _out.push(ComponentInfo::of::<$name>()); )*
            }

            #[allow(non_snake_case)]
            fn take(self, _f: &mut dyn FnMut(TypeId, *mut u8)) {
                let ($($name,)*) = self;
                $(
                    let mut $name = ManuallyDrop::new($name);
                    _f(TypeId::of::<$name>(), (&raw mut *$name).cast::<u8>());
                )*
            }
        }
    };
}

impl_bundle!();
impl_bundle!(A);
impl_bundle!(A, B);
impl_bundle!(A, B, C);
impl_bundle!(A, B, C, D);
impl_bundle!(A, B, C, D, E);
impl_bundle!(A, B, C, D, E, F);
impl_bundle!(A, B, C, D, E, F, G);
impl_bundle!(A, B, C, D, E, F, G, H);
