# 33. Key bindings: actions, keys, and the menu in between

Until now the client asked "is W down?" in the middle of its code. Now the player can choose
the keys (pause menu > Settings > Key bindings), and that needs one more step between the
keyboard and the game:

```
key W ──> binding ──> action "forward" ──> FrameInput ──> InputMapper ──> PlayerInput
(window)  (player's   (what the game      (one per       (docs/learn/04) (to the server)
           choice)     understands)        frame)
```

Everything right of the binding is unchanged. The server never learns which key you
pressed, so key bindings need no network change. (Weapon slots 3 to 7 only got default
keys: `PlayerInput::weapon_slot` always had room for 1 to 7.)

## 1. Actions are data

`lg_engine::bindings::ACTIONS` is a table. One entry:

```rust
def(action::RELOAD, "Reload", "Combat", &["KeyR"])
//  id for the file  label     heading   default keys
```

The menu page, the defaults and the lookup all read this table, so a new action is one new
line plus the code that uses it. The id is text and not an `enum`: an enum is closed (only
our crate can add a variant), but a game will want its own "open inventory".

## 2. Our own names for keys

`winit`, the window library, can print a key code (`{:?}` gives `KeyR`). That text is meant
for debugging; an update may change it, and every saved binding would be lost. So
`bindings/names.rs` has our own list: the names of the web standard (`KeyR`, `ControlLeft`,
`Digit1`) plus `MouseLeft`, `Mouse4` and so on. Rule: never rename one.

**Names are positions.** `KeyW` means "the key where W is on a US keyboard". For moving that
is right: WASD is a shape under your fingers, and on a French AZERTY keyboard the same shape
is ZQSD. It works there without a change. **Known limit:** the menu shows the US label, so
that player reads `W` for the key printed `Z`. Showing the printed letter needs the
keyboard layout from the operating system, which we do not ask for yet.

## 3. Logic without a window

`lg_engine` also runs inside the headless server, so it must not know `winit`. How can it
decide whether "jump" is down? The caller passes a small function (a *closure*):

```rust
bindings.frame_input(mouse, |name| input_held(input, name))
```

`Bindings` asks "is `Space` down?" and the closure knows the answer. The client and the
editor answer from their window, a unit test answers from a list. Two things follow:

- all rules can be tested without a window (`crates/lg_engine/src/bindings/tests.rs`);
- the editor's Play mode uses the same function as the game, so it follows the same
  bindings. It reads the client's settings file each time you press Play.

`input_held` and `input_pressed` come from the macro `named_input_functions!`. It holds the
list "name -> winit key" once and is filled in by the two programs that do know `winit`.

## 4. Changing a key

On a row: Enter or a click, then press the new key or mouse button. Backspace or "reset"
gives the default back.

- **While the menu waits for a key, that key goes nowhere else.** Otherwise binding `S`
  would also move the selection down, and `F5` would change the anti-aliasing. `Menu::frame`
  therefore builds a different list of events in that state.
- **Escape cancels. Fixed keys are refused**, with a message: Tab, F1 to F12, the arrows,
  Enter and Backspace. They always work, so a player with strange bindings can still open
  the menu and repair them. W/A/S/D and Space also move the menu, but they stay bindable.
- **A key has one job.** Giving a used key to another action *moves* it. If the old action
  has no key left, its row turns red. The alternative (both actions on one key) looks fine
  in the menu and is confusing in the game.
- The menu gives an action one key. A list with several (`crouch` has Left Ctrl and C by
  default) can be written in the file.

## 5. In the settings file

```json
{ "input": { "sensitivity": 0.044, "fov": 70 },
  "bindings": { "reload": ["KeyF"], "jump": [] } }
```

- **Only changes are stored.** If we improve a default later, players who never touched
  that action get it.
- **An empty list means "no key, on purpose".** A missing entry means "default".
- **What we do not understand is kept**: actions and key names of a newer version survive
  when an older version saves. `Bindings` keeps the section as it was read and edits only
  the entry that changes.
- It is not inside `input`, because saving the mouse sensitivity rewrites that section.
- Junk (wrong types, duplicates, lists with thousands of entries) never stops the game. A
  file edited by hand can give one key to two actions: both work, both rows are red.

`lg_core::settings_file` writes a temporary file and renames it over the old one. A rename
is one step for the file system, so a crash leaves the old or the new file, never half of
one. A file that is not valid JSON is copied to `client_settings.json.broken` first.

## 6. Held keys when a menu closes

Press Space on "Resume": the menu closes, and one frame later Space is *still down*. Before,
the player jumped. The mouse button had a special case (`hold_fire`), Space did not.

The rule now: **everything held when a menu closes is ignored until it is released.**
`HeldInputs` remembers the physical inputs that are down while the menu is open.
`frame_input` skips them, and each one counts again after its release. The rule does not ask
*how* the menu was closed or *what* a key is bound to, so it cannot miss a case.

## Try it

- Bind Reload to F, then Fire to F: Reload turns red. "Reset all to defaults" repairs it.
- Hold Space on Resume: no jump. Release it and press again: jump.
- `LIGHTGO_MENU_OPEN=controls` (or `=capture`) starts on the page, for screenshots.
