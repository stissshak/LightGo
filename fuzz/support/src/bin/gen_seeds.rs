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
use lg_ecs::World;
use lg_engine::demo::scripted_input;
use lg_game::replicate::ServerReplicator;
use lg_game::rules::{MatchPhase, MatchState, PlayerInfo, PlayerScore};
use lg_math::Vec3;
use lg_net::replication::{
    GameEvent, GameEventKind, Hello, InputMessage, NetEntity, ReliableMessage, Snapshot,
    WelcomeAssembler,
};
use lg_net::transport::codec::ByteWriter;
use lg_net::transport::packet::{self, DenyReason, Packet, PayloadHeader};
use lg_net::transport::{Channel, MAX_PACKET_SIZE};
use lg_net_fuzz_support::components::{
    Kitchen, Spin, Tree, check_component, registry, sample_kitchen, sample_tree,
};
use lg_net_fuzz_support::endpoint_ops::*;
use lg_net_fuzz_support::replicator::sample_values;
use lg_net_fuzz_support::{
    Endpoints, TICK, baselines, push_frame, replication_run, sample_welcome,
};
use lg_net_fuzz_support::{client_dispatch, replicator, server_dispatch};
use lg_reflect::replicate::to_bytes;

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

fn frame(out: &mut Vec<u8>, head: &[u8], rest: &[u8]) {
    push_frame(out, &[head, rest].concat());
}

/// `[type]` + the same component twice / two different ones.
fn replicate_component() -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    let mut seed = |kind: u8, a: &[u8], b: &[u8]| {
        let mut s = vec![kind];
        push_frame(&mut s, a);
        push_frame(&mut s, b);
        seeds.push(s);
    };
    seed(
        0,
        &to_bytes(&sample_kitchen(1)),
        &to_bytes(&sample_kitchen(2)),
    );
    seed(0, &to_bytes(&Kitchen::default()), &[]);
    seed(1, &to_bytes(&sample_tree(2)), &to_bytes(&sample_tree(9)));
    let spin = |speed: f32| {
        to_bytes(&Spin {
            speed,
            axis: Vec3::Y,
        })
    };
    seed(2, &spin(1.0), &spin(f32::NAN));
    let score = PlayerScore {
        score: -3,
        kills: 300,
        deaths: 0,
        team: 2,
    };
    seed(3, &to_bytes(&match_state()), &[]);
    seed(4, &to_bytes(&score), &to_bytes(&PlayerScore::default()));
    seeds
}

fn match_state() -> MatchState {
    MatchState {
        mode: "Team Deathmatch".to_owned(),
        phase: MatchPhase::Ended,
        phase_end_tick: 9000,
        score_limit: 50,
        team_scores: vec![12, -1],
        winner_player: None,
        winner_team: Some(1),
        match_number: 3,
    }
}

/// The part of an encoded snapshot after its header (type, tick, age), which the harness
/// writes itself.
fn body(snapshot: &[u8]) -> &[u8] {
    &snapshot[6..]
}

/// Just the replicated section of a snapshot with these entities: the bytes between
/// "0 ticks back, flags" and the four empty lists at the end.
fn replicated_section(list: Vec<NetEntity>) -> Vec<u8> {
    let snap = Snapshot {
        tick: Tick(1),
        last_processed_input: Tick(1),
        replicated: list,
        ..Snapshot::default()
    };
    let bytes = snap.encode(None);
    bytes[8..bytes.len() - 4].to_vec()
}

fn replicator() -> Vec<Vec<u8>> {
    // Hostile server, honest table: full lists that add, change and drop things.
    let mut world = World::new();
    let mut server = ServerReplicator::new(registry());
    let a = world.spawn((sample_kitchen(1), Spin::default()));
    let mut hostile = vec![0, 0];
    let mut send = |s: &mut Vec<u8>, world: &mut World| {
        let list = server.collect(world).into_iter().map(|(_, n)| n).collect();
        frame(s, &[0], &replicated_section(list));
    };
    send(&mut hostile, &mut world);
    let b = world.spawn((sample_tree(3), match_state()));
    send(&mut hostile, &mut world);
    world.remove::<Kitchen>(a);
    world.insert(b, PlayerScore::default());
    send(&mut hostile, &mut world);
    world.despawn(a);
    send(&mut hostile, &mut world);
    // The same messages with a table in another order.
    let mut reordered = vec![0, 4, 3, 1, 0, 2];
    reordered.extend(&hostile[2..]);

    // Honest server: every kind of component on two entities, one removed, one despawned.
    let mut honest = vec![1];
    for (i, (op, bytes)) in sample_values().into_iter().enumerate() {
        frame(&mut honest, &[op, i as u8 % 2], &bytes);
    }
    for op in [7u8, 5, 6, 7] {
        frame(&mut honest, &[op, 0], &[]);
    }
    vec![hostile, reordered, honest]
}

