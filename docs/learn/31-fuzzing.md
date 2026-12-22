# 31. Fuzzing the network decoders

Every byte the server receives over UDP can come from anyone on the internet: a buggy
old client, a port scanner, or someone trying to crash the server for all 16 players.
Every byte the client receives comes from a server the player picked from a list. The
decoders in `lg_net` are therefore written to treat input as hostile (bounds-checked
reads, counts capped before allocating, unknown bits rejected; see `replication/codec.rs`).
Fuzzing is how we check that they really are.

```sh
scripts/fuzz.sh                    # list the targets
scripts/fuzz.sh snapshot 300       # fuzz snapshot decoding for 5 minutes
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
| huge allocation | one `malloc` above `MALLOC_LIMIT_MB` (64) | `Vec::with_capacity(n)` with `n` from the wire: out of memory |

The targets also check **round trips**: a message that decodes must re-encode to something
that decodes to the same value (and transport packets to the same bytes). If not, the
encoder and decoder disagree, and the server and client would disagree about the world.

On a crash libFuzzer stops and saves the input to `fuzz/artifacts/<target>/crash-...`
(or `timeout-...`, `oom-...`). Reproduce it with

```sh
cargo +nightly fuzz run --fuzz-dir fuzz <target> fuzz/artifacts/<target>/crash-...
```

then turn it into a normal `#[test]` in `lg_net` (with the bytes inline) before fixing it,
so the fix is checked by `cargo test` forever.

## 3. The targets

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

## 4. Seeds and corpus

libFuzzer starts faster from valid examples. `fuzz/support/src/bin/gen_seeds.rs` writes
real encoded messages for every target (control packets and captured traffic, inputs,
snapshots that exercise every section, small and multi-part welcomes) into `fuzz/seeds/`,
and checks that each one is accepted by its decoder. They are regenerated on every run
instead of committed, so they follow the wire format when `PROTOCOL_ID` changes.

`fuzz/corpus/<target>/` is what libFuzzer has learned: it grows every run, and the next run
starts from it. Both directories, `fuzz/target` and `fuzz/artifacts` are local
(`fuzz/.gitignore`).

## 5. What the first runs found

Five minutes per target (December 2026). Six targets found nothing; two found a bug each,
both now covered by regression tests in `lg_net/src/replication/welcome.rs`:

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

## 6. Limits

- A fuzzer finds what the harness can reach and what it can *see*. A logic bug that does
  not panic or break a round trip (a wrong but well-formed value) goes unnoticed.
- The game's replicated component bytes (`#[derive(Replicate)]` in `lg_reflect`, decoded
  in `lg_game::replicate`) are also network input, and so are the `lg_game` message
  dispatchers. They are not covered here yet.
- Five minutes per target is a smoke test. Real projects run fuzzers for hours, or
  continuously (OSS-Fuzz), and keep the corpus.
