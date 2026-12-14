//! A minimal schedule: an ordered list of systems run one after another.
//!
//! A "system" here is any `FnMut(&mut World)`. Giving every system the whole world
//! mutably is the simplest possible model and is deterministic by construction
//! (same order every tick), which netcode needs: client prediction and server must
//! run the same systems in the same order to reach the same state.
//!
//! What's deliberately missing (for later): declaring which components a system
//! reads/writes so non-conflicting systems can run in parallel, and run criteria.

use crate::World;

type BoxedSystem = Box<dyn FnMut(&mut World) + Send>;

/// Ordered list of systems. See the module docs.
#[derive(Default)]
pub struct Schedule {
    systems: Vec<(&'static str, BoxedSystem)>,
}

impl Schedule {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a system; it runs after all previously added ones.
    ///
    /// `Send` is required so a schedule can be moved to a server/sim thread.
    pub fn add_system<F>(&mut self, system: F) -> &mut Self
    where
        F: FnMut(&mut World) + Send + 'static,
    {
        // The closure/fn type name is a decent debug label for free.
        self.systems
            .push((std::any::type_name::<F>(), Box::new(system)));
        self
    }

    /// Run every system once, in insertion order.
    pub fn run(&mut self, world: &mut World) {
        for (name, system) in &mut self.systems {
            // One profiler zone per system, named by its type name (`lg_profile`: nothing
            // at all unless the app is built with `--features profile`).
            let _zone = lg_profile::zone_named(name);
            system(world);
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.systems.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.systems.is_empty()
    }

    /// Debug labels of the systems, in run order.
    pub fn system_names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.systems.iter().map(|(name, _)| *name)
    }
}
