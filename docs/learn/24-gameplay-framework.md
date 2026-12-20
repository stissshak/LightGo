# 24. The gameplay framework: weapons as data, server hooks, game modes, replicated components

Until now the rules of the game were engine code: two weapons in a Rust array, one way to
play (shoot, respawn, forever), and the only per-game knob was the starting loadout. This
milestone turns the rules into things a game supplies:

- **Weapons as data:** a `weapons.json` per game. The server sends its table to every
  client when they connect, so the client predicts with exactly the server's numbers.
- **Movement tuning per game**, sent the same way.
- **Server hooks:** game code that runs inside the server's tick: when a player joins,
  takes damage (change it, cancel it), dies, picks something up, enters a trigger volume,
  and every tick.
- **Game modes:** deathmatch and team deathmatch with a warmup, a score limit, a time
  limit, an end screen and the next match. A Tab scoreboard on the client.
- **`#[derive(Replicate)]`:** mark a component, put it on an entity in the server's game
  world, and clients get a copy, kept up to date through the snapshots.

```sh
cargo run -p server                     # the arena: deathmatch, first to 20 (games/arena/mode.json)
cargo run -p client -- --connect 127.0.0.1:27015    # hold Tab for the scoreboard
cargo run -p server --example bot_client -- --script shoot --secs 60   # a bot to fight
cargo test -p lg_game --test gameplay -- --nocapture   # hooks, handshake, modes, bandwidth
```

## Where the code is

| file | what |
|---|---|
| `crates/lg_engine/src/combat/weapon.rs` | `WeaponDef` (now `Reflect`), `WeaponTable` (load, validate, JSON), weapon logic taking the table |
| `crates/lg_net/src/replication/welcome.rs` | the welcome message (rules + content hash) and the client's `Hello` answer |
| `crates/lg_net/src/replication/messages.rs` | snapshots' replicated-entity section (`NetEntity`) |
| `crates/lg_reflect/src/replicate.rs`, `lg_reflect_derive/src/replicate.rs` | `#[derive(Replicate)]`: compact binary encoding, net ids, `ReplicaRegistry` |
| `crates/lg_game/src/project.rs` | `Game::with_weapons_file`, `GamePlugin`'s server hooks |
| `crates/lg_game/src/rules.rs` | hook events, `ServerCtx`, scores, `MatchState`, `GameMode` + `ModeRules` (the match flow), `Scoreboard` |
| `crates/lg_game/src/replicate.rs` | game world <-> snapshot entities (server and client halves) |
| `crates/lg_game/src/server.rs`, `client.rs` | the join handshake, hooks in the tick, replicated state in and out |
| `crates/lg_game/src/testing.rs` | `TestMatch`: a whole online match in one test, on a fake clock |
| `crates/lg_fpskit` | `Deathmatch`, `TeamDeathmatch`, `with_mode_file` |
| `games/arena/weapons.json`, `mode.json` | the arena's rules |

## 1. Weapons as data

A weapon is a row of numbers: fire mode (hitscan with range and damage falloff, or a
projectile with speed, gravity, splash, knockback), damage, headshot multiplier, ticks
between shots, magazine, ammo, reload and switch times, recoil, and the names of its
sound and visual effect. Before, they lived in `const WEAPONS: [WeaponDef; 2]`. Now a
`WeaponTable` is loaded from the game's `weapons.json` (`Game::with_weapons_file`):

```json
{"weapons": [
  {"name": "rifle", "fire": {"Hitscan": {"range": 200.0, "falloff_start": 25.0, ...}},
   "damage": 25.0, "fire_interval_ticks": 6, "magazine": 30, ..., "sound": "rifle_shot"},
  {"name": "launcher", "fire": {"Projectile": {"speed": 25.0, "splash_radius": 3.5, ...}}, ...}
]}
```

