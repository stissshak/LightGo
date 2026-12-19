# 23. Prefabs, versioned scene files and hot reload

Three features that make building levels faster, by hand or through an LLM:

- **Versioned scene files:** every scene says which format it uses, and old files are
  upgraded on load by a chain of small migrations. The format can change without breaking
  anyone's levels.
- **Prefabs:** build a pillar (or a doorway, a lamp post) once, save it as a file, place it
  many times. Edit the file and every copy changes, but each copy keeps its own tweaks.
- **Hot reload:** save a scene, prefab, glTF model or texture in any program and the
  running editor (or client) shows the change in about 0.2 s, without restarting.

```sh
cargo run -p editor -- scenes/prefab_demo.json      # 8 pillars from prefabs/pillar.prefab.json
# edit prefabs/pillar.prefab.json in a text editor and save: every pillar changes
LIGHTGO_HOT_RELOAD=1 LIGHTGO_LEVEL=scenes/prefab_demo.json cargo run -p client
```

## 1. Scene format versions and migrations

A scene file starts like this:

```json
{"format": "lightgo.scene", "format_version": 2, "entities": [...], "instances": [...]}
```

Version 1 (everything written before this milestone) called the field `version` and had no
`instances`. When we load a file, `lg_command::scene` does:

```text
raw JSON --check_header--> declared version v --MIGRATIONS[v-1..]--> latest JSON --serde--> Scene
```

Each migration is a function `fn(&mut serde_json::Value) -> Result<(), String>` from one
version to the next (`scene_v1_to_v2` renames `version` to `format_version`). They run in a
chain, so a v1 file goes v1 -> v2 -> v3 ... when there are more. **Why on raw JSON and not
on the Rust struct?** The struct only knows the *latest* shape; an old file may have
fields the struct no longer has, or lack fields it requires. JSON is the one type that can
hold every version.

Rules (also in AGENTS.md): never change an old migration (files in the wild depend on it);
a format change = bump `SCENE_FORMAT_VERSION`, append a migration, update the JSON Schema
(`schema.rs`) and the tests. Saving always writes the latest version. A file from a
*newer* LightGo is refused with a clear message instead of being half-understood.

Prefab files have their own format (`lightgo.prefab`) and version (`format_version: 1`),
checked the same way.

## 2. Prefabs

### The files

```text
prefabs/pillar.prefab.json          scenes/prefab_demo.json
  entities:                           entities: floor, walls (plain entities)
    1 base   (root)                   instances:
    2 shaft                             {id: 12, name: "pillar_3",
    3 cap                                prefab: "prefabs/pillar.prefab.json",
                                         transform: {translation: [-4.5, 0, -9]},
                                         overrides: [{entity: 3, component: "MaterialOverride",
                                                      path: "base_color", value: [0.9,0.25,0.2,1]}]}
```

A prefab is a list of entities, like a small scene. The **first entity is the root**; the
others' Transforms are in *prefab space* (relative to the prefab's origin). A prefab may
also contain `instances` of other prefabs (nesting).

An **instance record** in a scene says: which prefab, where (`transform`: the root's
world placement), and what differs (`overrides`, `added`, `removed`,
`removed_entities`). Nothing else: the 3 entities of each pillar are *not* in the scene
file. That is what makes "edit the prefab, every instance changes" work.

### Hierarchy decision: flat expansion, the root carries the placement

Engines differ here. Unity and Godot have a real parent/child hierarchy, and an instance
is a subtree under its root. Our ECS has no hierarchy (no `Parent` component, no
transform propagation system), and every other system (renderer, collision, picking, the
server) reads plain world `Transform`s. Adding a hierarchy would touch all of them.

So in a World an instance is **expanded into ordinary entities** with world Transforms:

```text
pillar_3          PrefabInstance {prefab}  PrefabMember {instance: 12, local: 1}  Transform (world)
pillar_3/shaft    PrefabMember {instance: 12, local: 2}                           Transform (world)
pillar_3/cap      PrefabMember {instance: 12, local: 3}                           Transform (world)
```

The renderer, collision and the server see three boxes, nothing new to learn. The prefab
behaviour lives in the **command layer** (`lg_command`), which already mediates every
edit:

- Moving the root (`set_field`/`set_component` on its Transform, the gizmo) moves the
  members rigidly with it (`carry_members`): a hierarchy *only for prefabs*, one level
  deep, done where edits happen instead of in a per-frame system.
- Despawning the root despawns the members; renaming it renames `pillar_3/...`.
- Saving (`export_scene`) **collapses** each instance back into a record by comparing the
  world with what the prefab would produce (`prefab::collapse`).

The cost: a member's Transform is world-space in the World, so the override diff has to
convert it back to prefab space (`placement_from`, `relative`): one matrix multiply per
member, only when saving or inspecting.

### Overrides: computed, not tracked

An override is "this field differs from the prefab". We do **not** record overrides as
the user edits; we **compute** them by diffing whenever needed (save, inspector, MCP
`get_instance`):

