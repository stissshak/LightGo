//! Resources: global singletons stored in the world (the clock, the map, input...).
//!
//! Why not just components on a special entity? Because there is exactly one of each,
//! and looking it up by type is clearer than "find the entity that has a `Clock`".
//! Plain `Box<dyn Any>` storage is fine here: resources are few and accessed a
//! handful of times per tick, so there's nothing to gain from column storage.

use std::any::{Any, TypeId};
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct Resources {
    map: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
}

impl Resources {
    pub(crate) fn insert<R: Any + Send + Sync>(&mut self, value: R) -> Option<R> {
        self.map
            .insert(TypeId::of::<R>(), Box::new(value))
            .map(|old| *old.downcast::<R>().expect("resource map keyed by TypeId"))
    }

    pub(crate) fn get<R: Any + Send + Sync>(&self) -> Option<&R> {
        self.map.get(&TypeId::of::<R>())?.downcast_ref()
    }

    pub(crate) fn get_mut<R: Any + Send + Sync>(&mut self) -> Option<&mut R> {
        self.map.get_mut(&TypeId::of::<R>())?.downcast_mut()
    }

    pub(crate) fn remove<R: Any + Send + Sync>(&mut self) -> Option<R> {
        self.map
            .remove(&TypeId::of::<R>())
            .map(|old| *old.downcast::<R>().expect("resource map keyed by TypeId"))
    }
}
