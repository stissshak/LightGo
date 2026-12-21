# 26. Packaging a game for players

Until now a LightGo game ran from its source folder with `cargo run`. Players do not have
Rust, the engine checkout or your project; they get a folder (or a zip) and double-click
the game. This milestone is the "ship it" button:

```sh
cd my_game
lightgo package                          # dist/My_Game/: the game for this OS
lightgo package --server --archive zip   # + a headless dedicated server, + a .zip
cargo run -p lightgo-cli -- package      # from the engine repo: packages the arena
```

The same thing is in the editor (*File > Package game...*) and in MCP (`package_game`).
`lightgo` is the CLI's binary; inside the engine repository run it as
`cargo run -p lightgo-cli -- package ...`, or install it once with
`cargo install --path apps/lightgo-cli`.

## 1. What you get

```text
dist/My_Game/
  my_game                     the game (my_game.exe on Windows)
  my_game-server              with --server: the dedicated server, headless
  lightgo-package.json        marks this folder as a packaged game (section 4)
  settings.json               default player settings
  README.txt                  for players: requirements, how to run, where logs go
  THIRD_PARTY_LICENSES.txt    license notices of every crate in the executables
  scenes/  prefabs/  assets/  weapons.json  mode.json   the data the game uses
dist/My_Game-linux.tar.gz     with --archive (zip for Windows players)
```

Sizes for reference (Linux, release): the arena is about 21 MB (14.6 MB client, 5.9 MB
server, 0.4 MB data, 0.4 MB license notices), 8 MB as `.tar.gz`. A fresh `lightgo new`
project is about the same.

Options:

| option | what |
|---|---|
| `--release` / `--debug` | release is the default (players get optimized code); `--debug` builds faster and turns the Vulkan validation layers on, for testing a package |
| `--target linux\|windows` | which OS (default: this one); see section 6 |
| `--out DIR` | where the folder goes (default `./dist`) |
| `--server` | also build the dedicated server |
| `--all-assets` | ship every file of `assets/`, `scenes/`, `prefabs/`, not only the referenced ones |
| `--archive zip\|tar.gz` | also write an archive |
| `--remote` | let the packaged game accept `--remote` (MCP control); off by default |
| `--project DIR`, `--offline` | package another folder; no network for Cargo |

Optional settings go in the game's `Cargo.toml` (the template has the table):

```toml
[package.metadata.lightgo]
name = "My Game"            # default: from Game::new("...") in src/main.rs
extra_files = ["credits.txt", "assets/music"]   # files or folders, always shipped
scene_folders = ["scenes", "assets"]            # where scene files are looked for
data_files = ["weapons.json", "mode.json"]      # shipped when present
levels = []                                      # extra levels (a .glb default level)
```

## 2. Building only what players need

A game project's binary does everything: `my_game`, `my_game editor`, `my_game server`.
Players should not get the editor (more code, egui, a bigger download), and a server
admin should get a server that runs on a machine without a GPU, display or sound card.

That is a job for Cargo **features**, and it needed a small change to the template. The
old `Cargo.toml` said

```toml
lightgo = { path = "...", features = ["client", "editor"] }
```

A feature switched on in a dependency line cannot be switched off from the command line:
`--no-default-features` only affects the package's *own* default features. So the
template now forwards them through the game's own features:

```toml
[features]
default = ["client", "editor"]       # cargo run: everything, as before
client = ["lightgo/client"]
editor = ["lightgo/editor"]

[dependencies]
lightgo = { path = "..." }           # headless by default
```

and `lightgo package` builds

| build | cargo flags | contains |
|---|---|---|
| the game | `--release --no-default-features --features client` | client (renderer, window, audio), no editor |
| the server | `--release --no-default-features` | `lightgo` alone: simulation, networking, no render/platform/audio |

The same binary name comes out of both builds, so each one is copied aside before the
next build overwrites it, then renamed (`my_game`, `my_game-server`). Without the client
feature, `lightgo::run` starts the server when given no subcommand
(`lightgo::parse_launch_or`), so `my_game-server --port 27020` just works.

Proof that the server is headless: `generated_server_build_is_headless`
(`apps/lightgo-cli/tests/new_project.rs`) runs `cargo tree` on a generated project with
exactly the flags above and fails on `lg_render`, `lg_platform`, `lg_audio`, `ash`,
`winit`, `kira`, `cpal`, `egui`, `image`; it also checks the client build has no editor.
The arena's server was already checked by `apps/server/tests/headless_deps.rs`.

Projects made before this change (no `client` feature) still package: the game is built
with its default features (the editor comes along) and `--server` explains what to add.