```text
expected = prefab value (placed into the world)     current = the entity's value
diff_values(expected, current) -> [ {path: "base_color", value: ...}, ... ]
```

Why diff instead of tracking? Edits come from everywhere: the inspector, the gizmo, undo,
MCP tools, a running game. Tracking would need every path to report "I touched field X",
and an edit that sets a field back to the prefab value would leave a stale override.
Diffing has one source of truth (the values) and is always right. Details:

- Field paths are `lg_reflect` paths (`translation`, `base_color`, `items[2].amount`).
- Numbers compare with an epsilon (1e-4) so float round-trips do not invent overrides.
- Small numeric structs (`Vec3`, `Quat`, colors) are **atomic**: an override replaces the
  whole vector. Overriding only `scale.y` of a vector is rarely what people mean, and a
  vector path is easier to read.
- A component the instance has but the prefab doesn't is an **added** component; one it
  lost is **removed**; a deleted member is a **removed entity**.
- The root's Transform is never an override: it *is* the placement.
- Values are normalized through the type registry first (`ComponentRegistration::normalize`
  = `from_value` then `to_value`), because a prefab file may use shorthands (`[x, y, z]`,
  `{"yaw_pitch_roll_deg": ...}`, missing fields) while the World always has the full form.

Editing the prefab: change one instance, then `apply_overrides_to_prefab` writes its
overrides into the file and rebuilds every *other* instance, which **keep their own
overrides** (collapse each instance with the old prefab, swap the file, expand again with
the same records). Stale overrides (a field the new prefab no longer has) are dropped
silently on expansion.

### Stable ids and names

Tools and the editor address entities by id and name, so they must be the same after a
reload. Member ids are **derived**, not allocated:

```text
member id = (instance id << 32) | key      key = the member's id inside the prefab file
pillar_3 (instance 12): root = 12, shaft = (12 << 32) | 2 = 51539607554, cap = ...| 3
```

So the same file always gives the same ids, on every machine, after every reload. Members
of a *nested* prefab get a key from a hash (FNV-1a) of the path through the nesting, with
bit 31 set so it never collides with a plain key. Ids stay below 2^53 (instance ids below
2^21), because JSON numbers in JavaScript-based tools are doubles. Names are
`<instance>/<member name>`.

### Nesting and cycles

A prefab can contain instances of other prefabs (`prefabs/gate.prefab.json` = two
pillars + a beam). Loading flattens the tree; a prefab that contains itself, directly or
through others, is refused with the chain: `prefab cycle: a -> b -> a`.

### Commands (all undoable, all MCP tools)

| op | does | undo |
|---|---|---|
| `instantiate_prefab` | spawns an instance | despawn it |
| `create_prefab_from_entities` | writes a new prefab file, replaces the entities by an instance | restore the entities (the file stays: we never delete a user's file) |
| `apply_overrides_to_prefab` | writes overrides into the file, refreshes all instances | old file back, instances refreshed |
| `revert_override` | field / component / member / whole instance back to the prefab | the overridden values back |
| `unpack_prefab` | removes `PrefabInstance`/`PrefabMember`: plain entities | adds them back |
| `save_prefab` | writes a whole prefab document | old document back |
| `get_prefab`, `get_instance`, `list_prefabs` | queries | - |

Undo of a file-writing command writes the old file back. That is unusual (most undo only
touches memory), but without it "undo" after "apply" would leave the instances and the
file disagreeing.

### Who expands instances

`lg_command::load_scene` / `import_scene` expand instances using the `PrefabLibrary`
resource of the World (a cache of parsed prefab files plus the allowed folders).
`lg_game::spawn_level` inserts one with the game's folders, so the **server, local play,
the client and collision** all see expanded entities from the same files: nothing else
in the engine knows prefabs exist.

### In the editor

- Bottom panel **Prefabs** tab: every `*.prefab.json`, with its instance count.
  Double-click (or "Place at camera") places an instance; drag one into the view to drop
  it where the cursor points.
- **Edit > Create prefab from selection...**: the selected entity becomes a prefab file
  and is replaced by an instance (one entity from the UI; several through MCP, which
  takes a list, until the editor has multi-select).
- Inspector of an instance entity: a "Prefab instance" box (file, override count,
  Select root, Apply to prefab, Revert all, Unpack); overridden components and fields are
  **bold blue**, with a "Revert <field>" button each.
- Editing a prefab "in isolation" (opening the prefab file as its own scene) is not there
  yet; the simple flow is: edit any instance, then **Apply to prefab**.

## 3. Hot reload

### Watching files

`lg_game::hot_reload` wraps the `notify` crate (inotify on Linux, ReadDirectoryChangesW on
Windows, FSEvents on macOS). It watches the project's `assets/`, `scenes/`, `prefabs/` (the
game's folders first, then the engine's, see `lg_core::paths`). The OS calls us back on its
own thread; a channel hands events to the app's main thread, which polls once a frame.

