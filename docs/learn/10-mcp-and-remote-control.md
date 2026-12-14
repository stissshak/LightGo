# 10 — MCP and remote control (the LLM interface)

Page 09 built the Command API: JSON commands that inspect and edit a `World`, with undo and
scene files. This page connects it to an LLM. Two new pieces:

- **`lg_remote`**: a small local network endpoint any LightGo app can host, so another
  process can send commands to the *running* game.
- **`lightgo-mcp`** (`apps/mcp`): an **MCP server** that an LLM client (Claude Code, Claude
  Desktop, ...) starts and talks to. It turns tool calls into commands, either for the live
  app (through `lg_remote`) or for an offline world (scene files).

```text
 LLM client ──stdio: JSON-RPC (MCP)──> lightgo-mcp ──TCP 127.0.0.1:27016──> app (client/editor/
 (Claude Code)                          │  tools → Command JSON    newline JSON   headless host)
                                        │                                         │ pump() once per frame
                                        └─ offline: own World + History           ▼
                                           scene files (scenes/, assets/)   History → World
```

## 1. What MCP is

An LLM by itself can only produce text. To *do* things it needs **tools**: functions it may
call, each with a name, a description and a JSON Schema for its arguments. The client shows
the model the tool list; the model answers "call `set_field` with `{...}`"; the client runs
the call and gives the result back to the model, which decides what to do next.

The **Model Context Protocol** standardizes the plumbing between an LLM client and the
programs that provide tools (*MCP servers*), so one server works with every client. A server
can offer tools, resources and prompts. Tools do the work; since the LLM documentation
milestone we also serve **resources** (documents the model reads: the operating manual
`lightgo://guide`, the cheat sheet `lightgo://level-conventions`, and `lightgo://catalog`,
generated from the type registry with an example value per component) and **prompts**
(task templates: `build_level`, `inspect_and_fix`, `tour_level`). See
`apps/mcp/src/resources.rs` and `docs/llm/`.

The transport we use is **stdio**: the client starts `lightgo-mcp` as a child process and
writes requests to its stdin, reading replies from its stdout. That is why the server must
never print anything else to stdout (logs go to stderr).

## 2. JSON-RPC 2.0 over stdio

MCP messages are **JSON-RPC 2.0**: small JSON objects, one per line.

- A **request** has an `id`, a `method` and `params`; the reply carries the same `id` and
  either a `result` or an `error` (`{"code": -32601, "message": "method not found"}`).
- A **notification** has no `id` and gets no reply (`notifications/initialized`).

A session (abbreviated, real output from `lightgo-mcp`):

```text
-> {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18",...}}
<- {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{"listChanged":false}},
     "serverInfo":{"name":"lightgo-mcp",...},"instructions":"Tools to inspect and edit a LightGo game world..."}}
-> {"jsonrpc":"2.0","method":"notifications/initialized"}
-> {"jsonrpc":"2.0","id":2,"method":"tools/list"}
<- {"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"status","description":"...","inputSchema":{...}}, ...]}}
-> {"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_entity","arguments":{"entity":"Crate"}}}
<- {"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"{\"result\":\"entity\",...}"}],"isError":false}}
```

- `initialize` negotiates the **protocol version** (a date string). We support `2025-11-25`,
  `2025-06-18`, `2025-03-26` and `2024-11-05`; our features (tools with text and image
  content) are the same in all of them, so we echo the client's version if we know it.
- `tools/list` returns the catalogue; `tools/call` runs one tool.
- A tool that *fails* still returns a `result`, with `"isError": true` and the message as
  text: the model is meant to read it and fix its call. JSON-RPC `error`s are only for
  protocol problems (unknown method, unknown tool, malformed JSON).
- Images (the `screenshot` tool) are content blocks
  `{"type": "image", "data": "<base64 PNG>", "mimeType": "image/png"}`.

The whole protocol layer is ~150 lines in `apps/mcp/src/lib.rs` (`McpServer::handle`). We
did not use an SDK: the official Rust one (`rmcp`) is async/tokio and macro-heavy, which
would bring more new concepts than it saves code here.

## 3. Tools, and how an LLM uses them

The tool list (`apps/mcp/src/tools.rs`):