The file format is not a new parser: `WeaponDef` derives `Reflect` (doc 09), so the same
machinery that reads scene files reads it, gives MCP its JSON Schema, and rejects a wrong
type with a precise message. `WeaponTable::validate` adds the rules types can't say: 1 to
7 weapons, a fire interval of at least one tick, finite numbers, a magazine that isn't
empty.

**Why the table is passed around, not a global.** Every function that used `WEAPONS`
(firing, recoil, rockets, pickups) now takes `&WeaponTable`. A global would be simpler,
but an online client must predict with the *server's* table, which it only learns after
connecting, and a test may run several servers with different tables in one process.
Passing it makes "which rules?" explicit at every call.

**Why 7 weapons:** the weapon request in each input is 3 bits (slots 1..=7, 0 = keep);
the snapshot sends ammo for as many weapons as the table has.

## 2. The welcome handshake

Prediction (doc 06) only works if client and server run *the same* simulation. With
rules as data, a client with an older `weapons.json` would predict wrong damage, rates and
recoil, get corrected constantly, and nobody would know why. So the rules travel with the
connection:

```text
client                                   server
  | -- connect (transport handshake) ---> |
  | <-- MSG_WELCOME part 1..n (reliable) - |  game name, tick rate, weapon table,
  |                                        |  movement config, loadout, replicated
  |                                        |  component table, + FNV-1a hash of all of it
  | -- MSG_HELLO Ready{hash} ------------> |  (or Reject{reason})
  |                                        |  hash matches: the player joins
  | <-- snapshots ------------------------ |  (`on_player_join` hooks run here)
```

- The welcome is split into parts of at most 1000 bytes because the transport doesn't
  fragment (a weapon table with 7 weapons is ~600 bytes, with room to grow).
- The **content hash** covers every byte of the rules. The client recomputes it from what
  it decoded and answers with it; the server only lets in a client whose hash matches. That
  catches a corrupted or truncated welcome and a client that couldn't apply it.
- The client **refuses** (`Hello::Reject`) a welcome it can't honour: a replicated
  component type it doesn't know (a client of another game, or an older build), or a
  different tick rate. It disconnects and shows `NetStatus::Rejected` with the reason.
- The client starts predicting only after the welcome, with the welcome's movement
  config and weapons, so there is no window where it guesses.

This changed the wire format, so `PROTOCOL_ID` is now `0x4C470005` (old builds ignore new
ones at the transport level, before any of this).

## 3. Server hooks

A game plugs code into the server's tick through `GamePlugin` (doc 21) methods:

| hook | when | can |
|---|---|---|
| `on_server_start` | first tick | spawn rule state (a `MatchState`, flags) |
| `on_player_join` / `on_player_leave` | after the welcome / on disconnect | assign a team, reset scores |
| `on_damage(&mut DamageEvent) -> DamageVerdict` | every hit, before it is applied | change `amount`, `knockback`; `Cancel` it |
| `on_kill(&KillEvent)` | a player died | score it, change the respawn time |
| `on_pickup(&PickupTaken)` | an item was taken | anything |
| `on_trigger(&TriggerEvent)` | a living player entered a trigger volume this tick | score a jump pad, a goal |
| `on_tick` | end of every tick | timers, the match state machine |
| `is_relevant(world, entity, player)` | building a snapshot | hide a replicated entity from a player |

Inside a tick the order is fixed: inputs, respawns, movement, weapons (each damage event
through `on_damage`, then applied; deaths through `on_kill`), pickups (`on_pickup`),
triggers (`on_trigger`), `on_tick`, snapshots. Plugins run in the order the game added
them, so a later plugin sees and can override an earlier one's decisions (the test
`no_friendly_fire_in_team_deathmatch` puts everyone on one team after the mode chose).

Hooks get a `ServerCtx`: the server's **game world** (an ECS `World` holding a player
entity per player with `PlayerInfo` + `PlayerScore`, and whatever the game spawns), the
tick, `dt`, and methods for the engine state a rule needs: `position`, `health` /
`set_health`, `teleport`, `respawn`, `set_respawn_tick`, `score` / `add_score`, `team` /
`set_team`, `find::<T>()`.

