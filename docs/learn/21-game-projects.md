# 21. Game projects: the engine as a library

Until Stage 3 the game *was* the engine repository: `apps/client` hard-coded the level,
the window title, the sound folder; to make another game you would fork everything. This
milestone splits the two: a game is its own Cargo package (in its own folder, its own
git repository if you like) that depends on the engine like on any other library, and the
arena shooter becomes the first game built that way (`games/arena`).

```sh
cargo run -p lightgo-cli -- new ../my_game --name "My Game"   # generate a project
cd ../my_game
cargo run                    # play
cargo run -- editor          # edit scenes/main.json
cargo run -- server          # dedicated server
```

The API is a **first version and unstable**: it covers what the arena and the template
need, and section 8 lists honestly what is missing.

## 1. What changed in the repository

Before:

```text
apps/client   bin: the whole client (window, sessions, HUD, menu, audio) + the arena's choices
apps/editor   bin: the whole editor
apps/server   bin: the server loop + the arena's choices
```

After:

```text
crates/lg_client    lib: the client, `lg_client::run(game, args)`      (moved from apps/client/src)
crates/lg_editor    lib: the editor, `lg_editor::run(game, args)`      (moved from apps/editor/src)
crates/lightgo      lib: the facade games depend on: re-exports, Game, run/run_server
                         (+ run_client / run_editor behind features)    (server loop from apps/server)
crates/lg_game      + project.rs: Game, GamePlugin, install()
crates/lg_core      + paths.rs: asset roots
games/arena         lib: `arena::game()`, the arena as a game
apps/client         bin `client`:  lg_client::run(arena::game(), args)   (launcher.rs, 3 lines)
apps/editor         bin `editor`:  lg_editor::run(arena::game(), args)
apps/server         bin `server`:  lightgo::run_server(arena::game(), args)
apps/lightgo-cli    bin `lightgo`: `lightgo new` (template in apps/lightgo-cli/template/)
```

Everything you ran before runs the same way: `cargo run -p client`, `-p server`,
`-p editor`, the same flags and `LIGHTGO_*` variables, the same settings files. One
visible difference: log lines carry the new module paths (`lg_client`, `lg_editor`,
`lightgo::server` instead of `client`, `editor`, `server`), so a filter like
`RUST_LOG=server=debug` becomes `RUST_LOG=lightgo::server=debug`.

Why are the launchers called `launcher.rs` and not `src/main.rs`? The old client code
was `apps/client/src/main.rs` and moved to `crates/lg_client/src/lib.rs`. If a *new* file
appeared at the old path, git would see "main.rs was rewritten" instead of "main.rs was
renamed", and every branch still editing the old file would conflict when merged. With
the old folder gone, git follows the rename (and moves new files of that folder along).

## 2. The API: data plus plugins

```rust
use lightgo::prelude::*;

let game = Game::new("My Game", env!("CARGO_MANIFEST_DIR"))   // name + folder
    .with_default_level("scenes/main.json")                  // first level
    .with_scene_folders(["assets", "scenes"])                // what tools may write
    .with_loadout(Loadout::all())                            // weapons at spawn
    .with_plugin(SpinPlugin);                                // the game's code
lightgo::run(game)   // `my_game [client|server|editor] [args]`
```

[`Game`](../../crates/lg_game/src/project.rs) is a plain struct: name, root folder,
default level, scene folders, loadout, plugins. A
[`GamePlugin`](../../crates/lg_game/src/project.rs) is a trait whose hooks all have
empty defaults:

| hook | when | runs on |
|---|---|---|
| `register_types(&mut TypeRegistry)` | every time the engine creates a `World` | client, editor (edit and play worlds) |
| `update(&mut World, dt)` | every rendered frame, after the simulation | client (offline and online), editor Play |

Why this shape and not one big `trait Game { fn level(); fn weapons(); fn hud(); ... }`?

- Most of what differs between two games today **is data**: which level, which
  folders, which weapons at spawn. Data can be printed (`{game:?}`), tested, and later
  loaded from a file. A trait method returning a constant is data in disguise.
- The code a game must run goes into **plugins**: several small pieces instead of one
  god object, each implementing only the hooks it needs. Adding a hook later (with a
  default) does not break any existing game; adding a required trait method would.
- It mirrors what the engine already does inside (`lg_engine::Plugin` for `App`).

### Why a process-wide "installed game"

The launchers call `lg_game::project::install(game)` once. Engine code that needs a game
setting reads it from there: `lg_game::level_path()` (default level),
`lg_game::project::scene_paths()` (file allowlist), `lg_game::loadout()` (spawn weapons),
`lg_game::project::name()` (titles), and `lg_engine::reflect::register_world_types` calls
the game's `register_types` through a hook (`set_game_types`).

