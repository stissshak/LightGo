//! Pickups online: the real [`GameServer`] and two real [`NetSession`]s over the
//! in-memory network (fake clock, 40 ms each way).
//!
//! Level: the box room with a health pack (25, respawn 2 s) at the origin and a rocket
//! launcher 1.5 m further along -Z. Player A (slot 0, spawns at (0, 0, 3) facing -Z) is
//! hurt to 40 health by the test, waits, then walks straight over both items and stops.
//! Player B (slot 1) stands still elsewhere.
//!
//! Checks:
//! - the server gives A the health (40 -> 65) and the launcher, once each;
//! - **both** clients see the health pack disappear, then reappear exactly
//!   `respawn_secs` later (from the snapshot's availability bitset), and both get the
//!   pickup events;
//! - A hears its pickups;
//! - no prediction corrections after start-up: neither movement nor the *weapon* state
//!   (the launcher grant is replayed on A's prediction, not corrected);
//! - A really owns the launcher on its client.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use lg_core::Tick;
use lg_ecs::World;
use lg_engine::combat::LAUNCHER;
use lg_engine::demo::box_room;
use lg_engine::{Pickup, PickupItems, PickupKind, PlayerInput};
use lg_game::{GameServer, GameSound, MAX_PLAYERS, NetSession, NetStatus, TICK_RATE_HZ};
use lg_math::{Transform, Vec2, Vec3};
use lg_net::transport::{
    LinkConditions, MemoryNetwork, Server, ServerConfig, SimConfig, SimulatedSocket, Socket,
};

const SERVER_ADDR: ([u8; 4], u16) = ([10, 0, 0, 1], 27015);
const STEP: Duration = Duration::from_millis(1);
const TICK: Duration = Duration::from_micros(15_625);
const PLAY: Duration = Duration::from_secs(7);
const IDLE_TICKS: u32 = 110;
/// A walks this many ticks (about 4 m), then stops well past both items.
const WALK_TICKS: u32 = 64;
const SETTLED: Duration = Duration::from_millis(1500);
const HEALTH_RESPAWN_SECS: f32 = 2.0;

fn items() -> PickupItems {
    let mut world = World::new();
    world.spawn((
        Transform::from_translation(Vec3::new(0.0, 0.5, 0.0)),
        Pickup {
            kind: PickupKind::Health {
                amount: 25,
                overheal: false,
            },
            respawn_secs: HEALTH_RESPAWN_SECS,
            radius: 0.5,
        },
    ));
    world.spawn((
        Transform::from_translation(Vec3::new(0.0, 0.5, -1.5)),
        Pickup {
            kind: PickupKind::Weapon { slot: LAUNCHER },
            respawn_secs: 10.0,
            radius: 0.5,
        },
    ));
    let items = PickupItems::from_world(&world, TICK_RATE_HZ);
    assert_eq!(items.len(), 2);
    items
}

fn walker(tick: Tick, first: Tick) -> PlayerInput {
    let t = tick.0 - first.0;
    PlayerInput {
        tick,
        move_axis: if (IDLE_TICKS..IDLE_TICKS + WALK_TICKS).contains(&t) {
            Vec2::new(0.0, 1.0)
        } else {
            Vec2::ZERO
        },
        ..PlayerInput::default()
    }
    .quantized()
}

fn idle(tick: Tick, _first: Tick) -> PlayerInput {
    PlayerInput {
        tick,
        ..PlayerInput::default()
    }
}

struct Client {
    session: NetSession,
    frame_len: Duration,
    next_frame: Instant,
    last_frame: Instant,
    script: fn(Tick, Tick) -> PlayerInput,
    first_tick: Option<Tick>,
    corrections_at_settle: Option<(u64, u64)>,
    /// (newest snapshot tick, health pack available) whenever it changes.
    seen: Vec<(Tick, bool)>,
    sounds: Vec<GameSound>,
}