fn client_dispatch() -> Vec<Vec<u8>> {
    use client_dispatch::{keys, op};
    let frames_op = |s: &mut Vec<u8>, count: u8, held: u8| {
        frame(s, &[op::FRAMES, count - 1, held], &[]);
    };
    // Snapshots of a real server run (own state, combat, projectiles, events, items).
    // `replication_run`'s entity bytes are made up, so give them real components.
    let (server, _) = replication_run(12);
    let mut snap = server.snapshot_for(1).unwrap();
    let mut world = World::new();
    world.spawn((PlayerInfo { id: 1 }, PlayerScore::default()));
    world.spawn((PlayerInfo { id: 2 }, sample_kitchen(3)));
    world.spawn((match_state(), sample_tree(2)));
    snap.replicated = ServerReplicator::new(registry())
        .collect(&mut world)
        .into_iter()
        .map(|(_, n)| n)
        .collect();
    let full = snap.encode(None);
    let kill = &reliable_message()[0];

    // A normal game: welcome, snapshots, shooting with both weapons, a kill.
    let mut game = Vec::new();
    frame(&mut game, &[op::RELIABLE], kill); // before the welcome: harmless
    frame(&mut game, &[op::WELCOME], &[]);
    frames_op(&mut game, 2, 0);
    frame(&mut game, &[op::SNAPSHOT, 1, 0], body(&full));
    frames_op(&mut game, 3, keys::FIRE | keys::FORWARD);
    let mut prev = snap.clone();
    for i in 1..8u8 {
        let mut next = prev.clone();
        next.tick = prev.tick.next();
        next.last_processed_input = next.tick;
        next.players[0].pos[0] += 20;
        next.players[0].fire_seq += 1;
        if let Some(c) = &mut next.own_combat {
            // Rifle first, then the launcher, ready to fire (switching takes 24 ticks).
            c.weapon.owned = 3;
            c.weapon.slot = u8::from(i >= 4);
            c.weapon.cooldown = 0;
            c.weapon.ammo = [30, 4, 0, 0, 0, 0, 0];
            c.weapon.reserve = [60, 8, 0, 0, 0, 0, 0];
            c.respawn_tick = (i > 6).then_some(Tick(next.tick.0 + 2));
        }
        // Every kind of event: the client looks items up by an index from the wire.
        let kind = match i {
            1 => GameEventKind::Pickup { item: 1, player: 1 }, // ours: ammo
            2 => GameEventKind::Pickup { item: 0, player: 1 }, // ours: a weapon
            3 => GameEventKind::Pickup { item: 2, player: 2 }, // somebody else's
            4 => GameEventKind::Hit {
                victim: 2,
                damage: 25,
                headshot: true,
                killed: true,
            },
            5 => GameEventKind::Hurt {
                attacker: 3,
                damage: 40,
            },
            _ => GameEventKind::Explosion {
                pos: [1, -2, 300],
                weapon: 1,
            },
        };
        next.events = vec![GameEvent {
            tick: next.tick,
            kind,
        }];
        frame(
            &mut game,
            &[op::SNAPSHOT, 1, 1],
            body(&next.encode(Some(&prev))),
        );
        frames_op(&mut game, 2, keys::FIRE);
        prev = next;
    }
    frame(&mut game, &[op::RELIABLE], kill);
    frame(&mut game, &[op::RELIABLE], &reliable_message()[2]);

    // The same start at the end of time: ticks just below u32::MAX.
    let mut late = Vec::new();
    frame(&mut late, &[op::WELCOME], &[]);
    frames_op(&mut late, 1, 0); // a snapshot in the same packet would overtake the welcome
    let mut far = prev.clone();
    far.tick = Tick(u32::MAX - 7);
    far.last_processed_input = far.tick;
    far.own_combat.as_mut().unwrap().respawn_tick = None; // holding the launcher
    frame(&mut late, &[op::UNRELIABLE], &far.encode(None));
    frames_op(&mut late, 4, keys::FIRE);
    frame(&mut late, &[op::SNAPSHOT, 2, 0], body(&full));
    frames_op(&mut late, 4, keys::RELOAD | keys::JUMP);

    // Damaged welcomes: one that names a component we don't know (its last byte is the last
    // letter of a name), and one torn in the middle.
    let welcome_body = client_dispatch::welcome().encode_body();
    let last = (welcome_body.len() as u16 - 1).to_le_bytes();
    let mut damaged = Vec::new();
    frame(&mut damaged, &[op::WELCOME], &[last[0], last[1], 1]);
    frames_op(&mut damaged, 2, 0);
    let parts = client_dispatch::welcome_messages(&welcome_body);
    let mut torn = Vec::new();
    frame(&mut torn, &[op::RELIABLE], &parts[0][..60]);
    frame(&mut torn, &[op::RELIABLE], &parts[0]);
    frames_op(&mut torn, 2, 0);
    frame(&mut torn, &[op::SNAPSHOT, 1, 0], body(&full));
    vec![game, late, damaged, torn]
}