The alternative, passing `&Game` everywhere, would touch every constructor that makes a
`World` (the editor alone has a dozen) for a value that never changes while the process
runs. More important is *agreement*: the server's `Combat` and every client's
`ClientCombat` must start players with the same weapons, or prediction is corrected on
every respawn. `lg_game::move_config()` already solved this for movement by being the one
function both sides call; `lg_game::loadout()` does the same for the game's loadout. A
`OnceLock` makes the installed game write-once, so nothing can swap it halfway through,
and without one (unit tests, `lightgo-mcp`) everything falls back to the engine defaults,
which are exactly the arena's settings.

## 3. Cargo features and the headless server

The facade `lightgo` is headless: it re-exports `lg_core`, `lg_math`, `lg_ecs`,
`lg_reflect`, `lg_command`, `lg_assets`, `lg_engine`, `lg_net`, `lg_game` and has
`run_server`. The window and the editor are optional features, **off by default**:

```toml
lightgo = { path = "../LightGo/crates/lightgo", features = ["client", "editor"] }
```

Why off? Cargo *unifies* features: within one build, a crate is compiled once with the
union of the features every dependent asked for. If any engine package enabled
`lightgo/client`, then `cargo build --workspace` (and CI's release build of `client` +
`server` together) would compile the server's `lightgo` with `client` too, linking the
renderer, winit and the audio library into the dedicated server, which must run on
machines without a GPU, display or sound card. So inside the engine workspace nobody
turns these features on: `apps/client` uses `lg_client` directly, `games/arena` depends on
plain `lightgo`. Two tests in `apps/server/tests/headless_deps.rs` guard it: the server's
own tree has no windowed crate, and `cargo tree --workspace` (which resolves features
exactly like a workspace build) shows no path from `lightgo`/`arena`/`server` to
`lg_client`/`lg_editor`. CI checks the features with `cargo clippy -p lightgo --features
client,editor`.

A game project is its own workspace, so it enables both features for its one binary,
through its *own* features (`default = ["client", "editor"]`, `client =
["lightgo/client"]`, ...) rather than on the dependency line: that way `lightgo package`
can build the game without the editor (`--no-default-features --features client`) and a
headless server (`--no-default-features`). See docs/learn/26-packaging.md.

The `#[derive(Reflect)]` macro writes code that names `::lg_reflect::...`. A path like
that only resolves to a crate the game lists *itself*, not one re-exported through
`lightgo`, so a game that derives `Reflect` also depends on `lg_reflect` directly. (A
`#[reflect(crate = ...)]` option would lift that; not needed yet.)

## 4. Files: asset roots and the allowlist

A game has its own `scenes/` and `assets/`; the engine has data every game shares
(`assets/levels/test_level.glb`, the default meshes `floor_cube/0`, `wall_cube/0`, ...;
`assets/sounds/*.wav`). `lg_core::paths` searches **asset roots** in order:

| root | how it is found (first match wins) |
|---|---|
| game | `LIGHTGO_PROJECT_ROOT`, else `Game::root` (if it exists), else the current folder if it has `assets/` or `scenes/`, else the engine root |
| engine | `LIGHTGO_ENGINE_ROOT`, else the source tree the engine was compiled from (if it exists), else the current folder |

`lg_core::paths::resolve("scenes/main.json")` tries the current folder, then each root.
So a game can override an engine file by putting its own at the same relative path, and
a brand new game works before it has any art. Sounds: the first root with an
`assets/sounds/` folder provides the whole set. Shaders are not runtime files: they are
compiled into the renderer, so they need no root.

Why "the source tree the engine was compiled from" as a fallback? `env!("CARGO_MANIFEST_DIR")`
is baked in when the engine compiles, and for a path or git dependency that folder holds
the engine's `assets/`. `cargo run` in a game folder then just works. A packaged game
(`lightgo package`, docs/learn/26-packaging.md) ships the data next to the executable; a
`lightgo-package.json` there makes both roots the executable's folder, and the
compile-time paths are never used.

Tools get the **game root** as the root of their file allowlist
(`lg_command::ScenePaths`): the editor's File > Open/Save and the scenes'
`mesh_libraries` resolve inside `Game::root` and only in `Game::scene_folders` (default
`assets/`, `scenes/`; `LIGHTGO_MCP_ALLOW` still overrides). `lightgo-mcp` writes scene
files itself, with its own root: `LIGHTGO_PROJECT_ROOT`, else its current folder.

## 5. The editor and a game's components

`mygame editor` (or `lg_editor::run(game, args)`) installs the game first, so:

- the default level is the game's (`scenes/main.json`), File > Open/Save work in the
  game's folders, the title says "My Game Editor";
