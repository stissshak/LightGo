//! Writes the starting corpus: valid encoded messages for every fuzz target, into
//! `<out>/<target>/seed-NNN` (default `<out>` = `fuzz/seeds`).
//!
//! Why seeds? A fuzzer starting from nothing first has to discover the 4-byte protocol id,
//! the message type bytes, the varint shapes... Starting from real messages, every
//! mutation already lands deep inside the decoder. And why generate them instead of
//! committing files? They are rebuilt from the current encoders on every
//! `scripts/fuzz.sh` run, so they stay valid when the wire format changes (a new
//! `PROTOCOL_ID` would make committed seeds useless).
//!
//! Usage: `cargo run --manifest-path fuzz/Cargo.toml -p lg_net_fuzz_support --bin gen_seeds [out]`

use std::fs;
use std::path::{Path, PathBuf};

use lg_core::Tick;
use lg_engine::demo::scripted_input;
use lg_net::replication::{Hello, InputMessage, ReliableMessage, Snapshot, WelcomeAssembler};
use lg_net::transport::codec::ByteWriter;
use lg_net::transport::packet::{self, DenyReason, Packet, PayloadHeader};
use lg_net::transport::{Channel, MAX_PACKET_SIZE};
use lg_net_fuzz_support::endpoint_ops::*;
use lg_net_fuzz_support::{
    Endpoints, TICK, baselines, push_frame, replication_run, sample_welcome,
};

struct Out {
    root: PathBuf,
}

impl Out {
    fn write(&self, target: &str, seeds: &[Vec<u8>]) {
        let dir = self.root.join(target);
        fs::create_dir_all(&dir).expect("create seed dir");
        for (i, s) in seeds.iter().enumerate() {
            // Write + rename, so a fuzzer reading this directory (another target's run
            // regenerates it too) never sees a half-written file.
            let tmp = dir.join(format!(".seed-{i:03}.{}", std::process::id()));
            fs::write(&tmp, s).expect("write seed");
            fs::rename(&tmp, dir.join(format!("seed-{i:03}"))).expect("rename seed");
        }
        println!("{target}: {} seeds", seeds.len());
    }
}

/// Real traffic of a connection: (from client?, bytes) in send order.
fn captured_traffic() -> Vec<(bool, Vec<u8>)> {
    let mut e = Endpoints::connected();
    for _ in 0..40 {
        e.step(TICK, true);
    }
    // Interleave by taking both logs; order within each direction is what matters.
    let client: Vec<_> = e
        .client_log
        .lock()
        .unwrap()
        .iter()
        .map(|(_, p)| (true, p.clone()))
        .collect();
    let server: Vec<_> = e
        .server_log
        .lock()
        .unwrap()
        .iter()
        .map(|(_, p)| (false, p.clone()))
        .collect();
    let mut out = Vec::new();
    let (mut c, mut s) = (client.into_iter(), server.into_iter());
    loop {
        match (c.next(), s.next()) {
            (None, None) => break,
            (a, b) => out.extend(a.into_iter().chain(b)),
        }
    }
    out
}

fn transport_packet() -> Vec<Vec<u8>> {
    let mut seeds: Vec<Vec<u8>> = [
        Packet::ConnectionRequest {
            client_salt: 0x1234_5678_9abc_def0,
        },
        Packet::Challenge {
            client_salt: 1,
            server_salt: 2,
        },
        Packet::ChallengeResponse { session: 3 },
        Packet::Accepted {
            session: 3,
            client_id: 7,
        },
        Packet::Denied {
            client_salt: 1,
            reason: DenyReason::ServerFull,
        },
        Packet::Disconnect { session: 3 },
    ]
    .iter()
    .map(packet::encode_control)
    .collect();
    // Hand-built payloads: empty, both channels, a max-size message.
    let header = PayloadHeader {
        session: 5,
        sequence: 9,
        ack: 7,
        ack_bits: 0xF0F0_0001,
    };
    for msgs in [
        vec![],
        vec![
            (Channel::Unreliable, 0u16, b"snap".to_vec()),
            (Channel::Reliable, 3, b"chat".to_vec()),
        ],
        vec![(Channel::Reliable, 65_535, vec![1, 2, 3]); 5],
        vec![(
            Channel::Unreliable,
            0,
            vec![0xAA; lg_net::transport::MAX_MESSAGE_SIZE],
        )],
    ] {
        let mut w = ByteWriter::with_limit(MAX_PACKET_SIZE);
        packet::begin_payload(&mut w, &header).unwrap();
        for (ch, id, d) in &msgs {
            packet::write_message(&mut w, *ch, *id, d).unwrap();
        }
        seeds.push(w.into_vec());
    }
    // Real traffic (a sample: there are many near-identical keepalives).
    seeds.extend(captured_traffic().into_iter().step_by(7).map(|(_, p)| p));
    seeds
}