**Which hooks run in client prediction? None.** The client predicts only its own
movement and weapon (doc 06/07): things that must feel instant. Rules (scores, who may
hurt whom, when the match ends) are decided by the server only and reach clients through
replicated state. That keeps hooks simple (no rollback, no "it ran twice") but it means a
hook that changes something the client predicts, like cancelling damage that killed or
teleporting a player, shows up as a correction one round trip later. Fine for rules,
wrong for things the player does every second: those belong in the predicted simulation
(movement, `WeaponDef`), not in hooks.

**Determinism.** Hooks run inside the authoritative tick, so the same rules apply as for
any simulation code (CLAUDE.md): no wall clock (use `ctx.tick` and `ctx.dt`), no unseeded
randomness, iterate in a fixed order (`ctx.players()` is sorted). The test
`hooks_run_in_order_and_deterministically` runs the same match twice and compares every
hook call and its tick.

## 4. Game modes

Most of a mode is the same in every mode: a warmup, then play until a score or time
limit, an end screen, the next match. `lg_game::rules::ModeRules<M>` is that flow, as a
`GamePlugin`; a `GameMode` (`M`) only says how it scores and who wins:

```text
 Warmup --(warmup over, enough players)--> Playing --(score limit / time up)--> Ended
   ^                                         (kills score)                (damage off,
   +-------------------(end_ticks over: scores reset, everyone respawns)-----winner shown)
```

The numbers come from a `mode.json` (`ModeConfig`: score limit, time limit in ticks,
warmup, end screen, respawn delay, teams, friendly fire, minimum players). Times are in
ticks because the simulation never reads the clock.

`lg_fpskit` has two modes: `Deathmatch` (kill +1, suicide -1) and `TeamDeathmatch`
(players join the smallest team, a team's score is the sum of its players', team kills
cost a point, no friendly fire unless the file says so). `with_mode_file("mode.json")`
picks one by `teams`. Why a separate crate? The engine core keeps the *mechanism*
(hooks, scores, match flow); which modes exist is shooter policy, and a racing or co-op
game shouldn't carry it. It is also the example of a gameplay plugin crate built only on
public API.

Points can come from anywhere, not only kills: the template's jump pad gives 5 points in
`on_trigger`, and `ModeRules` checks the score limit every tick of play.

The match state (`MatchState`) and scores (`PlayerScore`) are replicated components (next
section), so the client's scoreboard is just a view of them (`Scoreboard::from_world`,
Tab in the client, a one-line state at the top of the HUD).

## 5. `#[derive(Replicate)]`

How do scores, the match state or a game's own `Flag { team, carried_by }` get to the
clients? Before, everything in a snapshot was hand-written encoding (doc 06b). Now:

```rust
#[derive(Debug, Clone, PartialEq, lg_reflect::Replicate)]
struct Flag { team: u8, carried_by: Option<u32> }

impl GamePlugin for Ctf {
    fn register_replicated(&self, r: &mut ReplicaRegistry) { r.register::<Flag>(); }
    fn on_server_start(&self, ctx: &mut ServerCtx<'_>) { ctx.world.spawn((Flag { team: 1, carried_by: None },)); }
}
// client: session.replicated() is a World with the same Flag, updated every snapshot
```

What happens:

1. **Encoding.** The derive writes a compact binary form, field by field in order:
   integers as varints (small numbers take 1 byte; signed ones zigzag-encoded so -1 is
   small too), floats as their exact bits (no rounding: what the server has is what the
   client gets), `Option` as a flag byte + value, `Vec`/`String` with a length, fieldless
   enums as a `u8`. Decoding checks everything (truncation, bad enum index, overlong
   varint, trailing bytes) and returns an error, never panics.
