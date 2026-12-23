# 31. Fuzzing everything that reads network input

Every byte the server receives over UDP can come from anyone on the internet: a buggy
old client, a port scanner, or someone trying to crash the server for all 16 players.
Every byte the client receives comes from a server the player picked from a list. The
decoders in `lg_net` are therefore written to treat input as hostile (bounds-checked
reads, counts capped before allocating, unknown bits rejected; see `replication/codec.rs`).
Fuzzing is how we check that they really are.

```sh
scripts/fuzz.sh                    # list the targets
scripts/fuzz.sh snapshot 300       # fuzz snapshot decoding for 5 minutes
scripts/fuzz.sh server_dispatch 300  # hostile clients against the whole game server
```

Needs nightly Rust and `cargo install cargo-fuzz`. Nothing else changes: `fuzz/` is its
own Cargo workspace, so `cargo build`, `cargo test` and CI never compile it.

## 1. What a fuzzer does

A unit test checks inputs *you* thought of. A fuzzer generates millions of inputs per
minute and keeps the ones that make the program do something new.

"Something new" is measured with **coverage**: the compiler (with `cargo fuzz`) inserts a
counter on every branch. libFuzzer, the engine `cargo fuzz` drives, keeps a **corpus** of
inputs. It takes one, mutates it (flips bits, inserts bytes, splices two inputs, copies
"magic" values it saw being compared), and runs it. If the run reaches a branch no earlier
input reached, the input joins the corpus. Coverage grows step by step into the decoder,
the way you would explore a maze by remembering every new room.

That is why a fuzzer finds bugs random testing does not: to reach the projectile section
of a snapshot, an input must first pass the type byte, the tick, the flags, the own state,
the player list... Random bytes almost never get that far. Coverage-guided mutation gets
there in seconds, because each step is rewarded.

`lg_net` already had a randomized test (`malformed_bytes_never_panic` in
`replication/tests.rs`, `garbage_and_foreign_packets_are_ignored` in
`tests/transport.rs`): a fixed number of random flips of a few valid messages. It runs in
`cargo test` on stable and is a good smoke test. The fuzz targets go much deeper, and they
keep what they learned in a corpus between runs.

## 2. What counts as a bug

`scripts/fuzz.sh` builds the targets with optimizations **plus** debug assertions and
integer overflow checks, under AddressSanitizer (ASan, which catches out-of-bounds or
freed memory in `unsafe` code and C dependencies). A crash is any of:

| what | how it shows up | why it matters on a server |
|---|---|---|
| panic | `index out of bounds`, `unwrap` on `None`, a failed `assert!` | one packet kills the server for everyone |
| integer overflow | `attempt to subtract with overflow` | in release builds it silently wraps: wrong tick, wrong length, wrong index |
| endless or very slow loop | one input runs longer than `TIMEOUT` (5 s) | the game loop freezes |
| huge allocation | one `malloc` above `MALLOC_LIMIT_MB` (64; 2 for single components) | `Vec::with_capacity(n)` with `n` from the wire: out of memory |

The targets also check **round trips**: a message that decodes must re-encode to something
that decodes to the same value (and transport packets to the same bytes). If not, the
encoder and decoder disagree, and the server and client would disagree about the world.

On a crash libFuzzer stops and saves the input to `fuzz/artifacts/<target>/crash-...`
(or `timeout-...`, `oom-...`). Reproduce it with

```sh
cargo +nightly fuzz run --fuzz-dir fuzz <target> fuzz/artifacts/<target>/crash-...
```

then turn it into a normal `#[test]` in the crate at fault (with the bytes inline) before fixing it,
so the fix is checked by `cargo test` forever.

## 3. The decoder targets

| target | entry point | input |
|---|---|---|
| `transport_packet` | `packet::decode`, `packet::parse_messages` | one datagram |
| `transport_endpoints` | a connected `Server` + `Client` (handshake done) | a sequence of datagrams + time steps |
| `input_message` | `InputMessage::decode`, `ServerReplication::receive_input` + `tick` | one message |
| `hello` | `Hello::decode` | one message |
| `reliable_message` | `ReliableMessage::decode` | one message |
| `snapshot` | `Snapshot::peek_header` + `Snapshot::decode`, full or delta | baseline pick + message |
| `client_snapshots` | `ClientReplication::receive_snapshot`, `advance`, `predict` | a sequence of snapshots |
| `welcome` | `WelcomeAssembler::push`, `Welcome::decode_body`, then movement with the decoded config | parts, or a body |

