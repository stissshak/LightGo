# 25. The editor for game makers

Milestone C1 turns the editor from "a level viewer you can poke" into a tool for building a
game: select many things, find assets, edit prefabs on their own, and extend the editor
with your game's own panels.

```sh
cargo run -p editor -- scenes/prefab_demo.json
```

## 1. Selecting several entities

| Input | What it does |
|-------|--------------|
| click | select only that |
| Ctrl+click | add / remove (toggle) |
| Shift+click (hierarchy) | the range from the last clicked row |
| Shift+click (view) | add |
| left drag in the view | box select (Shift/Ctrl: add to the selection) |
| Ctrl+A | everything |

The selection is an **ordered list** (`crates/lg_editor/src/selection.rs`): the entity
clicked last is the *active* one (bold in the hierarchy, brighter outline). Order matters:
the active entity orients the gizmo, is the pivot in "Active" mode, and becomes the root of
"Create prefab from selection".

Box select projects each entity's box center to the screen and keeps what falls inside
the rectangle. Simple, fast, and good enough: an entity counts when its middle is inside.

### Moving a group: a virtual pivot

The gizmo still edits *one* transform: a virtual **pivot** (`gizmo.rs`, `GizmoTarget`).
Each frame of a drag we compute how the pivot changed since the drag started (a
`GroupDelta`: translate, rotate, scale in the pivot's frame) and apply that same change to
every selected entity (`lg_command::multi::apply_group_delta`):

```text
p' = pivot + R * (S * (p - pivot))    position: scaled and rotated around the pivot
r' = R * r                            rotation: turned by the same rotation
```

Why the start, not the previous frame: applying small per-frame deltas accumulates
floating-point error; "start + total delta" never drifts.

The toolbar's **Pivot** chooses the point: the center of the selection, the active entity,
or each entity around itself ("Individual"). It is saved with your settings.

### One drag = one undo step

Each frame of a group drag runs a `batch` of `set_component Transform` commands through
`History::execute_merge`. The history merges a new batch into the previous step when both
touch the same entities in the same order (`history.rs`, `same_target`), so a 3-second
drag of 10 crates is one Ctrl+Z, exactly like a single-entity drag.

### Mixed values

With several entities selected the inspector shows the components they **all** have.
`inspector::merge_values` compares their values leaf by leaf; a field that differs shows
`—` (a checkbox shows "indeterminate"). Typing a value or dragging it sets it on every
entity: that is how you line things up ("y = 0 for all of these"). Every edit is one
`batch`, one undo step.

### Duplicate, copy, paste, rename

All through the Command API, so MCP gets the same:

- **Ctrl+D** runs `duplicate`: it exports the selection as a little scene document
  (`lg_command::multi::export_ids`), renames and offsets the copies, and imports it. A
  prefab instance is exported as an *instance record* with its overrides, so the copy is
  an instance with the same tweaks, not a pile of loose entities.
- **Ctrl+C / Ctrl+X** put the same scene JSON on the system clipboard
  (`clipboard.rs`); **Ctrl+V** imports it with fresh ids and free names. Because it is
  plain text, you can paste between two scenes, two editor windows, or into a chat with
  an LLM.
- **F2** with several entities: one base name for all (`crate`, `crate_2`, ...).

## 2. The asset browser

Bottom tab **Assets** (`assets.rs`). It indexes the game's folder first, then the engine's,
and shows meshes, textures, sounds, scenes, prefabs and game data files with search and a
type filter.

- The folders are walked once into an `AssetIndex` and filtered in memory each frame. The
  hot-reload watcher invalidates the index when anything changes on disk.
- **Texture thumbnails** are decoded with the `image` crate, shrunk to 64 px and uploaded
  as egui textures, at most two per frame, so a folder of 4K textures does not freeze the
  UI. They are cached by path.
- **Meshes** get an icon, not a rendered preview: a preview means an offscreen ray-traced
  render per mesh in `lg_render`, which this milestone avoids.
- Double-click: a scene opens, a prefab opens in isolation, a sound plays (kira, through
  `lg_audio`), a glTF file imports its meshes.
- "Loaded meshes": drag one into the view and it lands where the cursor points, resting on
  the surface, with a `BoxCollider` fitted to its bounds.
- Dragging a texture onto an entity tells you it cannot apply it yet:
  `MaterialOverride` only has colors. Per-entity textures need a texture slot in the
  renderer's material table. That is future work.

## 3. Editing a prefab in isolation

Inspector > instance box > **Open prefab** (or the Prefabs tab's Open button, or
double-click in the asset browser). The editor swaps its whole world (`doc.rs`,
`Doc::open_prefab`):

```text
scene world + history + file   --set aside-->   PrefabEdit { scene_world, scene_history, ... }
prefab world (only its entities, prefab space, empty history)  --becomes-->  the edited world
```

Why swap whole worlds instead of hiding the rest of the scene? The prefab file stores the
prefab in *its own* space, with nothing around it. A world holding exactly that makes
"Save" a plain export, and nothing in the scene can be changed by accident. Every tool
(gizmo, inspector, MCP) works unchanged, because it is just "the world".

- The prefab gets a neutral sky. If it has no light, the renderer gets a preview sun that
  is never part of the prefab's world or file.
- The breadcrumb bar shows `scene.json > pillar.prefab.json`, with **Save prefab** and
  **Back**.
- **Save** builds the prefab document (root first) and runs `save_prefab` *in the scene's
  world, through the scene's history*. Every instance is rebuilt with its overrides at
  once, and Ctrl+Z in the scene brings the old version back.
- **Back** with unsaved changes asks Save / Don't save / Cancel.
- Play, Open and hot reload of scenes and prefabs wait until you are back in the scene.

## 4. Editor plugins (API v0, unstable)

A game adds editor features without forking the editor:

```rust
use lg_editor::{EditorPlugin, GameEditorExt, PluginCx, egui};

struct Hello;
impl EditorPlugin for Hello {
    fn name(&self) -> &str { "Hello" }
    fn has_panel(&self) -> bool { true }
    fn panel_ui(&mut self, ui: &mut egui::Ui, cx: &mut PluginCx<'_>) {
        ui.label(format!("{} selected", cx.selection.len()));
    }
}

lg_editor::run(my_game().with_editor_plugin(Hello), args)
```

Hooks: a bottom tab (`panel_ui`), a "Plugins" menu (`menu_ui`), extra inspector UI per
component type (`inspector_components` + `inspector_ui`), and drawing over the viewport
(`viewport_ui`, with `cx.project` for world-to-screen).

Design points:

- **Type erasure keeps the server headless.** `lg_game::Game` is shared by client,
  server and editor and must not know egui. It stores editor plugins as
  `Arc<dyn Any + Send + Sync>`. Only `lg_editor` knows they are `PluginSlot`s and
  downcasts them back. That is also why the example plugin lives in `apps/editor` and not
  in the arena crate: the arena is linked into the server, and Cargo would compile egui
  into it.
- **Plugins request, the editor executes.** `cx.run(command)` queues a Command API
  command that the editor runs through the undo history afterwards. A plugin's change is
  then undoable, marks the scene dirty, and is the same thing an LLM could do.
  `cx.select`, `cx.focus` and `cx.message` are requests too.
- **`&mut self` behind a `Mutex`.** egui calls the plugin every frame, and the plugin
  keeps its own state in `self`. The mutex only makes it shareable. Only the UI thread
  locks it, so it never waits.

The example plugin, `apps/editor/spawn_points.rs`, has a "Spawn points" tab listing
entities named `spawn*` with Go to buttons, "Add spawn point here", rings and arrows in
the view, and a "Go to exit" button on every `Teleporter`'s inspector.

## 5. Quality of life

- **F** frames the whole selection (the box around all of it).
- **Settings** (`settings.rs`, in your user config folder, not the project): snap steps,
  pivot, panel sizes, open panels and bottom tab, and **File > Open recent** (8 files).
  Panel sizes are measured each frame and saved when the mouse is released, not during a
  drag.
- **Unsaved changes**: File > Quit, the window's close button (a new
  `lg_platform::App::close_requested` hook that may say "not yet"), opening a recent file
  and Back from a prefab all ask first.
- **"The UI lags one frame after a resize"** was the camera's aspect ratio. The editor
  built the view camera *before* the UI ran, from *last* frame's viewport rectangle. When
  the window or a panel changed size, that frame rendered (and drew the gizmo) with the
  old aspect: one stretched frame. Now the viewport code and the renderer both use this
  frame's rectangle.

## 6. MCP

New Command API ops: `duplicate`, `transform_entities` (both in the schema, `execute_command`,
and as MCP tools). New live-editor tools over the remote `editor` method: `get_selection`,
`select_entities`, `open_prefab`, `close_prefab`. The `status` tool reports `selection` and
`prefab_open`. Recipe: `docs/llm/mcp-guide.md` section 4.14.
