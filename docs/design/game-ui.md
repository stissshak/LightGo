# Game UI framework: design

Status: proposal, revision 2 (general framework), 2026-12-24. Nothing here is built. Line numbers
are from `main` at `009b0ab`. Bare `lib.rs`, `hud.rs`, `menu.rs`, `settings.rs` and `net_game.rs`
mean the files in `crates/lg_client/src/`.

A `file:line` or a link marks a **fact** I checked there. **(J)** marks my judgment, **(?)**
something not verified (listed in section 13). Nothing was compiled or measured, so there are no
speed numbers. Limits such as "16 levels" are starting values to tune (J).

## Summary (one page)

**The problem.** The HUD, scoreboard and pause menu are Rust code inside `lg_client`. A game made
with LightGo cannot move, restyle, translate or extend them. A game of another kind, with an
inventory or a shop, has nothing to build with.

**The solution.** Our own UI framework, with a small core that knows nothing about games:

1. **A small core.** Five blocks: box, text, image, scroll area, list. Separate *behaviours* such as
   "can be pressed" or "can be dragged" say how a block reacts, not how it looks.
2. **Components in files.** A game builds its own pieces from blocks, for example `item_slot`, and
   uses them in any screen. Our own button, slider and health bar are made the same way.
3. **Custom widgets in Rust.** For what blocks cannot draw, such as a radar. Files use them exactly
   like components.
4. **Any data, any action.** A game publishes named values, called **models**, and handles named
   **actions**. Health and ammo are only one model, published by the shooter kit.
5. **Surfaces.** The core draws on a flat *surface*. The first is the screen. Later it can be a
   panel in the 3D world or a name tag, with the same files.

Screens and components are JSON files. A **binding** such as `{"bind": "shop.gold"}` shows a value
and follows its changes. Bindings only read. Buttons only send action names, never code. There is no
scripting language.

```text
 game + shooter kit           lg_ui (new, no window, no GPU)          lg_render
 +------------------+ values +----------------------------------+    +-----------+
 | models:          | =====> | screens, components, widgets     |    | UI pass:  |
 |  hud, match, shop|        | bindings, layout, text, focus    | => | triangles |
 | action handlers  | <===== | one draw list per surface        |    | on screen |
 +------------------+ actions+----------------------------------+    +-----------+
                      lg_client connects the three
```

**Why files.** They are the one form that a maker, the editor, hot reload, undo and an LLM over MCP
can all edit and check. Weapons, game modes, scenes and prefabs already work this way.

**What we do not write ourselves:** layout (`taffy`) and text (`parley` and `swash`: choosing
glyphs, mixing left-to-right with right-to-left, missing characters). egui stays in the editor and
never enters shipped games. The server links none of this.

**The riskiest unknown** is text, so milestone 1 tests only that. After it come components, then
custom widgets, and only then the shooter HUD.

**What generality costs.** Compared with the first plan: two more milestones before the new HUD, one
more crate, more rules to document. The guard: every core feature needs a real screen that uses it.

**Limit of version 1.** Actions stay on the player's machine. A shop can be shown and browsed, but
"buy" needs a message to the server, which does not exist yet (decision D5).

**Key bindings (task 7) can start before any of this.** See section 7.5.

## 1. What exists today

| Piece | Where | What it does |
|---|---|---|
| HUD data | `crates/lg_game/src/hud.rs:44-77` (`CombatHud`) | Health, ammo, armor, kill feed, hit markers |
| HUD drawing | `hud.rs:191-238`, filled by `net_game.rs:205-261` | Fixed order, positions and colors; strings such as `Player 3 [rifle] You` |
| Scoreboard | `crates/lg_game/src/rules.rs:821-887` | Finished English lines, padded for a monospace font |
| Pause menu | `menu.rs` | Two pages, 3 + 10 rows, in Rust enums (`:41-45`, `:61-72`) |
| Drawing | `crates/lg_render/src/overlay.rs`, `font.rs` | Rectangles, lines, an 8x8 bitmap font |
| Editor Play HUD | `crates/lg_editor/src/play.rs:224-266` | A second, separate HUD made of egui labels |

**What a game cannot do:** change look or layout (`crates/lg_game/src/project.rs:46-48`), show its
own values, use characters outside ASCII (they become `?`, `crates/lg_render/src/overlay.rs:267`),
scale smoothly (whole steps of `height / 540`, `hud.rs:185-187`), or use a gamepad. Even known data
is dropped: `fill_hud` ignores reload progress, owned weapons and damage direction.

**Two weaknesses to remove on the way:**

- **The HUD finds "you" by searching text.** The kill feed highlights any line containing `You`
  (`hud.rs:415`), the scoreboard any line containing `*` (`hud.rs:441`). Weapon names come from the
  server, so a weapon called `You` already highlights the wrong lines. The new UI compares ids.
- **A held key leaks out of the menu.** After closing, only the left mouse button is ignored until
  released (`lib.rs:495-497`, `577-583`). Space also activates menu rows (`lib.rs:894`), so choosing
  Resume with Space makes the player jump. Checked by reading, not by running **(?)**.

**Ideas to keep.** One layout serves drawing and mouse hits (`menu.rs:862-921`). The menu is a pure
state machine, tested without a window (`menu.rs:298-318`). A resting mouse does not steal the
selection from the arrow keys.

## 2. Goals and non-goals

**Goals.** A game of any genre builds its UI without touching engine code. A small change needs no
Rust and no restart. An LLM can do the same through MCP, with a schema and useful errors. The game,
editor Play mode and a preview show the same UI. Nothing a server sends can crash the UI, or pass as
the game's own. The simulation and the server do not know the UI exists.