Two tricks make the stateful targets work:

- **Sequences.** Bugs in the reliable channel's window or the client's snapshot history
  only show up after the right *series* of messages. So one fuzz input holds several,
  framed as `u16 length + bytes` (`fuzz/support/src/lib.rs`, `frames`). Mutating the
  bytes then changes a message, a boundary between two, or how many there are.
- **Getting past the checks a fuzzer cannot guess.** A payload packet must carry the
  connection's random 64-bit session, or the transport drops it on arrival (that is the
  anti-spoofing design). The `transport_endpoints` harness can write the real session
  into a datagram, so mutations reach the connection logic behind it. In the same way,
  the welcome body is covered by a hash, so `welcome` can also feed bodies straight to
  `decode_body`; and `snapshot` gives every delta the baseline its header asks for.

## 4. The game targets: from bytes to state

A decoder can be perfect and the game still fall over: the message is well-formed, but its
*values* are absurd, or it arrives at a moment nobody thought of. So four more targets drive
the code behind the decoders. First, what that code is, and what it trusts:

**Client** (`lg_game::client`, one `NetSession::frame`): the server is a stranger's.

| bytes | path | checks on the way |
|---|---|---|
| reliable, type 5 | `WelcomeAssembler` -> `on_welcome` -> prediction, weapons, component table | part order, hash, `WeaponTable`/`MoveConfig::validate`; every component known, listed once |
| reliable, other | `ReliableMessage::decode` -> `ClientCombat::on_reliable` (kill feed) | unknown weapon -> `"?"`; player ids are only shown |
| unreliable | ignored before the welcome; `receive_snapshot` -> history, clock, prediction, interpolation | floats finite, lists sorted + unique, baseline known |
| ... then | `ClientReplicator::apply` -> mirror `World` | index inside the table, bytes decode, else skipped and counted |
| ... then | `ClientCombat::on_snapshot` -> weapon state, events, rockets | `WeaponState::is_valid` against the table; item index looked up with `get` |

What the client *believes*: its own position, health, and every tick number. It has to, the
server is the authority. A hostile server can make the game look wrong; it must not be able
to crash it.

**Server** (`lg_game::server`, step 3 of `GameServer::tick`): the client is a stranger.

| bytes | path | checks on the way |
|---|---|---|
| reliable, type 6 | `on_hello` -> join, or disconnect | only while the welcome is unanswered; the content hash must match |
| reliable, other | ignored | |
| unreliable | `ServerReplication::receive_input` -> input buffer, snapshot ack | only joined players; tick at most 128 ahead; acks only for snapshots really sent |

What the server believes: nothing but the inputs, which are small integers with no invalid
combination, and `view_age` (lag compensation), capped at 250 ms.

| target | what runs | what is checked, besides "no crash" |
|---|---|---|
| `replicate_component` | one component's bytes -> `from_bytes`, `ReplicaRegistration::apply`; a test component with every field kind, a type that contains itself, engine types | what decodes re-encodes to the *same bytes*; a failed `apply` leaves the entity exactly as it was; no allocation over 2 MB from 512 bytes |
| `replicator` | sequences of snapshots -> `ClientReplicator::apply`. Mode 0: a hostile server's raw entity lists and component table; mode 1: a real `ServerReplicator` with arbitrary game state | after every snapshot the mirror world equals a simple model, bit for bit; lists are sorted and unique; a server's own snapshot always decodes |
| `client_dispatch` | a real `NetSession` and a fake server: any messages, any order, damaged welcomes, frames with keys held in between | everything the HUD and renderer ask for still works and is in range; the mirror has the newest snapshot's entities |
| `server_dispatch` | a real `GameServer`, two hostile clients, one to three honest players | every honest player gets in, stays in, and can read every snapshot; until an attacker properly joins, a standing player is not moved by a single bit; silent clients are cleaned up |

