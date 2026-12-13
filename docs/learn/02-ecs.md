# 02 — The ECS: entities, components, archetypes

LightGo stores all game state in an **ECS** (Entity Component System), implemented from
scratch in `crates/lg_ecs`. This page explains the ideas and points at the code.

## The three words

- **Entity**: just an id. "Player 3", "rocket 812". It has no data and no methods.
- **Component**: a plain data struct attached to an entity: `Position`, `Velocity`,
  `Health`, a zero-sized tag like `Player`. Any `'static + Send + Sync` type works
  (`crates/lg_ecs/src/component.rs`, trait `Component`).
- **System**: a function that runs every tick over all entities that have some set of
  components, e.g. "for everything with `Position` and `Velocity`, move it".

Compare with classic OOP, where a `Player` object owns its position, health, mesh and
logic. In an ECS the data for *all* players' positions sits together in one array, and
the logic lives in systems. You build "kinds" of objects by combining components, not by
inheritance: a rocket is `(Position, Velocity, Damage)`, a grenade is the same plus
`Fuse`.

```rust
let mut world = World::new();
let rocket = world.spawn((Position(..), Velocity(..), Damage(100)));
world.insert(rocket, Fuse(3.0));           // add a component later
let fuse: Option<Fuse> = world.remove::<Fuse>(rocket);
world.despawn(rocket);
```

## Entity ids and generations

`Entity` (`src/entity.rs`) is two `u32`s: an **index** into the world's entity table and a
**generation**. When an entity is despawned its slot is put on a free list and its
generation is incremented. The next spawn reuses the slot with the new generation.

Why? Some other entity may still hold the old handle (a turret's `Target(Entity)`
component). With a plain index, that turret would now aim at whatever was spawned into
the reused slot. With generations, the old handle simply stops matching:

```rust
let a = world.spawn(());   // Entity(0v0)
world.despawn(a);
let b = world.spawn(());   // Entity(0v1): same slot, new generation
assert!(!world.is_alive(a));
assert!(world.get::<Health>(a).is_none());
```

## Archetypes and columns: where the data actually lives

An **archetype** (`src/archetype.rs`) is a table holding every entity that has *exactly*
the same set of component types. Inside it, each component type gets one **column**: a
densely packed array (`src/column.rs`). Row `i` of every column belongs to the same
entity:

```text
Archetype {Position, Velocity}             Archetype {Position, Velocity, Health}
  entities: [ e3 , e7 , e1 ]                 entities: [ e2 , e9 ]
  Position: [ p3 , p7 , p1 ]                 Health:   [ h2 , h9 ]
  Velocity: [ v3 , v7 , v1 ]                 Position: [ p2 , p9 ]
                                             Velocity: [ v2 , v9 ]
```

The world also remembers, for each entity, *which archetype and which row* it is in
(`EntityLocation`). That makes `world.get::<T>(e)` two array lookups plus a binary search
over the archetype's (few) component types.

### Why this layout?

A query like `world.query::<(&mut Position, &Velocity)>()` (`src/query.rs`):

1. Looks at each archetype once and asks "do you have both `Position` and `Velocity`?"
   Here both archetypes above match.
2. For a matching archetype, grabs the start pointer of the `Position` and `Velocity`
   columns.
3. Walks rows `0..len`, yielding `(&mut positions[row], &velocities[row])`.

No per-entity hash lookup, no pointer chasing, no "does this entity have X?" branch: just
linear walks over arrays. CPUs are extremely good at that (caches and prefetching). The
`examples/iterate_1m.rs` benchmark updates 1M positions in about 1.5 ms (~1.5 ns per
entity) on the dev laptop (`cargo run --release -p lg_ecs --example iterate_1m`).

### The cost: moving between archetypes

Adding or removing a component changes the entity's component set, so it must **move**
to another archetype: each of its other components is copied into the new archetype's
columns, and its old row is filled by moving the last row into the hole ("swap remove",
so arrays stay dense). See `World::insert`, `World::remove` and `move_row` in
`src/world.rs`. Each archetype caches "me + T" / "me − T" edges so repeated moves don't
re-sort type lists.