**Debouncing.** One save is many events: an editor writes a temp file and renames it, a
glTF exporter writes the `.gltf`, then the `.bin`, then each texture. Reloading on the
first event would read a half-written file. The `Debouncer` waits until a file has been
quiet for 200 ms and reports it once. It is a pure function of the event times (time is
passed in), so it is unit-tested without a file system.

**No reload loops.** The editor saving `scenes/a.json` triggers the watcher like anyone
else's write. Reloading it would replace the world with itself and wreck the undo history.
So apps remember a hash of the text they last wrote or read (`ContentMemo`; for prefabs,
`PrefabLibrary` keeps the hashes) and ignore a change whose content is identical. This
does not depend on timing, so it can't race.

Who has it on: the **editor by default** (`LIGHTGO_HOT_RELOAD=0` turns it off), the
**client** with `LIGHTGO_HOT_RELOAD=1`, the **dedicated server** only with
`LIGHTGO_HOT_RELOAD=1` (a production server must not change its level under connected
players).

### What reloads, and how

| change | editor | client (opt-in) | server (opt-in) |
|---|---|---|---|
| its scene file | replaced as **one undo step**, ids kept: selection and camera survive | level entities, collision, volumes, pickups swapped; players keep their state | collision, volumes, pickups swapped |
| a prefab | instances rebuilt, overrides kept | level reloaded (as above) | level reloaded |
| glTF / texture | all meshes + textures re-uploaded | same | collision of glTF levels |
| sound | not yet (play mode loads sounds when it starts) | not yet | - |

During **Play** in the editor, scene and prefab changes are queued and applied when Play
stops (the play world is a copy; changing the scene under a running game would be
confusing, and the copy is thrown away anyway).

### GPU side: why "wait idle" is fine here

Re-uploading meshes means freeing the old vertex/index buffers, BLASes (one acceleration
structure per mesh), the TLAS and the textures. The GPU may still be using them: up to
two frames are "in flight" (recorded and submitted, not finished). Freeing a buffer the
GPU is reading is undefined behaviour (garbage or a device lost).

Two standard answers:

1. **Retire lists:** put old resources on a per-frame list and free them when that
   frame's fence signals (a few frames later). No stall, more code, more memory for a
   moment.
2. **`vkDeviceWaitIdle`:** wait until the GPU has finished everything, then free.

We use (2), through the existing `Renderer::load_scene`, which already waits idle and
rebuilds everything. A reload happens when a human saves a file, a few times a minute at
most; a one-time stall of a few milliseconds plus the upload is invisible next to the
200 ms debounce. Retire lists pay off for streaming (World streaming, roadmap item 5),
where uploads happen every frame; that is when we will build them.

After `load_scene`, everything added *after* the level is gone too (the client's player
and weapon-effect meshes): the client adds them again. Entities name meshes
(`StaticMesh {mesh: "crate_cube/0"}`) and the name -> index table is rebuilt, so
entities keep drawing the right mesh even if a file gained or lost meshes. The denoiser's
history is reset (it refers to the old geometry).

## 4. Rust hot patching (not done yet: the plan)

Changing *code* without restarting is a different problem. The plan, at the
`GamePlugin` boundary (docs/learn/21):

1. Build the game's plugins as a `cdylib` with a C ABI entry (`extern "C" fn
   lightgo_plugin() -> PluginVTable`), loaded with `libloading`.
2. On rebuild, `cargo build` writes a new library; the app copies it to a unique name
   (the OS locks loaded files), loads it, and swaps the vtable between frames.
3. State survives because it lives in the World, as reflected components and resources:
   the new code reads the same data. Types whose layout changed are re-created from their
   reflected `Value` (the same mechanism scene files use).
4. Limits: no hot-patching the engine itself; a change to a type's fields needs the
   reflection path; plugins must not keep raw pointers across a reload.

## 5. Files

| file | what |
|---|---|
| `crates/lg_command/src/scene.rs` | format versions, `MIGRATIONS`, `Scene` |
| `crates/lg_command/src/prefab.rs` | prefab files, instance records, flatten, expand, collapse, refresh |
| `crates/lg_command/src/exec.rs` | the prefab commands, root-carries-members, despawn cascade |
| `crates/lg_command/src/prefab_tests.rs` | migrations, overrides, refresh, nesting, cycles, ids, undo |
| `crates/lg_game/src/hot_reload.rs` | watcher, `Debouncer`, `ContentMemo` |
| `crates/lg_game/src/level.rs` | `reload_scene`, `reload_meshes`, prefab library in `spawn_level` |
| `crates/lg_editor/src/{ui,inspector,doc}.rs` | Prefabs tab, instance header, override marks, reloads |
| `prefabs/pillar.prefab.json`, `scenes/prefab_demo.json` | the demo |
| `docs/llm/mcp-guide.md` 4.12 | the LLM recipe: 8 pillars, edited once |