The harnesses are in `fuzz/support/src/`. Some ideas in them are worth stealing:

- **Compare bytes, not values.** A component may hold a NaN, and `NaN != NaN`: "decode,
  encode, decode, compare" would report a bug that is none. The *bits* of a NaN compare fine.
  And since every value has exactly one encoding, the check can be stricter: the output bytes
  must be the input bytes.
- **Check against a model.** `apply` is clever (it diffs, skips, removes). The model next to
  it is dumb: a map from (entity, component) to bytes, rebuilt from scratch each time. When
  they disagree, one of them is wrong. That turns silent wrong state, which a fuzzer cannot
  see, into a failed `assert!`.
- **Give the fuzzer a witness.** "A bad client must not disturb others" is not something a
  crash detector notices. Putting an honest client in the room and checking on *it* is.
- **Go through the front door.** The dispatch functions are private. Rather than making them
  public for the harness, both targets talk over the in-memory network. That also covers what
  a direct call skips, like several messages landing in one tick, and that is exactly where
  the worst server bug was. Nothing had to change visibility.
- **Write the parts a fuzzer cannot guess.** The harness computes the welcome's hash *after*
  the fuzzer damaged it (a hostile server hashes its lies correctly), writes snapshot headers
  with a tick that is newer and a baseline the client has, and knows the content hash a
  `Hello::Ready` needs.

**Does the harness work at all?** A fuzzer that finds nothing looks the same as a fuzzer that
checks nothing. So each new target was tried on code with a bug planted on purpose:

| target | planted bug | found |
|---|---|---|
| `replicate_component` | no length check before taking bytes | by the first seeds |
| | `Vec::with_capacity` with the count from the wire | 278 inputs (one allocation of 64 MB) |
| `replicator` | components that a snapshot dropped stay in the world | by the first seeds |
| | the decoder allows the same entity id twice | 370,000 inputs, about a minute |
| `client_dispatch` | the own weapon state is not checked against the table | 6,500 inputs, seconds |
| | a pickup's item index is used without a check | first **not found**, see below |
| `server_dispatch` | an input from a client that never joined is `expect`ed to be a player's | by the first seed |
| | the slot bug of section 6, put back | 156 inputs, a second |

The item index is why this exercise is worth the time. The fuzzer ran two minutes, 180,000
inputs, and saw nothing: no seed held a pickup event the client would act on, and building one
from nothing takes several correct bytes in a row. With every kind of event in the seed (and
`gen_seeds` checking that the client heard the pickup sounds) it took 17,000 inputs. If you add
a new message or event, add it to a seed too.

## 5. Seeds and corpus

libFuzzer starts faster from valid examples. `fuzz/support/src/bin/gen_seeds.rs` writes
real encoded messages for every target (control packets and captured traffic, inputs,
snapshots that exercise every section, small and multi-part welcomes) into `fuzz/seeds/`,
and checks that each one is accepted by its decoder. They are regenerated on every run
instead of committed, so they follow the wire format when `PROTOCOL_ID` changes.

For the game targets "accepted" is not enough: `gen_seeds` runs each seed through the harness
and checks how far it got (playing, shots fired, snapshots applied, four players on the
server). A seed that stops getting past the welcome fails the script instead of quietly making
the fuzzer useless.

`fuzz/corpus/<target>/` is what libFuzzer has learned: it grows every run, and the next run
starts from it. Both directories, `fuzz/target` and `fuzz/artifacts` are local
(`fuzz/.gitignore`).

## 6. What the runs found

**The decoders** (December 2026, five minutes per target). Six targets found nothing; two
found a bug each, both now covered by regression tests in
`lg_net/src/replication/welcome.rs`:

- **A server could crash every client that joined** (`welcome`). The welcome carries the
  server's `MoveConfig`; the weapon table in it was validated, the movement config was
  not. `movement::step` clamps the pitch with `pitch.clamp(-max_pitch, max_pitch)`, and
  `f32::clamp` *panics* when its min is above its max, so `max_pitch < 0` (or
  `eye_height_speed < 0`, clamped the same way) crashed the client on its first predicted
  tick. Fix: `MoveConfig::validate` (finite numbers, those two limits, a real player box),
  called by `Welcome::decode_body`; the client now refuses such a welcome with a reason.
  Lesson: a decoder's job does not end at "the bytes are well-formed"; the *values* must be
  ones the rest of the program can handle.
