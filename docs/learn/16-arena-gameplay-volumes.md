# 16: Arena gameplay volumes (trigger boxes, jump pads, teleporters)

Quake-style arenas are made of a few simple pieces that change how you move: a **jump
pad** throws you onto a platform, a **teleporter** sends you across the map. This milestone
adds them as ordinary reflected components, so the editor, the MCP tools and scene files
handle them like any level piece, and, more interesting, makes them work **online
without a single prediction correction**.

Read `04-game-loop-and-movement.md` (the pure `step` function and the determinism rules)
and `06b-replication.md` (prediction, reconciliation, interpolation) first.

Code map:

| File | What it does |
|---|---|
| `crates/lg_engine/src/gameplay.rs` | `TriggerVolume`, `JumpPad`, `Teleporter`; `GameplayVolumes` (world-space list); `apply_volumes`, `step_with_volumes`; `JumpPad::launch_toward` |
| `crates/lg_engine/src/movement/mod.rs` | `MoveState::trigger_cooldown` and `MoveState::teleport_seq` |
| `crates/lg_engine/src/player.rs` | the offline movement system calls `step_with_volumes` |
| `crates/lg_game/src/gameplay.rs` | `volumes_from_world` (teleporter destinations by `Name`), `gameplay_volumes_system`, `level_simulation` (collision + volumes from a level file) |
| `crates/lg_net/src/replication/{server,prediction}.rs` | the server tick and the client prediction both run `step_with_volumes` |
| `crates/lg_net/src/replication/messages.rs` | wire format: own trigger state, remote `teleport_seq` (protocol `0x4C470003`) |
| `crates/lg_net/src/replication/interpolation.rs` | remote players snap when `teleport_seq` changes |
| `scenes/arena_demo.json` | the test level with two jump pads and a teleporter pair |
| `crates/lg_game/tests/arena.rs` | online test: pad + teleport, zero corrections, remote snap; scene round trip |
| `apps/editor/src/volumes.rs` | Create menu entries, icons, trigger wireframes, teleporter line |

## 1. Trigger volumes: boxes you overlap instead of hitting

