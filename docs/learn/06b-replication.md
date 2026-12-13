# 06 (part 2): Replication: snapshots, prediction, interpolation

Part 1 (`06-netcode.md`) explains the transport: how bytes get from one machine to another
over UDP, with acks, channels and RTT. This part explains what those bytes *mean* for the
game. The code is `crates/lg_net/src/replication/`. It never touches a socket: it turns game
state into byte payloads and back, and it is told "client X received snapshot N" by a method
call. That is why every scenario below is tested with an in-memory fake link
(`replication/tests.rs`): latency, jitter, reordering and loss, fully reproducible.

Prerequisite: `04-game-loop-and-movement.md`, especially "why movement must be
deterministic". Everything here relies on `movement::step` giving the same bits on client
and server.

## 1. The shape of an authoritative shooter

- The **server** is the only authority. It runs the simulation at 64 Hz. Clients send it
  *inputs* ("on tick 812 I held W"), never positions.
- Each client draws **two different kinds** of players:
  - **itself**: *predicted*, i.e. simulated immediately from its own inputs, so the
    controls respond in the same frame. Later checked against the server.
  - **everyone else**: *interpolated*, i.e. drawn slightly in the past, blended between
    two snapshots that already arrived. Smooth, but ~50 ms behind (plus the network trip).
- The server regularly sends each client a **snapshot**: "at tick N, here is your state and
  where everyone else is".

```text
client                                   server
 tick 812: sample input, predict 812 ─┐
 tick 813: ...                        └──input(805..812)──▶ buffer[812]
                                                            ... tick 812: apply buffer[812]
                                        ◀──snapshot(812)── build snapshot for this client
 compare predicted 812 with server 812;
 equal → nothing; different → rewind + replay 813..now
```

## 2. Ticks are a shared clock (and the client runs ahead)

Our design is *tick-aligned* (like Overwatch): the input the client labels "tick t" is
applied by the server exactly when it simulates tick t. One input per player per tick, no
more, no less. The server never waits for anyone.

For that to work the client's input for tick t must *arrive before* the server simulates t.
The input travels RTT/2, so the client has to simulate tick t a bit earlier than the server
does: the client runs **ahead** of the server.

```text
target_client_tick = estimated_server_tick + RTT/2 + margin
```

`margin` (2 ticks by default) is the input jitter buffer: an input can be up to ~30 ms later
than usual and still be in time. `ClockSync` (`clock.rs`) computes this target from the
snapshot ticks it receives plus the RTT the transport measures. Two details make it robust:

- **Feedback.** Each snapshot carries `input_slack`: how many ticks early this client's
  inputs actually arrive. If it is consistently lower than the margin (RTT underestimated,
  asymmetric route), a slow integrator pushes the target further ahead, and vice versa.
- **No jumps.** If the client is a little off its target, it runs its simulation up to 5%
  faster or slower (`time_scale`). Ticks are never skipped or repeated, so nothing visible
  happens. Only at start-up (or after a huge lag spike) does it jump.

Everything in `ClockSync` is arithmetic on numbers the caller passes in (frame time, RTT,
snapshot ticks). It never reads the wall clock, so it is a plain, testable struct.

## 3. Input messages: redundancy instead of reliability

UDP loses packets. We could resend lost inputs (reliable channel), but by the time we know
an input was lost it's too late: its tick has been simulated. So instead **every input
message repeats the last 8 inputs**. One input is 7 bytes on the wire (lg_engine's 11-byte
`PlayerInput` minus its tick, since the ticks are consecutive), so a message is

```text
type(1) newest_tick(4) last_snapshot_tick(4) count(1) 8 × input(7) = 66 bytes
```

Losing up to 7 packets in a row costs nothing. The server keeps inputs in a small buffer
keyed by tick, so the duplicates are just ignored.