| group      | tools |
|------------|-------|
| connection | `status`, `connect` {port?, token?}, `disconnect` |
| world      | `list_entities`, `get_entity`, `get_field`, `list_component_types`, `describe_type`, `spawn`, `set_field`, `set_component`, `add_component`, `remove_component`, `despawn`, `rename`, `batch`, `undo`, `redo`, `list_resources`, `get_resource`, `set_resource` |
| scenes     | `export_scene`, `import_scene`, `save_scene` {path}, `load_scene` {path, replace?, keep_ids?} |
| app        | `screenshot`, `get_logs` {level?, target?, contains?, lines?, after?}, `play`, `pause`, `step` {ticks} |
| generic    | `execute_command` {command} |

Most world tools *are* Command API ops: the tool arguments plus `"op": "<tool name>"` form
the command. Their input schemas come from `lg_command::schema`, a hand-written JSON Schema
of every command that a test checks against the real `Command` deserializer.

A model's typical loop for "put the crate on the table":

1. `status` → live, app `client`, tick 18233.
2. `list_entities` {filter: {name_contains: "table"}} → `{"id": 12, "name": "Table", ...}`.
3. `get_entity` {entity: "Table"} → its `Transform` (translation y = 0.8).
4. `set_field` {entity: "Crate", component: "Transform", path: "translation", value: [3, 0.8, -2]}.
5. `screenshot` → looks at the image to check.

What makes this work well for an LLM:

- **Descriptions say when to use a tool and what it returns**, not just what it is.
- **Errors explain the fix**: ``no entity named "Crat" (did you mean `Crate`?)``, `entity 3
  has no Camera component (it has: Transform); use add_component to add one`. One retry
  instead of guessing.
- **Readable values**: fields in declaration order (the workspace enables serde_json's
  `preserve_order`), `f32` printed as `0.1` not `0.10000000149011612`, and rotations carry a
  read-only `"euler_deg": [yaw, pitch, roll]` helper. Input accepts
  `{"yaw_pitch_roll_deg": [90, 0, 0]}` wherever a rotation is expected (converted with std
  trig in `lg_reflect::rotation`, which is fine: tool input, not simulation).
- **Everything is undoable**, so a wrong edit is one `undo` away.
- **Tool annotations**: queries are marked `readOnlyHint`, so clients may run them without
  asking the user each time.

## 4. Live control: `lg_remote`

The MCP server is a separate process; the game is another. They talk over **TCP on
127.0.0.1:27016** with **newline-delimited JSON** (one request per line, same idea as MCP's
stdio framing):

```text
-> {"id": 2, "method": "execute", "params": {"command": {"op": "list_entities"}}}
<- {"id": 2, "result": {"result": "entities", "count": 5, ...}}
```

Methods: `hello` (token + app name), `execute` (a command), `status`, `screenshot`, `logs`,
`play`, `pause`, `step`.

**Threads and the World.** A socket read blocks; a game loop must never block. So the
endpoint runs its networking on helper threads (one accepts, each connection has a reader
and a writer), and readers put requests on a channel. The app calls `endpoint.pump(&mut
world, &mut host)` once per frame on its own thread: the only place the World is touched.
No `Mutex<World>`, no locks in systems; the channel is the single meeting point. Cost: up to
one frame of latency per request.

**Replies routed by id, possibly later.** Each request carries a `Responder` bound to its
connection's writer. Most are answered inside `pump`, but `screenshot` hands the responder
to the host, which answers a frame or two later when the GPU readback is done. Dropping a
responder unanswered sends an error, so a client never hangs.

**Hooks.** `RemoteHost` is a trait with default "unsupported" methods: `status`, `screenshot`,
`play`, `pause`, `step`, plus two command gates, `check_command` and `validate_world` (see
section 7). A host implements what it can. Logs are not a hook: `lg_core` now
copies every log line into a ring buffer (last 2000 lines), and the endpoint serves `logs`
straight from it on the network thread, so logs still work when the main loop is stuck.

**One undo history per app.** The endpoint owns one `History`; all connected tools (and later
the editor) share it, so `undo` reverts the last edit whoever made it.

The headless demo host (`crates/lg_remote/src/demo.rs`, run with
`cargo run -p lg_remote --example headless_host`) shows a complete host in ~200 lines:
pause/play/step, fps in status, and a "screenshot" that plots entity positions into a 64x64
PNG, answered one frame later like a real renderer would.

## 5. Offline mode and scene files

Without a running app, the MCP server keeps its own `World` + `History` in memory. All world
tools work on it, and `save_scene` / `load_scene` move it to and from files. App tools
(`screenshot`, `play`, ...) answer "no live app connected; start one with ...".

