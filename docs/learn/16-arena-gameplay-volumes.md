# 16: Arena gameplay volumes (trigger boxes, jump pads, teleporters) and pickups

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
| `crates/lg_editor/src/volumes.rs` | Create menu entries, icons, trigger wireframes, teleporter line |
| `crates/lg_engine/src/pickup.rs` | `Pickup`, `PickupKind`, `PickupItems`; pickup rules, overheal decay (section 6) |
| `crates/lg_engine/src/combat/{mod,weapon}.rs` | armor (`absorb_damage`), reserve ammo, owned weapons, `Loadout` |
| `crates/lg_game/src/pickups.rs` | the server's pickup tick: who takes what, ties, respawn timers |
| `crates/lg_game/src/client_combat.rs` | pickup events -> sounds, weapon grant replay |
| `crates/lg_game/tests/pickups.rs` | online test: health pack + launcher taken, respawn seen by both clients, zero corrections |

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

## 6. Pickups: health, armor, ammo, weapons

Quake-style items: a health pack lies on the floor, you walk over it, it vanishes, and it
comes back 20 seconds later. Controlling the map's items (and knowing when they come
back) is half of arena shooter strategy, which is why the rocket launcher now comes
*only* from a pickup: players spawn with the rifle (`Loadout::default()`).

### The pieces