- every world it creates (edit world, play world) registers the game's components: they
  appear in the inspector and the Add Component list, MCP tools see them
  (`list_component_types`), and scene files save them;
- Play runs the game's `update` hooks on the play world (the spinning beacon spins),
  and the in-process server uses the game's loadout.

The arena has no components of its own, so for it the editor behaves exactly as before.
To edit a game project with an LLM, run the game's client or editor with the remote
endpoint (`cargo run -- --remote`, the editor has it on by default) and connect
`lightgo-mcp` live: it then sees the game's types. Offline (no app running),
`lightgo-mcp` knows only the engine's types; start it with `LIGHTGO_PROJECT_ROOT=<game
folder>` so `save_scene` writes into the game.

## 6. `lightgo new`

```sh
cargo run -p lightgo-cli -- new <path> [--name "My Game"]
    [--engine-path PATH | --git URL [--branch B | --tag T | --rev R]]
```

writes:

| file | why |
|---|---|
| `Cargo.toml` | `lightgo` + `lg_reflect` by path (relative when possible) or git; features `client`/`editor` (default on, forwarded to `lightgo`); its own `[workspace]`; dependencies optimized in debug like the engine; `[package.metadata.lightgo]` for `lightgo package` |
| `Cargo.lock` | a copy of the engine's: the game starts with exactly the dependency versions the engine is built and tested with (a fresh resolve could pick a crate needing a newer Rust); also makes `--offline` builds work |
| `rust-toolchain.toml` | the engine's Rust version |
| `src/main.rs` | `game()`, a `Spinner` component and its plugin, `main` = `lightgo::run(game())`, a headless test that the scene loads |
| `scenes/main.json` | floor, four walls, a sun, a spawn pad (no collider), a pedestal, a spinning beacon |
| `README.md`, `.gitignore`, `assets/README.md` | |

The template files are plain files in `apps/lightgo-cli/template/`, embedded with
`include_str!`; the generator only replaces four placeholders. Tests
(`apps/lightgo-cli/tests/new_project.rs`): the fast ones check the files and load the
scene with the real loader; `generated_project_builds` (ignored by default: it compiles
the engine into a separate target folder) runs `cargo check --all-targets` and `cargo
test` in a generated project:

```sh
cargo test -p lightgo-cli -- --ignored --nocapture
```

Players spawn on a ring 1.25..4.5 m around the origin (`lg_game::spawn_point`), so the
template keeps 5 m around it free and marks it with a pad; there is no spawn-point
entity yet.

## 7. Running a game project

Everything the engine's apps accept works with the game's subcommands, because they
*are* the same code: `cargo run -- --connect host:port`, `--remote`, `LIGHTGO_DEMO_BOTS=3`,
`LIGHTGO_LEVEL=scenes/other.json`, `LIGHTGO_SMOKE_TEST_SECS=4`, graphics variables,
`cargo run -- server --port 27020`, `cargo run -- editor scenes/other.json`.

User settings (graphics, volumes, sensitivity, editor snapping) live in the engine's
config folder (`~/.config/lightgo/`), shared by every game during development; a
packaged game uses its own subfolder (`~/.config/lightgo/<id>/`, doc 26).

## 8. Not there yet (and the plan)

- **Server-side game code**: done in doc 24 (server hooks, game modes, replicated
  components).
- **Headless tools without the game's code.** `lightgo-mcp` offline and the engine's
  test bot (`apps/server/examples/bot_client.rs`) only know the engine's components, so
  they refuse a scene that uses a game component ("unknown component type `Spinner`").
  Live MCP (connected to the game's client or editor) sees them. A game that needs a
  headless bot writes one against `lightgo` (it is ~100 lines on `lg_game::NetSession`).
- **Weapons as data per game**: done in doc 24 (`weapons.json`, sent to clients in the
  welcome handshake).
- **HUD and menu hooks.** The HUD and pause menu are the engine's; no game text or
  widgets yet.
- **Movement tuning per game**: done in doc 24 (`Game::with_move_config`, sent in the
  welcome). Still fixed: player count, tick rate.
- **Per-game settings folder**, per-file sound overrides.
- **Hot reload / hot patching** (the next Stage 3 step). Plan: data first (watch the
  scene file and reload it, as live MCP edits already do in memory), then Rust code by
  patching functions in the running process (the approach of Dioxus's `subsecond`: the
  game is rebuilt, the changed functions are linked into a patch and swapped in through
  a jump table). The `GamePlugin` hooks are natural patch boundaries: the engine calls
  game code only there. A reloadable `dylib` per game was considered and set aside: Rust
  has no stable ABI, so any change to a shared type's layout crashes instead of failing
  to compile.
- **Packaging**: done in doc 26 (`lightgo package`, editor File > Package game, MCP
  `package_game`). Still open: AppImage/installers, signing.
