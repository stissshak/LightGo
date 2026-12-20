# 06: Netcode

LightGo uses an **authoritative dedicated server**: the server runs the real game at
64 ticks per second, clients send it their inputs, and it sends back what the world
looks like. This page has two parts:

- **Part 1: Transport** (`crates/lg_net/src/transport/`): getting bytes between the
  client and server quickly and safely. Nothing in it knows about the game.
- **Part 2: Replication** (`crates/lg_net/src/replication/`): what those bytes *mean*
  (snapshots, prediction, interpolation).

---

# Part 1: Transport

Code map:

| File | What it does |
|---|---|
| `transport/mod.rs` | public types: `Channel`, `ClientId`, `SendTicket`, configs, stats, constants |
| `transport/codec.rs` | `ByteWriter/Reader`, `BitWriter/Reader`: safe encoding helpers (replication uses them too) |
| `transport/packet.rs` | the wire format: every packet type as bytes |
| `transport/sequence.rs` | wrap-around sequence numbers, ack bits, `SequenceBuffer` |
| `transport/connection.rs` | one live connection: acks, both channels, RTT, loss, keepalive, timeout |
| `transport/server.rs`, `client.rs` | the handshake and the public `Server` / `Client` API |
| `transport/socket.rs` | `Socket` trait, real `UdpSocket`, in-memory `MemoryNetwork` for tests |
| `transport/simulator.rs` | fake latency/jitter/loss/duplicates/reordering (`LIGHTGO_NETSIM`) |
| `tests/transport.rs` | end-to-end tests; `examples/echo.rs` is a runnable demo |

## 1. Why UDP and not TCP?

TCP gives you a *stream* of bytes that always arrives complete and in order. That sounds
ideal until a packet is lost: TCP holds back **everything after it** until the resend
arrives, at least one round trip later. This is **head-of-line blocking**. With 1% loss
and 100 ms ping you get a freeze of 100+ ms every couple of seconds.

In a shooter most data goes stale fast. If the snapshot from tick 812 is lost, we
don't want it resent: tick 813 already replaced it. So we use **UDP**, which sends
independent *datagrams* (packets) that may be lost, duplicated or reordered, and we build
only the guarantees we need on top.

UDP gives us:
- no connection (anyone can send to our port, and the sender address can be faked);
- no reliability, no ordering;
- a checksum against random corruption (that part we get for free).

Everything else in this part fills those gaps.

## 2. Packet size: stay under 1200 bytes

The network path between two computers has a **MTU** (maximum transmission unit): the
largest packet every link can carry. If an IP packet is bigger, it gets split into
**fragments**. Fragments are bad for games: if *any* fragment is lost the whole packet is
lost, and some routers drop fragments entirely.

IPv6 guarantees at least 1280 bytes. Minus 40 bytes of IPv6 header and 8 of UDP header
leaves 1232. We use **`MAX_PACKET_SIZE = 1200`** for a little margin. A single message
can be up to **`MAX_MESSAGE_SIZE = 1174`** bytes (1200 minus the 21-byte packet header
and a 5-byte message header). The transport does not split big messages; the replication
layer must keep a snapshot under that size (delta compression helps a lot here).

## 3. Wire format

All integers are little-endian.

```text
every packet   : protocol_id u32 | packet_type u8 | ...

0 ConnectionRequest  client -> server  client_salt u64 | zero padding to 1200 bytes
1 Challenge          server -> client  client_salt u64 | server_salt u64
2 ChallengeResponse  client -> server  session u64 | zero padding to 1200 bytes
3 Accepted           server -> client  session u64 | client_id u16
4 Denied             server -> client  client_salt u64 | reason u8
5 Payload            both ways         session u64 | sequence u16 | ack u16 | ack_bits u32 | messages
6 Disconnect         both ways         session u64

message: channel u8 | message_id u16 (reliable only) | len u16 | len bytes
```

