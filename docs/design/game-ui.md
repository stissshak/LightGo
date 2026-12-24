# Game UI framework: design

Status: proposal, 2026-12-24. Nothing here is built. Written against `main` at `009b0ab`; line
numbers are from that commit. Bare `lib.rs`, `hud.rs`, `menu.rs`, `settings.rs` and `net_game.rs`
mean the files in `crates/lg_client/src/`.

How to read the claims:

- A statement with a `file:line` or a link is a **fact** I checked there.
- **(J)** marks my judgment. You can disagree without anything being "wrong".
- **(?)** marks something I could not verify. Section 13 collects them.
- Nothing was compiled or measured for this document, so it has no speed numbers.

## Summary (one page)

**The problem.** The HUD, scoreboard and pause menu are Rust code inside `lg_client`. A game made
with LightGo cannot move, restyle, translate or extend them. The editor's Play mode draws a
different HUD from the game. Text is ASCII only.

**The recommendation (J).** Build a small UI framework of our own, where a screen is a *data file*:

- A screen is a tree of widgets in JSON: `ui/hud.ui.json`, `ui/scoreboard.ui.json`,
  `ui/pause.ui.json`. Colors and sizes live in `ui/theme.json`, words in `ui/strings/en.json`.
- Widgets show game values through **bindings**: `{"bind": "hud.ammo"}` means "show this value, and
  update when it changes". Bindings can only read.
- Buttons send **actions**: `{"action": "game.resume"}`. An action is a name from a fixed list,
  never code.
- We write the tree, bindings, focus and drawing. We do *not* write layout or text shaping: `taffy`
  does flexbox layout and `parley` + `swash` do text.
- egui stays in the editor. It does not enter shipped games.

**Why data files.** They are the one form that a maker, the editor, hot reload, undo and an LLM over
MCP can all edit and check. Weapons, game modes, scenes and prefabs already work this way. They also
solve a real constraint: every game crate is linked into the headless server, so UI written as Rust
code would pull UI libraries into the server unless every game gates it off.

**The shape.**

```text
 lg_game (headless)        lg_ui (new, headless)              lg_render (Vulkan)
 +----------------+  view  +-------------------------------+  +------------------+
 | CombatHud      | =====> | documents -> tree -> layout   |  | UI pass: one     |
 | Scoreboard     | values | bindings, focus, text, themes |=>| pipeline, atlas, |
 | game components|        | OUT: draw list + actions      |  | scissor rects    |
 +----------------+        +-------------------------------+  +------------------+
        ^                              |  actions (names)
        +------- lg_client: runs the allowed action <-----+
```

**The riskiest unknown** is text: whether `parley` 0.13 and `swash` build on our pinned Rust 1.93
and look good through our Vulkan path. So milestone 1 tests only that.

**What you must decide** (section 12): own framework or egui; the text dependencies; the default
font and its license; whether UI may ever send messages to the server; whether players get names.
The last two change the network protocol.

**Task 7 (key bindings) can start before any of this.** Section 7.5 says what to build so the
framework can take it over. The main trap: store bindings in their own top-level `bindings` section,
because saving mouse options rewrites the whole `input` section.

## 1. What exists today

### 1.1 The pieces

| Piece | Where | What it does |
|---|---|---|
| HUD data | `crates/lg_game/src/hud.rs:44-77` (`CombatHud`) | Health, ammo, armor, kill feed, hit markers. The roadmap's "HudData". |
| HUD drawing | `hud.rs:191-238` | Fixed order, positions and colors. |
| Data to HUD | `net_game.rs:205-261` | Turns `CombatHud` into strings such as `Player 3 [rifle] You`. |
| Scoreboard | `crates/lg_game/src/rules.rs:821-887` | Builds finished English text lines, padded for a monospace font. |
| Pause menu | `menu.rs` | Two pages, 3 + 10 rows, in Rust enums (`:41-45`, `:61-72`). |
| Settings file | `settings.rs:251-266` | Saves one top-level section at a time. |
| Drawing | `crates/lg_render/src/overlay.rs`, `font.rs` | Rectangles, lines, an 8x8 bitmap font. |
| Editor Play HUD | `crates/lg_editor/src/play.rs:224-266` | A second, separate HUD made of egui labels. |

The overlay is drawn after tone mapping, anti-aliasing and upscaling, straight into the window's
image (`crates/lg_render/src/renderer.rs:1504-1555`). That order is right and stays.

### 1.2 What a game cannot do

1. **Change the look or layout.** No hook exists. The docs say so:
   `crates/lg_game/src/project.rs:46-48` and `docs/learn/24-gameplay-framework.md` section 7.
2. **Show its own values.** A game can replicate its own component to clients, but nothing can draw
   it on the HUD.
3. **Show data we already have.** `fill_hud` drops reload progress, magazine size, owned weapons,
   damage direction, and whether a hit was a kill or a headshot.
4. **Use another language.** Characters outside ASCII become `?`
   (`crates/lg_render/src/overlay.rs:267`), and words such as `RELOADING` are in the code
   (`hud.rs:376`).
5. **Scale smoothly.** The scale is a whole number: `height / 540`, at least 1 (`hud.rs:185-187`).
   There is no user setting.
6. **Use a gamepad.** `lg_platform` has no gamepad, text or IME input
   (`crates/lg_platform/src/input.rs:37`).