#[test]
fn health_pack_is_taken_and_respawns_for_everyone_without_corrections() {
    lg_core::log_init::init();
    let net = MemoryNetwork::new();
    let server_addr = SocketAddr::from(SERVER_ADDR);
    let link = SimConfig::symmetric(
        LinkConditions {
            latency: Duration::from_millis(40),
            ..LinkConditions::default()
        },
        11,
    );
    let transport = Server::with_socket(
        Box::new(SimulatedSocket::new(net.socket(server_addr), link)),
        ServerConfig {
            max_clients: MAX_PLAYERS,
            ..ServerConfig::default()
        },
    );
    let world = box_room();
    let items = items();
    let mut server = GameServer::new(transport, world.clone());
    server.set_pickups(items.clone());

    let t0 = Instant::now();
    let make = |i: u8, frame_len: Duration, script: fn(Tick, Tick) -> PlayerInput| {
        let addr = SocketAddr::from(([10, 0, 0, 2 + i], 40_000));
        let socket: Box<dyn Socket> = Box::new(net.socket(addr));
        let mut session = NetSession::with_socket(socket, server_addr, world.clone());
        session.set_pickups(items.clone());
        Client {
            session,
            frame_len,
            next_frame: t0,
            last_frame: t0,
            script,
            first_tick: None,
            corrections_at_settle: None,
            seen: Vec::new(),
            sounds: Vec::new(),
        }
    };
    let mut clients = vec![make(0, Duration::from_micros(6_944), walker)];
    let mut taken = Vec::new();
    let mut hurt = false;
    let mut next_tick = t0;
    let mut now = t0;
    while now - t0 < PLAY {
        now += STEP;
        if now >= next_tick {
            server.tick(now);
            next_tick += TICK;
            taken.extend(server.last_pickups().iter().copied());
            // Hurt A once it exists (as if it had been shot).
            if !hurt {
                if let Some(f) = server.combat_mut().fighter_mut(0) {
                    f.health = 40;
                    hurt = true;
                }
            }
        }
        if clients.len() == 1 && matches!(clients[0].session.status(), NetStatus::Playing(_)) {
            clients.push(make(1, Duration::from_micros(16_667), idle));
            clients[1].next_frame = now;
            clients[1].last_frame = now;
        }
        for c in &mut clients {
            if now < c.next_frame {
                continue;
            }
            let dt = (now - c.last_frame).as_secs_f32();
            c.last_frame = now;
            c.next_frame += c.frame_len;
            let first = &mut c.first_tick;
            let script = c.script;
            c.session.frame(now, dt, &mut |tick, _| {
                let f = *first.get_or_insert(tick);
                script(tick, f)
            });
            c.sounds.extend(c.session.drain_sounds());
            if let Some(tick) = c.session.replication().newest_snapshot_tick() {
                let avail = c.session.pickups()[0].1;
                if c.seen.last().is_none_or(|&(_, a)| a != avail) {
                    c.seen.push((tick, avail));
                }
            }
            if now - t0 >= SETTLED && c.corrections_at_settle.is_none() {
                c.corrections_at_settle = Some((
                    c.session.replication().stats().corrections,
                    c.session.combat_stats().weapon_corrections,
                ));
            }
        }
    }
    assert_eq!(clients.len(), 2, "B joined");

    // --- Server: A took the health pack once and the launcher once. ---
    eprintln!("taken: {taken:?}");
    assert_eq!(taken.len(), 2, "{taken:?}");
    let health = taken.iter().find(|t| t.item == 0).expect("health taken");
    assert_eq!(health.player, 0);
    assert!(taken.iter().any(|t| t.item == 1 && t.player == 0));
    let fighter = server.combat().fighter(0).unwrap();
    assert_eq!(fighter.health, 65, "40 + 25");
    assert!(fighter.weapon.owns(LAUNCHER));
    assert!(
        server.pickups().states().available(0),
        "the health pack came back"
    );
    assert!(!server.pickups().states().available(1), "launcher: 10 s");

    // --- Both clients: gone at the pickup tick, back exactly respawn_secs later. ---
    let respawn_ticks = lg_engine::pickup::respawn_ticks(HEALTH_RESPAWN_SECS, TICK_RATE_HZ);
    for (i, c) in clients.iter().enumerate() {
        eprintln!("client {i} saw item 0: {:?}", c.seen);
        let (gone, back) = match c.seen.as_slice() {
            [(_, true), (gone, false), (back, true)] => (*gone, *back),
            [(gone, false), (back, true)] if i == 1 => (*gone, *back), // B joined later
            other => panic!("client {i}: expected available -> gone -> back, saw {other:?}"),
        };
        if i == 0 {
            assert!(gone >= health.tick, "not before the server decided");
        }
        // Snapshots go out every tick here, so the client sees the exact tick.
        assert_eq!(back, Tick(health.tick.0 + respawn_ticks), "client {i}");
        assert!(
            c.session
                .combat()
                .pickups_seen()
                .iter()
                .any(|&(t, item, p)| t == health.tick && item == 0 && p == 0),
            "client {i} got the pickup event"
        );
    }
    let own_pickups = clients[0]
        .sounds
        .iter()
        .filter(|s| matches!(s, GameSound::Pickup { own: true, .. }))
        .count();
    assert_eq!(own_pickups, 2, "A heard both of its pickups");
    assert!(
        clients[1]
            .sounds
            .iter()
            .any(|s| matches!(s, GameSound::Pickup { own: false, .. })),
        "B heard someone else's pickup"
    );

    // --- No corrections caused by pickups (movement or weapon). ---
    let a = &clients[0];
    let (moves_settled, weapons_settled) = a.corrections_at_settle.unwrap();
    let st = a.session.replication().stats();
    let ws = a.session.combat_stats();
    eprintln!(
        "A: {} movement corrections ({} after start-up), {} weapon corrections ({} after)",
        st.corrections,
        st.corrections - moves_settled,
        ws.weapon_corrections,
        ws.weapon_corrections - weapons_settled
    );
    assert_eq!(st.corrections - moves_settled, 0);
    assert_eq!(ws.weapon_corrections - weapons_settled, 0);
    assert!(
        a.session.combat().weapon().owns(LAUNCHER),
        "client owns it too"
    );
    let hud = a.session.hud();
    assert_eq!(hud.health, 65);
}