- `lg_engine::pickup::Pickup { kind, respawn_secs, radius }`: a reflected component on an
  entity with a `Transform`. `kind` is `Health { amount, overheal }`, `Armor { amount }`,
  `Ammo { weapon, amount }` or `Weapon { slot }`. No `TriggerVolume`: a sphere of
  `radius` around one point is all an item needs (sphere vs. the player's box: clamp the
  item's position into the box, compare the distance with the radius).
- `PickupItems::from_world`: every pickup of the level in **entity order**. That order is
  the item's *index*, and the index is all the network ever says about an item. Server
  and clients build the list from the same scene file, so item 3 is the same item
  everywhere (the same trick as the collision boxes and the volumes in section 5).
- The rules (`lg_engine::pickup::apply_pickup`), all integer math:
  - health: +amount up to **100**; `overheal` items go up to **200**, and everything above
    100 decays **1 point per second** (on every tick that is a multiple of 64: no timer
    to store, and it can't depend on when you picked it up);
  - armor: up to **100**. A hit of `d` damage takes `ceil(2d/3)` from armor (as long as
    there is armor) and the rest from health (`combat::absorb_damage`; 25 damage with
    armor = 8 health + 17 armor). Armor starts at 0 on every spawn;
  - ammo: reserve rounds (rifle max 180, launcher max 20). The reserve is finally real:
    a reload moves `min(magazine space, reserve)` rounds, and with an empty reserve
    there's nothing to reload;
  - weapon: owned from now on, full magazine + its spawn reserve; already owned: ammo;
  - an item that would do nothing (full health, full armor, full reserve) is **not**
    taken: it stays for someone who needs it.

### Server authority: who took it?

Items are *contested*: two players run for the same mega health and exactly one gets it.
Only the server can decide that, because only it knows where everyone was on the same
tick. `lg_game::pickups::ServerPickups::tick` runs after movement and combat every tick:

1. items whose respawn tick has come are back (so an item can be taken on the very tick
   it respawns);
2. for each available item, in item order: the alive players touching it, by
   **ascending player id**; the first one it helps takes it;
3. the item is gone until `tick + respawn_ticks`; everyone gets a `Pickup { item, player }`
   event, and the availability bitset changes.

**Ties.** Two players touching an item on the same tick: the lowest id wins. That is
arbitrary, but it's *deterministic* and written down. The alternatives are worse:
"whose packet arrived first" rewards a low ping, "whoever the hash map lists first"
changes from run to run. And "the same tick" is a 1/64 s window, below anything a
human can perceive, so the arbitrary rule almost never matters.

**After combat, not before.** A player killed this tick picks nothing up, and health
taken now protects from the next tick's shots, never retroactively from this tick's.

### What goes over the wire (protocol `0x4C470003` -> `0x4C470004`)

(Later `0x4C470005`: the welcome handshake and replicated components, doc 24. Players
entering volumes also fire the server's `on_trigger` hooks there.)

- **Availability**: one bit per item in the snapshot (`ItemStates`, at most 64 items, so
  a `u64`). Delta coded by omission: a snapshot carries the bits only when they differ
  from its baseline's (flags bit 4); a full snapshot carries them whenever the level has
  items. Items change a few times a minute, so nearly every snapshot spends **0 bytes**
  on them; the worst case is 1 + 8 bytes. Clients show or hide item meshes from this
  state, nothing else. Why a state and not just events? Events can be dropped (only the
  newest 32 fit a snapshot) and a player who joins late never saw them; a state is
  always right.
- **Events**: `GameEventKind::Pickup { item, player }`, repeated in the snapshots until
  acked like hit markers (fast, no resend delay). They drive the pickup sound and the
  weapon replay below.
- **Own combat**: `armor`, the reserve per weapon and the owned-weapons bits.

The worst-case full snapshot (16 players, 20 rockets, 32 events, 64 items) is 863 B, under
the 1174 B message limit.

### Why pickups are *not* predicted

Movement through pads is predicted (section 2) because a correction there is a visible
rubber band. A pickup is different:

- **It is contested.** The client only knows where the *other* players were a round
  trip ago. If it predicted "I took the mega health" and the server gave it to the
  player who got there 5 ms earlier, the client would have hidden the item, played the
  sound and shown +100 health that never happened, then had to undo all of it. A false
  "you got it" is much worse than a late one.
- **The cost of waiting is small.** The item vanishes and the sound plays one round trip
  later (50-100 ms). You are already past the item by then; nothing about your movement
  depends on it (items don't block or push).
- **Health isn't predicted anyway.** Damage is server-only; predicting health gains but
  not losses would make the number jump around.

One thing *must* not be late, though: ammo and weapons are part of the **predicted**
weapon state (ammo, reloads, which weapons can be selected). If the client ignored the
pickup, its predicted weapon state would disagree with the server's from the pickup
tick on: a "weapon correction" every time. The event tells us exactly which tick and
which item, and the grant is pure integer math, so before comparing with the server the
client *replays* the grant on its predicted history at that tick
(`ClientCombat::replay_grant`) and re-steps the later ticks. Result: zero corrections
from pickups (checked by `crates/lg_game/tests/pickups.rs`). It's the same idea as
prediction itself: don't guess what the server will decide, but once you know, apply
it exactly as the server did.

### Timing fairness

- **Respawn timers are ticks, not seconds.** `respawn_secs` becomes
  `ceil(secs * 64)` ticks when the level loads; the server counts ticks. Every client
  sees the item come back on exactly the same server tick (the test checks it's
  `pickup tick + respawn ticks` on both clients), whatever its frame rate.
- **Nobody sees it early.** Clients render remote players in the past (interpolation)
  but show items from the newest snapshot, so an item appears to everyone at
  "server tick + their one-way latency". A low ping helps a little, as with everything
  online; the server-side tie rule makes sure it doesn't help *beyond* that (no
  first-packet-wins).
- **Taking is decided at the server tick, with server positions.** There is no lag
  compensation for pickups (unlike hitscan): rewinding would let two players take the
  same item "in the past". Your position on the server is the one your own inputs
  produced, so for the taker what you see is what you get, one RTT late.
- **Listen for it.** Others' pickups play a quieter positional sound: in Quake, hearing
  the mega health being taken is how you start its 35 s timer in your head.

## 7. Local play: running the server rules in-process

Pickups, damage, death and respawn are *server* rules (`lg_game::server`,
`combat.rs`, `pickups.rs`). Offline play used to be a different program path: the
client's own `Game` simulated movement only, so items were decoration and nobody could
be hurt. Two ways to fix that:

1. **Extract a `LocalGame`** that calls the same rule functions directly (combat, pickups,
   respawn) without a network. Cheaper per tick, but it is a *second caller* of every
   rule, with its own ordering and its own copy of "what happens in a tick". Every future
   rule has to be wired twice, and the two drift apart.
2. **Host the real `GameServer` in-process** and connect the local player with a real
   `NetSession` over `lg_net`'s `MemoryNetwork` (packets are byte buffers in a shared
   queue: no sockets, no latency, no loss).

LightGo does (2): `lg_game::LocalHost`. Offline play is then *by construction* the same
game as online: same tick order, same lag compensation, same snapshots. The client's
online code (`crates/lg_client/src/net_game.rs`) is reused as-is for the HUD, kill feed,
effects and sounds; `NetGame::local` only adds "tick the in-process server first".

**Bots for free.** Each demo bot (`LIGHTGO_DEMO_BOTS=N`) is one more `NetSession` driven
by `lg_game::AimBot`, the same bot the headless tests use. They aim at what *their*
client draws, so they even exercise lag compensation, and they can be shot, die and
respawn like anyone else.

**Time.** Gameplay never reads the wall clock, and the transport's timeouts would fire
during a long pause if it did. `LocalHost` keeps a *virtual* clock that only moves by the
frame times it is given: paused = advance by zero, single step = advance by exactly one
tick (`1/64 s`). So the remote-control `pause`/`step` still work offline.

**Cost.** Measured in `crates/lg_game/tests/local.rs`: about 0.09 ms per tick for the
server plus five sessions (player + 4 bots) in a release build, i.e. ~6 ms of CPU per
second. Encoding a snapshot is cheap next to rendering a frame.

**Trade-off.** The in-process server builds collision once, from the level file, like a
real server: tools that move boxes while you play change what is drawn but not what you
bump into. `LIGHTGO_SIMPLE_OFFLINE=1` keeps the old movement-only simulation whose
collision follows live edits (handy when blocking out a level with the MCP tools).

### Exercises (local play)

1. Make collision follow live edits in local play: when `LevelCollision` changes, hand the
   new `AabbWorld` to both the server and the local session in the same frame. Why must
   both change *on the same tick*?
2. Measure the overhead in a debug build. Which part dominates: encoding, decoding or the
   simulation?


1. Make a "kill floor": a `TriggerVolume` with a new `Hazard { damage_per_second }`.
   Where must the damage be applied, and does it need prediction?
2. Pads currently ignore the incoming velocity. Add `additive: bool` (Quake 3
   `trigger_push` vs. a "boost" pad). What has to change in the tests?
3. Respawns also jump players across the map. Bump `teleport_seq` in the server's respawn
   too, and remove the 4 m distance guess: what breaks?
4. Predict your own pickup *cosmetically* (hide the item and play the sound at once,
   restore it if the server's next snapshots don't confirm it within one RTT). What do
   you need to remember per item, and what happens when two players both predict it?
5. Add Quake's "armor decays above 100" rule like the overheal decay. Which tests
   change?