- `protocol_id` (`0x4C470005` today, "LG" + format version): packets from other programs or from
  an older build are rejected after reading 4 bytes. Bump it when the format changes.
- A payload packet carries **any number of messages** back to back, until the packet ends.
  Sending one packet with five messages is much cheaper than five packets: each UDP packet
  costs 28+ bytes of IP/UDP headers plus per-packet work in every router.

**Never trust the bytes.** Anyone can send anything to our port. The decoder:
- rejects anything over 1200 bytes and anything with leftover bytes at the end;
- checks every length against the bytes that are really there (`ByteReader::read_bytes`
  returns an error, never reads past the end, never allocates based on a length);
- parses *all* messages of a packet before acting on any of them, so a half-valid packet
  does nothing;
- never panics. `tests/transport.rs::garbage_and_foreign_packets_are_ignored` throws
  20 000 random and bit-flipped packets at a live server and client to check this.

## 4. The handshake (and why it looks like this)

A UDP packet's source address is **trivial to fake**. Two attacks follow:

1. **Fake players.** An attacker sends "connect me" from 16 made-up addresses and fills
   the server.
2. **Amplification.** An attacker sends a small packet "from" a victim's address; if our
   reply is bigger than the request, we multiply the attacker's bandwidth and flood the
   victim for them.

The handshake defends against both:

```text
client                                       server
  | ConnectionRequest(client_salt) [1200 B]     |
  |-------------------------------------------->|  remember (addr, client_salt, server_salt)
  |            Challenge(client_salt, server_salt)|
  |<--------------------------------------------|  21 bytes, smaller than the request
  | ChallengeResponse(client_salt ^ server_salt) [1200 B]
  |-------------------------------------------->|  only someone who *received* the
  |            Accepted(session, client_id)     |  challenge knows server_salt
  |<--------------------------------------------|  -> ServerEvent::Connected
```

- **Salts** are random 64-bit numbers. The server's salt goes only to the real address,
  so to answer you must really receive packets there. Fake addresses never see it.
- The **session** `client_salt ^ server_salt` is then put in *every* packet. A packet
  with the wrong session is ignored, so an off-path attacker cannot inject messages
  or disconnect someone (that would need guessing a 64-bit number).
- **Padding**: requests are padded to 1200 bytes and the server rejects shorter ones,
  so every server reply is smaller than the request that caused it. No amplification.
- **Full server**: the answer is `Denied(ServerFull)` (also smaller than the request).
- **Lost handshake packets**: the client resends every 100 ms; the server answers a
  repeated request with the *same* challenge, and a repeated response with the same
  Accepted. The client gives up after 5 s (`ConnectTimedOut`).
- Half-finished handshakes are kept in a bounded table (`max_pending`) and forgotten after
  5 s, so a flood of fake requests cannot use up memory.

What this does **not** protect against: someone *on the path* (same Wi-Fi, a router in
between) can see the salts and forge packets. Stopping that needs encryption and signed
connect tokens (what netcode.io does). That is a later step if we ever need it.

Salts come from `rng::unpredictable_u64`, which uses only `std`: `RandomState` gets secret
keys from the OS so attackers cannot predict `HashMap` layouts, and we hash a counter
with those keys. Tests use a separate *deterministic* RNG, see section 9.

## 5. Sequence numbers and acks

Every payload packet gets a **sequence number**, a `u16` that goes up by one for each
packet sent. It wraps after 65 535 (about 17 minutes at 64 packets/s), so comparisons
must be **wrap-aware**: we treat the numbers as a circle, and `a` is newer than `b` if it
is less than half the circle (32 768) ahead:

```rust
fn sequence_greater_than(a: u16, b: u16) -> bool {
    (a > b && a - b <= 32768) || (a < b && b - a > 32768)
}
// sequence_greater_than(3, 65_530) == true: 65530 -> 65535 -> 0 -> 3 is 9 steps forward
```