- **The Hello encoder and decoder disagreed** (`hello`, caught by the round-trip check, no
  crash). The encoder cut a reject reason to 200 bytes, the decoder accepted 256. Fix: one
  constant, `MAX_REJECT_REASON`, used by both.

**The game targets** (December 2026). Every new target found something, mostly within a
minute. Each bug has a regression test:

- **A refused player could get somebody else kicked** (`server_dispatch`). When a client
  disconnects, its slot is free at once, but the event "client 1 disconnected" waits for the
  game's next tick. If a new client got slot 1 in between, the game read "client 1 says:
  I refuse your welcome" and then talked to client 1, who was somebody else by now, and
  kicked them. It needs no hostile bytes, only two packets in the same tick. This is the
  classic danger of reusing ids (the ECS solves it with a generation in `Entity`). Fix: the
  transport does not hand out a slot while unread events still mention it; the new client's
  next retry, a moment later, gets in. Test: `a_slot_is_not_reused_while_its_events_are_unread`.
- **One long string could freeze the match for everybody** (`replicator`). The decoder refuses
  components over 512 bytes, and with them the whole snapshot; the encoder wrote any size. A
  game with a long text in a component would have sent snapshots no client accepts. Fix: the
  server leaves such a component out and logs a warning. Lesson: a limit that only one side
  knows is a bug waiting for data.
- **Two smaller disagreements between server and mirror** (`replicator`). A change from 0.0
  to -0.0 was skipped, because `apply` compared values and `0.0 == -0.0` (now it compares
  bytes); and a hostile component table naming one type twice made removing one of the two
  indices delete the component of the other (now such a welcome is refused).
- **Numbers with two spellings** (`replicate_component`). A varint (7 bits per byte) needs 10
  bytes for a `u64`, which has room for 70 bits; the 6 extra ones were dropped silently. Now
  they are an error, so every value has exactly one encoding.
- **Absurd but well-formed values from a server** (`client_dispatch`). A reload with more
  ticks left than a reload takes gave the HUD a negative progress; a tick close to `u32::MAX`
  overflowed `spawn_tick + 8`. Lesson: with numbers from the network, write
  `a - b > limit` with a saturating subtraction, not `a > b + limit`.
- **Memory of players who left** (found by reading, while writing the map in section 4). The
  client remembered each player's shot counter forever. A hostile server could grow that map
  without end, and a new player with a reused id appeared to fire once on arrival.

The oversized component and the tick overflow were first suspected while reading the code, and
then confirmed by writing a seed that sits right at the limit. That is a good habit: a fuzzer
mutates what it has, and it can take very long to arrive at "513 bytes" or "`u32::MAX - 1`" by
itself.

## 7. Limits

- A fuzzer finds what the harness can reach and what it can *see*. A logic bug that does
  not panic or break a round trip (a wrong but well-formed value) goes unnoticed.
- Your *game's* own components are network input too. `replicate_component` covers every field
  kind the derive supports, so their decoding is covered; what your game code then does with
  the values (an index into a list, a string on the screen) is not.
- `Vec<T>` of a type that encodes to nothing (a unit struct, or only `skip` fields) can have
  up to 1024 items per 2 bytes received. Harmless for small types; do not put one with large
  skipped fields in a `Vec`.
- `server_dispatch` uses the default rules without a game mode's hooks, and a level without
  jump pads. The renderer is not covered: a hostile server can send our own position as
  1e38, and what the camera does then is untested.
- Text from the peer (a refusal's reason) goes into the server log as it came.
- `server_dispatch` runs a whole match per input, so it manages only about 75 inputs a second
  (`replicate_component`: 20,000). In five minutes it is still discovering code, so it is the
  target that gains most from a longer run.
- Five minutes per target is a smoke test. Real projects run fuzzers for hours, or
  continuously (OSS-Fuzz), and keep the corpus.
