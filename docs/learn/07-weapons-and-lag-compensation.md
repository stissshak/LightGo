# 07: Weapons, damage and lag compensation

Milestone 6 turns "walking around online" into a shooter: two weapons (a hitscan rifle and
a rocket launcher), health, deaths, respawns, a kill feed, and the trick that makes
hitscan fair over the internet: **lag compensation**. This page explains the design and,
mostly, *why*. Code: `crates/lg_engine/src/combat/` (deterministic building blocks),
`crates/lg_game/src/{combat,lagcomp,client_combat,bot}.rs` (rules, client side, bot).

## 1. Who decides what

The golden rule of an authoritative server is unchanged: **the client never decides
anything that matters**. It sends inputs ("on tick 812 I held FIRE"), the server decides
what happened. But waiting a round trip to see your own gun fire feels awful, so the
client *predicts* what it can predict exactly:

| thing                         | client predicts? | why                                          |
|-------------------------------|------------------|----------------------------------------------|
| ammo, fire cooldown, reload   | yes              | pure integer state machine, exact            |
| own tracer / muzzle effect    | yes              | cosmetic                                     |
| own rocket's flight           | yes              | deterministic; replaced by the server's copy |
| hits, damage, deaths          | **never**        | only the server knows where everyone *was*   |
| knockback from explosions     | no               | needs the server's explosion: 1 correction   |

## 2. Weapons as data

A weapon is a row in a table (`lg_engine::combat::WEAPONS`), not code:

```rust
WeaponDef { name: "rifle", fire: FireMode::Hitscan(HitscanDef { range: 200.0, falloff... }),
            damage: 25.0, headshot_multiplier: 3.0, fire_interval_ticks: 6,
            magazine: 30, reload_ticks: 141, switch_ticks: 16, recoil: RecoilDef { ... } }
```

The per-player state the client predicts is `WeaponState`: selected slot, ammo per
weapon, and **countdown timers in ticks** (cooldown, reload left, ticks since the last
shot). Countdowns instead of "ready at tick N" make the state self-contained: two equal
states behave identically forever, and "does my prediction match the server?" is `==`.

`weapon_step(state, input, alive) -> (state, Option<Shot>)` runs once per tick on both
sides with the same input. Order inside a tick: timers count down, weapon switch, reload
progress/start, fire. It's integers only, so bit-exactness is free.

### Randomness that both sides agree on

The rifle's spray has a fixed pattern (kick up, sway sideways, learnable like CS) plus a
little random jitter that grows with the burst. "Random" here is a **hash of (tick,
player id)** (the SplitMix64 finalizer), not an RNG with state: the client predicting its
tracer and the server checking the hit compute the same number without ever syncing a
seed. Trig goes through `sim_math` (libm), like movement.

### Switching weapons: why a slot number, not a "next" bit

`PlayerInput::weapon_slot` says "select slot 2", not "next weapon". The server *repeats
the previous input* when one is missing (06b). "Next" applied twice switches twice;
"select 2" applied twice is still 2. Absolute requests are **idempotent**, which is what
anything the server may have to guess must be. It costs nothing: 2 spare bits of the
flags byte.

## 3. Wire format changes

| message           | before | after  | what                                                     |
|-------------------|--------|--------|----------------------------------------------------------|
| `PlayerInput`     | 11 B   | 12 B   | flag bits 5-6 `weapon_slot`, new byte `view_age`          |
| `InputMessage`    | 66 B   | 74 B   | 8 redundant inputs x 1 byte                              |
| snapshot header   |        | +1 flag| bit 3: own combat block present                          |
| own combat        |        | 11-17 B| health, dead + respawn tick, weapon state, kills, deaths |
| remote player     |        | +2 B   | alive + weapon, `fire_seq` (delta: only when changed)    |
| projectiles       |        | ~20 B each | id, weapon, owner, spawn tick, pos (4 mm), vel (1/64 m/s) |
| events            |        | 5-12 B each | hit marker / hurt / explosion, repeated until acked  |
| reliable (new)    |        | 6-12 B | kill feed, respawn                                       |

`PROTOCOL_ID` went from `0x4C470001` to `0x4C470002`, so old builds ignore new ones (and to
`0x4C470003` with the teleport counter and `0x4C470004` with pickups, see `16-arena-gameplay-volumes.md`;
`0x4C470005` when weapons became data sent in a welcome message, see `24-gameplay-framework.md`).
Since then the weapon table is not `const WEAPONS` any more but each game's `weapons.json`.
Measured worst case: a full snapshot with 16 players, 20 rockets and 32 events is
**851 bytes** (limit 1174, `crates/lg_game/tests/combat.rs`); a typical one in a 1v1 fight
is under 90 bytes.

## 4. Lag compensation

### The problem

Your client draws other players **in the past** (interpolation, 06b): about
`RTT/2 + interpolation delay` behind the server. Your inputs arrive at the server
*ahead* of time (the client runs ahead, 06b). Put together, when you click on someone's
head on your screen, the server simulates that click ~`RTT + 80 ms` after the moment you
saw. At 100 ms ping that's 180 ms; a running player has moved 1.3 m. You'd have to lead
every target by an amount that depends on your ping.

### The fix

```text
           client draws remote players at render tick R (fractional)
input t:   view_age = (t - R) * 4     (quarter ticks, 1 byte)
server, simulating t:
   rewind = min(view_age / 4, 16 ticks)
   for every other player: pose at (t - rewind), interpolated exactly like the client did
   ray: level first (walls block, never rewound), then rewound hitboxes, nearest wins
```

