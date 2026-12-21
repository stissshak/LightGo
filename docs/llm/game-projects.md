# Creating a LightGo game project (for LLM agents)

How to create a new game that uses the LightGo engine, build a first level in it, and
run it. Background and design: `docs/learn/21-game-projects.md`. Level-building rules:
`docs/llm/level-conventions.md`; tool recipes: `docs/llm/mcp-guide.md`.

## 1. Generate the project

From the engine repository root:

```sh
cargo run -p lightgo-cli -- new ../my_game --name "My Game"
```

- The folder must not exist (or be empty). The package name is derived from `--name`
  (or the folder name): lowercase, `_` for other characters.
- The engine is a path dependency by default (written relative to the project).
  `--git URL [--branch B | --tag T | --rev R]` uses a git dependency instead.
- Result: `Cargo.toml`, `Cargo.lock` (copy of the engine's), `rust-toolchain.toml`,
  `src/main.rs`, `scenes/main.json`, `prefabs/lamp_post.prefab.json`, `weapons.json`,
  `mode.json`, `README.md`, `.gitignore`, `assets/README.md`.

Check it builds (the first build compiles the engine: minutes):

```sh
cd ../my_game && cargo check && cargo test
```

## 2. What to edit

- **The level**: `scenes/main.json` (a scene file, same format `save_scene` writes). Meshes
  come from the engine's default library: `floor_cube/0`, `wall_cube/0`, `pillar_cube/0`,
  `stairs_cube/0`, `platform_cube/0`, `ledge_cube/0`, `crate_cube/0`, `corridor_cube/0`
  (all unit cubes; scale them). Keep the floor top at y = 0 and nothing solid within 5 m
  of the origin (players spawn on a ring 1.25..4.5 m around it).
- **The game**: `src/main.rs`, function `game()`:
  `Game::new(name, env!("CARGO_MANIFEST_DIR"))` with `.with_default_level(path)`,
  `.with_scene_folders([...])`, `.with_loadout(Loadout::all())`, `.with_plugin(P)`.
- **A new component**: copy `Spinner`: `#[derive(Debug, Clone, PartialEq, Reflect)]`,
  `#[reflect(default)]` + a `Default` impl, `///` docs on the type and fields (tools show
  them), then `registry.register::<T>()` in a plugin's `register_types`. Per-frame
  behavior goes in the plugin's `update(world, dt)`: client and editor Play only, never
  the server, so only visual changes (no colliders, pads or pickups).

## 3. Build a level with the MCP tools

Option A, live (sees the game's own components):

```sh
cd ../my_game
cargo run --release -- editor        # remote endpoint on by default (port 27016)
# or: cargo run --release -- --remote  (the game client)
```

Then use `lightgo-mcp` as usual (`status`, `spawn`, `set_field`, `save_scene` to
`scenes/<name>.json`). In the editor, Ctrl+S (or File > Save) writes into the game's
`scenes/`.

Option B, offline (engine components only): run `lightgo-mcp` with
`LIGHTGO_PROJECT_ROOT=/abs/path/to/my_game` so `load_scene` / `save_scene` use the game's
`scenes/` folder. Offline it rejects scenes that contain the game's own components
(e.g. `Spinner`: "unknown component type"); use option A for those.

## 4. Run it

```sh
cargo run                                   # play the default level
LIGHTGO_LEVEL=scenes/other.json cargo run   # another level
cargo run -- server                         # dedicated server (same LIGHTGO_LEVEL as clients)
cargo run -- --connect 127.0.0.1:27015      # join it
LIGHTGO_SMOKE_TEST_SECS=4 cargo run         # start, run 4 s, exit (check the log)
```

## 5. Weapons and the game mode (data)

- `weapons.json`: the weapon table (`WeaponTable`; slot = position, 1..=7 weapons). Read
  and write it with the MCP tools `get_game_data` / `set_game_data` (`kind: "weapons"`):
  they return the JSON Schema and validate before writing. Times are ticks (64 per
  second). `sound`: `rifle_shot` or `rocket_launch`; `effect`: `tracer` or `rocket`.
- `mode.json`: `ModeConfig` (`kind: "mode"`): `score_limit`, `time_limit_ticks`,
  `warmup_ticks`, `end_ticks`, `respawn_ticks`, `teams` (0 = deathmatch, 2..=4 = team
  deathmatch), `friendly_fire`, `min_players`.
- Both are read when the game starts; restart the server after editing. Online clients
  receive the server's rules when they connect (they never need the file).

## 6. Recipe: make a game mode

A mode is server code: `GamePlugin` hooks (`docs/learn/24-gameplay-framework.md`). The
match flow (warmup, play, end screen, next match, the replicated scoreboard) comes from
`ModeRules`; a mode only decides scoring and the winner.

1. Numbers only (deathmatch / team deathmatch): edit `mode.json`. Done.
2. Different scoring: in `src/main.rs`, implement `GameMode` and add it with
   `ModeRules::new(...)` instead of `.with_mode_file(...)`:

   ```rust
   use lightgo::lg_game::rules::{GameMode, ModeRules, Winner};

   /// Kills count double with the rocket launcher (weapon slot 1).
   struct RocketMania(ModeConfig);
   impl GameMode for RocketMania {
       fn name(&self) -> &str { "Rocket Mania" }
       fn config(&self) -> &ModeConfig { &self.0 }
       fn score_kill(&self, ctx: &mut ServerCtx<'_>, kill: &KillEvent) {
           if kill.is_suicide() { ctx.add_score(kill.victim, -1); return; }
           ctx.add_score(kill.killer, if kill.weapon == 1 { 2 } else { 1 });
       }
   }
   // in game(): .with_plugin(ModeRules::new(RocketMania(ModeConfig::load(
   //     concat!(env!("CARGO_MANIFEST_DIR"), "/mode.json"))?)))
   ```

   Other overridable methods: `pick_team` (team of a joining player), `check_winner`
   (return `Some(Winner::Player(id) | Winner::Team(t) | Winner::Draw)` to end the match).
3. Extra rules: a separate `GamePlugin` with hooks, added after the mode (plugins run in
   the order added). Examples: `on_trigger` (the template's jump pad gives +5:
   `if trigger.kind == TriggerKind::JumpPad { ctx.add_score(trigger.player, 5) }`;
   `trigger.name` is the volume entity's `Name`), `on_damage` (return
   `DamageVerdict::Cancel`, or change `event.amount`), `on_kill`, `on_pickup`, `on_tick`
   (use `ctx.tick`, never the clock).
4. Game state clients must see (a flag, a capture timer): a component with
   `#[derive(Debug, Clone, PartialEq, lightgo::lg_reflect::Replicate)]`, registered in the
   plugin's `register_replicated`, spawned in `ctx.world` (e.g. in `on_server_start`).
   Clients read it from `NetSession::replicated()`. Needs `lg_reflect` as a direct
   dependency (the template has it).
5. Test it headless with `lightgo::lg_game::testing::TestMatch` (a server and bot clients
   in one process; see docs/learn/24 section 6), then play: `cargo run -- server` and two
   `cargo run -- --connect 127.0.0.1:27015`; hold Tab for the scoreboard.

Rules for hook code: deterministic (no wall clock, no unseeded random, iterate sorted:
`ctx.players()` is), no client prediction (hooks run only on the server).

## 7. Package it for players

```sh
lightgo package                         # in the game folder: dist/<Game>/ (release, no editor)
lightgo package --server --archive zip  # + headless dedicated server, + an archive
```

(In the engine repository: `cargo run -p lightgo-cli -- package --project <game folder>`.)
Or the MCP tools: `package_game {server?, archive?, target?, all_assets?, out?}` starts a
background job and returns `{job}` immediately; then call
`package_status {job, wait_secs: 30}` until `state` is `done` (folder, files, bytes,
warnings) or `failed` (error). A build takes 1-10 minutes; one job at a time; `out` must
be inside the project.

What ships: the scenes in `scenes/`/`assets/`, the prefabs and models they reference
(followed transitively), the sounds, `weapons.json`, `mode.json`, plus
`[package.metadata.lightgo] extra_files`. **Read the warnings**: each one names a file a
scene references that does not exist (fix the reference or add the file). Files a scene
does not reference (loaded by computed names) need `extra_files` or `all_assets: true`.
Details: `docs/learn/26-packaging.md`.

## Limits of the game API (first version)

No HUD/menu hooks (the scoreboard is the engine's), weapon sounds/effects only from the
engine's set, hooks cannot add predicted behaviour, rules files need a server restart.
Do not try to work around these from the game crate; they need engine changes
(`docs/learn/24-gameplay-framework.md`, section 7).