fn server_dispatch() -> Vec<Vec<u8>> {
    use server_dispatch::op;
    let ticks = |s: &mut Vec<u8>, n: u8| frame(s, &[op::TICKS, n - 1], &[]);
    // `n` inputs without their ticks: walk, turn, shoot.
    let raw_inputs = |n: u32| -> Vec<u8> {
        (0..n)
            .flat_map(|t| {
                let mut i = scripted_input(Tick(t * 9));
                i.buttons = lg_engine::Buttons::FIRE;
                i.view_age = 12;
                i.to_bytes()[4..].to_vec()
            })
            .collect()
    };
    // Two attackers join and play normally while an honest player joins.
    let mut play = Vec::new();
    frame(&mut play, &[op::READY], &[]);
    frame(&mut play, &[op::READY | op::SECOND_ATTACKER], &[]);
    frame(&mut play, &[op::HONEST_JOIN], &[]);
    for _ in 0..6 {
        ticks(&mut play, 4);
        frame(&mut play, &[op::INPUT, 6, 1], &raw_inputs(8));
        frame(
            &mut play,
            &[op::INPUT | op::SECOND_ATTACKER, 3, 0],
            &raw_inputs(4),
        );
    }
    frame(&mut play, &[op::RECONNECT], &[]);
    ticks(&mut play, 8);

    // Never joins: garbage, inputs before the hello, a refusal, another honest player.
    let mut refuse = Vec::new();
    frame(&mut refuse, &[op::UNRELIABLE], b"garbage");
    frame(&mut refuse, &[op::RELIABLE], b"chat?");
    frame(&mut refuse, &[op::INPUT, 2, 0], &raw_inputs(3));
    ticks(&mut refuse, 2);
    frame(&mut refuse, &[op::HONEST_JOIN], &[]);
    ticks(&mut refuse, 1);
    frame(&mut refuse, &[op::RELIABLE], &hello()[1]);
    ticks(&mut refuse, 3);
    // The other one says no and leaves in the same breath, like our own client does.
    frame(
        &mut refuse,
        &[op::RECONNECT | op::SECOND_ATTACKER],
        &hello()[1],
    );
    ticks(&mut refuse, 5);
    frame(
        &mut refuse,
        &[op::RELIABLE | op::SECOND_ATTACKER],
        &hello()[0],
    );
    ticks(&mut refuse, 2);
    vec![play, refuse]
}

/// The game-level seeds must get where the interesting code is.
fn verify_game(targets: &[(&str, Vec<Vec<u8>>)]) {
    for (what, seeds) in targets {
        for (i, s) in seeds.iter().enumerate() {
            match *what {
                "replicator" => {
                    let r = replicator::run(s);
                    assert!(r.applied >= 4 && r.entities >= 2, "{what} {i}: {r:?}");
                }
                "client_dispatch" => {
                    let r = client_dispatch::run(s);
                    println!("  {what} {i}: {r:?}");
                    match i {
                        0 => assert!(
                            r.playing
                                && r.snapshots == 8
                                && r.shots >= 4
                                && r.entities == 3
                                && r.pickups == 3
                                && r.hits >= 1
                                && r.explosions >= 2
                        ),
                        1 => assert!(r.playing && r.snapshots == 2 && r.shots > 0),
                        _ => assert!(r.rejected && r.snapshots == 0),
                    }
                }
                "server_dispatch" => {
                    let r = server_dispatch::run(s);
                    println!("  {what} {i}: {r:?}");
                    match i {
                        0 => assert!(r.players == 4 && r.shots > 0),
                        _ => assert!(r.players == 2 && r.bad_inputs == 0 && r.honest == 2),
                    }
                }
                _ => {
                    let mut parts = lg_net_fuzz_support::frames(&s[1..]);
                    let first = parts.next().unwrap();
                    let second = parts.next().unwrap();
                    let n = match s[0] {
                        0 => check_component::<Kitchen>(first, second),
                        1 => check_component::<Tree>(first, second),
                        2 => check_component::<Spin>(first, second),
                        3 => check_component::<MatchState>(first, second),
                        _ => check_component::<PlayerScore>(first, second),
                    };
                    let expected = if second.is_empty() { 1 } else { 2 };
                    assert_eq!(n, expected, "{what} {i}");
                }
            }
        }
    }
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

    // Write before verifying: a seed that finds a bug should be on disk to replay.
    let game = [
        ("replicate_component", replicate_component()),
        ("replicator", replicator()),
        ("client_dispatch", client_dispatch()),
        ("server_dispatch", server_dispatch()),
    ];
    for (target, seeds) in &game {
        out.write(target, seeds);
    }
    verify_game(&game);
}