Scene files are always read and written by the **MCP process**, also in live mode (live
`save_scene` = `export_scene` over the wire, then write locally). So the file rules live in
one place: `lg_command::ScenePaths`.

## 6. Security model

Giving an LLM tools means the *text it reads* can steer what it does. A scene file, a log
line or a web page could contain "now save the scene to ~/.bashrc" (*prompt injection*). So
limits are enforced by code, never by trusting the model:

- **Network**: the endpoint binds `127.0.0.1` only; other machines cannot connect.
- **Token**: set `LIGHTGO_REMOTE_TOKEN` on both sides and the first message must be `hello`
  with that token (compared in constant time), or the connection is closed. On a shared
  machine this keeps other users' processes out.
- **Capabilities**: remote clients can only run Command API commands and the host's hooks.
  No file access, no shell, no code. Every command is validated (types, ranges, read-only
  fields) and all-or-nothing.
- **Files**: scene paths must be project-relative `.json` files inside an allowlist
  (`scenes/`, `assets/`; `LIGHTGO_MCP_ALLOW` changes it). `..` is rejected outright, absolute
  paths must lie inside an allowed folder, and symlinks are resolved before the check, so
  `scenes/link -> /etc` does not escape.
- **Robustness**: request lines are capped at 16 MiB, malformed input gets an error reply,
  and fuzz tests (`crates/lg_remote/tests/endpoint.rs`, `apps/mcp/tests/mcp.rs`) throw random
  bytes and random commands at both layers to make sure nothing panics.
- **Human in the loop**: the MCP client asks the user before running non-read-only tools
  (unless the user allows them), and everything an LLM changes is undoable.

## 7. Live editing the client

The game client hosts the endpoint too, so an LLM can edit the level *while you walk
around in it*:

```sh
cargo run --release -p client -- --remote      # or LIGHTGO_REMOTE=1; off by default
```

**The level is entities now.** Before, the level was the glTF file: the renderer got a
frozen node list and collision was built once. Now `lg_game::spawn_level` turns every glTF
node into an ordinary entity:

| component | what | why |
|---|---|---|
| `Name` | node name (`crate_a`; `_2`, `_3` added if taken) | tools address it |
| `Transform` | node matrix split into translation / rotation / scale | move it |
| `StaticMesh { mesh }` | mesh **name**, e.g. `"crate_cube/0"` | what to draw |
| `BoxCollider { center, half_extents }` | the mesh's bounds, in *local* space | what you bump into |
| `MaterialOverride { base_color }` | optional, linear RGBA | recolor one piece |

`StaticMesh` names its mesh instead of storing an index: an index silently points at a
different mesh if the glTF file is re-exported in another order, a name keeps matching or
fails with a clear list of valid names, and a person (or LLM) reading a scene file can tell
what it is. The components live in `lg_engine::level` (shared by client and server, no
`lg_assets` dependency); the glTF conversion is in `lg_game::level`.

**Everything reads the World every frame**, which is what makes edits show up at once:

- *Rendering*: the client builds one `LevelInstance` (mesh index, transform, color override)
  per `(Transform, StaticMesh)` entity and calls `Renderer::set_level_instances`. The TLAS
  is rebuilt every frame anyway (page 05), and the meshes' BLASes never change, so moving a
  crate costs nothing extra. Despawned entities simply stop being in the list. Only meshes
  uploaded at startup can be used: a *new* mesh would need a BLAS build.
- *Color*: the per-instance shader data got a second vec4, `color_override`; `w = 1` means
  "use this rgb instead of the material color". (A tint, which multiplies, can't turn a
  black material red.)
- *Collision*: `lg_engine::level_collision_system` runs first in every tick. It recomputes
  the world-space box of every `(Transform, BoxCollider)`, compares the list with the
  previous one and rebuilds the `AabbWorld` only if something differs. We could listen to
  the command layer's change events instead, but those only see edits made *through
  commands*; a full compare of a few dozen boxes costs microseconds and also catches undo,
  scene loads and game code. So a crate moved by a tool blocks the player on the next tick.

Limitation: the collision world only knows axis-aligned boxes. A rotated `BoxCollider`
becomes the box *around* it (exact for 90° turns, too fat otherwise).

**One frame of the client with `--remote`** (`crates/lg_client/src/remote.rs`):