`last_snapshot_tick` tells the server which snapshot the client has. It is used as a
delta-compression ack (section 5) and, later, for lag compensation ("what did this player
see when they fired?").

## 4. Server: one input per tick, guess when missing

Each tick, for each client (`server.rs`):

1. take the input for this tick from the buffer;
2. if it isn't there (lost 8 times in a row, or late), **repeat the previous input** and
   count a *miss*. Players usually hold keys for many ticks, so this is usually right;
3. run `movement::step`;
4. on snapshot ticks, build this client's snapshot.

An input arriving after its tick was simulated is counted as *late* and dropped. The client
will notice when the snapshot arrives (its prediction used the real input, the server used
the repeated one) and correct itself.

## 5. Snapshots and delta compression

A snapshot for one client contains:

- header: tick, the tick of the last input applied (equal to the tick in our design), flags,
  `input_slack`;
- **its own state in full precision**: raw `f32` bits of position, velocity, yaw, pitch,
  ground normal, eye height, plus three bools;
- **every other player, quantized**: id, position in 1/256 m units, yaw as `u16` (full
  circle), pitch as `i16`, crouched and on-ground flags.

### Why the own state is not quantized

Prediction compares the client's predicted state with the server's *bit for bit*. If we
rounded the position to 4 mm, the client would rewind to a state the server never had, the
next comparison would differ again, and we'd correct every single snapshot forever. The
same goes for velocity: one bit of error grows. ~50 bytes once per snapshot is cheap.

### Why other players can be quantized

They are only drawn (and lag compensation will use the server's own full-precision
history, not these numbers). Nobody sees 4 mm. Integers also make "did it change?" exact and
make the changes small numbers.

| value    | resolution     | encoding                         | range          |
|----------|----------------|----------------------------------|----------------|
| position | 1/256 m ≈ 4 mm | zigzag varint per axis           | ±32 km         |
| yaw      | 0.0055°        | u16, wraps                       | full circle    |
| pitch    | 0.0027°        | i16                              | ±90°           |

(*varint*: 7 bits per byte, high bit means "more follows", so small numbers take 1 byte.
*zigzag*: maps 0, -1, 1, -2, ... to 0, 1, 2, 3, ... so small negative numbers are small too.)

### Delta compression against an acked baseline

Most of the world doesn't change much between snapshots. So the server encodes a snapshot
as **the difference from an older snapshot the client is known to have** (the *baseline*):

- players that didn't change at all: omitted;
- players that changed: a 1-byte mask of which fields changed, then the small difference of
  each changed field;
- new players: sent in full; players that left: listed by id.
- own state: a mask of changed fields, then just those fields.

The crucial word is **known**: the baseline must be a snapshot the client confirmed it
received (via the transport ack or the `last_snapshot_tick` in its inputs). If we used the
previous snapshot and it was lost, the client could never decode anything again. So the
server keeps the last 64 snapshots it sent each client, and uses the newest acked one. No
ack yet (or a very old one): send a full snapshot.

Spawning and despawning fall out of this for free: a player is simply present or absent in
a snapshot.

### Sizes (from `cargo test -p lg_net bandwidth -- --nocapture`)

| players | full snapshot | delta, everyone moving, acks ~110 ms old | per client at 64 Hz |
|---------|---------------|------------------------------------------|---------------------|
| 2       | 74 B          | 58 B                                     | 3.7 KB/s            |
| 8       | 149 B         | 122 B                                    | 7.8 KB/s            |
| 16      | 247 B         | 209 B                                    | 13.4 KB/s           |

With 8 players of which only 2 move, the average delta is ~48 B versus a 132 B full
snapshot, and if nothing moves it's 12 B. A 16-player full snapshot is far below the
transport's 1174-byte payload limit, so we never need fragmentation for player state. (When
everyone moves, deltas save little because the baseline is ~7 ticks old and every position
changed. That's normal; the big win is idle players, and later, static entities.)

## 6. Client prediction and reconciliation

`Prediction` (`prediction.rs`) keeps a ring of `(tick, input, predicted state)`.

- Every client tick: `state = step(state, input.quantized())`, store it, send the input.
- When a snapshot for tick s arrives with the server's state S:
  1. find our predicted state at s;
  2. compare bit for bit. **Equal**: drop everything before s, done. This is by far the
     most common case;
  3. **different**: replace our state at s with S and **replay** every stored input after
     s with `step`. Our "now" jumps to where it should have been, and the inputs still in
     flight are kept.

### Bitwise, not epsilon

Since `step` is deterministic and the own state is lossless, identical inputs give
identical bits. Any difference means something really diverged: a lost/late input (the
server repeated the previous one), or a determinism bug. An epsilon would hide determinism
bugs, and a "small" difference that we accept is one we keep, and it can grow (a slightly
different velocity hits a wall corner a tick earlier). Replaying ~10-20 ticks costs
microseconds, so there is no reason to tolerate anything.

### Hiding corrections

A correction moves our predicted position instantly. Snapping the camera by even a few cm
is visible, so the renderer draws the local player at `predicted + error_offset`. The
offset starts at "old position - new position" (so the picture doesn't move at the moment
of the correction) and decays to zero over ~100 ms. The *simulation* is fixed at once;
only the picture glides. Errors over 2 m (respawn, teleport) snap.

### What the test proves

`rtt_100ms_with_loss_reconciles_bit_exact` runs the scripted demo from lg_engine in the box
room for 420 ticks over a link with 2-5 ticks of delay each way (~110 ms RTT, packets
reordered) and 5% loss in both directions, plus a second player. Results:

- ~320 snapshots matched bit for bit, 2-4 corrections per client;
- every correction is explained by a tick where the server had to repeat a missing input
  (the test asserts this). They happen at start-up (before the clock settled) and when a
  jittered input arrived a tick late;
- after a clean drain, the client's final predicted state equals the server's state at the
  same tick, bit for bit.

With 8× input redundancy, 5% random loss almost never costs a single input. Corrections
come from *late* inputs, which is what the margin and the slack feedback are for.

`zero_latency_prediction_is_exact` checks the trivial case: with no latency there must be
zero corrections and prediction equals the server on every tick.

## 7. Interpolating other players

We don't have other players' inputs, so we can't predict them. Drawing each snapshot as it
arrives looks jerky (arrival times vary, some are lost). So `InterpolationBuffer`
(`interpolation.rs`) stores each remote player's states by server tick and we draw them at

```text
render_tick = (server estimate - RTT/2) - interp_delay
            = newest snapshot we expect to have - interp_delay
interp_delay = 2 snapshot intervals + 1 tick margin + 2 × measured arrival jitter
```

At that time we usually have a snapshot *before* and *after*, so we blend:

- position: linear interpolation;
- yaw: the **short way around** (from 179° to -179° is +2°, not -358°);
- flags (crouched): from whichever sample is nearer.

Gaps (lost snapshots) are interpolated across: for straight-line movement that is exact.
If we run out of snapshots, we extrapolate along the last velocity for at most 4 ticks
(~60 ms), then freeze: extrapolation is a guess and guesses are wrong whenever the player
turns. Jumps larger than 4 m between samples are treated as teleports (snap, don't glide).

The cost is that other players are shown in the past. Lag compensation (a later
milestone) fixes this for hit detection: the server rewinds other players to what the
shooter saw (the `last_snapshot_tick` it reported, minus the interpolation delay).

Test: `remote_player_is_interpolated_smoothly` has one player running at 7 m/s while another
watches through a lossy, jittery link. The drawn position stays within 2 mm of the server's
true position at the render time, and the per-frame movement deviates from 7 m/s × 1/64 s
by at most ~1 cm.

## 8. Robustness: never trust bytes

Every decoder (`codec.rs`, `messages.rs`) checks bounds on each read, caps every count
before allocating, rejects unknown flag bits, non-finite floats and trailing bytes, and
returns an error instead of panicking. `malformed_bytes_never_panic` throws 30 000 random
and mutated messages at the decoders, the server and the client.

## 9. Putting it together (what the integration does)

Client, each frame:

```text
for payload in transport.received(): client.receive_snapshot(payload, &world)
client.set_rtt(transport.rtt())
for _ in 0..client.advance(frame_dt):
    input = mapper.next_tick(...)
    client.predict(input, &world)
    transport.send_unreliable(client.input_message())
draw self at client.own_render_position(), others from client.remote_players()
```

(The real client, `lg_game::NetSession`, lets the frame's time pass on the clock *before*
applying that frame's snapshots, and asks "how many ticks now?" afterwards. Why that
matters once frames are uneven is in `06c-playing-online.md`.)

Server, each tick:

```text
for (id, payload) in transport.received(): server.receive_input(id, payload)
server.tick(&world)
if server.is_snapshot_tick():
    for id in clients: (tick, bytes) = server.build_snapshot(id)
                       ticket = transport.send_unreliable(id, bytes); remember (ticket → tick)
for ticket in transport.drain_acked(): server.on_snapshot_acked(id, remembered tick)
```

## Further reading

- Glenn Fiedler, *Networked Physics* and *Snapshot Compression* (gafferongames.com).
- Gabriel Gambetta, *Fast-Paced Multiplayer* (client prediction, reconciliation,
  interpolation, with live demos).
- Valve, *Source Multiplayer Networking* (interpolation delay, lag compensation).
- Tim Ford, *Overwatch Gameplay Architecture and Netcode* (GDC 2017): tick-aligned inputs,
  the input buffer and client time scaling.