**Non-goals for version 1 (J).** No HTML, CSS, scripting or expression language in UI files. No
replacement for egui in the editor, and no visual designer. No UI in the 3D world yet; section 5.6
only makes sure it fits later. No blur, 3D models or animation timeline, no chat or server browser.
No screen reader, but blocks carry a role and a label, so
[`accesskit`](https://crates.io/crates/accesskit) could be connected later.

## 3. Which way to build it

### 3.1 How other engines do it

| Engine | What it does | What we take |
|---|---|---|
| Unreal [Slate](https://dev.epicgames.com/documentation/en-us/unreal-engine/understanding-the-slate-ui-architecture-in-unreal-engine) | Three kinds of widget: leaf (no children), panel (any number), compound (fixed, *named* slots) | Named slots in components |
| Unreal [viewmodels](https://dev.epicgames.com/documentation/en-us/unreal-engine/umg-viewmodel-for-unreal-engine) (Beta) | Named data models push changes to bound widgets; conversion functions sit in the binding | Models and named converters, but not the push (section 6.2) |
| Unity UI Toolkit | [Templates](https://docs.unity.com/en-us/engine/current/manual/uitoolkits/uielements/uie-structure-ui/uie-uxml/uie-reuse-uxml-files) reuse a file; instances override attributes by element name. [Custom controls](https://docs.unity.com/en-us/engine/6000.0/manual/uitoolkits/uielements/uie-structure-ui/uie-custom-controls/uie-create-custom-controls) in C# are then used in the files | Custom widgets look like any other element. *Not* overrides by name |
| [Godot](https://docs.godotengine.org/en/stable/tutorials/ui/custom_gui_controls.html) | A custom control overrides `_draw`, `_get_minimum_size` and `_gui_input` | The same three jobs in our widget trait |
| Bevy [ui_widgets](https://docs.rs/bevy_ui_widgets/0.20.1/bevy_ui_widgets/) | Widgets "have no inherent styling". Most do not change their own state: they emit `ValueChange` and the app applies it | Behaviours separate from looks; the app owns the value |
| Roblox | The same objects work [on screen](https://create.roblox.com/docs/ui/on-screen-containers) and [in the world](https://create.roblox.com/docs/ui/in-experience-containers) | Surfaces |

Why typed parameters and not Unity's overrides: an override names an element *inside* the template,
so renaming that element breaks its users. Unity's page also says data binding does not work with
overrides. A parameter is a promise the component makes on purpose.

### 3.2 The options

**Immediate mode** means code describes the whole UI again every frame. **Retained mode** means the
UI is a stored tree and only changes are applied. The roadmap asks for it (`docs/ROADMAP.md:34`).

- **A. egui with a theme.** Least new code. But a screen is Rust code, so tools and LLMs cannot edit
  it as data, and the server test forbids egui (`apps/server/tests/headless_deps.rs:44-59`).
- **B. Our own core, with libraries for layout and text.** Fits how weapons, scenes and prefabs
  work. But it is the most code, we own the bugs, and the file format becomes a promise to makers.
- **C. An existing retained library.** [RmlUi](https://github.com/mikke89/RmlUi) is mature, but
  brings C++, FreeType and an `unsafe` wrapper into every game.
  [Slint](https://github.com/slint-ui/slint/blob/master/LICENSE.md) has licenses outside our allow
  list and needs Rust 1.95; we pin 1.93. [bevy_ui](https://crates.io/crates/bevy_ui) needs Bevy.

**Decided: B** (D1). Only B keeps LightGo's promise that makers and LLMs build games through checked
data. It is affordable because we borrow the two hard parts:

| Need | Crate | License / minimum Rust | Note |
|---|---|---|---|
| Layout | [`taffy`](https://crates.io/crates/taffy) 0.17 | MIT / 1.85 | Flexbox and grid; also used by bevy_ui |
| Text layout | [`parley`](https://crates.io/crates/parley) **0.13** | Apache-2.0 or MIT / 1.88 | 0.14 needs Rust 1.96, too new for us |
| Glyph pixels | [`swash`](https://crates.io/crates/swash) 0.2.11 | Apache-2.0 or MIT | Turns a glyph outline into pixels |

The client's stated minimum Rust goes from 1.87 to 1.88. `cosmic-text`, the other common text crate,
needs `ttf-parser`, which is
[unmaintained](https://github.com/rustsec/advisory-db/blob/main/crates/ttf-parser/RUSTSEC-2026-0192.md),
so our `deny.toml` rejects it.

## 4. What a maker writes

A game keeps its UI in one folder, `ui/`: screens (`*.ui.json`), `components/*.ui.json`,
`theme.json` (colors, sizes, fonts, styles), `strings/en.json` (every word the player sees),
`fonts/` and `images/`. Names in the examples may change while building.

### 4.1 Blocks and behaviours

| Block | For | Version 1? |
|---|---|---|
| `box` | Background, border, and children in a row, column, grid or stack | yes |
| `text` | A string key, a bound value, or raw text | yes |
| `image` | A picture from `ui/images/`; can be tinted or cut to a fraction | yes: hit marker, item icons |
| `list` | Repeats a template for each entry of a model list | yes: scoreboard, kill feed |
| `scroll` | A clipped area larger than its frame | yes: key binding rows do not fit |

| Behaviour | Gives | Version 1? |
|---|---|---|
| `press` | Sends an action on click, Enter or gamepad A | yes: menu buttons |
| `drag` | Reports a position from 0 to 1 along an axis | yes: volume slider |
| `focus` | Can be reached by arrow keys; automatic with `press` and `drag` | yes: pause menu |
| `text_edit`, `drop` (pick up and drop), a popup layer for tooltips and dropdowns | | planned: no screen needs them yet |

There is no `toggle` behaviour. A toggle is a `press` whose look follows a bound value. As in Bevy,
the block does not own the value: it sends an action, the handler changes the value, and the new
value comes back through the binding. So the screen never shows a setting that was refused.

### 4.2 A component

`ui/components/item_slot.ui.json`:

```json
{
  "format": "lightgo.ui", "format_version": 1,
  "component": {
    "name": "item_slot", "version": 1, "docs": "One item with its icon and count.",
    "params": {
      "item": { "type": "model", "fields": { "icon": "image", "count": "int" } },
      "size": { "type": "number", "default": 64, "min": 16, "max": 256 },
      "selected": { "type": "bool", "default": false },
      "on_pick": { "type": "action" }
    },
    "slots": { "corner": { "max": 1 } }
  },
  "root": {
    "type": "box", "layout": "stack", "style": "slot",
    "width": { "bind": "param.size" }, "height": { "bind": "param.size" },
    "press": { "bind": "param.on_pick" },
    "when": [ { "if": { "bind": "param.selected", "eq": true }, "style": "slot_selected" } ],
    "children": [
      { "type": "image", "image": { "bind": "param.item.icon" } },
      { "type": "text", "text": { "bind": "param.item.count" }, "style": "slot_count",
        "place": { "anchor": "bottom_right" }, "visible": { "bind": "param.item.count", "gt": 1 } },
      { "type": "slot", "name": "corner" }
    ]
  }
}
```

**Parameter types:** `bool`, `int`, `number`, `text`, `color` (a theme token), `image`, `enum` (with
`options`), `model`, `list` and `action`. A parameter with a `default` is optional; all others are
required. Numbers may have `min` and `max`. A string from a model may feed an `image`; it is looked
up by name while running (section 6.4). A **`model`** parameter lists the fields it needs, not a
Rust type name. So `item_slot` works with an inventory entry and a shop offer, if both have an
`icon` and a `count`.

### 4.3 The rules of components

- **Scope works like a function.** Inside a component, bindings see only `param.*` and the entry
  names of its own lists. They cannot read `shop.*` directly. This costs some typing, but a
  component then works anywhere and its needs are visible at the top. Screens see all models.
- **Slot content belongs to the caller.** Blocks placed in `corner` see the caller's bindings, not
  the component's parameters. The first user is `ui.panel`, whose content is a slot.
- **Ids are local.** Two `item_slot`s may both contain an `icon`. From outside, the path is
  `slot_3/icon`. List entries use their `key` instead of a number.
- **Names.** Common keys (`id`, `type`, `style`, `place`, `visible`, `when`, `slots`, `nav`) cannot
  be parameter names. Plain names belong to the game. Library names have a prefix: `ui.button`,
  `fps.health_bar`. Block names are reserved. Two files with one name are an error that lists both.
- **Replacing a library component** is explicit:
  `"replaces": { "name": "ui.button", "version": 1 }`. The new one must accept the same parameters.
  This is how a game restyles every default menu.
- **No recursion.** A component that contains itself is refused with the chain shown, as prefabs do
  (`crates/lg_command/src/prefab.rs:740-746`).
- **Limits.** 16 levels of components, 64 levels of blocks, 4096 blocks on one screen after
  everything is expanded. Lists count while running: extra entries are cut and logged once.
- **Versions.** Adding an optional parameter changes nothing for users. A renamed parameter keeps
  `"was": "old_name"`; old files load with a warning. For any other break, a library makes a *new
  component name* and leaves the old one. `version` counts interface changes; `format_version` is
  about the file format.

Errors name the file, the path and a fix:

```text
ui/shop.ui.json: root/children[1]/template: item_slot needs "item.count" (int),
  but shop.offers[] has no "count". Its fields: id, icon, name, price.
ui/shop.ui.json: root/children[1]/template: unknown parameter "sise"; did you mean "size"?
```

### 4.4 Worked example: an inventory

This has nothing to do with shooting, and needs no engine change. `ui/inventory.ui.json`:

```json
{
  "format": "lightgo.ui", "format_version": 1,
  "screen": { "input": "menu", "back": { "action": "ui.close" }, "focus": "grid" },
  "root": {
    "type": "box", "layout": "column", "style": "window", "place": { "anchor": "center" },
    "children": [
      { "type": "text", "text": { "key": "inv.gold", "args": { "n": { "bind": "bag.gold" } } } },
      { "type": "list", "id": "grid", "layout": "grid", "columns": 6, "max": 48,
        "items": { "bind": "bag.items" }, "as": "it", "key": "id",
        "template": {
          "type": "item_slot", "item": { "bind": "it" }, "selected": { "bind": "it.selected" },
          "on_pick": { "action": "bag.select", "args": { "id": { "bind": "it.id" } } }
        } },
      { "type": "text", "text": { "bind": "bag.selected_name" } },
      { "type": "ui.button", "text": { "key": "inv.drop" }, "enabled": { "bind": "bag.can_drop" },
        "on_press": { "action": "bag.drop" } }
    ]
  }
}
```

The game's Rust side:

```rust
// Both derive Reflect. BagItem { id: u32, icon: String, count: i32, selected: bool }
struct Bag { gold: i32, items: Vec<BagItem>, selected_name: String, can_drop: bool }

impl GamePlugin for Inventory {
    fn register_ui(&self, ui: &mut UiRegistry) {
        ui.model::<Bag>("bag");                    // the type gives the schema for checking
        ui.action::<PickArgs>("bag.select");       // PickArgs { id: u32 }
        ui.action::<()>("bag.drop");
    }
    fn ui_models(&self, cx: &UiCx, out: &mut UiModels) {
        out.set("bag", &self.build_bag(cx));       // client only, once per frame, read-only
    }
    fn ui_action(&self, action: &UiAction, cx: &mut UiActionCx) {
        // client only: "bag.select" remembers the selected id
    }
}
```

| Part of the example | Version 1? |
|---|---|
| Show items and gold | yes, if the server replicates them. One component is at most 512 bytes, and `is_relevant` must hide it from the other players |
| Select an item, see its name, move with the arrow keys | yes, local |
| **Drop, use, buy, craft** | **no: the server must decide, and clients cannot ask it yet (D5)** |

Until D5, the plugin sets `can_drop` to false, so the button is visible but disabled.

### 4.5 The shooter HUD is made the same way

The kit's HUD screen is a list of components with places. `fps.health_bar` and `fps.ammo` are files
in the shooter kit, built from `ui.bar`, `box` and `text`:

```json
{ "type": "box", "layout": "stack", "visible": { "bind": "hud.alive" }, "children": [
  { "type": "fps.health_bar", "place": { "anchor": "bottom_left", "offset": [16, 16] },
    "fraction": { "convert": "ratio",
                  "args": [ { "bind": "hud.health" }, { "bind": "hud.max_health" } ] },
    "value": { "bind": "hud.health" } },
  { "type": "fps.ammo", "place": { "anchor": "bottom_right", "offset": [16, 16] },
    "magazine": { "bind": "hud.ammo" }, "reserve": { "bind": "hud.reserve" } },
  { "type": "fps.damage_ring", "place": { "anchor": "center" },
    "hits": { "bind": "hud.damage_taken" } }
] }
```

`fps.damage_ring` is a custom Rust widget, and the file cannot tell the difference. A game keeps
this HUD, copies the file and changes it, or leaves the kit out.

### 4.6 The standard kit

| Piece | Made as | Why |
|---|---|---|
| `ui.button`, `ui.toggle`, `ui.bar`, `ui.panel` | component file | Box, text and `press` are enough |
| `ui.slider`, `ui.choice` (`< TAA >`) | component file | A `drag` box over a bar; two buttons and a text instead of a dropdown |
| `ui.setting`, `ui.key_row` | component file | They read the client's `settings` and `bindings` models |
| `scroll`, `list`, and later a text field | **Rust, in the core** | Clipping, scroll position, reuse of entries, cursor and IME need state |
| Radar, graph, ring | **custom Rust widget** | Shapes that boxes cannot draw |

`ui.setting` shows the idea. The client publishes `settings.audio.master` with `label`, `kind`,
`value`, `min` and `max`. The component shows a slider, toggle or choice by `kind` and sends
`settings.set`. The Rust handler checks the range, as `menu.rs:108-117` does now.

## 5. Architecture

### 5.1 Who owns what

| Crate | Gets | Linked by the server |
|---|---|---|
| `lg_ui` (new) | Core, components, standard kit files, layout, text, focus, widget trait, draw list | no |
| `lg_game` | `UiRegistry`, `UiModels`, `UiAction`: names, schemas and plain values only | yes, holds no UI code |
| `lg_fpskit` | Models `hud`, `match`, `feed`, and the HUD, scoreboard and kill feed **files** | yes, text and values only |
| `lg_fpskit_ui` (new, small) | The shooter kit's custom Rust widgets (a damage direction ring) | no |
| `lg_render`, `lg_platform` | A pass that draws plain triangles; text and IME events, later gamepads | no |
| `lg_client` | Connects them; publishes `settings`, `bindings`, `client`; owns the pause menu file | no |
| `lg_editor`, `apps/mcp` | Preview, inspector, tools | no |

**Why the shooter data can move to `lg_fpskit`.** It is headless and depends only on `lg_core`,
`lg_game`, `log` and `anyhow`; it would add `lg_reflect`, also headless. `CombatHud` and
`Scoreboard` stay in `lg_game`, because prediction and replication fill them. The kit turns them
into models through the same public hooks as any game. Its JSON is embedded, so a server binary
carries some unused text but no UI library. Its Rust widgets need `lg_ui`, hence the separate
`lg_fpskit_ui`.

`lg_ui` must not depend on `lg_render`, `lg_platform` or `lg_game`. Add `lg_ui`, `lg_fpskit_ui`,
`taffy`, `parley` and `swash` to the banned list in `headless_deps.rs`.

### 5.2 Custom Rust widgets

```rust
pub trait Widget: Default + 'static {          // the value itself is this widget's own state
    type Props: Reflect + Default;             // parameters: schema, ranges and docs for free
    fn measure(&self, props: &Self::Props, cx: &mut MeasureCx, room: Room) -> Vec2;
    fn draw(&self, props: &Self::Props, cx: &mut DrawCx);
    fn event(&mut self, _p: &Self::Props, _e: &UiEvent, _cx: &mut EventCx) -> Handled { Handled::No }
    fn focusable(&self, _props: &Self::Props) -> bool { false }
}
```

- `DrawCx` offers rectangles, rounded boxes, lines, triangles, images and text, clipped to the
  widget. `EventCx` can send an action or take focus. Neither reaches Vulkan or the world.
- A file uses it like a component: `{ "type": "radar", "range": 40 }`. So a component without slots
  can later be rewritten in Rust, or the other way round, without changing any screen. In version 1
  a custom widget has no children.

**Where the code lives.** Every game crate is linked into the server. A game project therefore puts
widgets in a module behind a feature:

```rust
#[cfg(feature = "ui")]
let game = game.with_widget::<Radar>("radar");
```

`Game` stores it type-erased, as it does for editor plugins (`crates/lg_game/src/project.rs:85-90`).
The facade gets a feature `ui` that re-exports `lg_ui`. In the game's `Cargo.toml`, both `client`
and `editor` switch it on, because the editor previews the same widgets.

Inside our own workspace this does not work: Cargo merges features, so the server would get the UI
too (`crates/lightgo/Cargo.toml:12-19`). Engine widgets live in a separate crate that only
`apps/client` and `apps/editor` use, as the example editor plugin does
(`docs/learn/25-editor-for-makers.md:150-154`).

**A missing widget** is not a broken file. The rest of the screen works. In development, a striped
box shows the name and the log says how to register it. In a packaged game the space stays empty.
`lightgo package` can start the built client with `--check-ui` to find unknown types; it does not
contain the game's code itself.

### 5.3 Building UI in Rust without files

```rust
let screen = ui::column().style("window")
    .child(ui::text_key("inv.title"))
    .child(ui::node("item_slot").set("item", ui::bind("bag.best")).on("on_pick", "bag.drop"));
game.with_screen("best_item", screen)            // behind the `ui` feature
```

The builder makes the same `Document` value as the JSON loader, so checks, limits, themes and
preview are the same, and `screen.to_json()` writes a file. JSON stays the main way in, because only
files can be edited by tools and reloaded.

### 5.4 The tree, reflection and undo

- **Widgets are not ECS entities (J).** Scene tools would list buttons among level pieces, and our
  ECS has no parent/child hierarchy. The tree is a `Vec` of nodes inside `lg_ui`.
- **`lg_reflect`** describes the properties of each block, widget, model and action. It cannot
  describe types that contain themselves (`crates/lg_reflect/src/schema.rs:12-13`), as a UI tree
  does. So `lg_ui` reads the nesting itself, and joins the schemas with a JSON Schema `$ref`.
- **Undo:** one command, `save_ui_file { path, text }`, remembers the old text, like `save_prefab`.
  The server links `lg_command`, so the host passes in the checking function.
- **Hot reload:** add `ChangeKind::Ui`. Today a `.ui.json` file would count as a scene
  (`crates/lg_game/src/hot_reload.rs:60`). Changing a component rebuilds every open screen that uses
  it. Focus, scroll and list state survive where the id path is unchanged. A broken file never
  removes the UI: the last good version stays, else the built-in one.

### 5.5 Layout, themes and text

- Sizes are in **UI units**: 1 unit is 1 pixel at 1080p. The scale is
  `window height / 1080 x user scale`, and may be fractional. Final edges snap to whole pixels.
  `place` pins a block to a corner, edge or the center. `"safe_width": "16:9"` helps on very wide
  screens.
- A **theme** has **tokens**, which are named values (`"accent": "#56B4E9"`), and **styles** that
  use them. States are fixed: `normal`, `hover`, `focus`, `pressed`, `disabled`. A `when` adds a
  style, and the later one wins. There are no CSS-like selectors, so a color is easy to trace.
- The game ships its fonts and system fonts stay off, so layout is the same on every machine. Glyphs
  go into an **atlas**: one texture holding many small images. The bitmap font stays for the perf
  overlay, and as a last resort.

### 5.6 Surfaces

A **surface** is a flat area that UI is laid out on. The core knows only this:

```rust
pub struct Surface {
    pub size: Vec2,                // in UI units
    pub pixels_per_unit: f32,      // text is drawn at this sharpness
    pub pointer: Option<Vec2>,     // where the player points, in UI units
    pub accepts_input: bool,
}
```

Each surface gives one draw list. *Where* it is shown is decided outside the core, by `lg_client`
and `lg_render`. This is the plan; only the first column is built now:

| | Screen (now) | Name tag (later) | Panel in the world (later) |
|---|---|---|---|
| Size | Window | Fixed size around a projected point | Meters x pixels per meter |
| Pointer | Mouse | None | Ray from the camera hits the rectangle, if nothing is in front and it is in reach |
| Hidden by walls | Never | A line-of-sight ray on the CPU, then fade | Like any object |
| Drawn | After upscaling, full resolution | After upscaling, in the screen pass, full resolution | First into a texture, used as a material in the ray traced scene; softened by TAA and upscaling |

- **Why a panel is a texture (J).** Then walls cover it and mirrors show it without special cases.
  Epic does the same: world widgets are drawn [to a render
  target](https://dev.epicgames.com/documentation/en-us/unreal-engine/API/Runtime/UMG/UWidgetComponent)
  and that is shown in the world. The price: exposure changes its colors, and moving content has no
  motion vectors, so fast text may ghost. Panels suit signs and shop screens, not small text.
- A panel can also be drawn "always on top", after upscaling: sharp, but never covered. Roblox has
  such a switch. Only one surface has focus. The cost now is one struct, and a list of targets with
  one entry.

### 5.7 The Vulkan path

The place in the frame does not change (`crates/lg_render/src/renderer.rs:1504-1572`):

```text
trace -> denoise -> composite + tone map -> AA / upscale / sharpen -> copy to window image
      -> [ UI pass ] -> old overlay (perf, labels) -> egui (editor) -> present
```

After tone mapping, white stays white. After upscaling, text has full resolution. After TAA, text
does not smear. The pass is one pipeline: textured, colored triangles with premultiplied alpha and
one clip rectangle per draw. `crates/lg_render/src/egui_pass.rs` is the model: it already uploads
textures at run time and frees them only when the GPU is done.

**Cost.** Not measured. It depends on the number of draws, the pixels under see-through panels, and
new glyphs per frame. M1 adds a GPU timer label `ui`; the overlay has none. Blending is in linear
light, so dark see-through panels look weaker than in a paint program
(`docs/learn/08-overlay-and-hud.md`, section 5).

## 6. Data flow and security

### 6.1 Models and actions

| Model | Published by | Examples |
|---|---|---|
| `hud`, `match`, `feed` | `lg_fpskit`, from `CombatHud` and `Scoreboard` | `hud.ammo`, `match.players` |
| `me`, `world` | `lg_game`: replicated components on your player, or that exist once | `me.Flags.captures` |
| `settings`, `bindings`, `client` | `lg_client` | `settings.audio.master`, `client.fps` |
| anything else | the game's plugins | `bag.items`, `shop.offers` |

To the core these are all the same. Two plugins that register one name are an error at start.

- **It does not touch prediction.** `CombatHud` is the finished result with predicted ammo. The UI
  gets copies, and no `&mut` access to the session.
- **`Reflect` is needed** on every model type. `CombatHud`, `MatchState`, `PlayerInfo` and
  `PlayerScore` lack it today (`crates/lg_game/src/rules.rs:123-171`). For `me` and `world`, a game
  component derives both `Reflect` and `Replicate`.
- **Actions** have a name and typed arguments, both checked when the file loads. The client handles
  `ui.open`, `ui.close`, `game.resume`, `game.quit` and `settings.*`. The rest go to the plugin that
  registered them. Handlers may change presentation state only, like `GamePlugin::update` today.

### 6.2 How changes are noticed: compare, do not notify

Each frame the client builds the models, and the UI compares the values that some open screen binds.
Only blocks with a changed value are updated, and layout runs only if a size, text or list changed.
The other way is **notification**: the code that changes a value tells the UI. Unreal's viewmodels
do that. I choose comparison:

1. **Notification would reach into the simulation.** Health changes in prediction code, which must
   not know the UI. Our ECS has no change tracking to help (`crates/lg_ecs/src/column.rs:10`).
2. **Prediction rewrites values.** The client replays ticks after a correction. A notification would
   fire for steps nobody should see. A comparison sees only the final value.
3. **A forgotten notification is a silent bug:** old numbers on screen. A comparison cannot forget.
   Slate's page gives similar advice about the structure of a UI: "When UI structure is changing,
   prefer polling to notification."

The price is work every frame, and Slate's page admits that polling is sometimes too slow. So a
large model can pass a revision number: `out.set_if_changed("shop", self.revision, || build())`.
Same number, no work. A model that no open screen uses is not built at all.

**Events are not values.** "You hit someone" is a list of recent entries with an id and an age, as
`CombatHud` has now. A list's `key` ties an entry to its blocks, so focus stays when rows move.

### 6.3 Converters

A binding can pass through one named function:
`{ "bind": "match.seconds_left", "convert": "mm_ss" }`, or with several inputs,
`{ "convert": "ratio", "args": [ ... ] }`. Built in: `ratio`, `percent`, `fixed` (decimals),
`mm_ss`, `not`. A game registers its own in Rust, as a function from values to a value. Converters
cannot be nested, and `if` compares one binding with one value (`eq`, `ne`, `lt`, `le`, `gt`, `ge`).
That line stops JSON from slowly becoming a programming language. Anything smarter is a new field in
the model.

### 6.4 A hostile server or player

| Attack | Defense |
|---|---|
| Text that looks like a binding or key | Network text is only ever a *value*. It is never parsed, never a key, a format string or a type name. Arguments are inserted once. |
| Very long text | Decoders limit bytes (32 for a weapon name, 512 for a replicated component). The UI also cuts by characters and by width. |
| Control characters, direction overrides, stacks of accents | Removed or limited before layout. Names are wrapped in Unicode isolates (FSI and PDI), made for text of unknown direction ([UAX #9](https://www.unicode.org/reports/tr9/)). |
| Thousands of entries, each a deep component | `list` needs a `max`. The limit of 4096 blocks counts *after* expansion, so lists in components in lists cannot multiply past it. |
| A huge model, from a server or a game bug | At most 10 000 values and 1024 characters per string in one model. Above that, the last good value stays and one error is logged. |
| An image name from the server | Looked up in the game's own images, never opened as a path. Unknown names show a placeholder. |
| Endless new glyphs; NaN, infinite or huge numbers | Fixed atlas size and a limit per frame, extra ones wait. Fractions clamp to 0..1, bad sizes count as 0, bad numbers show as `-`. |
| A name that imitates "You" or a server message that imitates our UI | "Me" is decided by id. Server text appears only in a labeled box: `Server says: "..."`. Look-alike letters are *not* solved. |
| A server that sends UI files | Not possible. Files come only from the installed game. |

Today the refusal reason goes into the window title (`net_game.rs:381-386`). Local files have limits
too, because an LLM can write a bad one by accident. A custom widget is trusted Rust code: it gets
clipping and cleaned text, but it can still be slow or panic.

**If D5 is accepted,** the server must check every request: known name, size limit, rate limit, then
the rules (does this player have the gold?).
[Roblox](https://create.roblox.com/docs/scripting/security/client-server-boundary) says it plainly:
"Every piece of data sent from a client must be validated by the server before it's used." A
disabled button is a hint for the player, never a protection.

## 7. Input

### 7.1 Screens form a stack

The topmost screen that wants input gets it, as in Unreal's
[CommonUI](https://dev.epicgames.com/documentation/en-us/unreal-engine/input-fundamentals-for-commonui-in-unreal-engine).
`"input": "game"` keeps the cursor captured and the game playing (HUD, scoreboard). `"menu"` frees
the cursor and stops game input (pause, inventory). `"both"` is planned: free cursor while walking.
A plugin or a button opens a screen with `ui.open`. The shooter kit opens its HUD when play starts,
and the scoreboard while Tab is held.

### 7.2 Who gets an event

1. `InputState` sees **every** event, always. Otherwise a key released in a menu stays "held".
2. A block that is capturing (a drag, a key binding row) gets the event first.
3. Then the topmost screen: focused block first, then its parents. Custom widgets use the same path.
4. If nobody used it and the screen allows it, the game gets it.

Two rules generalize today's fixes. **Everything held when a menu closes is ignored until
released.** This replaces `hold_fire` and fixes the Space jump. And mouse movement gathered while
the cursor was free is dropped.

### 7.3 Focus

**Focus** is the block that Enter or the gamepad's A button would press.

- Arrows, D-pad and stick move to the nearest block in that direction, using the layout rectangles.
  So a grid of components needs no setup. A file can override it: `"nav": { "down": "quit" }`.
- A menu always has a focused block. Godot needs an explicit
  [`grab_focus()`](https://docs.godotengine.org/en/stable/tutorials/ui/gui_navigation.html); ours is
  automatic. If the focused block disappears, focus moves to the nearest one left.
- Moving the mouse hides the focus ring; a key shows it again. Scroll areas follow the focus.

### 7.4 Later: gamepad and text entry

**Gamepad.** [`gilrs`](https://crates.io/crates/gilrs) 0.11 supports Linux and Windows. On Linux it
needs `pkg-config` and libudev to build ([README](https://gitlab.com/gilrs-project/gilrs)); CI does
not install libudev today (`.github/workflows/ci.yml:102-103`). **Text entry** needs an **IME**, the
system tool for typing Chinese, Japanese and Korean. winit reports IME events only after
[`set_ime_allowed`](https://docs.rs/winit/0.30.13/winit/window/struct.Window.html), and on X11 this
changes how dead keys work. So it is on only while a text field has focus.

### 7.5 Task 7: key bindings before the framework

Built as described here: `lg_engine::bindings`, [docs/learn/33](../learn/33-key-bindings.md).
Different from the text below: all of F1-F12, the arrows, Enter and Backspace are refused, too.

Movement, combat and weapon keys become rebindable in the pause menu; menu keys and F-keys stay
fixed. This needs nothing from the framework, which later replaces only the drawing:

1. **One table of actions, as data.** Each entry has a stable `id` that is saved in the file
   (`"reload"`), a label, a category (movement, combat, weapons) and its default inputs. An input is
   a key or mouse button, stored by our own stable names (`"KeyR"`, `"MouseLeft"`). Do not save
   winit's debug output; a winit update could change it. Leave room for gamepad buttons, and use
   string ids, not a closed enum: a game will add its own entries, such as "open inventory".
2. **Pure logic, no window.** Functions for: is this action down, find conflicts, assign, reset one,
   reset all. Put them in `lg_engine`, which already holds `FrameInput`. The client and the editor
   each have their own `frame_input` (`lib.rs:969`, `crates/lg_editor/src/lib.rs:943`). Both should
   call one shared function that takes a closure "is this input down?". Then `lg_engine` never sees
   winit, and the editor's Play mode follows the same bindings.
3. **Its own top-level section in the settings file,** as in the example below.
4. **A capture state.** After "press a key", the next key or mouse button goes only to the capture
   and must not also move the menu. Escape cancels. Escape, F3-F8 and Tab are refused with a
   message, because they stay fixed. (Tab is not in the task text; I suggest fixed.)
5. **Conflicts are visible (J).** Assigning a used key moves it. The other action becomes unbound
   and its row is highlighted.
6. **`hold_fire` must follow the binding.** It checks the left mouse button by name
   (`lib.rs:495-511`). Use the general rule from 7.2.
7. **Weapon slots 1 to 7.** The wire already carries 3 bits (`crates/lg_engine/src/input.rs:18`), so
   no protocol change is needed. The comment on `FrameInput::weapon_slot` still says 1 to 3.

```json
{ "input": { "sensitivity": 0.044, "fov": 70 },
  "bindings": { "reload": ["KeyF"], "crouch": ["ControlLeft", "KeyC"] } }
```

- It must be top level. `Input::to_section` writes only `sensitivity` and `fov` (`settings.rs:340`),
  so a list inside `input` would be erased by the next mouse change.
- Store only actions the player changed. An empty list means "unbound on purpose". Keep unknown
  action names when saving: they may belong to a newer version.
- Default keys belong in the action table, not in a packaged `settings.json`. `merge_settings`
  replaces whole sections (`settings.rs:214-217`), so one changed key would hide every default.
- The editor cannot use `lg_client`'s settings code today. Move the small file functions (path,
  merge, save section) to `lg_core`, which already has `serde_json`.

Known limit: names are physical positions, so an AZERTY player sees `W` for the key printed `Z`.
Later the client publishes this table as the `bindings` model, `ui.key_row` shows a row, and
`bindings.capture` starts the capture state. Only the rows in `menu.rs` are deleted.

## 8. Accessibility and languages

- **UI scale:** 75% to 200%. Microsoft's guideline asks for text that can grow to
  [200%](https://docs.xbox.com/build/game-principles/accessibility/xag-deep-dives/xag-101-text-display),
  with a minimum of 18 px at 1080p on PC. Our small labels are 16 px today. The default theme starts
  at 18, and smaller text gives a warning.
- **Contrast:** at least
  [4.5:1](https://learn.microsoft.com/en-us/gaming/accessibility/xbox-accessibility-guidelines/102)
  for normal text, 7:1 in a high contrast theme. A test computes this for the default theme. HUD
  text over the 3D image needs a panel or outline.
- **Team colors** come from the Okabe-Ito palette, chosen for color-blind viewers: `#E69F00`,
  `#56B4E9`, `#009E73`, `#CC79A7`. All have at least 5:1 on a dark `#101418` panel (computed). Teams
  also show a number, never color alone.
- **Strings:** one JSON file per language. A missing key falls back to English, then shows the key
  itself. Arguments have names (`{hp}`), so translators can reorder them. Kits bring their own
  strings, and a game can override them. Plural rules are left out
  ([`fluent`](https://crates.io/crates/fluent) is the known solution). `LIGHTGO_LANG=pseudo` makes
  every string longer, with accents, to find fixed widths and forgotten strings without a
  translator.

## 9. Editor and MCP

**Editor.** A UI tab lists screens and components with their errors. The preview uses the real UI
pass at any size, scale, language and theme. Without a match there is no data, so a screen can have
sample files such as `ui/samples/inventory.full.json`. A component is previewed alone, with its
parameters as editable fields from the same schema. Play mode shows the game's real HUD; `hud_lines`
is deleted.

| MCP tool | Does |
|---|---|
| `list_ui` | Screens, components (with parameters and slots), custom widgets, styles, errors |
| `get_ui_file` / `set_ui_file` | Content, schema and notes / check the whole file, then write. Undoable |
| `list_ui_data` | Every model path with its type, every action with its arguments, every converter |
| `preview_ui` | A picture at a chosen size, language and sample |
| `check_ui` | Cut text, low contrast, missing strings, unreachable buttons, components near a limit |

This follows `get_game_data` and `set_game_data` (`apps/mcp/src/game_data.rs:120-175`). **One
limit:** `lightgo-mcp` is its own program and does not contain the game's Rust code. A running game
or editor can list the game's models, actions and custom widgets. Offline, the tool checks only
structure, blocks and components, and says which names it could not check.

## 10. Moving over

Each step leaves a working game. `LIGHTGO_UI=new` shows the kit's HUD instead of the old one, whose
code stays. Once you accept it, it is the default and `LIGHTGO_UI=old` is the way back (M5). The
pause menu is the riskiest move, because of input and settings (M8). The old code goes last (M10).

**What stays:** egui in the editor; the perf overlay (F3) and render mode labels on `Overlay`,
because a debugging tool should not depend on what it may need to debug.

**Packaging:** collect everything under `ui/`, with all of `ui/images/`, because data may name an
image. `ttf` and `otf` are unknown today (`crates/lg_package/src/assets.rs:39-41`); until then use
`extra_files`. Font licenses must reach `THIRD_PARTY_LICENSES.txt`.

## 11. Milestones

Each can be merged alone, is useful alone, and passes the normal merge gate. No time estimates.
**The guard against overbuilding:** every core feature names the real screen that uses it. If that
screen is dropped, so is the feature.

**M1. Text on screen.** `lg_ui` with only fonts, shaping and atlas; the UI pass with one surface.
- *Done when:* a debug switch shows Latin, Cyrillic, Arabic and Japanese text at 1080p and 4K, sharp
  and correct to your eye (the last two with fonts from your machine, not shipped). A server's
  refusal reason appears on screen, cleaned. The `ui` GPU time shows in F3. The license check has no
  new exceptions.
- *Tests:* glyph positions for fixed strings; atlas eviction; missing font; hostile strings.
- *Stop and rethink if* parley 0.13 does not build on Rust 1.93, or adds more to the binary than you
  accept. Plan B is `swash` with Latin and Cyrillic only. D2 becomes final here.

**M2. The core.** `box`, `text`, `image`, `list`; layout, theme, strings; models, bindings,
converters; the Rust builder.
- *Done when:* a scoreboard, written once in JSON and once in Rust, gives the same draw list. With
  `LIGHTGO_UI_PREVIEW=file` the client draws any UI file with a file of sample values.
- *Tests:* rectangles at three resolutions; a fuzz target for the file loader and the text cleaner.

**M3. Components.** Parameters, slots, scope, versions; `ui.bar` and `ui.panel`.
- *Done when:* the preview draws the inventory from 4.4, and `item_slot` also shows a shop offer.
- *Tests:* scope, types, cycles, name conflicts, all limits. Error messages are compared as text,
  because LLMs depend on them.

**M4. Game data and custom widgets, in the running client.** `register_ui`, `ui_models`,
`with_widget`, the `ui` feature, the placeholder box.
- *Done when:* a new project shows its own replicated value and its own Rust widget, with no engine
  change. This is the first milestone a game maker can use.
- *Tests:* the server links no UI crate; a missing widget; two plugins with one name; a huge model.

**M5. The shooter HUD, in the kit, behind a switch.** Models `hud` and `feed`; the damage ring.
- *Done when:* everything on today's HUD is there, plus reload progress and damage direction, and
  you accept the screenshots.
- *Tests:* game states to visible blocks; a weapon named `You`; no shooter word inside `lg_ui`.

**M6. Scoreboard and match line.** Models `match`, `me` and `world`.
- *Done when:* the arena adds a column from its own replicated component, with no engine change.
- *Tests:* 0, 1 and 64 rows; the longest names; a player leaving while shown.

**M7. Hot reload, MCP files, packaging.**
- *Done when:* an LLM changes a component in a running game, sees a picture and undoes it. A
  packaged game shows its own HUD and font.
- *Tests:* a broken file keeps the last good UI; the package contains UI files and font licenses.

**M8. Menus.** Screen stack, `press`, `drag`, `scroll`, focus, actions; the rest of the standard
kit; `replaces`, used by the arena to restyle its buttons; widget `event`.
- *Done when:* the pause menu is a file with all of today's rows and task 7's bindings. The
  inventory can be opened and browsed with keyboard and mouse.
- *Tests:* port the existing menu tests; reach every control by arrows only; held keys do not leak.

**M9. Editor preview.** UI tab, preview, samples, inspector; Play mode uses the real HUD.
- *Done when:* you can change a component in the editor without a text editor, and undo it.

**M10. Remove the old code.** Old HUD, menu and `hud_lines` deleted; learn page, LLM page, template.
- *Done when:* a search finds no player-facing text in `lg_client` code, only in its UI files.

**Later, each only when a real screen needs it:** actions to the server, name tags, world panels,
gamepad, text entry, popups, `drop`. You can stop after M4 (games have their own passive UI) or M7
(they also own the shooter HUD).

## 12. Risks and decisions

### 12.1 Risks

| Risk | What we do |
|---|---|
| Overbuilding: a general core before any real screen | The guard in section 11. M3 and M4 have a fixed end: the inventory test and the template |
| The kit gets secret shortcuts, so the core is not really general | The kit uses only public hooks. The search test in M5 |
| Parley changes its API between releases, and 0.13 needs `parlance` 0.1.1 (0.1.2 needs Rust 1.96) | Only one module uses parley types. The lock file pins both |
| The format is wrong and games depend on it | Migrations from day one. Called unstable until M8 |

### 12.2 Decided (owner, 2026-12-24)

- **D1. Our own framework, and a general one,** built on the five ideas in the summary.
- **D2. Yes to `taffy`, `parley` and `swash`** with full Unicode text, to be confirmed after the
  text test in M1.
- **D3. Yes to a default font under the OFL,** with its notice shipped. I suggest Noto Sans (Latin,
  Cyrillic, Greek). `deny.toml` checks crates, not font files, so the package test covers the
  notice.

### 12.3 Still open

- **D4. JSON, or a nicer syntax of our own?** Recommend: JSON, more than before. Components make
  files shorter, and tools and LLMs work at once. A custom syntax reads better, but needs a parser,
  editor support and docs.
- **D5. May UI actions reach the server (buy, use, drop, team choice)?** Recommend: yes, as a
  separate design started after M4, so it can follow M8. This is stronger than in the first version:
  without it, an inventory or shop can only be looked at. It changes the protocol.
- **D6. Player names?** Recommend: yes, as its own task before M6. The protocol has only an id today
  (`crates/lg_game/src/rules.rs:123-127`). It needs a wire change, length and character rules, and a
  place to type the name (`text_edit`, or the settings file at first). Name tags need it too.
- **D7. Gamepad: menus only, or playing too?** Recommend: menus first, after M8. Playing needs aim
  assist and fairness decisions. Both add libudev to the Linux build.
- **D8. Update Rust past 1.93 for this?** Recommend: no. Use parley 0.13. Updating gives parley 0.14
  and a newer egui, but mixes two risky changes.
- **D9 (new). Does a new project start with the shooter kit's UI?** Recommend: yes, as a visible
  line in the template's `main.rs`, `.with_plugin(ShooterUi)`, because arena shooters are the
  reference genre. Without it a game has only the pause menu. A second, non-shooter template would
  show the generality better, but must be maintained.
- **D10 (new). Which world surface first: name tags or panels?** Recommend: name tags, after D6.
  They are cheap, stay sharp and suit shooters. Panels need work in the ray tracing materials;
  choose them first if a game with shop screens or terminals comes earlier.

## 13. What I could not verify

- That `parley` 0.13 and `swash` build on Rust 1.93, pass `cargo deny` and look good, and how much
  they add to the binary. I read their published metadata only.
- Any time or memory cost, including the comparison of models each frame.
- That the Rust sketches compile as written, and that Space on Resume makes the player jump.
- How a UI texture looks in our ray traced scene with TAA (5.6). The ghosting is my expectation.
- The Okabe-Ito colors come from [a secondary source](https://siegal.bio.nyu.edu/color-palette/).
  Other engines were read about, not tried. Crate versions are from 2026-12-24.