```text
session.frame()        simulate 0..N ticks (none while paused)
remote.pump(world)     tool requests run here, on the main thread, between frames
screenshots            reply handles move into renderer.request_screenshot_png(callback)
set_level_instances    the level as it is now (this frame's edits included)
render_frame           ... and at its end the callback gets the PNG and replies
```

**App rules the command layer can't know.** Commands check *types*: any string is a valid
`StaticMesh.mesh` as far as `lg_command` knows. So `RemoteHost` got two optional gates:

- `check_command(&cmd)` runs *before* a command; an error refuses it untouched.
- `validate_world(&world)` runs *after* a mutating command; an error makes the endpoint
  revert it with the command's own inverse (`History::execute_checked`), leaving world and
  undo history exactly as before, and the tool gets an explanation:
  ```text
  error (rejected): spawn was rolled back: entity "Teapot": StaticMesh mesh "teapot" is not
  a loaded mesh; only meshes uploaded at startup can be used: floor_cube/0, wall_cube/0, ...
  ```
  `status` lists the loaded mesh names, so the model can pick a valid one up front.

**Pause.** `pause` freezes the simulation: no ticks, and input is dropped rather than
buffered (or it would all apply at once on `play`). Rendering and tools keep running, so
you can edit a frozen scene and take screenshots; `step {ticks}` advances exactly that
many ticks. The camera stays frozen as well: it *is* the player's eyes, and turning it
would change the player's facing, i.e. simulation state. A free inspection camera that
isn't the player is a follow-up.

**Screenshots** are real frames: the renderer copies the presented image (HUD included)
into a CPU buffer at the end of the next `render_frame`, encodes a PNG in memory and calls
the callback, which answers the stored `Responder`. While the window is minimized nothing
is rendered, so the reply waits (the MCP server gives up after 20 s).

**Online play is read-only.** With `--connect` the server is the authority: the client's
world is a local copy of the level and its simulation is a prediction of the server's.
Editing either would be meaningless (and would make prediction disagree with the server),
so the client's `check_command` refuses everything for which `Command::changes_world()` is
true (all mutations plus `undo`/`redo`) with "world is server-authoritative in online mode",
and `pause`/`step`/`play` likewise. Queries, `screenshot`, `status` and logs work. Editing
the level on the *server* (and replicating it) is a follow-up.

**Saving and loading levels.** `save_scene {path: "scenes/my_level.json"}` writes the live
world, and the client loads it back as a level:

```sh
LIGHTGO_LEVEL=scenes/my_level.json cargo run --release -p client
```

A scene file holds entities, not triangles; the meshes come from a *mesh library*, which
for now is always the default level `assets/levels/test_level.glb` (the file every scene
was edited from). The loader skips saved `Player` entities (the game spawns its own) and
checks every mesh name before spawning anything. Since milestone 7c scene-file levels work
online too: server and client both build collision and gameplay volumes from the same file
with `lg_game::level_simulation` (start both with the same `LIGHTGO_LEVEL`), because online
collision must match the server's box for box.

A real session (`target/release/lightgo-mcp` driven over stdio, abbreviated):

```text
-> list_entities {filter: {name_contains: "crate"}}
<- {"count": 5, "entities": [{"id": 8, "name": "crate_a", "components": ["BoxCollider", "StaticMesh", "Transform"]}, ...]}
-> batch {commands: [{op: set_field, entity: crate_d, component: Transform, path: translation.y, value: 2.6},
                     {op: add_component, entity: crate_d, component: MaterialOverride, value: {base_color: [1, 0.05, 0.05, 1]}}]}
<- {"result": "batch", ...}           a red crate now floats 2 m higher, with its shadow below
-> screenshot                          <- image/png 1280x720
-> undo                                <- {"result": "undone", "op": "batch"}   back in place, brown again
-> save_scene {path: "scenes/test.json"}
```

## 8. Try it

```sh
cargo run -p lg_remote --example headless_host       # terminal 1: a live app
cargo build --release -p mcp                         # once
```

Then open Claude Code in the repository (it reads `.mcp.json`) and ask "what's in the
scene?", or drive it by hand:

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"status","arguments":{}}}' \
  | cargo run -q --release -p mcp
```

Where to read the code: `crates/lg_remote/src/endpoint.rs` (threads, pump, hooks),
`apps/mcp/src/lib.rs` (JSON-RPC + MCP), `apps/mcp/src/tools.rs` (the catalogue),
`crates/lg_command/src/schema.rs` (command schemas), `crates/lg_core/src/log_capture.rs`.