How the build is driven: `lg_package` runs `cargo build --message-format=json-render-diagnostics`
and reads the `compiler-artifact` message, which names the executable Cargo wrote, so a
custom `CARGO_TARGET_DIR` or `--target` never confuses it.

The engine repository has no such game crate: the arena's client and server are two
launcher packages. The root `Cargo.toml` describes how to package it instead:

```toml
[workspace.metadata.lightgo.package]
name = "LightGo Arena"
client = { package = "client", bin = "client", exe = "arena" }
server = { package = "server", bin = "server", exe = "arena-server" }
data_files = ["games/arena/weapons.json", "games/arena/mode.json"]
levels = ["assets/levels/test_level.glb"]
```

## 3. Shipping only the data the game uses

Copying the project would ship work files and that 200 MB sample model you tried once.
`lg_package::assets` starts from what the game loads and follows references, the way a
linker keeps only reachable code:

1. **Roots:** every scene file (`"format": "lightgo.scene"`) in the scene folders,
   `weapons.json`/`mode.json`, `extra_files`, `levels`, the engine's default mesh library
   (`assets/levels/test_level.glb`, which scene files draw `floor_cube/0` and friends
   from) and the sound set (`assets/sounds/`: the first root with one provides the whole
   set, exactly as at run time).
2. **References**, followed transitively: a scene's `mesh_libraries`, its prefab
   instances (`"prefab": "prefabs/x.prefab.json"`), any string that names a data file
   (`.glb`, `.gltf`, `.png`, `.wav`, ...), a prefab's nested instances, and a `.gltf`
   file's external buffers and images (relative to the `.gltf`; `.glb` files embed
   theirs).

Every path is looked up like the engine does (game folder first, then engine folder), and
lands in the package at the same relative path. A reference that resolves nowhere is a
**warning** naming the file that made it; the package is still written (that scene may
never be opened). Packaging the arena warns about the four Khronos sample models of
`scenes/pbr_demo.json`, which are downloaded on demand and not in the repository.

Scene files are read as plain JSON, not with the scene loader: we only need file names,
and the game's own component types are unknown to the packager (they live in the game's
code).

`--all-assets` adds every file under `assets/`, `scenes/`, `prefabs/`, for games that
build file names at run time.

## 4. Finding the data next to the executable

The engine finds files through *asset roots* (`lg_core::paths`, docs/learn/21): the game
folder, then the engine folder. In development those are `env!("CARGO_MANIFEST_DIR")`
paths baked in at compile time. On a player's machine they do not exist, and, worse, on
*your* machine they do: a package that forgot a file would still work for you, reading it
from your project.

So a packaged game is recognised by a marker file, **`lightgo-package.json` next to the
executable** (`lg_core::package`), found through `std::env::current_exe()`. Not the
current folder: a player may start the game from a shortcut, a file manager or a terminal
anywhere. When the marker is there:

- the game root *and* the engine root are the executable's folder, and the compile-time
  source tree is never used, even if it exists (`paths::pick_engine_root`);
- `Game::new` ignores the root it is given and uses the package folder, so
  `with_weapons_file`/`with_mode_file` read the packaged copies (the arena's
  `games/arena/src/lib.rs` does the same for its rules files);
- ship mode is on (section 5).

No environment variable is needed. `LIGHTGO_PROJECT_ROOT`/`LIGHTGO_ENGINE_ROOT` still win
when set, for debugging a package.

Why a file and not a Cargo feature like `--features shipping`? A feature recompiles every
engine crate a second time for a decision that is about *where the binary sits*, not what
it contains. The file also carries what the game needs at run time (name, id, version,
whether remote control is allowed), and the very binary you ship still behaves like a dev
build when run from `target/release/` (no marker there).

## 5. Ship mode

| | developer build | packaged game |
|---|---|---|
| log | stderr | stderr + `<data>/logs/client.log` (previous run kept as `client.prev.log`) |
| panic | message on stderr | + crash report `<data>/crashes/crash-<time>-client.txt` + a message box |
| fatal start error (no RT GPU...) | message on stderr | + logged + message box |
| hot reload | client/server: `LIGHTGO_HOT_RELOAD=1`; editor: on | off unless `LIGHTGO_HOT_RELOAD=1` |
| remote control (`--remote`) | allowed | refused unless packaged with `--remote` |
| player settings | `~/.config/lightgo/client_settings.json` | `~/.config/lightgo/<id>/client_settings.json`, defaults from the package's `settings.json` |
| perf overlay default | FPS line | off (package `settings.json`) |