A `BoxCollider` is solid: the movement sweep stops at it. A `TriggerVolume` is the same
kind of box (local `center` + `half_extents`, placed by the entity's `Transform`) but
nothing collides with it. Instead, after each movement step we ask "does the player's box
**overlap** the volume's box?". Two axis-aligned boxes overlap when their intervals
overlap on all three axes:

```text
a.min.x < b.max.x && a.max.x > b.min.x   (and the same for y and z)
```

Strict `<` on purpose: a player standing exactly *next to* a volume (touching faces) is not
inside it.

A volume alone does nothing. Its effect comes from a second component on the same entity:

- `JumpPad { launch_velocity }`: set the player's velocity;
- `Teleporter { destination, keep_velocity, exit_speed }`: move the player.

A pad is usually three things on one entity: a flat visible mesh (`StaticMesh` +
`MaterialOverride` to make it glow), a thin solid `BoxCollider` you can stand on, and a
`TriggerVolume` slab sitting just above the top, where your feet are.

### The rule, once per tick, per player

```text
1. trigger_cooldown -= 1 (not below 0)
2. if trigger_cooldown > 0: nothing
3. else: the first volume (entity order) the player overlaps fires, and
   trigger_cooldown = ceil(0.25 s / dt)   (16 ticks at 64 Hz)
```

Why a cooldown? A pad volume is a few cm thick and you leave it within a tick or two, but
for those ticks it would keep *re-setting* your velocity. And a teleporter whose exit sits
inside another teleporter would bounce you back and forth forever. A quarter second of
"no triggers" fixes both. ("Per player" is natural here: the counter lives in each
player's `MoveState`.)

Why "first in entity order"? Determinism: if two volumes overlap, every machine must pick
the same one. Entity order is the same on every machine that loaded the same file.

## 2. Why jump pads must be predicted

Remember how prediction works: the client runs `step` for its own player immediately with
its own input, and later compares with the server's answer **bit for bit**. Any difference
is a *correction*: rewind to the server state, replay the inputs in flight, and the camera
glides (or snaps) to the corrected place.

Now imagine the pad only on the server:

```text
tick 100  client: walking over the pad (y = 0)      server: launched, vy = 12 m/s
tick 101  client: y = 0                             server: y = 0.18
...       (the snapshot for tick 100 arrives ~RTT later)
tick 110  correction! rewind to tick 100, replay 10 inputs -> you are 1.8 m up
```

Every pad use would be a visible rubber band, ~100 ms late. The cure is the same as for
everything else in our movement: **the client simulates the pad too**, with exactly the
same rule, the same data, on the same tick. Then its prediction *is* the server's result
and there is nothing to correct. `crates/lg_game/tests/arena.rs` checks precisely this:
a bot walks over a pad and through a teleporter over a 40 ms link, and its prediction
needs **zero** corrections after start-up.

For that to hold, three things must be identical on both sides:

1. **The code**: both call `lg_engine::step_with_volumes` = `step` then `apply_volumes`.
2. **The data**: both build `GameplayVolumes` from the same level file with the same
   function, `lg_game::level_simulation` (exactly like the collision world). The server
   and the client must be started with the same `LIGHTGO_LEVEL`.
3. **The state**: everything the volumes read or change is in `MoveState`, which the
   prediction stores per tick, rewinds and replays. That is why the cooldown is a field
   of `MoveState` and not a side table "player -> last pad time": during a replay after a
   correction, the cooldown must be rewound together with the position, or the replay
   would launch from a pad the original run had skipped. And because it is state, the
   server sends it in the own-player part of the snapshot (losslessly, like the rest).

## 3. Determinism: what math is allowed in the tick

The rules of `04-game-loop-and-movement.md` apply: only `+ - * /` and `sqrt`, which
IEEE-754 rounds correctly (same bits on every CPU), and trig only through `sim_math`
(the pure-Rust `libm`). `apply_volumes` needs no trig at all:

- a pad does `velocity = launch_velocity` (an assignment);
- a teleport needs the exit direction. The destination's facing is computed **once**,
  when the volumes are built: `yaw = sim_math::atan2(-f.x, -f.z)` of the destination's
  `-Z` axis, and `forward = (-sin yaw, 0, -cos yaw)` with `sim_math::sin_cos`. The tick
  only multiplies `forward * speed`.

`clippy.toml` in `lg_engine` and `lg_game` forbids `f32::sin`, `atan2`, ... so a slip is a
lint error, not a desync found weeks later.

The golden movement test (`demo::tests::golden_demo_final_position`) still passes
unchanged: `step` itself did not change, the new `MoveState` fields start at 0, and
`apply_volumes` with no volumes only counts the cooldown down (tested in
`gameplay::tests::without_volumes_the_step_is_unchanged`).

### Velocity, or "target + apex"?

`JumpPad` stores the **launch velocity**. A designer thinks "land *there*, peak *this*
high", so `JumpPad::launch_toward(from, target, apex_height, gravity)` computes it:

```text
vy      = sqrt(2 g h)                  (rise h: kinetic energy v^2/2 = g h)
t_up    = vy / g                       (time to the apex)
t_down  = sqrt(2 (apex - target.y) / g)  (fall from the apex to the target height)
v_xz    = (target - from)_xz / (t_up + t_down)
```

Why store the velocity and not the target? Applying it is a single assignment in the tick
(no extra float math to keep in sync), and the pad keeps doing the same thing even if a
tool changes `MoveConfig::gravity` live; re-run the helper if you want it to follow the new
gravity. Our movement integrates gravity half before and half after the move, which
follows the exact parabola, so the real apex lands within a few cm of the requested one
(`jump_pad_trajectory_reaches_target_apex_and_lands_on_target`).

Note the launch *replaces* the velocity (Quake's `trigger_push`): every launch flies the
same arc whatever speed you came in with. It also sets `on_ground = false`, because a
grounded player's next step zeroes the vertical velocity (that is how walking works) and
would eat the launch.

## 4. Teleports and interpolation

A teleport moves your feet to the destination's position, turns you to face along its
`-Z`, and sets the horizontal velocity along that direction: your incoming horizontal speed
(`keep_velocity`, at least `exit_speed`) or exactly `exit_speed`.

For **your own** player that is just predicted state like a pad launch. Only the
rendering needs care: the camera is drawn between the previous and the newest tick
(64 Hz ticks, 144 Hz frames). Across a teleport that blend would show one frame of the
camera halfway, maybe inside a wall. `NetSession::own_view` therefore skips the blend
when `teleport_seq` changed between the two ticks.

For **other** players it matters more. They are drawn ~100 ms in the past by blending
between two snapshots (`06b`). The interpolation already snapped when two samples were
more than 4 m apart (a guess at "respawn or teleport"). But a teleporter can move you 3 m
through a wall, and a fast player covers 1 m per snapshot; no distance threshold can tell
the two apart. So the server now **says** it: `MoveState::teleport_seq` is a wrapping
counter, bumped on every teleport, and replicated for every player. Two samples with
different counters are never blended: the player is drawn at the old spot until the
sample that shows the new one, then cut. The online test measures it: the watching client
never draws the teleporting player more than a few cm from somewhere the server really
had them (without the counter: 1.2 m off, mid-air between entry and exit).

### Wire format changes (protocol `0x4C470002` -> `0x4C470003`)

- Own state: field-mask bit 6 (`OWN_TRIGGERS`) adds `u16 trigger_cooldown` + `u8
  teleport_seq` (3 bytes, and only when they changed vs. the delta baseline).
- Remote players: the "extra" bytes after alive/weapon and `fire_seq` gain `teleport_seq`
  (full entries: always, +1 byte; delta entries: only with mask bit 7, which now also
  fires when the counter changes).
- Worst-case full snapshot (16 players, 20 rockets, 32 events) grows by 18 bytes (15
  remote entries + the 3 own bytes) to 869 B, well under the 1174-byte message limit
  (`snapshot_fits_with_16_players_and_20_projectiles` in `lg_game`'s combat tests).

The protocol id changed, so old and new builds ignore each other instead of misreading the
bytes.

## 5. Level files, online

Until now, scene-file levels (`.json`) were offline-only, because the server built its
collision from the glTF nodes. `lg_game::level_simulation(&LoadedLevel)` now gives both
sides the same `(AabbWorld, GameplayVolumes)`:

- glTF level: collision from the nodes (unchanged), no volumes;
- scene level: spawn the entities into a scratch `World`, collision from their
  `BoxCollider`s (entity order, exactly what the offline game builds), volumes from their
  `TriggerVolume`s.

```sh
LIGHTGO_LEVEL=scenes/arena_demo.json cargo run --release -p server
LIGHTGO_LEVEL=scenes/arena_demo.json cargo run --release -p client -- --connect 127.0.0.1:27015
```

Offline (and in the editor's play mode), `gameplay_volumes_system` rebuilds the
`GameplayVolumes` resource whenever the entities change (recompute and compare, like the
collision), so moving a pad with a tool takes effect on the next tick.

## Exercises

1. Make a "kill floor": a `TriggerVolume` with a new `Hazard { damage_per_second }`.
   Where must the damage be applied, and does it need prediction?
2. Pads currently ignore the incoming velocity. Add `additive: bool` (Quake 3
   `trigger_push` vs. a "boost" pad). What has to change in the tests?
3. Respawns also jump players across the map. Bump `teleport_seq` in the server's respawn
   too, and remove the 4 m distance guess: what breaks?