The server keeps one pose per player per tick for the last second
(`lagcomp::LagCompensation`). The interpolation rules mirror the client's
`InterpolationBuffer` (lerp positions, crouch/alive from the nearer sample, no gliding
across a teleport), so the rewound box is where the client drew it, within millimeters.
The test `shooter_with_100ms_rtt_hits_where_they_saw_the_target` checks: aiming at the
drawn position hits, aiming at the current position misses, and the same shot without
compensation misses.

Why a `view_age` per input instead of the existing `last_snapshot` ack (`client_view_tick`)?
The ack says which snapshot the client *has*, but it draws 3-5 ticks behind that (the
interpolation delay adapts to jitter), and with input redundancy the shot may arrive in a
later message. A per-input byte is precise to 1/4 tick (~2 cm at running speed) and rides
along with the 8x redundancy for free.

### The cost: "shot around the corner"

Rewinding favors the shooter. The victim sees the opposite: you sprint behind a wall,
you're safe on your screen, and you die anyway, because 150 ms ago on the shooter's
screen you were still in the open. Every lag-compensated game has this. Two limits:

- **the cap**: at most 16 ticks (250 ms) of rewind. 250 and not 200, because the rewind
  includes the ~80 ms of input margin + interpolation on top of the RTT: 250 ms fully
  covers players up to ~170 ms ping. Beyond that they must lead targets. The cap also
  stops a cheater from claiming a huge `view_age` to shoot into the past (it's a hostile
  byte from the network: clamp it);
- **walls are not rewound**: if a wall was between you *then*, it still blocks.

## 5. Projectiles

Rockets are server entities: spawned on the fire tick at the shooter's eye, moved every
tick with a **swept** test (the path from the old to the new position is cast, so a fast
rocket can't tunnel through a thin wall or a player between two ticks), exploding on the
first thing in the way. Splash damage falls off linearly from the closest point of each
player's box; walls between the explosion and a player block it; the shooter takes half.

**Not lag compensated.** A rocket flies for a while in a world everyone sees with
different delays; there is no single "what the shooter saw" moment to rewind to. Rewinding
per tick of flight would let the victim die to a rocket that visibly missed on their
screen, for the whole flight time. So rockets hit what is there *now* on the server, and
you lead your target (you already must: rockets are slow).

**Replication**: a new entity list in the snapshot (id, weapon, owner, spawn tick,
position, velocity), listed in full every snapshot. Delta coding wouldn't help much: they
move every tick. A projectile that disappears from the list is gone; the explosion
arrives as an event.

**Client**: when you fire, a *predicted* rocket leaves your barrel immediately (same
`Projectile::launch` + `step_projectile` as the server, level only). When the server's
rocket with the same `(owner, spawn tick)` appears in a snapshot, it replaces the
prediction. Your own rockets are drawn on *your* timeline (client time, extrapolated from
the snapshot along the velocity); everyone else's at the interpolation render time, like
the players they come from.

**Knockback** changes your velocity, which is movement state. So it must be in the
authoritative simulation: the server adds the impulse after the tick, the next snapshot
disagrees with your prediction, and the usual rewind + replay (06b) puts you on the right
trajectory. One correction per explosion; rocket jumps therefore start ~RTT late on your
screen (the smoothing hides the jump in position, not the delay). Predicting your own
explosion would need the server's knowledge of who blocks the rocket: not worth it.

## 6. Events: reliable or not?

- **Kill feed, respawns** -> the **reliable** channel: must arrive exactly once, a little
  late is fine.
- **Hit markers, damage taken, explosions** -> **inside snapshots**. A reliable message
  stuck behind a lost packet waits for a resend (an RTT or more); a hit marker 200 ms late
  is useless. Instead each event is repeated in every snapshot until the client acks a
  snapshot that contained it (the delta-baseline ack we already have), and the client
  takes only events newer than the previous newest snapshot. A lost packet costs one
  snapshot interval, never a resend timeout.
- **Others' gunfire** -> a 1-byte `fire_seq` counter per remote player. When it changes,
  that player fired; the client draws a tracer from their (interpolated) eye along their
  aim when the render time reaches that snapshot. No per-shot event needed.

## 7. Death and respawn

Health 100, no armor. At 0: dead, `respawn_tick = death + 192` (3 s). From the next tick
the server reduces a dead player's input to mouse look (`PlayerInput::without_actions`):
you can look around, not move or shoot. The client knows the rule *and* the respawn tick
(own combat block), so it applies the same freeze while predicting, and when it first learns
of its death it rewrites its stored inputs for those ticks (`Prediction::map_inputs`) so
the next replay matches: one correction per death instead of one per snapshot.

Respawn happens at the **start** of the respawn tick, before movement: teleport to the
free spawn spot farthest from living enemies, full health, fresh weapons. The client
resets its predicted weapon state on that same tick (it knows the tick), so weapons stay
in sync; the teleport itself is one (snapped) correction.

Trades: all of a tick's shots are evaluated first, damage is applied after, so two players
who shoot each other on the same tick both hit, regardless of player ids.

## 8. Try it

```sh
cargo run -p server
cargo run -p server --example bot_client -- --script shoot --secs 60   # an opponent
cargo run -p client -- --connect 127.0.0.1:27015                      # you
```

Left mouse fires, R reloads, 1 / 2 switch weapons (default keys, see docs/learn/33). Two bots fighting on a bad network,
with the server's once-per-second combat line (shots, hits, kills, max rewind):

```sh
LIGHTGO_NETSIM="latency=40,jitter=5,loss=2" cargo run -p server
cargo run -p server --example bot_client -- --script shoot --secs 20 &
cargo run -p server --example bot_client -- --script shoot --secs 20
```