`<data>` is the user data folder (`lg_core::config::user_data_dir`):
`~/.local/share/lightgo/<id>/` on Linux, `%LOCALAPPDATA%\LightGo\<id>\` on Windows.
Two games made with LightGo keep separate settings and logs through `<id>` (from the
manifest).

**Why a crash report.** A player has no terminal: a panic just makes the window vanish.
The panic hook (`lg_core::ship`) runs Rust's default hook, then writes a plain text file
with what a developer needs first: time, game and engine version (with the git commit),
OS, GPU name (the renderer records it when it picks a device), thread, the panic message
and location, a backtrace (`Backtrace::force_capture`: players never set
`RUST_BACKTRACE`), and the last 60 log lines from the in-memory log ring. Then it shows a
message box saying where the file is. Care points inside a panic hook: no `log::` calls
(the panic may have happened inside the logger, holding its lock), `try_lock` for the log
ring, and a flag against a panic inside the hook.

**Message boxes.** Windows has `MessageBoxW` in user32.dll (declared by hand, no
`windows` crate for one function). Linux has no standard API; we try `zenity` and
`kdialog` and give up quietly. The server never shows one. `LIGHTGO_NO_DIALOG=1` turns
them off (scripts); `LIGHTGO_CRASH_TEST=1` makes a packaged game crash at start, to see
all of it.

## 6. Windows

`lightgo package` works natively on Windows (it only runs `cargo`; paths, `.exe` names,
zip archives are handled). Cross-compiling from Linux (`--target windows`) uses the GNU
target, `x86_64-pc-windows-gnu`: it needs `rustup target add x86_64-pc-windows-gnu` and
the MinGW-w64 linker (`x86_64-w64-mingw32-gcc`). The shaders are no problem (`glslc` runs
on the build machine, the SPIR-V is the same everywhere), but the audio and window crates'
C parts must cross-compile too, which is untested. Without that toolchain the command
stops early and says what is missing.

The dependable path is CI: the `package` job of `.github/workflows/ci.yml` packages the
arena and a fresh `lightgo new` project on `ubuntu-latest` and `windows-latest` and
uploads the folders as artifacts (download them from the run's page). It runs on pushes
to `main` and by hand (*Actions > CI > Run workflow*, any branch). It also starts each
packaged dedicated server for a few seconds from a temporary folder with
`LIGHTGO_ENGINE_ROOT` pointing nowhere (the runners have no GPU, so only the server can
run there).

## 7. Licenses

Most crates are MIT and/or Apache-2.0: shipping them in a closed game is fine as long as
the copyright and license texts go along. `THIRD_PARTY_LICENSES.txt` lists exactly the
crates of the shipped executables, from `cargo tree -e normal` with the same flags as the
build (so the editor's egui is not listed for a game without the editor), with license
and repository, then every distinct license text found in those crates' sources
(`LICENSE*`, `COPYING*`, `NOTICE*`) once, with the crates using it, and the SMAA lookup
textures' notice. Limitations: crates that put their license only in an SPDX expression
with no file are listed but have no text; the system libraries (Vulkan loader, ALSA) are
not Rust crates and are not listed (they are part of the OS).

## 8. Try it

```sh
cargo run -p lightgo-cli -- package --server --archive tar.gz --out /tmp/pkg
mkdir /tmp/play && tar -xzf /tmp/pkg/LightGo_Arena-linux.tar.gz -C /tmp/play
cd /    # anywhere
LIGHTGO_ENGINE_ROOT=/nonexistent /tmp/play/LightGo_Arena/arena      # still finds everything
/tmp/play/LightGo_Arena/arena-server --port 27020 &                 # headless
/tmp/play/LightGo_Arena/arena --connect 127.0.0.1:27020
LIGHTGO_CRASH_TEST=1 /tmp/play/LightGo_Arena/arena                  # see a crash report
VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation /tmp/play/LightGo_Arena/arena   # validation in a release build
```

Tests: `cargo test -p lg_package` (reference walking and missing-file warnings, layout,
archives, the arena pipeline with stand-in executables), `lg_core` (`paths`:
exe-relative roots; `ship`: crash report text; `package`: manifest), `lg_client`
(`packaged_default_settings_are_the_client_defaults`, remote permission),
`apps/lightgo-cli` (`generated_server_build_is_headless`; the ignored
`generated_project_builds` also runs `lightgo package --server`), `apps/mcp`
(`package_game_runs_as_a_job`).

## 9. Not there yet

- AppImage / installer / code signing (Windows SmartScreen warns about unsigned
  executables; macOS is not a target).
- Cooked assets (BC7 textures, packed archives): files ship as they are (stage A's asset
  database).
- Per-file sound overrides, splash screen, icon embedded in the `.exe`.
- A crash *uploader*: reports stay on the player's disk.
- Steam integration (depots, overlay).