Each packet also says what it received from the other side (Glenn Fiedler's scheme):

- `ack`: the newest sequence received;
- `ack_bits`: 32 bits, bit `i` = "I also received `ack - 1 - i`".

So **every packet acknowledges the last 33 packets**. Example: we received 100, 99, 97:

```text
ack = 100
ack_bits = ...0000_0101
                     ^ bit 0: 99 received
                    ^  bit 1: 98 missing
                   ^   bit 2: 97 received
```

Since every packet repeats this, an ack is only lost if around 33 packets *in a row*
are lost. That means no separate ack packets and no "ack of the ack". The receiving side
(`ReceivedTracker`) also uses this window to **drop duplicates**. A packet more than 32
behind the newest one is too old to tell, so it is dropped (its data is stale anyway).

The sender keeps a record of every packet it sent in a `SequenceBuffer`, a fixed-size
ring indexed by `sequence % 1024`. Each record says when the packet was sent and what
it carried. When an ack for it arrives we know:

- **RTT**: now minus the send time (section 7);
- **which reliable messages arrived**, so the reliable channel stops resending them;
- **which tickets arrived**, which we report to the layer above (section 6).

## 6. Channels

```rust
pub enum Channel { Unreliable, Reliable }
```

**Unreliable** sends a message once. It may be lost, and duplicates are filtered by the
packet duplicate check. Use it for snapshots and inputs: data where only the newest
matters. It never waits for anything, so a lost packet never delays later ones
(`tests/transport.rs::unreliable_latency_is_bounded_under_loss`).

**Reliable (ordered)** delivers every message exactly once and in the order sent. Use it
for chat, kill feed, round start, spawn info. How it works (`connection.rs`):

1. Each message gets a `u16` **message id** and waits in a send queue.
2. On every flush, every message that has not been sent yet, or was sent more than
   about one RTT ago (`resend_delay = RTT + 4 x variance`), goes into the packet *again*.
3. When **any** packet that carried message `n` is acked, `n` is done and leaves the
   queue. No ack messages are needed: the packet acks from section 5 do the job.
4. The receiver keeps out-of-order messages in a window of 256 slots and hands them out
   strictly in id order. Already-delivered ids and ids too far ahead are dropped.

The send queue is **bounded** (256 unacked messages). If it fills, `send` returns
`ReliableQueueFull`, which in practice means the peer stopped acking. The bound also
guarantees the receiver's 256-slot window can always hold whatever we send.

The cost: a lost packet *does* delay later reliable messages (head-of-line blocking
again, but only on this channel). That is why bulk data never goes here.

**Tickets: "did they get it?"** Every `send` returns a `SendTicket` (a per-connection
counter). When a packet carrying that message is acked, the ticket appears in
`drain_acked()`. Replication needs this for **delta compression**: "the client
confirmed snapshot 812, so encode snapshot 815 as the changes since 812". The
transport only says *which message* arrived; deciding what that means is replication's job.
`drain_acked_packets()` gives the raw packet sequence numbers too.

## 7. RTT and packet loss

**RTT** (round-trip time) is measured from acks: the time between sending packet N and
receiving the first packet that acks it. Samples jump around, so we smooth them the way
TCP does (RFC 6298):

```text
first sample:  srtt = r;  rttvar = r / 2
later:         rttvar = 0.75 * rttvar + 0.25 * |srtt - r|
               srtt   = 0.875 * srtt  + 0.125 * r
```

`srtt` is the RTT we show. `rttvar` is how much it varies (a jitter indicator), and the
reliable resend delay uses it. Only the newest `ack` in a packet gives a sample. Packets
acked through `ack_bits` were received a while ago and acked late, so they would make the
RTT look too big. The measured RTT includes the time the peer waited before sending
something back (up to one tick). That is fine: the game feels that delay too.

**Packet loss**: when the peer's `ack` moves more than 32 past one of our packets, the
ack bits can never mention it again, so it is now definitely acked or definitely lost.
Each verdict goes into a moving average (`loss += (x - loss) * 0.01`, roughly the last 100
packets). Both numbers are in `ConnectionStats`, along with packet/byte counters.

## 8. Keepalives, timeouts, disconnect

- `flush` sends an empty payload packet if nothing was sent for 100 ms
  (`keepalive_interval`). This keeps acks flowing and keeps the port open in home
  routers (NAT mappings expire when idle).
- No valid packet for **5 s** (`timeout`): the connection is dropped (`TimedOut`).
- `disconnect` sends a `Disconnect` packet **3 times**. It is not acked, so we send
  copies and hope one arrives. If none do, the timeout cleans up.

## 9. Testing networks on one machine

On loopback, packets arrive instantly and in order, so bugs stay hidden. Two tools:

**`MemoryNetwork`**: a fake network inside the process. Tests create sockets on it,
pass in a *fake clock* (`Instant` values we advance by hand), and run 10 seconds of game
in a few milliseconds. This is why every API takes `now: Instant` and the transport
never reads the clock itself (the same rule as gameplay code: no wall-clock reads).

**`SimulatedSocket`**: wraps any socket and adds, per direction:

| knob | what it does |
|---|---|
| `latency` | fixed one-way delay |
| `jitter` | extra random delay per packet in `[-jitter, +jitter]` |
| `loss` | chance a packet disappears |
| `duplicate` | chance a packet arrives twice |
| `reorder` | chance a packet is held back an extra `reorder_delay`, so later ones overtake it |

It uses a **seeded, deterministic RNG** (`SimRng`, SplitMix64). The same seed drops the
same packets on every run, so a failing test can be replayed. Enable it in any app:

```sh
LIGHTGO_NETSIM="latency=80,jitter=10,loss=5,dup=1,reorder=2,seed=7" cargo run ...
```

(apps put `SimConfig::from_env()` into `ServerConfig::sim` / `ClientConfig::sim`).
Values are per direction and percentages for the chances.

Try the demo:

```sh
cargo run -p lg_net --example echo
```

```text
simulating (each direction): latency 80ms +- 10ms, loss 5%, dup 0%, reorder 0%
[server] ClientId(0) connected
[client] connected as ClientId(0) after 390.9ms
[client] rtt  187.8 ms (+-  9.8)  loss  0.0%  sent    40 pkts /   1165 B  resends   0
[client] rtt  184.5 ms (+-  8.3)  loss  5.3%  sent   232 pkts /   6784 B  resends   3
---
unreliable: 295 sent, 269 echoed (91.2%; two lossy hops, so ~90.2% expected)
reliable:   36 sent, 36 echoed, in order: true
```

The RTT is about 160 ms (80 each way) plus a tick or two of waiting. The connect takes
two round trips (request/challenge, response/accepted).

## 10. Using it

```rust
use lg_net::transport::*;

// Server, once per tick:
server.update(now);                        // read packets, handshakes, timeouts
while let Some(ev) = server.receive() {    // Connected / Disconnected / Message
    /* ... */
}
// ... simulate the tick ...
let ticket = server.send(id, Channel::Unreliable, &snapshot_bytes)?;
server.send_to_all(Channel::Reliable, b"round over")?;
server.flush(now);                         // put packets on the wire
for t in server.drain_acked(id) { /* client confirmed ticket t */ }

// Client: same shape.
let mut client = Client::connect(server_addr, ClientConfig::default())?;
client.update(now); /* receive() */ client.send(Channel::Unreliable, &input)?; client.flush(now);
```

`update` and `flush` are separate so that messages queued during a tick go out in the
same tick instead of waiting for the next `update`.

## Further reading

- Glenn Fiedler, *Networking for Game Programmers* and *Building a Game Network
  Protocol* (gafferongames.com). This transport follows his designs closely: packet acks,
  reliable messages, client/server connection with salts.
- Yojimbo / netcode.io, the production version of those ideas (adds encryption and
  connect tokens).
- RFC 6298, *Computing TCP's Retransmission Timer* (the RTT smoothing).
