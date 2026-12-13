# 09 — Reflection and the Command API (editor + LLM foundation)

LightGo will get two tools that edit a running world: a visual **editor** (egui) and an
**MCP server** through which an LLM can inspect and change scenes. They look very
different, but both need the same three things:

1. **Look at components without knowing their Rust types** ("what is on entity 3?").
2. **Change them safely from data** ("set `Transform.translation.y` to 2.5"), with
   clear errors and **undo**.
3. **Save and load** sets of entities (scene files).

So both are thin front-ends over one core: `lg_reflect` (types as data) and
`lg_command` (commands, undo, scenes). This page explains how they work and why.

```text
  egui editor  ──┐                       ┌── MCP server (LLM)
                 ▼                       ▼
         lg_command: Command (JSON) ─> execute / History ─> Response | CommandError
                 │       identity (EntityId, Name) · undo stack · events · scenes
                 ▼
         lg_reflect: Reflect trait · Value · Schema · paths · TypeRegistry
                 ▼
         lg_ecs::World  (archetype storage, unchanged)
```

## 1. Reflection: Rust types as runtime data

Rust erases almost everything about a type at compile time. There is no built-in way to
say "list the fields of whatever this is". *Reflection* fills that gap. Engines do it in
two ways:

- **Runtime introspection** (C#, Java): the language keeps metadata.
- **Code generation** (Rust, C++ engines): a tool writes the metadata code for you.

We use code generation via a **derive macro**. `#[derive(Reflect)]` runs inside the
compiler (`crates/lg_reflect_derive`): it receives the struct's tokens, parses them with
`syn`, and writes an `impl Reflect for Camera { ... }` with `quote!`. You can see roughly
what it generates by reading the hand-written `impl Reflect for Transform` in
`crates/lg_reflect/src/reflect.rs`: it is the same shape.

```rust
/// Marks the entity the scene is viewed from.          <- becomes the schema's docs
#[derive(lg_reflect::Reflect)]
#[reflect(default)]                                      <- missing fields = Default
pub struct Camera {
    /// Vertical field of view in radians.               <- field docs
    #[reflect(range(0.1, 3.0))]                          <- checked on every write
    pub fov_y: f32,
    ...
}
```

The `Reflect` trait has four functions:

| function        | what it does                                                        |
|-----------------|---------------------------------------------------------------------|
| `schema()`      | the type as data: name, docs, fields, read-only flags, ranges        |
| `to_value()`    | the instance as a [`Value`] tree                                     |
| `from_value()`  | build a new instance from a tree, checking every node                |
| `apply()`       | update in place from a (possibly partial) tree                       |

### `Value`: JSON-shaped data

`Value` (`crates/lg_reflect/src/value.rs`) is `Null | Bool | Int | Float | String | List
| Map`: exactly the shapes JSON has. A `Transform` becomes
`{"translation": {"x":1,"y":2,"z":3}, "rotation": {...}, "scale": {...}}`. Why not just
`serde_json::Value`? Our `Map` keeps field order (x, y, z, not alphabetical) and we keep
integers and floats apart for better error messages.

A subtle detail: `f32` is widened to `f64` through its *shortest decimal* (`0.1f32`
becomes `0.1`, not `0.10000000149011612`), and parsed back the same way. That makes the
JSON readable **and** makes `f32 -> JSON -> f32` bit-exact, which undo relies on.

### Field paths, safely

`path::set_path(&mut transform, "translation.x", Value::Float(5.0))` works in three
safe steps:

1. `to_value()` the whole object;
2. replace the node at the path in the tree;
3. `apply()` the tree to a **clone**; if that succeeds (types, ranges) and no read-only
   field changed, swap the clone in.

Some engines instead hand out raw `&mut dyn Any` pointers to fields. That is faster but
needs `unsafe` or a large trait. Editor commands happen a few times per second, so we
pay a few allocations for zero `unsafe` and all-or-nothing writes.

`#[reflect(skip)]` fields are never in the tree, and `apply` only touches keys that are
present, so a path write keeps skipped fields intact.

### Errors written for LLMs

Every error says where, what was expected, what was found, and what would be valid:

```text
at `translation.x`: expected a number (f32), found string "far"
unknown field `lable` on Inner (did you mean `label`?); fields are: a, label
unknown component type `Transfrom` (did you mean `Transform`?); registered types: Camera, ...
```

An LLM fixes its call from such a message on the first retry; from "invalid input" it
guesses. The "did you mean" comes from a small Levenshtein (edit distance) function in
`error.rs`.

## 2. The type registry: from a name to code

A command says `"component": "Transform"`. The world stores components by Rust type
(`world.insert::<Transform>(..)`), and generics need the type at compile time. The
bridge is a table of **function pointers** (`crates/lg_reflect/src/registry.rs`):

```rust
fn get_impl<T: Reflect + Component>(world: &World, e: Entity) -> Option<Value> {
    world.get::<T>(e).map(T::to_value)
}
// registry.register::<Transform>() stores `get_impl::<Transform>` under "Transform".
```

`register::<Transform>()` makes the compiler produce a copy of each small generic function
for `Transform` (*monomorphization*); we store plain `fn` pointers to them by name. Later,
given only the string, we look them up and call them. That table is a hand-made
**vtable**, the same thing `dyn Trait` builds behind the scenes.

The registry is a World resource (`world.registry()` via the `ReflectWorldExt` extension
trait), so lg_ecs knows nothing about reflection. The only lg_ecs change was one safe
method, `World::component_infos_of(entity)`, so tools can ask "which component types does
this entity have?".

Registering is explicit (`lg_engine::reflect::register_types`), because Rust has no "run
this for every type with a derive". Unregistered components (like `CurrentInput`) still
exist; they are listed as `unreflected` so tools know they are there but cannot edit or
save them.

## 3. Entity identity: why not `Entity`?

`lg_ecs::Entity` is `index + generation`: an address in *this* world *right now*. It
changes on save/load, when undo re-creates a deleted entity, and means nothing to a
process on the other end of a socket. So tools use:

- **`EntityId(u64)`**: handed out once, never reused, saved in scene files, restored by
  undo. Entities spawned by game code get one lazily on the first command.
- **`Name`**: optional, kept unique by the command API, so `"entity": "Crate"` works as
  well as `"entity": 3`.

## 4. Commands, and undo for free

A `Command` is plain serde data (`crates/lg_command/src/command.rs`):

```json
{"op": "set_field", "entity": "Crate", "component": "Transform",
 "path": "translation.y", "value": 2.5}
```

Mutations: `spawn`, `despawn`, `rename`, `add_component`, `set_component` (partial
patch), `set_field`, `remove_component`, `batch`, `import_scene`. Queries:
`list_entities` (filters: name, `with`/`without` components, `where` field conditions,
`limit`), `get_entity`, `get_field`, `list_component_types`, `describe_type`,
`export_scene`. Plus `undo` / `redo`.

**Undo** uses the *command pattern*: while a mutation runs, it computes its **inverse**,
another ordinary command.

| command                         | recorded inverse                                   |
|---------------------------------|----------------------------------------------------|
| `set_field x = 5` (was 3)       | `set_field x = 3`                                  |
| `set_component` (patch)         | `set_component` with the full old value            |
| `add_component`                 | `remove_component`                                 |
| `remove_component`              | `add_component` with the old value                 |
| `spawn` (got id 7)              | `despawn 7`                                        |
| `despawn 7`                     | `spawn` with id 7, its name and component values   |
| `batch [a, b, c]`               | `batch [c⁻¹, b⁻¹, a⁻¹]` (one undo step)            |

Undo = run the inverse. Running the inverse returns *its* inverse, which is the redo
command. No world snapshots, no per-feature undo code. Inverses always address entities by
`EntityId`: that id survives a despawn/respawn cycle; a name or `Entity` handle might not.

**Atomicity.** Every command is all-or-nothing: values are fully built before the world is
touched, path writes go through a clone, and a failing `batch` rolls back the steps it
already ran (by running their inverses) before reporting `batch command #2 (set_field)
failed, ...`.

**Change events.** Each mutation also emits `ChangeEvent`s (`component_changed {id,
component}`, ...). The future editor drains them (`History::drain_events`) to refresh only
the panels that changed. They describe *edits*: game systems moving things every tick do
not produce events.

Limit: undo of `despawn` can only restore *reflected* components. The `despawn` response
lists the others as `lost_components`.

## 5. Scene files

```json
{
  "format": "lightgo.scene",
  "version": 1,
  "entities": [
    { "id": 2, "name": "Crate",
      "components": { "Transform": { "translation": { "x": 2.0, "y": 0.5, "z": -3.0 }, ... } } }
  ]
}
```

JSON because LLMs read and write it best and git diffs stay readable. The `version` field
lets the format evolve: the loader checks it *before* parsing the rest, so a newer file
fails with "unsupported version 2" instead of a confusing "unknown field". A scene is
literally a list of `spawn` commands, so loading reuses validation, error messages,
atomicity and undo (`import_scene` through a `History` is one undo step).

## 6. Try it

```text
cargo run -p lg_command --example cli
> {"op": "list_entities"}
> {"op": "set_field", "entity": "Crate", "component": "Transform", "path": "translation.y", "value": 3}
> {"op": "undo"}
> {"op": "describe_type", "component": "Camera"}
> save /tmp/scene.json
```

Where to read the code: `crates/lg_reflect/src/{value,reflect,path,registry}.rs`, the
derive in `crates/lg_reflect_derive/src/lib.rs`, and `crates/lg_command/src/exec.rs`
(every command and its inverse in one file).
