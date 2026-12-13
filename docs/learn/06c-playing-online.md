# 06 (part 3): Playing online: the server binary and the client loop

Parts 1 and 2 built the pieces (transport, replication). This part is the glue that makes
them a game you can join: `apps/server`, `crates/lg_game` and the client's network mode.
Most of it is "call things in the right order", and the interesting lessons are about
*why that order*, learned the hard way with real processes and a real window.

## 1. Who owns what

```text
apps/server  (binary: when to tick)          apps/client (binary: window, input, drawing)
      |                                            |
      v                                            v
lg_game::GameServer  (one server tick)       lg_game::NetSession (one client frame)
      |       \                                   /       |
      |        lg_game: level collision, spawns, tick rate, MoveConfig
      v                                                   v
lg_net::transport::Server + replication::ServerReplication / Client + ClientReplication
```

`lg_game` exists so that client and server build *the same* collision world from the
same level file with the same function. Prediction compares states bit for bit; one box
in a different order and every wall touch would be "corrected".

The headless bot (`apps/server/examples/bot_client.rs`) and the in-process test
(`crates/lg_game/tests/online.rs`) run the very same `NetSession` as the windowed client;
only the input source differs.

## 2. The server loop: a fixed rate without burning a core

64 ticks per second = one every 15.625 ms. Two traps:

- **Drift.** "Tick, then sleep 15.6 ms" runs slower than 64 Hz, because the tick itself
  takes time. Instead keep an absolute deadline: `next += tick_len` after every tick.
- **Sleep precision.** `thread::sleep` wakes up *at least* that late, sometimes ~1 ms
  later. So we sleep until 1 ms before the deadline and spin (`spin_loop`) the rest.

If the server falls far behind (a debugger pause), it skips ticks instead of running
hundreds at once; clients resynchronize their clocks.

One tick: `update` (read packets) -> acks -> joins/leaves/inputs -> `tick` (simulate) ->
snapshots -> `flush` (send). Acks are processed *before* building snapshots, so the new
snapshots can already be deltas against the newest acknowledged one.

### Tickets -> ticks

The transport says "message #1234 was acked" (a `SendTicket`). Replication wants "the
client has snapshot tick 5678". `GameServer` keeps a small queue of (ticket, tick) per
client to translate. A subtle consequence: the transport acks every packet it
*received*. If a client received a snapshot but threw it away, the server would still
use it as a delta baseline and every later delta would be undecodable. So the client
must hand every snapshot to replication.

## 3. The client frame, and three lessons from real windows

The order (see `lg_game::client`): read packets -> set RTT -> **advance the clock by
the frame time** -> apply snapshots -> ask how many ticks are due -> predict + send each
-> flush.

The fake-link tests in part 2 step everything at exactly 1/64 s. A real window doesn't:
resizing it or saving a screenshot can freeze a frame for 300 ms. Three things went wrong
the first time and were fixed (and are now covered by the "hitch" in the online test):

1. **Time counted twice.** Snapshots read now say where the server is *now*. Applying
   them and *then* adding the frame time moved the clock forward twice. After a 317 ms
   hitch the client ran 20 ticks ahead and then froze ~0.3 s waiting for the server.
   Fix: advance the clock first, then read the snapshots.
2. **Stale bursts.** After a hitch ~20 snapshots arrive at once, oldest first. The
   oldest looks 300 ms late and dragged the server estimate back. Fix: snapshots that
   arrive in the same frame count as one measurement, the newest (`ClockSync::on_snapshot`).
3. **Inflated RTT.** An ack that sat unread in the socket during a hitch looks like a
   300 ms round trip. Delays only ever make RTT samples too *high*, so the clock is fed
   the minimum RTT of the last 2 s (`RttFilter`), a classic clock-sync trick.

And one about starting up: the first snapshot arrives before any RTT sample exists, so
prediction starts with "RTT = 0" and the first round trip of inputs arrives late (one
correction each, ~6 at 100 ms). When the first sample arrives, `ClockSync::set_rtt`
shifts the server estimate and re-arms the start-up jump, so it stops there instead of
creeping toward the right place at +5% speed for 1.5 s (~100 corrections, measured).

## 4. Drawing

- **Own player**: not drawn (first person). The camera sits at the predicted position,
  blended between the last two predicted ticks (frames are not ticks), plus the decaying
  correction offset; view angles are the predicted ones plus the mouse movement the next
  tick will apply (`InputMapper::pending_look`), so aiming has no tick delay.
- **Others**: `remote_players()`, interpolated in the past. Each gets the player model,
  tinted by player id (golden-ratio hue steps: distinct and the same on every client),
  squashed vertically while crouching.

## 5. Try it

See the README's "Play" section. Useful while experimenting:

```sh
RUST_LOG=info,lg_game::client=trace cargo run -p client -- --connect 127.0.0.1:27015
```

prints the clock every frame: server estimate, target, client time, time scale.