2. **Ids.** Each type gets a stable **net id**: the FNV-1a hash of its name (`"Flag"`, or
   `#[replicate(name = "...")]`). The welcome lists the server's `(id, name)` table; the
   client checks every one is known locally with the same name and refuses otherwise.
   Snapshots then refer to a type by its *index* in that table (1 byte), not the 4-byte id.
3. **Entities.** On each snapshot tick the server collects every game-world entity with a
   replicated component, gives it a `NetId` (never reused while the server runs, so a
   client can't confuse a new entity with a despawned one), and encodes its components.
4. **Delta.** A snapshot carries the replicated entities as a diff against the client's
   acked baseline snapshot (the same baseline as everything else, doc 06b): only
   components whose bytes changed, components removed, entities despawned. A whole
   component is resent when any field changes.
5. **Client.** `ClientReplicator` mirrors the newest snapshot's list into its own small
   `World` (one entity per `NetId`), which game code and the HUD read. Unknown indices or
   bad bytes (a buggy or hostile server) are skipped and counted, never trusted.
6. **Budget.** A snapshot must fit one 1174-byte message. If the replicated changes don't
   fit next to the players, the server sends as many as fit (in id order) and the rest
   in the following snapshots: the delta baseline makes them converge. (Known gap: an
   entity with a low id that changes every snapshot can starve higher ids when the budget
   is tight; priorities come with interest management.)
7. **Relevance.** `GamePlugin::is_relevant(world, entity, player)` can hide an entity from
   a player (default: everything is sent). It's the seam for interest management later
   (only send what a player can see or hear); today it's just a filter.

**What it costs** (`cargo test -p lg_game --test gameplay replicated_bandwidth --
--nocapture`):

| | bytes |
|---|---|
| `PlayerScore` encoded / `Flag` / `MatchState` | 4 / 3 / 8 |
| 16 players' info + scores + the match state, full snapshot | 233 |
| the same after a kill (2 scores changed), delta | 21 |
| nothing changed, delta | 0 |
| a 2-player match, average snapshot without / with a `Flag` changing every 0.5 s | 29.4 / 31.0 |

Rarely changing state (scores, match state, a flag) is nearly free. A component that
changes every tick (a moving platform's `Transform`, 40 bytes) would cost its full size in
every snapshot, which adds up quickly with many entities.

**Next steps** for replication: per-field change masks (send only the changed fields),
quantized floats (`#[replicate(quantize = 0.01)]`, as the player positions already do,
doc 06b), interpolation of replicated transforms on the client, client-to-server
replicated state (none today: clients only send inputs), and real interest management
behind `is_relevant` (distance, line of sight, team).

## 6. Testing rules: `TestMatch`

`lg_game::testing::TestMatch` runs a server and N real clients in one process over the
in-memory network with a fixed 20 ms latency, on a fake clock: a simulated minute takes
about a second, and every run is identical. Each client gets a `Brain` (an `AimBot`, `Idle`,
or any closure from tick to input). Game projects can use it to test their own modes:

```rust
let mut m = TestMatch::new(2, |server| server.add_plugin(Arc::new(my_mode())));
let mut brains: Vec<Box<dyn Brain>> = vec![Box::new(AimBot::new(BotConfig::default(), 1)), Box::new(Idle)];
assert!(m.run_until(Duration::from_secs(60), &mut brains, |m| /* match ended */ true));
```

## 7. Limits (first version)

- Weapon names, sounds and effects are data, but sounds must be one of the engine's
  (`rifle_shot`, `rocket_launch`, ...), effects `tracer` or `rocket`, and weapon keys are
  1 and 2 in the client.
- Hooks are server-only and can't add new *predicted* behaviour.
- No HUD hooks yet: the scoreboard and match line are the engine's (stage D).
- Replicated components are whole-component diffs, server to client only.
- Changing `weapons.json` or `mode.json` takes a server restart (hot reload of rules:
  later; it would need a new welcome mid-game).