fn transport_endpoints() -> Vec<Vec<u8>> {
    let traffic = captured_traffic();
    let op = |out: &mut Vec<u8>, kind: u8, bytes: &[u8]| {
        out.push(kind | WITH_SESSION);
        push_frame(out, bytes);
    };
    let mut seeds = Vec::new();
    // Real packets, replayed in order, stamped with the live session, with frames between.
    for chunk in traffic.chunks(12) {
        let mut s = Vec::new();
        for (from_client, p) in chunk {
            op(&mut s, if *from_client { TO_SERVER } else { TO_CLIENT }, p);
            s.extend([STEP | WITH_TRAFFIC, 16]);
        }
        seeds.push(s);
    }
    // A payload acking far ahead, a long silence (timeout path), an attacker handshake.
    let mut w = ByteWriter::with_limit(MAX_PACKET_SIZE);
    packet::begin_payload(
        &mut w,
        &PayloadHeader {
            session: 0,
            sequence: 40_000,
            ack: 30,
            ack_bits: u32::MAX,
        },
    )
    .unwrap();
    packet::write_message(&mut w, Channel::Reliable, 200, b"far ahead").unwrap();
    let far = w.into_vec();
    let mut s = Vec::new();
    op(&mut s, TO_SERVER, &far);
    op(&mut s, TO_CLIENT, &far);
    s.extend([STEP, 255, STEP, 255, STEP | WITH_TRAFFIC, 1]);
    seeds.push(s);
    let mut s = vec![FROM_ATTACKER];
    push_frame(
        &mut s,
        &packet::encode_control(&Packet::ConnectionRequest { client_salt: 99 }),
    );
    s.extend([STEP, 16]);
    seeds.push(s);
    seeds
}

fn inputs(from: u32, to: u32) -> Vec<lg_engine::PlayerInput> {
    (from..=to).map(|t| scripted_input(Tick(t))).collect()
}

fn input_message() -> Vec<Vec<u8>> {
    vec![
        InputMessage::new(&[], None).encode(),
        InputMessage::new(&inputs(1, 1), Some(Tick(0))).encode(),
        InputMessage::new(&inputs(1, 8), None).encode(),
        // Ticks the 3-tick test server will actually apply.
        InputMessage::new(&inputs(1, 3), Some(Tick(2))).encode(),
        InputMessage::new(&inputs(60, 90), Some(Tick(55))).encode(),
        InputMessage::new(&inputs(200, 215), Some(Tick(u32::MAX - 1))).encode(),
    ]
}

fn hello() -> Vec<Vec<u8>> {
    vec![
        Hello::Ready {
            content_hash: sample_welcome(false).content_hash(),
        }
        .encode(),
        Hello::Reject {
            reason: "unknown component type game::Foo".to_owned(),
        }
        .encode(),
        Hello::Reject {
            reason: "ü".repeat(150),
        }
        .encode(),
    ]
}

fn reliable_message() -> Vec<Vec<u8>> {
    vec![
        ReliableMessage::Kill {
            tick: Tick(100),
            killer: 1,
            victim: 2,
            weapon: 0,
            headshot: true,
        }
        .encode(),
        ReliableMessage::Kill {
            tick: Tick(u32::MAX),
            killer: u32::MAX,
            victim: 300,
            weapon: 6,
            headshot: false,
        }
        .encode(),
        ReliableMessage::Spawn {
            tick: Tick(5),
            player: 3,
        }
        .encode(),
    ]
}

