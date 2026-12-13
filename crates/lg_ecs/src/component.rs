//! What a component is, and the type-erased description we keep for each type.

use std::alloc::Layout;
use std::any::TypeId;
use std::collections::HashMap;

/// Anything can be a component if it is `'static + Send + Sync`.
///
/// - `'static`: no borrowed data. Components outlive any particular function call,
///   and we identify types by [`TypeId`], which only exists for `'static` types.
/// - `Send + Sync`: we want to run systems on worker threads later (and move the
///   whole `World` to a server thread) without redesigning storage.
///
/// The blanket impl means you never write `impl Component for X` by hand.
pub trait Component: 'static + Send + Sync {}
impl<T: 'static + Send + Sync> Component for T {}

/// Everything storage needs to know about a component type once the static type
/// is "erased": how big it is, how it is aligned, and how to drop it.
///
/// Why erase types at all? An archetype holds a *runtime-chosen* set of component
/// types (whatever the game spawned), so it cannot be a generic `struct Archetype<A, B, C>`.
/// Instead each column stores raw bytes and this info tells it how to treat them.
#[derive(Clone, Copy, Debug)]
pub struct ComponentInfo {
    type_id: TypeId,
    layout: Layout,
    /// `None` when the type has no drop glue (e.g. `f32`, `Vec3`): we can then skip
    /// per-element drop calls entirely when despawning.
    drop: Option<unsafe fn(*mut u8)>,
    name: &'static str,
}

impl ComponentInfo {
    /// Describe `T`.
    #[must_use]
    pub fn of<T: Component>() -> Self {
        /// Monomorphized drop function. Stored as a plain fn pointer so a column can
        /// drop elements without knowing `T`.
        ///
        /// # Safety
        /// `ptr` must point to a valid, initialized, properly aligned `T` that is not
        /// used again afterwards.
        unsafe fn drop_ptr<T>(ptr: *mut u8) {
            // SAFETY: guaranteed by this function's contract (see above).
            unsafe { std::ptr::drop_in_place(ptr.cast::<T>()) }
        }
        Self {
            type_id: TypeId::of::<T>(),
            layout: Layout::new::<T>(),
            drop: if std::mem::needs_drop::<T>() {
                Some(drop_ptr::<T>)
            } else {
                None
            },
            name: std::any::type_name::<T>(),
        }
    }

    #[must_use]
    pub fn type_id(&self) -> TypeId {
        self.type_id
    }

    #[must_use]
    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Human-readable type name, for error messages and debugging only (not stable
    /// across compiler versions, so never put it on the wire).
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    pub(crate) fn drop_fn(&self) -> Option<unsafe fn(*mut u8)> {
        self.drop
    }
}

/// The world's registry: `TypeId -> ComponentInfo` for every component type seen so far.
///
/// Archetypes are identified by a sorted list of `TypeId`s; when we need to build a
/// new archetype (e.g. "the current one plus `Health`") we look the infos up here.
/// Later this is also the natural place to attach per-type netcode metadata
/// (a stable network id, serialize/deserialize fns for snapshots).
#[derive(Default)]
pub(crate) struct Components {
    infos: HashMap<TypeId, ComponentInfo>,
}

impl Components {
    pub(crate) fn register(&mut self, info: ComponentInfo) {
        self.infos.entry(info.type_id).or_insert(info);
    }

    pub(crate) fn get(&self, id: TypeId) -> &ComponentInfo {
        // Every TypeId that reaches an archetype went through `register` first.
        self.infos
            .get(&id)
            .expect("component type used before registration (lg_ecs bug)")
    }
}