Rule of thumb: adding/removing components is fine for state changes (picked up a
weapon, died), but don't toggle a component every tick; use a field instead.

## Type erasure and `unsafe`

An archetype's component set is decided at runtime, so a column can't be a `Vec<T>` with
a compile-time `T`. Instead `Column` stores raw bytes plus a `ComponentInfo`
(`src/component.rs`): the type's `Layout` (size, alignment) and a function pointer that
knows how to drop it. This is the only `unsafe` in the crate, and each block has a
`// SAFETY:` comment saying why it is correct. Things it must get right:

- **Drops**: a value is dropped exactly once: on despawn, on world drop, or when replaced
  by `insert`. When moved (archetype change, `remove`) it is copied bitwise and *not*
  dropped at the source. Tests with a drop-counting component verify this
  (`src/tests.rs`, `drops_exactly_once_across_all_operations`).
- **Zero-sized types** (tags like `Player`): they take no memory, so the column never
  allocates and uses an aligned dangling pointer.
- **Alignment**: the buffer is allocated with the component's alignment, so even
  `#[repr(align(32))]` SIMD types are correctly aligned.

## Queries and aliasing

Rust forbids two `&mut` to the same value, or `&mut` plus `&`. A query
`(&mut Position, &Position)` would do exactly that, and the type system can't easily
detect it, so `World::query` checks at runtime and **panics** with a clear message
(`assert_no_aliasing` in `src/query.rs`). `(&Position, &Position)` is allowed.

Supported query elements: `&T`, `&mut T`, `Entity` (which entity is this row?),
`Option<Q>` (component may be missing), and tuples of up to 8 of those.
`world.query()` needs `&mut World`; read-only queries can use `world.query_ref()` on
`&World`, so several can run at once.

## Resources and the schedule

**Resources** are singletons stored by type: the fixed clock, the map, input state:
`world.insert_resource(clock)`, `world.resource::<FixedClock>()`,
`world.resource_mut::<FixedClock>()` (`src/resource.rs`).

A **`Schedule`** (`src/schedule.rs`) is an ordered list of systems
(`FnMut(&mut World)`) that runs them one after another. Same order every tick means
deterministic results, which netcode needs. A parallel scheduler can come later.

## Why ECS fits netcode

LightGo uses authoritative-server netcode with client-side prediction. That needs:

- **Snapshots**: the server periodically sends "the state of the world" to clients.
  With an ECS, all state is plain data in a handful of arrays. A snapshot writer walks
  `world.archetypes()`, and for each archetype copies `entities()` and the
  `column_slice::<T>()` of each replicated component type. No object graph to traverse.
- **Rollback / reconciliation**: when the server corrects a client's prediction, the
  client restores the corrected state and re-simulates the ticks since. Restoring is
  "overwrite these arrays"; re-simulating is "run the schedule N times". Because systems
  are plain functions over data and run in a fixed order, re-running them gives the
  same result.
- **Entity ids on the wire**: `Entity::to_bits()` packs id + generation into a `u64`, and
  generations stop a late packet about a dead entity from affecting a new one in the same
  slot. (Server and client ids will be mapped to each other in the netcode layer.)
- **Delta compression (later)**: only send what changed. The storage is ready for
  per-component change ticks: a `Vec<Tick>` next to each column's data, stamped whenever
  a `&mut T` is handed out. Comments in `src/column.rs`, `src/query.rs` (`&mut T` fetch)
  and `src/world.rs` mark where it would go.

## Where to read next

- `crates/lg_ecs/src/world.rs`: `spawn`, `despawn`, `insert`, `remove`: the core logic.
- `crates/lg_ecs/src/column.rs`: the type-erased array and its `unsafe`.
- `crates/lg_ecs/src/tests.rs`: executable examples of every feature.