### 1.3 Two weaknesses to remove on the way

- **The HUD finds "you" by searching text.** The kill feed highlights a line that contains `You`
  (`hud.rs:415`); the scoreboard highlights a line that contains `*` (`hud.rs:441`). Weapon names
  come from the server, so a weapon called `You` already highlights every line about it. With player
  names it would get worse. The new UI compares player ids.
- **A held key can leak out of the menu.** After the menu closes, only the left mouse button is
  ignored until released (`lib.rs:495-497`, `577-583`). Space also activates menu rows
  (`lib.rs:894`), so choosing Resume with Space should make the player jump one frame later. I read
  this in the code; I did not run it **(?)**.

### 1.4 Ideas in today's code worth keeping

One layout serves both drawing and mouse hits (`menu.rs:862-921`), so they cannot disagree. The menu
is a pure state machine, tested without a window (`menu.rs:298-318`). A click is press and release on
the same thing. A resting mouse does not steal the selection from the arrow keys.

## 2. Goals and non-goals

**Goals**

1. A game changes its HUD, scoreboard and menus without touching engine code.
2. A small change (move, recolor, reword) needs no Rust and no restart.
3. An LLM can do the same through MCP, with a schema and useful errors.
4. The same UI appears in the game, in editor Play mode and in a preview.
5. Nothing a server sends can crash the UI, or pass as the game's own UI.
6. Mouse and keyboard reach every control. A gamepad uses the same path once it is added.
7. The simulation and the server do not know the UI exists.

**Non-goals for the first version (J)**

