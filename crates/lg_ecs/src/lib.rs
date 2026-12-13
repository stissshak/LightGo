//! LightGo's archetype-based Entity Component System.
//!
//! - [`Entity`]: a generational id (index + generation).
//! - Components: any `'static + Send + Sync` type, stored in archetype columns.
//! - [`World`]: owns entities, components and resources.
//! - Queries: `world.query::<(&A, &mut B)>()` iterate matching archetypes column by column.
//! - [`Schedule`]: runs systems (`FnMut(&mut World)`) in a fixed order.
//!
//! Beginner walkthrough: `docs/learn/02-ecs.md`.
//!
//! ```
//! use lg_ecs::{Schedule, World};
//!
//! struct Position(f32);
//! struct Velocity(f32);
//!
//! let mut world = World::new();
//! let e = world.spawn((Position(0.0), Velocity(2.0)));
//!
//! let mut schedule = Schedule::new();
//! schedule.add_system(|world: &mut World| {
//!     for (pos, vel) in world.query::<(&mut Position, &Velocity)>() {
//!         pos.0 += vel.0;
//!     }
//! });
//! schedule.run(&mut world);
//! assert_eq!(world.get::<Position>(e).unwrap().0, 2.0);
//! ```
//!
//! Storage internals (`column.rs`) use `unsafe` for type-erased arrays; every block
//! documents why it is sound with a `// SAFETY:` comment.

mod archetype;
mod bundle;
mod column;
mod component;
mod entity;
mod query;
mod resource;
mod schedule;
mod world;

#[cfg(test)]
mod tests;

pub use archetype::Archetype;
pub use bundle::Bundle;
pub use component::{Component, ComponentInfo};
pub use entity::Entity;
pub use query::{Access, QueryData, QueryIter, ReadOnlyQueryData};
pub use schedule::Schedule;
pub use world::World;