fn snapshot() -> Vec<Vec<u8>> {
    let bases = baselines();
    let (server, sent) = replication_run(40);
    // The server's stream refers to its own earlier snapshots as baselines, not to our
    // fixtures, so decode it in order (like a client) to get the logical snapshots, then
    // re-encode those against every fixture baseline (prefix byte = which one).
    let mut decoded: Vec<Snapshot> = Vec::new();
    for bytes in &sent {
        let (_, base_tick) = Snapshot::peek_header(bytes).unwrap();
        let base = base_tick.and_then(|t| decoded.iter().find(|s| s.tick == t));
        let snap = Snapshot::decode(bytes, base).expect("server stream decodes");
        decoded.push(snap);
    }
    decoded.push(server.snapshot_for(1).unwrap());
    let mut seeds = Vec::new();
    for snap in decoded.iter().step_by(3) {
        for (pick, base) in bases.iter().enumerate() {
            let base = base.clone().map(|mut b| {
                b.tick = Tick(snap.tick.0 - 1);
                b
            });
            seeds.push([vec![pick as u8], snap.encode(base.as_ref())].concat());
        }
    }
    // Players and entities gone since the baseline (the "removed" / "despawned" paths).
    let mut later = decoded.last().unwrap().clone();
    later.players.retain(|p| p.id != 3);
    later.replicated.pop();
    for (pick, base) in bases.iter().enumerate().skip(1) {
        let base = base.clone().map(|mut b| {
            b.tick = Tick(later.tick.0 - 3);
            b
        });
        seeds.push([vec![pick as u8], later.encode(base.as_ref())].concat());
    }
    seeds.push([vec![0], Snapshot::default().encode(None)].concat());
    seeds
}

fn client_snapshots() -> Vec<Vec<u8>> {
    let (_, sent) = replication_run(48);
    let mut seeds = Vec::new();
    for (step, control) in [(1usize, 1u8), (2, 2), (3, 0x0C)] {
        let mut s = Vec::new();
        for bytes in sent.iter().step_by(step) {
            push_frame(&mut s, &[vec![control], bytes.clone()].concat());
        }
        seeds.push(s);
    }
    // Out of order and duplicated.
    let mut s = Vec::new();
    for i in [0usize, 2, 1, 1, 5, 4, 3, 9] {
        push_frame(&mut s, &[vec![1], sent[i].clone()].concat());
    }
    seeds.push(s);
    seeds
}

fn welcome() -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    for big in [false, true] {
        let w = sample_welcome(big);
        let mut s = vec![0];
        for m in w.to_messages() {
            push_frame(&mut s, &m);
        }
        seeds.push(s);
        seeds.push([vec![1], w.encode_body()].concat());
    }
    seeds
}

/// Each seed must be *accepted* by its decoder (the same way the target calls it), or it
/// teaches the fuzzer nothing. Catches a fixture drifting from the targets.
fn verify(snapshot: &[Vec<u8>], welcome: &[Vec<u8>], small: &[(&str, Vec<Vec<u8>>)]) {
    let bases = baselines();
    for s in snapshot {
        let (pick, msg) = s.split_first().unwrap();
        let (_, base_tick) = Snapshot::peek_header(msg).unwrap();
        let base = bases[usize::from(*pick) % bases.len()]
            .clone()
            .zip(base_tick)
            .map(|(mut b, t)| {
                b.tick = t;
                b
            });
        Snapshot::decode(msg, base.as_ref()).expect("snapshot seed decodes");
    }
    for s in welcome {
        if s[0] % 2 == 1 {
            lg_net::replication::Welcome::decode_body(&s[1..]).expect("welcome body seed decodes");
        } else {
            let mut asm = WelcomeAssembler::default();
            let done = lg_net_fuzz_support::frames(&s[1..])
                .filter_map(|m| asm.push(m).unwrap())
                .count();
            assert_eq!(done, 1, "welcome seed completes");
        }
    }
    for (what, seeds) in small {
        for s in seeds {
            let ok = match *what {
                "input" => InputMessage::decode(s).is_ok(),
                "hello" => Hello::decode(s).is_ok(),
                _ => ReliableMessage::decode(s).is_ok(),
            };
            assert!(ok, "{what} seed decodes: {s:?}");
        }
    }
}

fn main() {
    let root = std::env::args().nth(1).map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../seeds"),
        PathBuf::from,
    );
    let out = Out { root };
    out.write("transport_packet", &transport_packet());
    out.write("transport_endpoints", &transport_endpoints());
    let (snap, wel) = (snapshot(), welcome());
    let small = [
        ("input", input_message()),
        ("hello", hello()),
        ("reliable", reliable_message()),
    ];
    verify(&snap, &wel, &small);
    out.write("input_message", &small[0].1);
    out.write("hello", &small[1].1);
    out.write("reliable_message", &small[2].1);
    out.write("snapshot", &snap);
    out.write("client_snapshots", &client_snapshots());
    out.write("welcome", &wel);
}
