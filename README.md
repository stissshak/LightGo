# LightGo

[![CI](https://github.com/stissshak/LightGo/actions/workflows/ci.yml/badge.svg)](https://github.com/stissshak/LightGo/actions/workflows/ci.yml)

An engine with good network code and RT: a 3D engine for online shooters, written in Rust on Vulkan, with hardware ray tracing on GPUs that have it.

Status: early development (milestone 5: online play on a dedicated server, with client-side
prediction; ray traced glTF test level; lights as editable entities with ray traced soft
shadows).

Regenerate the test level with `cargo run -p levelgen`.

## Play

Offline (local simulation, no server):

```sh
cargo run -p client
```

Online: start the dedicated server, then any number of clients (each in its own terminal):

```sh
cargo run -p server                                   # UDP 0.0.0.0:27015, Ctrl+C stops
cargo run -p client -- --connect 127.0.0.1:27015      # player 1
cargo run -p client -- --connect 127.0.0.1:27015      # player 2
```

From another machine use the server's LAN address (UDP port 27015 must be open). The window
title shows connecting / connected / disconnected. Other players are drawn as colored
figures (the color follows the player id).

Controls: click the window to capture the mouse, mouse to look, WASD to move, Space to jump,
Ctrl or C to crouch, left mouse to fire, R to reload, 1 to 7 for the weapons (the arena has
two: rifle, rocket launcher). All of these can be changed under Escape > Settings > Key
bindings (`docs/learn/33-key-bindings.md`; the editor's Play mode follows them). Tab
(scoreboard) and the F keys are fixed: F3 toggles the FPS / network line. Graphics: F4
cycles the quality presets (Competitive: SMAA native; Balanced: TAA native; Performance: TAA
upscaling from 67% + sharpening), F5 the anti-aliasing (Off / FXAA / SMAA / TAA), F6 the
render scale; the choice is saved in `client_settings.json` in your config folder
(`docs/learn/15-anti-aliasing-and-upscaling.md`). Escape opens the pause menu (Resume /
Settings / Quit) and frees the mouse cursor: hover a row and click it, click `<` / `>` or
drag a slider to change a value, or scroll over it; the keyboard works too (arrows or WASD,
Enter, Escape to go back). Settings change graphics, volumes, sensitivity, FOV, the perf
overlay and the keys live and are saved.

Simulate a bad network on one machine (on the client, the server, or both):

```sh
LIGHTGO_NETSIM="latency=40,jitter=5,loss=2" cargo run -p client -- --connect 127.0.0.1:27015
```

A headless test bot (no window, scripted input; reports prediction corrections and RTT,
exit code 0 = fine):

```sh
cargo run -p server --example bot_client -- --connect 127.0.0.1:27015 --script circle --secs 30
cargo run -p server --example bot_client -- --connect 127.0.0.1:27015 --script shoot --secs 20
```

`--script shoot` fights: it aims at the nearest visible player and fires the rifle (run two
of them against each other, or play against one).

Server options: `--port N` or `LIGHTGO_PORT`, `LIGHTGO_LEVEL` (client and server must load
the same level). Client: `LIGHTGO_CONNECT=host:port` instead of `--connect`, plus the
debugging variables listed at the top of `crates/lg_client/src/lib.rs`.

## Editor

`apps/editor` is the level editor: hierarchy, inspector generated from the reflected
components, ray traced viewport with picking and a move/rotate/scale gizmo, console,
assets, scene files, and Play/Stop to try the level in the game (Stop restores the scene
exactly).

```sh
cargo run --release -p editor                          # the test level
cargo run --release -p editor -- scenes/my_level.json  # a scene file
```

Right mouse + WASD/QE flies, left click selects, W/E/R pick move/rotate/scale (X: world or
local axes), drag a handle (Ctrl snaps, Esc cancels), Ctrl+Z/Ctrl+Y undo/redo, Ctrl+S saves, Ctrl+P plays; Help > Controls lists the rest. The
editor hosts the MCP endpoint by default (port 27016; `--port N`, `--no-remote`), so an LLM
can edit the same scene while you work, with one shared undo history. How it works:
`docs/learn/11-editor.md`.

Lights: Create > Directional / Point / Spot Light, Create > Environment... for the sky,
ambient light and exposure. A demo at dusk with 20 lights:
`cargo run --release -p client` with `LIGHTGO_LEVEL=scenes/lights_demo.json` (or open it in
the editor). Units and shading: `docs/learn/12-lights.md`.

Materials: glTF metal/rough PBR with textures (base color, metal/rough, normal, occlusion,
emissive, alpha mask), GGX shading, ray cone texture LOD, bindless textures
(`docs/learn/13-pbr-materials.md`). Sample models: `sh scripts/fetch_sample_assets.sh`
(Windows: `scripts\fetch_sample_assets.ps1`) downloads four Khronos glTF samples into
`assets/external/` (licenses: `assets/external/LICENSES.md`), then
`LIGHTGO_LEVEL=scenes/pbr_demo.json cargo run --release -p client`. The editor's Assets tab
can "Import glTF…" while running.

Image quality: the ray traced lighting is denoised (SVGF, `docs/learn/14-denoising.md`),
then anti-aliased (FXAA, SMAA 1x or TAA), optionally rendered at a lower resolution and
upscaled (TAAU or bicubic) and sharpened (CAS); `docs/learn/15-anti-aliasing-and-upscaling.md`.
Editor: View > Anti-aliasing. Client: `LIGHTGO_AA=smaa LIGHTGO_RENDER_SCALE=0.67` for one
run.

Arena pieces: jump pads, teleporters and trigger volumes are components (editor Create
menu, MCP, scene files) and work online without prediction corrections
(`docs/learn/16-arena-gameplay-volumes.md`). Try
`LIGHTGO_LEVEL=scenes/arena_demo.json cargo run --release -p client` (offline), or start the
server with the same `LIGHTGO_LEVEL` and `--connect` to it.

Sound: shots, explosions, hit markers, footsteps and jumps, positioned in 3D
(`crates/lg_audio`, `docs/learn/17-audio.md`). Volumes: `{"audio": {"master": 0.8, "sfx": 1.0}}`
in `client_settings.json`; `LIGHTGO_MUTE=1` disables audio. Without a sound device the game
runs silently. Placeholder sounds are generated: `cargo run -p lg_audio --example gen_sounds`.

## LLM interface (MCP)

`lightgo-mcp` is an [MCP](https://modelcontextprotocol.io) server: it lets an LLM client
(Claude Code, Claude Desktop, ...) inspect and edit LightGo worlds with tools such as
`list_entities`, `set_field`, `spawn`, `undo`, `set_resource`, `save_scene`, `screenshot`,
`get_logs`, `pause` / `step`. It works in two modes:

- **live**: connected to a running app that hosts the remote endpoint (TCP 127.0.0.1:27016);
  edits show up in the game immediately and go into the app's undo history;
- **offline**: an in-memory world for building scene files (`scenes/`, `assets/` only).

Claude Code picks it up from `.mcp.json` in the repository root (it runs
`cargo run -q --release -p mcp`). Build it once first so the first start is not a long
compile: `cargo build --release -p mcp`. Other clients: run that command as a stdio server
from the repository root.

Edit a level live: run the editor (it hosts the endpoint), or start the game client with
`--remote` (or `LIGHTGO_REMOTE=1`; off by default), then ask the LLM to move, recolor, add or delete level pieces (they are entities
with `StaticMesh`, `BoxCollider`, `MaterialOverride`), pause/step, take screenshots, and
`save_scene` to `scenes/foo.json`. Play that file with
`LIGHTGO_LEVEL=scenes/foo.json cargo run --release -p client` (online too, if the server
runs with the same `LIGHTGO_LEVEL`). With
`--connect` the remote control is read-only (the server owns the world).

```sh
cargo run --release -p client -- --remote
```

Try the live mode without a GPU:

```sh
cargo run -p lg_remote --example headless_host     # a 64 Hz headless app with a few entities
```

then ask the LLM for `status` (it connects automatically on start, or call `connect`).
Settings: `LIGHTGO_REMOTE_PORT`, `LIGHTGO_REMOTE_TOKEN` (shared secret, both sides),
`LIGHTGO_PROJECT_ROOT`, `LIGHTGO_MCP_ALLOW` (scene folders). How it works:
`docs/learn/10-mcp-and-remote-control.md`. The manual written for the LLM itself
(conventions, level rules, recipes) is `docs/llm/mcp-guide.md`, also served as the MCP
resource `lightgo://guide`; coding agents start at `AGENTS.md` (index: `llms.txt`).

## Make your own game

A game is its own Cargo project that uses the engine as a library (`lightgo` crate):

```sh
cargo run -p lightgo-cli -- new ../my_game --name "My Game"   # engine by path (or --git URL)
cd ../my_game
cargo run                    # play scenes/main.json (offline; LIGHTGO_DEMO_BOTS=3 for bots)
cargo run -- editor          # edit it; Ctrl+S saves
cargo run -- server          # dedicated server; `cargo run -- --connect 127.0.0.1` to join
```

`src/main.rs` describes the game (`Game::new(name, folder)`, first level, starting
weapons) and adds plugins: the template's `Spinner` component shows up in the editor and
MCP tools and spins in game. Files are looked up in the game folder first, then in the
engine's (default meshes and sounds). The arena in this repository is built the same way
(`games/arena`). Details, design and limits (the API is a first, unstable version):
`docs/learn/21-game-projects.md`.

## Requirements

Requirements: Rust 1.93 (pinned in `rust-toolchain.toml`, which rustup installs
automatically; the core crates' minimum is 1.87, the editor's egui needs 1.92+), a Vulkan
1.3 GPU, the Vulkan validation layers and `glslc` (shaderc) to build the shaders. Hardware ray
tracing (RTX 20+, RX 6000+, Arc) is recommended but not required: without it the engine draws a
simpler picture with no shadows yet, no reflections of the scene and no global illumination
(`docs/learn/32-without-ray-tracing.md`; try it with `LIGHTGO_RT=off`). On Linux the sound library also needs the ALSA headers
(`libasound2-dev` + `pkg-config` on Debian/Ubuntu, `alsa-lib` on Arch/Manjaro).

CI (`.github/workflows/ci.yml`) runs the merge gate on Linux and Windows for every pull
request and push to `main`, plus Miri for `lg_ecs`, and uploads release builds of every
`main` commit as run artifacts. CI machines have no GPU, so the renderer itself is only
checked by running the client locally. A second workflow (`deny.yml`) checks dependency
licenses and security advisories with `cargo deny` (policy: `deny.toml`), also weekly.