- No HTML, CSS or JavaScript, and no scripting language in UI files.
- No replacement for egui in the editor.
- No UI inside the 3D world, no name tags above players, no 3D models or blur in menus.
- No server browser, chat or store. The framework should allow them later.
- No screen reader support. The tree stores roles and labels, so
  [`accesskit`](https://crates.io/crates/accesskit) could be connected later.
- No drag-and-drop visual designer. The editor gets a preview and an inspector.

## 3. Three ways to build it

A term first. **Immediate mode** means code describes the whole UI again every frame (`if
ui.button("Quit").clicked()`). **Retained mode** means the UI is a stored tree, and only changes are
applied. The roadmap asks for retained (`docs/ROADMAP.md:34`).

### 3.1 The options

**A. egui with a theme.** We already use egui 0.35 in the editor, with a Vulkan pass.

- For: least new code. Text input, IME and scrolling exist.
- Against: a screen is Rust code, so the editor, undo and an LLM cannot edit it as data. We could
  put our own data format on top, but then we build most of option B anyway.
- Against: a game's UI code lives in the game crate, which the server links. The server test forbids
  egui (`apps/server/tests/headless_deps.rs:44-59`), so every game needs a feature gate around its
  UI.
- Against: egui looks like a tool. It can be themed, but a game HUD fights the defaults (J).

**B. Our own tree in data files, with libraries for the hard parts.** Recommended.

- For: matches how weapons, modes, scenes and prefabs already work. Validation, schema, undo, hot
  reload and MCP follow the same patterns.
- For: small and under our control. The server stays clean, because a game only names files.
- Against: the most code of our own: tree, bindings, focus, widgets, renderer pass.
- Against: we own the bugs, and the file format becomes a promise to makers.
- Against: a fixed widget set. An unusual HUD needs new widgets in Rust.

**C. An existing retained library.**

| Library | Good | Blocking problem for us |
|---|---|---|
| [RmlUi](https://github.com/mikke89/RmlUi) (C++) | Mature, HTML/CSS-like files, data bindings, a Vulkan backend, MIT | C++ and FreeType in every game build, an `unsafe` wrapper we must write (no `rmlui` crate on crates.io) |
| [Slint](https://github.com/slint-ui/slint/blob/master/LICENSE.md) 1.19 | Real designer tools, own UI language | License is GPL, "royalty-free" or paid, none on our allow list; needs Rust 1.95, we pin 1.93 |
| [bevy_ui](https://crates.io/crates/bevy_ui) 0.20 | Game-focused, Rust | Needs Bevy's ECS and asset system |

### 3.2 Recommendation

**Option B (J).** The deciding reason is not looks. LightGo's promise is that makers and LLMs build
games through checked data, and only B keeps that promise for UI.

It is affordable only because we borrow the two hard parts:

| Need | Crate | License / minimum Rust | Note |
|---|---|---|---|
| Layout | [`taffy`](https://crates.io/crates/taffy) 0.17 | MIT / 1.85 | Flexbox and grid; also used by bevy_ui |
| Text layout | [`parley`](https://crates.io/crates/parley) **0.13** | Apache-2.0 or MIT / 1.88 | 0.14 needs Rust 1.96, too new for us |
| Glyph pixels | [`swash`](https://crates.io/crates/swash) 0.2.11 | Apache-2.0 or MIT | Turns a glyph outline into pixels |

The workspace says it builds with Rust 1.87. `lg_ui`, and so the client, would need 1.88. The pinned
toolchain is newer, so this changes a line in `Cargo.toml`, not your setup.

Why not `cosmic-text`, the other common choice? Its released version depends on `ttf-parser`, which
is marked
[unmaintained](https://github.com/rustsec/advisory-db/blob/main/crates/ttf-parser/RUSTSEC-2026-0192.md),
and our `deny.toml` rejects unmaintained crates. Bevy also moved [to
parley](https://bevy.org/news/bevy-0-19/) in 0.19.

## 4. What a maker writes

These examples show the intended feel. Names may change while building.

### 4.1 Project files

```text
my_game/ui/
  hud.ui.json          always visible while playing
  scoreboard.ui.json   while Tab is held, and after the match
  pause.ui.json        Escape
  theme.json           colors, sizes, fonts, named styles
  strings/en.json      every word the player sees
  fonts/  images/
```

A missing file means "use the engine's default screen", which is built into the client. A new game
has a full UI on day one, and replaces one file at a time.

### 4.2 Health and ammo HUD

```json
{
  "format": "lightgo.ui", "format_version": 1, "screen": { "input": "game" },
  "root": {
    "type": "stack",
    "children": [
      {
        "type": "column", "style": "hud_panel", "visible": { "bind": "hud.alive" },
        "place": { "anchor": "bottom_left", "offset": [16, 16] },
        "children": [
          { "type": "bar", "style": "health_bar",
            "value": { "bind": "hud.health" }, "max": { "bind": "hud.max_health" },
            "when": [ { "if": { "bind": "hud.health", "le": 25 }, "style": "health_low" } ] },
          { "type": "text",
            "text": { "key": "hud.health", "args": { "hp": { "bind": "hud.health" } } } }
        ]
      },
      {
        "type": "row", "style": "hud_panel",
        "place": { "anchor": "bottom_right", "offset": [16, 16] },
        "children": [
          { "type": "text", "style": "ammo_big",
            "text": { "key": "hud.ammo", "args": {
              "mag": { "bind": "hud.ammo" }, "reserve": { "bind": "hud.reserve" } } },
            "when": [ { "if": { "bind": "hud.ammo", "le": 5 }, "style": "ammo_low" } ] },
          { "type": "text", "text": { "key": "hud.reloading" },
            "visible": { "bind": "hud.reloading" } }
        ]
      }
    ]
  }
}
```

With `ui/strings/en.json`:

```json
{ "hud.health": "{hp} HP", "hud.ammo": "{mag} / {reserve}", "hud.reloading": "RELOADING" }
```

Three rules keep this simple and safe:

- **No expressions.** A condition compares one binding with one value (`eq`, `ne`, `lt`, `le`, `gt`,
  `ge`). Anything smarter is computed in Rust and exposed as a new value.
- **Bindings are checked when the file loads.** A typo gives an error with a suggestion, like
  `lg_reflect` already does for field paths: `unknown value "hud.amo"; did you mean "hud.ammo"?`
- **Text needs a string key.** For a quick test, `"text": { "raw": "Hello" }` works and logs a
  warning.

### 4.3 Scoreboard

```json
{
  "format": "lightgo.ui", "format_version": 1, "screen": { "input": "game" },
  "root": {
    "type": "column", "style": "board", "place": { "anchor": "center" },
    "children": [
      { "type": "text", "style": "title", "text": { "bind": "match.mode" } },
      { "type": "list", "items": { "bind": "match.players" }, "as": "row", "max": 32,
        "columns": ["2fr", "1fr", "1fr", "1fr"],
        "template": {
          "type": "row",
          "when": [ { "if": { "bind": "row.is_me", "eq": true }, "style": "my_row" } ],
          "children": [
            { "type": "text", "text": { "bind": "row.name" }, "overflow": "ellipsis" },
            { "type": "text", "text": { "bind": "row.score" } },
            { "type": "text", "text": { "bind": "row.kills" } },
            { "type": "text", "text": { "bind": "row.deaths" } }
          ]
        } }
    ]
  }
}
```

`row.is_me` is computed from the player id, never from the name. A game that replicates its own
`Flags` component on players can add a column with `row.Flags.captures` (section 6.1).

### 4.4 Pause menu with settings

```json
{
  "format": "lightgo.ui", "format_version": 1,
  "screen": { "input": "menu", "back": { "action": "screen.close" }, "focus": "resume" },
  "root": {
    "type": "column", "style": "menu", "place": { "anchor": "center" },
    "children": [
      { "type": "button", "id": "resume", "text": { "key": "menu.resume" },
        "on_press": { "action": "game.resume" } },
      { "type": "setting", "setting": "audio.master" },
      { "type": "setting", "setting": "input.sensitivity" },
      { "type": "setting", "setting": "graphics.preset" },
      { "type": "key_bindings", "category": "combat" },
      { "type": "button", "text": { "key": "menu.quit" }, "on_press": { "action": "game.quit" } }
    ]
  }
}
```

`setting` is the important widget. The file says *which* setting; a Rust table knows its kind,
range, step and how to apply and save it. The UI file cannot invent a setting or go out of range.
That table is today's `SettingRow::slider` (`menu.rs:108-117`), made general.

### 4.5 When data is not enough: Rust

A game adds values and actions in its existing `GamePlugin`:

```rust
impl GamePlugin for MyGame {
    /// Client only, once per frame. Read-only world, plain values out.
    fn ui_values(&self, world: &World, out: &mut UiValues) {
        out.set("my.wave", 7);
    }
    /// Client only. Runs when a button sends an action whose name starts with "my.".
    fn ui_action(&self, name: &str, world: &mut World) { /* presentation only */ }
}
```

`UiValues` holds `lg_reflect::Value`s, so `lg_game` needs no UI crate for this and the server still
builds clean. `ui_action` gets the client's *presentation* world, the same rule as
`GamePlugin::update` today (`project.rs:285`). It cannot change the server's game.

A fully custom widget (a radar, say) is Rust that adds shapes to the draw list. It is registered
type-erased, like editor plugins are now (`project.rs:85-90`), behind the game's `client` feature.
That comes late; most games should not need it.

## 5. Architecture

### 5.1 Who owns what

| Crate | Gets | Must not |
|---|---|---|
| `lg_ui` (new) | Documents, tree, layout, text, themes, strings, bindings, focus, draw list. No window, no GPU. | Depend on `lg_render`, `lg_platform`, `lg_game` |
| `lg_game` | `UiValues`, the two `GamePlugin` hooks, UI file paths in `Game` | Depend on `lg_ui` |
| `lg_render` | A UI pass that draws plain vertices, textures and clip rectangles | Know widgets |
| `lg_platform` | Text and IME events, later gamepads | Know widgets |
| `lg_client` | Glue: builds values, feeds input, runs actions, draws | |
| `lg_editor`, `apps/mcp` | Preview, inspector, tools; use `lg_ui` directly | |

`lg_render` does not depend on simulation crates today; the client converts data into the renderer's
plain types. The UI pass follows that: `lg_render` defines a small input struct and the client fills
it from the draw list.

Add `lg_ui`, `taffy`, `parley` and `swash` to the banned list in `headless_deps.rs`, so a future
change cannot pull them into the server unnoticed.

### 5.2 Why the widgets are not ECS entities

Bevy makes UI nodes entities. I advise against it here (J). Scene tools would list buttons among
level pieces. Our ECS has no parent/child hierarchy, and UI is mostly hierarchy. Reloading a level
replaces the world, but the pause menu should survive. So the tree is its own structure inside
`lg_ui`: a `Vec` of nodes with indices.

### 5.3 Reuse of the reflection and command systems

- **`lg_reflect`:** widget types derive `Reflect`. That gives the JSON Schema, defaults, ranges,
  documentation and "did you mean" errors, as `mode.json` has today.
- **Versions:** the file header holds `format` and `format_version`, with a list of migration
  functions, copied from scenes (`crates/lg_command/src/scene.rs:69-76`).
- **Undo:** one command, `save_ui_file { path, text }`, remembers the old text, like `save_prefab`
  does. The server links `lg_command`, so that crate must not know `lg_ui`. The editor and MCP host
  therefore pass in the checking function.
- **Hot reload:** add `ChangeKind::Ui`. Without it, a `.ui.json` file would be treated as a scene
  (`crates/lg_game/src/hot_reload.rs:60`). `ui/` must also join the watched folders.
- **A broken file never removes the UI.** The last good version stays, and the error goes to the log
  and the editor. With no good version, the engine default is used.

### 5.4 One frame

Input goes to the UI first. Then the client builds the values, the UI compares them with the last
frame and marks changed nodes, `taffy` runs only if a size, text or list changed, and the tree
becomes a draw list that `lg_render` draws after the 3D image.

This is why retained mode helps: a HUD whose numbers did not change does no layout work. If a
measurement shows that this does not matter, drop the bookkeeping (J).

### 5.5 Layout and scaling

- `row`, `column`, `stack` and `list` map to taffy's flexbox and grid. `place` pins a node to a
  screen corner, edge or the center, as `Anchor` does now (`crates/lg_render/src/overlay.rs:103`).
- Sizes are in **UI units**: 1 unit is 1 pixel at 1080p. The scale is `window height / 1080 x user
  scale`, and may be fractional. Final edges snap to whole pixels.
- Very wide screens: `"safe_width": "16:9"` on the root keeps the HUD near the center.
- Layout must survive bad numbers. Sizes that are not finite count as 0 and log once.

### 5.6 Styles and themes

A **theme** has two parts. **Tokens** are named values (`"accent": "#56B4E9"`). **Styles** use
tokens (`"menu_button": { "background": "$accent" }`). Widgets name a style.

- States are fixed: `normal`, `hover`, `focus`, `pressed`, `disabled`.
- A node may use a style plus the styles added by `when`. The later one wins. There are no CSS-like
  selectors, so you can always see where a color comes from.
- Players choose variants (high contrast, team colors) by swapping tokens only.

### 5.7 Text and fonts

Terms: **shaping** turns characters into glyphs (Arabic letters change form by position). **Bidi**
is mixing left-to-right and right-to-left text. **Fallback** means using another font for a missing
character. `parley` does all three; `swash` makes the pixels.

- The game ships its fonts. System fonts stay off, so layout is the same on every machine.
- `theme.json` lists fonts in fallback order. Chinese, Japanese and Korean fonts are large, so a
  game adds them only if it needs them.
- Glyphs go into an **atlas**: one texture holding many small images. Glyphs that were not used
  recently are thrown out when it is full.
- The bitmap font stays for the perf overlay, and as a last resort if a font fails to load.

### 5.8 The Vulkan path

Order in the frame, unchanged from today (`renderer.rs:1504-1572`):

```text
trace -> denoise -> composite + tone map -> AA / upscale / sharpen -> copy to window image
      -> [ UI pass ] -> old overlay (perf, labels) -> egui (editor) -> present
```

- **After tone mapping:** a white label stays white whatever the exposure does.
- **After upscaling:** text is drawn at full window resolution, even at 50% render scale.
- **After TAA:** text does not smear or ghost, and needs no motion vectors.

The pass is one pipeline: textured, colored triangles with premultiplied alpha and one clip
rectangle per draw. Rounded corners and borders come from a small formula in the fragment shader.
`crates/lg_render/src/egui_pass.rs` already solves the hard parts, and is the model: runtime texture
uploads, and freeing old textures only when the GPU is done with them.

**Cost.** I have no numbers. What drives it: the number of draws (a new one for each texture or clip
change), the pixels covered by see-through panels, and new glyphs in a frame. The current overlay
has no GPU timer label of its own, so milestone 1 adds one (`ui`). Then we measure before
optimizing.

One visual detail: the window image is sRGB and blending happens in linear light, so dark
see-through panels look weaker than in a paint program (`docs/learn/08-overlay-and-hud.md`, section
5). Theme colors must be picked in the preview, not copied from an image editor.

## 6. Data flow and security

### 6.1 What the UI can read

The client builds one read-only tree of values per frame:

| Prefix | Source | Examples |
|---|---|---|
| `hud.*` | `NetSession::hud()` (`CombatHud`) | `hud.health`, `hud.reload_progress` |
| `match.*` | `MatchState` and `Scoreboard` | `match.mode`, `match.seconds_left`, `match.players` |
| `feed.*` | `CombatHud::kill_feed` | ids, weapon, `involves_me` |
| `me.<Component>.*` | Replicated components on your own player | `me.Flags.captures` |
| `world.<Component>.*` | A replicated component that exists once | `world.Payload.progress` |
| `settings.*`, `client.*` | Client settings, connection state | `client.fps`, `client.status` |
| `my.*` | `GamePlugin::ui_values` | `my.wave` |

- **It does not touch prediction.** `CombatHud` is already the finished result, with predicted ammo.
  The UI gets a copy and no `&mut` access to the session.
- **Work needed:** `CombatHud`, `MatchState`, `PlayerInfo` and `PlayerScore` do not derive `Reflect`
  yet (`rules.rs:123-171` derives only `Replicate`). A game component needs both derives to be
  visible.
- **Structured rows, not text.** `Scoreboard::lines` stays for tests and the bot. The UI uses
  `ScoreRow` (`rules.rs:763`).
- **Offline play** has no match. Values then have defaults, and `match.active` is false.

### 6.2 What the UI can do

A fixed list of actions: `game.resume`, `game.quit`, `screen.open`, `screen.close`,
`settings.reset`, plus the game's own `my.*` actions. An unknown name is an error when the file
loads.

**Actions stay on the client in version 1.** Buying an item or picking a team must reach the server,
but clients send only inputs today (`docs/learn/24`, section 5). A new message changes the wire
format, so it is your decision (section 12). If added, the server must treat each request as
hostile: known name, size limit, rate limit, and a rules check.

### 6.3 A hostile server or player

Assume every string and number from the network was chosen to break us.

| Attack | Defense |
|---|---|
| Text that looks like a binding or string key | Network text is only ever a *value*. It is never parsed as JSON, a key, a format string or a path. Arguments are inserted once, not expanded again. |
| Very long text | The decoders already limit bytes (32 for a weapon name, 512 for a whole replicated component). The UI also cuts by characters and by width (`ellipsis`). |
| Control characters, fake line breaks | Removed before layout. |
| Right-to-left override characters that reorder the text around a name | Removed. Names are wrapped in Unicode isolates (FSI and PDI), made for text of unknown direction ([UAX #9](https://www.unicode.org/reports/tr9/)). |
| Stacks of combining marks that cover the screen | At most a few marks per letter, and every name is clipped to its box. |
| Thousands of rows, or endless new glyphs | `list` has a required `max`, and the engine has its own limit. The atlas has a fixed size and a per-frame limit on new glyphs; extra ones wait a frame. |
| Infinite, NaN or huge numbers | Bars clamp to 0..1. Not-a-number shows as `-`. |
| A name that imitates another player or "You" | "Me" is decided by id. Look-alike letters are *not* solved; showing the id beside equal names helps. |
| A server message that imitates our UI | It appears only in a labeled box: `Server says: "..."`. Plain text, no links or buttons. |
| A server that sends UI files | Not possible. Files come only from the installed game. |

The refusal reason goes into the window title today (`net_game.rs:381-386`). The labeled box
replaces that.

Local UI files are trusted more, but still limited: node count, nesting depth, file size, and image
paths inside the project only. An LLM can write a bad file by accident.

## 7. Input

### 7.1 Screens form a stack

Each open screen declares who gets input. The topmost screen that wants input wins. Unreal's
CommonUI routes input [the same
way](https://dev.epicgames.com/documentation/en-us/unreal-engine/input-fundamentals-for-commonui-in-unreal-engine).

| `screen.input` | Cursor | Game gets input | Example |
|---|---|---|---|
| `game` | captured | yes | HUD, scoreboard |
| `menu` | free | no | pause menu |
| `both` | free | movement only | a buy menu (later) |

### 7.2 Who gets an event

1. `InputState` sees **every** event, always. Otherwise a key released while a menu is open would
   stay "held" in the game.
2. A widget that is capturing (key binding, text field) gets the event first.
3. Then the topmost screen, focused widget first, then its parents.
4. If nobody used it and the screen allows it, the game gets it.

Two rules generalize today's fixes:

- **Everything held when a menu closes is ignored until released.** This replaces `hold_fire`, which
  only knows the left mouse button.
- **Mouse movement gathered while the cursor was free is dropped.**

### 7.3 Focus and navigation

**Focus** is the control that Enter or the gamepad's A button would press.

- Arrows, D-pad and stick move focus to the nearest control in that direction, using the layout
  rectangles. A file can override it: `"nav": { "down": "quit" }`.
- A menu always has a focused control, so a gamepad never gets stuck. Godot needs an explicit
  [`grab_focus()`](https://docs.godotengine.org/en/stable/tutorials/ui/gui_navigation.html) for
  this; we make it automatic.
- Moving the mouse hides the focus ring; a key or stick shows it again.
- If the focused control disappears, focus moves to the nearest one left.
- Scroll areas scroll to keep focus visible.

### 7.4 Later: gamepad, text entry, IME

**Gamepad.** [`gilrs`](https://crates.io/crates/gilrs) 0.11 supports Linux and Windows, with
hotplug. Building it on Linux needs `pkg-config` and the libudev development files
([README](https://gitlab.com/gilrs-project/gilrs)); CI does not install libudev today
(`.github/workflows/ci.yml:102-103`). Menus with a gamepad are simple. *Playing* with one is a
separate project: sticks, dead zones, aim assist, and fairness online. Keep them apart (J).

**Text entry.** An **IME** is the system tool for typing Chinese, Japanese and Korean. winit reports
IME events only after
[`set_ime_allowed`](https://docs.rs/winit/0.30.13/winit/window/struct.Window.html), and on X11 this
changes how dead keys work. So it is on only while a text field has focus. No v1 screen needs one.

### 7.5 Task 7: key bindings before the framework

Task 7 makes movement, combat and weapon keys rebindable in the pause menu. Menu keys and F-keys
stay fixed. Built this way, the framework replaces only the drawing:

**1. One table of actions, as data.**

```rust
pub struct ActionDef {
    pub id: &'static str,        // "reload": stable, saved in the file
    pub label: &'static str,     // later a string key
    pub category: Category,      // Movement, Combat, Weapons
    pub defaults: &'static [InputId],
}
```

`InputId` is a key or mouse button, stored by our own stable names (`"KeyR"`, `"MouseLeft"`). Do not
save winit's debug output; a winit update could change it. Leave room for gamepad buttons.

**2. Pure logic, no window.** Functions for: is this action down, find conflicts, assign, reset one,
reset all. Put them in `lg_engine`, which already holds `FrameInput`. The client and the editor each
have their own `frame_input` (`lib.rs:969`, `crates/lg_editor/src/lib.rs:943`). Both should call one
shared function that takes a closure "is this input down?". Then `lg_engine` never sees winit, and
the editor's Play mode follows the same bindings.

**3. Its own section in the settings file.**

```json
{ "input": { "sensitivity": 0.044, "fov": 70 },
  "bindings": { "reload": ["KeyF"], "crouch": ["ControlLeft", "KeyC"] } }
```

- It must be top level. `Input::to_section` writes only `sensitivity` and `fov` (`settings.rs:340`),
  so a list inside `input` would be erased by the next mouse change.
- Store only actions the player changed. An empty list means "unbound on purpose".
- Keep unknown action names when saving: they may belong to a newer version.
- Default keys belong in the action table, not in a packaged `settings.json`. `merge_settings`
  replaces whole sections (`settings.rs:214-217`), so one changed key would hide every packaged
  default.
- The editor cannot use `lg_client`'s settings code today. Move the small file functions (path,
  merge, save section) to `lg_core`, which already has `serde_json`.

**4. A capture state.** After "press a key", the next key or mouse button goes only to the capture.
It must not also move the menu. Escape cancels. Escape, F3-F8 and Tab are refused with a message,
because they stay fixed. (Tab is not in the task text; I suggest fixed.)

**5. Conflicts are visible (J).** Assigning a used key moves it. The other action becomes unbound
and its row is highlighted. Silent double bindings are worse.

**6. `hold_fire` must follow the binding.** It checks the left mouse button by name
(`lib.rs:495-511`). If fire moves to another key, the wrong input is ignored. Use the general rule
from 7.2.

**7. Weapon slots 1 to 7.** The wire already carries 3 bits (`crates/lg_engine/src/input.rs:18`), so
no protocol change is needed. Update the comment on `FrameInput::weapon_slot`, which mentions only 1
to 3.

Known limit: names are physical positions, so an AZERTY player sees `W` for the key printed `Z`.
Fixing the label needs the layout text of a key event, which `InputState` does not keep.

When the framework arrives, the `key_bindings` widget reads the same table, calls the same
functions, and only the rows in `menu.rs` are deleted.

## 8. Accessibility and languages

Small-engine level: cheap if designed in now, expensive later.

- **UI scale:** a player setting from 75% to 200%. Microsoft's guideline asks for text that can grow
  to
  [200%](https://docs.xbox.com/build/game-principles/accessibility/xag-deep-dives/xag-101-text-display).
- **Text size:** the same guideline gives a minimum of 18 px at 1080p on PC and 26 px on console.
  Our small labels are 8 px glyphs at scale 2, so 16 px: below it. The default theme starts at 18,
  and a warning appears for less.
- **Contrast:** at least
  [4.5:1](https://learn.microsoft.com/en-us/gaming/accessibility/xbox-accessibility-guidelines/102)
  for normal text, and 7:1 in a high contrast theme. A test can compute this for every
  text/background pair in the default theme. HUD text over the 3D image needs a panel or outline,
  because its background is unknown.
- **Team colors:** defaults from the Okabe-Ito palette, chosen for color-blind viewers. The engine
  allows up to four teams: orange `#E69F00`, sky blue `#56B4E9`, green `#009E73`, purple `#CC79A7`.
  All four have at least 5:1 contrast on a dark `#101418` panel (computed).
- **Never color alone:** teams also show a number or shape, and low ammo also changes size.
- **Motion:** a "reduce flashes" setting limits hit flashes and fades.

**Strings.** One JSON file per language, key to text. A missing key falls back to English, then
shows the key itself, so the gap is visible. Tools list missing keys. Arguments have names (`{hp}`),
so translators can reorder them. Plural rules ("1 kill", "2 kills") are left out; if they are
needed, [`fluent`](https://crates.io/crates/fluent) is the known solution.

A fake language is worth having early: `LIGHTGO_LANG=pseudo` makes every string longer, with accents
(`[Rëšümé~~~]`). It finds fixed-width layouts and forgotten strings without a translator.

## 9. Editor and MCP

### 9.1 Editor

1. **UI tab:** lists `ui/*.ui.json` with errors.
2. **Preview:** the real UI pass, not an egui imitation. You choose resolution, scale, language and
   theme.
3. **Sample values:** the preview has no match running, so presets fill in: full health, low ammo,
   dead, 32 players with very long names. `HudState::demo` (`hud.rs:88`) is a start.
4. **Tree and inspector:** select a node, edit its fields. One drag is one undo step.
5. **Play mode** uses the game's real HUD. `hud_lines` is deleted.

Editing the text file outside with hot reload must work first. The inspector comes after.

### 9.2 MCP tools

| Tool | Does |
|---|---|
| `list_ui_files` | Files, screen type, errors, which are engine defaults |
| `get_ui_file` | Content, JSON Schema, notes. For a default screen: its content, ready to copy |
| `set_ui_file` | Checks the whole file, then writes it. Undoable |
| `list_ui_values` | Every binding path with its type and an example |
| `list_ui_actions` | Every action, setting and style name |
| `preview_ui` | A picture at a chosen size, language and sample preset |
| `check_ui` | Overflowing text, low contrast, missing strings, unreachable buttons |

This follows `get_game_data` / `set_game_data` (`apps/mcp/src/game_data.rs:120-175`): validate all,
then write, and return a schema and notes. `preview_ui` needs a running client or editor for the
picture. `check_ui` is headless, so an LLM without a GPU can still find most mistakes.

The docs for LLMs (`docs/llm/`) get a page with complete example files to copy.

## 10. Moving over, step by step

Each step leaves a working game. Milestones are in section 11.

1. The UI pass draws beside the old overlay. Nothing visible changes (M1, M2).
2. `LIGHTGO_UI=new` shows the new HUD. Once screenshots match, it becomes the default, and
   `LIGHTGO_UI=old` stays as a way back (M3).
3. The scoreboard moves (M4), then the pause menu, which is riskiest: input and settings (M6).
4. The editor's Play mode uses the same HUD (M7), and the old code is deleted (M8).

**What stays:**

- **egui** stays in the editor. Shipped games contain none today, and that remains so.
- **The perf overlay** (F3) and render mode labels stay on `Overlay` with the bitmap font. A
  debugging tool should not depend on the system it may need to debug.

**Packaging changes:**

- UI files, images and fonts must be collected. `ttf` and `otf` are not in the known extensions
  (`crates/lg_package/src/assets.rs:39-41`). Until then, `extra_files` works.
- Font licenses must reach `THIRD_PARTY_LICENSES.txt`. Fonts are not crates, so the current license
  collection does not see them.
- `lightgo new` gets a `ui/` folder with a small HUD to edit.

## 11. Milestones

Each can be merged alone. Riskiest unknown first. Every one must pass the normal merge gate. There
are no time estimates. M1 needs your answers to D1, D2 and D3 (section 12.2).

**M1. Text on screen.** New `lg_ui` with only fonts, shaping and atlas; the UI pass.
- *Done when:* a debug switch shows a paragraph with Latin, Cyrillic, Arabic and Japanese text at
  1080p and 4K, sharp and correct to your eye. The `ui` GPU time shows in F3. The license check
  passes with no new exceptions.
- *Tests:* glyph positions for fixed strings; atlas eviction; missing font; hostile strings.
- *Stop and rethink if* parley 0.13 does not build on Rust 1.93, or adds more to the binary than you
  accept. Plan B is `swash` with Latin and Cyrillic only.

**M2. Documents and layout, headless.** File format, version, schema, tree, taffy, themes, strings,
bindings. No client change.
- *Done when:* the example HUD from 4.2 becomes a correct draw list in a test.
- *Tests:* rectangles at three resolutions; every example loads; typos give the expected error;
  limits hold; a fuzz target for the file loader and the text cleaner.

**M3. The new HUD, behind a switch.** `Reflect` on the HUD types; values; default files.
- *Done when:* everything today's HUD shows is there, plus reload progress and damage direction.
  Screenshots are compared by you. Then it becomes the default.
- *Tests:* a table of game states to visible nodes; "me" by id with a player or weapon named `You`.

**M4. Scoreboard and kill feed.** `list`, columns, `GamePlugin::ui_values`, game components.
- *Done when:* the arena shows a column from its own replicated component, with no engine change.
- *Tests:* 0, 1 and 64 rows; the longest names; a player leaving while shown.

**M5. Hot reload and MCP files.** `ChangeKind::Ui`, the file tools, packaging of UI files.
- *Done when:* an LLM changes the HUD of a running game, sees a picture and undoes it. A packaged
  game shows its own HUD and font.
- *Tests:* a broken file keeps the last good UI; undo restores the exact text; a package test lists
  the UI files and font licenses.

**M6. Menus.** Screen stack, focus, mouse, settings catalog, task 7's bindings widget.
- *Done when:* the pause menu is a data file with all of today's rows, and the old one is off.
- *Tests:* port the existing menu tests; walk focus to every control by arrows only; held keys do
  not leak; capture ignores menu keys.

**M7. Editor preview.** UI tab, preview, sample values, inspector; Play mode uses the real HUD.
- *Done when:* you can change the HUD in the editor without opening a text editor.
- *Tests:* edit, undo, redo and save give the same file.

**M8. Remove the old code.** Old HUD, menu and `hud_lines` deleted; learn page and LLM page written;
template updated.
- *Done when:* a search finds no player-facing text in `lg_client` code.

**Later, each on its own and only when needed:** gamepad for menus; high contrast theme and more
languages; text entry and IME; custom Rust widgets; actions that reach the server.

If you stop after M5, games already have their own HUD and scoreboard. That is the most valuable
half (J).

## 12. Risks and decisions

### 12.1 Risks

| Risk | What we do |
|---|---|
| The text stack does not fit or changes often. Parley changes its API between releases. | M1 first. Only one module in `lg_ui` may use parley types. Pin the version. |
| Pinned versions grow old. Parley 0.13 needs `parlance` 0.1.1; its 0.1.2 needs Rust 1.96. | The lock file holds it. Plan a toolchain update as its own task. |
| The framework grows into a second CSS. | The non-goals. A new widget or field needs a real screen that uses it. |
| The format is wrong and games depend on it. | Versions and migrations from day one. Call it unstable until M6. |
| Two UI systems live side by side for too long. | M8 is part of the plan, not a wish. |

### 12.2 Decisions only you can make

**D1. Own data-driven UI, or egui with a theme?**
Recommend: own (option B). With egui you get menus sooner, but makers write Rust, LLMs get no
checked files, and shipped games contain egui.

**D2. Add `taffy`, `parley` and `swash`, with full Unicode text now?**
Recommend: yes, decided for good after M1. Latin-only text means fewer dependencies and less code,
but Arabic, Hindi and Chinese support later would mean replacing the text layer.

**D3. Ship a default font under the OFL license?**
Recommend: yes, one Latin/Cyrillic/Greek font such as Noto Sans. The OFL allows bundling with
software but its notice must ship too. `deny.toml` checks crates, not font files, so this needs your
explicit yes. Without it, a new game starts with the bitmap font.

**D4. JSON, or a nicer syntax of our own?**
Recommend: JSON. It is wordy and has no comments, but schema, tools and LLMs work at once. A custom
syntax reads better and needs a parser, editor support and its own docs.

**D5. May UI actions reach the server (buy menu, team choice)?**
Recommend: not in v1, then as a separate design with a protocol change. Saying yes now makes M6
depend on netcode work. Saying never limits the engine to HUDs and local menus.

**D6. Player names?**
Recommend: yes, but as its own task before or after M4. The protocol has none today (`PlayerInfo` is
only an id, `rules.rs:123-127`). It needs a wire change, length and character rules, and a place to
type the name. Until then rows say "Player 3".

**D7. Gamepad: menus only, or playing too?**
Recommend: menus first, later. Playing with a gamepad needs aim assist and fairness decisions, and
adds a libudev build dependency on Linux either way.

**D8. Update the Rust toolchain past 1.93 for this?**
Recommend: no. Use parley 0.13. Updating gives parley 0.14 and a newer egui, but mixes two risky
changes.

## 13. What I could not verify

- That `parley` 0.13 and `swash` build on Rust 1.93, pass `cargo deny`, and look good. I read their
  published metadata only.
- How much `parley`'s Unicode data adds to the binary.
- Any frame time or memory cost of the UI.
- That Space on Resume makes the player jump (section 1.3). It follows from the code.
- Vendor advice on drawing the HUD after upscaling. [AMD's FSR
  page](https://gpuopen.com/manuals/fidelityfx_sdk/techniques/super-resolution-upscaler/) recommends
  tone mapping and film grain after upscaling, but does not mention the HUD. The order in 5.8 rests
  on today's working code and the reasons given there.
- Whether Slint's royalty-free license covers games; its text does not say.
- The Okabe-Ito colors come from secondary sources, for example [this
  page](https://siegal.bio.nyu.edu/color-palette/).
- Crate versions are from crates.io on 2026-12-24. Check again before starting.
