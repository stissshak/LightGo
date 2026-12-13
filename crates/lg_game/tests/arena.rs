//! Jump pads and teleporters online: the real [`GameServer`] and two real [`NetSession`]s
//! over the in-memory network (fake clock, 40 ms each way), in a room with one jump pad
//! and one teleporter.
//!
//! - Player A (slot 0) waits, then walks straight ahead: over the pad (launched), lands,
//!   walks into the teleporter and comes out 3 m to the side facing the other way.
//! - Player B (slot 1) stands still and watches A.
//!
//! Checks:
//! - A's prediction matches the server **with zero corrections** after start-up, even
//!   though A was launched and teleported (both sides apply the same volumes in the same
//!   tick), and is bit-identical to the server at the end;
//! - the server really launched and teleported A;
//! - B never draws A somewhere A never was: the teleport is only 3 m (under the
//!   interpolation's 4 m distance snap), so without the replicated teleport counter B
//!   would glide A sideways through the gap.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use lg_command::Name;
use lg_core::Tick;
use lg_ecs::World;
use lg_engine::demo::box_room;
use lg_engine::{
    GameplayVolumes, JumpPad, MoveConfig, MoveState, PlayerInput, Teleporter, TriggerVolume,
    sim_math,
};
use lg_game::{GameServer, MAX_PLAYERS, NetSession, NetStatus, volumes_from_world};
use lg_math::{Quat, Transform, Vec2, Vec3};
use lg_net::replication::move_state_bits_eq;
use lg_net::transport::{
    LinkConditions, MemoryNetwork, Server, ServerConfig, SimConfig, SimulatedSocket, Socket,
};

const SERVER_ADDR: ([u8; 4], u16) = ([10, 0, 0, 1], 27015);
const STEP: Duration = Duration::from_millis(1);
const TICK: Duration = Duration::from_micros(15_625);
const PLAY: Duration = Duration::from_secs(6);
/// A idles this many ticks first, so the clock has settled before the pad is used.
const IDLE_TICKS: u32 = 110;
/// Start-up corrections (first round trip before the RTT is known) end well before this.
const SETTLED: Duration = Duration::from_millis(1500);

/// The level's volumes: a pad at the origin throwing players 4 m further along -Z, and a
/// teleporter at z = -6.5 whose exit is 3 m to the +X side, facing +Z.
fn arena_volumes() -> GameplayVolumes {
    let cfg = MoveConfig::default();
    let mut world = World::new();
    world.spawn((
        Name("pad".into()),
        Transform {
            translation: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            scale: Vec3::new(2.0, 0.2, 2.0),
        },
        TriggerVolume::default(),
        JumpPad {
            launch_velocity: JumpPad::launch_toward(
                Vec3::ZERO,
                Vec3::new(0.0, 0.0, -4.0),
                1.5,
                cfg.gravity,
            ),
        },
    ));
    world.spawn((
        Name("tele".into()),
        Transform {
            translation: Vec3::new(0.0, 1.0, -6.5),
            rotation: Quat::IDENTITY,
            scale: Vec3::new(2.0, 2.0, 1.0),
        },
        TriggerVolume::default(),
        Teleporter {
            destination: "tele_exit".into(),
            keep_velocity: true,
            exit_speed: 2.0,
        },
    ));
    world.spawn((
        Name("tele_exit".into()),
        Transform {
            translation: Vec3::new(3.0, 0.0, -6.5),
            // Facing +Z: -Z turned half a turn.
            rotation: sim_math::quat_from_rotation_y(std::f32::consts::PI),
            scale: Vec3::ONE,
        },
    ));
    let volumes = volumes_from_world(&world);
    assert_eq!(volumes.volumes.len(), 2);
    assert!(volumes.unresolved.is_empty());
    volumes
}

fn walker(tick: Tick, first: Tick) -> PlayerInput {
    PlayerInput {
        tick,
        move_axis: if tick.0 - first.0 < IDLE_TICKS {
            Vec2::ZERO
        } else {
            Vec2::new(0.0, 1.0)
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
    corrections_at_settle: Option<u64>,
}

#[test]
fn jump_pad_and_teleport_are_predicted_and_snap_remotes() {
    let net = MemoryNetwork::new();
    let server_addr = SocketAddr::from(SERVER_ADDR);
    let link = SimConfig::symmetric(
        LinkConditions {
            latency: Duration::from_millis(40),
            ..LinkConditions::default()
        },
        7,
    );
    let transport = Server::with_socket(
        Box::new(SimulatedSocket::new(net.socket(server_addr), link)),
        ServerConfig {
            max_clients: MAX_PLAYERS,
            ..ServerConfig::default()
        },
    );
    let world = box_room();
    let volumes = arena_volumes();
    let mut server = GameServer::new(transport, world.clone());
    server.set_volumes(volumes.clone());

    let t0 = Instant::now();
    let make = |i: u8, frame_len: Duration, script: fn(Tick, Tick) -> PlayerInput| {
        let addr = SocketAddr::from(([10, 0, 0, 2 + i], 40_000));
        let socket: Box<dyn Socket> = Box::new(net.socket(addr));
        let mut session = NetSession::with_socket(socket, server_addr, world.clone());
        session.set_volumes(volumes.clone());
        Client {
            session,
            frame_len,
            next_frame: t0,
            last_frame: t0,
            script,
            first_tick: None,
            corrections_at_settle: None,
        }
    };
    // A connects first (slot 0: spawn (0, 0, 3) facing -Z, straight at the pad).
    let mut clients = vec![make(0, Duration::from_micros(6_944), walker)];

    let mut history: Vec<(Tick, MoveState)> = Vec::new(); // A's authoritative states
    let mut drawn_a: Vec<Vec3> = Vec::new(); // where B drew A
    let mut next_tick = t0;
    let mut now = t0;
    let mut launched = false;
    while now - t0 < PLAY {
        now += STEP;
        if now >= next_tick {
            let t = server.tick(now);
            next_tick += TICK;
            if let Some(s) = server.replication().state(0) {
                launched |= s.velocity.y > 3.0;
                history.push((t, *s));
            }
        }
        // B joins once A has its slot.
        if clients.len() == 1 && matches!(clients[0].session.status(), NetStatus::Playing(_)) {
            clients.push(make(1, Duration::from_micros(16_667), idle));
            clients[1].next_frame = now;
            clients[1].last_frame = now;
        }
        for (i, c) in clients.iter_mut().enumerate() {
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
            if now - t0 >= SETTLED && c.corrections_at_settle.is_none() {
                c.corrections_at_settle = Some(c.session.replication().stats().corrections);
            }
            if i == 1 {
                for r in c.session.remote_players() {
                    if r.id == 0 {
                        drawn_a.push(r.state.position);
                    }
                }
            }
        }
    }
    assert_eq!(
        clients[0].session.status(),
        NetStatus::Playing(lg_net::transport::ClientId(0))
    );

    // --- The server launched and teleported A. ---
    assert!(launched, "A never got launched by the pad");
    let last = history.last().unwrap().1;
    assert_eq!(last.teleport_seq, 1, "A teleported exactly once: {last:?}");
    assert!(
        last.position.x > 2.5,
        "A walks on from the exit: {:?}",
        last.position
    );

    // --- Prediction: zero corrections after start-up, bit-identical at the end. ---
    let a = &clients[0];
    let st = a.session.replication().stats();
    let settled = a.corrections_at_settle.unwrap();
    eprintln!(
        "A: {} corrections ({} after start-up), predicted {} ticks",
        st.corrections,
        st.corrections - settled,
        a.session.predicted_ticks()
    );
    assert_eq!(
        st.corrections - settled,
        0,
        "pad/teleport must not cause corrections"
    );
    let (tick, predicted) = (
        a.session.replication().current_tick().unwrap(),
        a.session.replication().own_state().unwrap(),
    );
    // Let the server catch up with A's newest prediction, then compare bits.
    let mut guard = 0;
    while server.current_tick() < tick {
        guard += 1;
        assert!(guard < 200_000, "server never caught up");
        now += STEP;
        if now >= next_tick {
            server.tick(now);
            next_tick += TICK;
            for c in &mut clients {
                c.session.send_inputs();
            }
            if let Some(s) = server.replication().state(0) {
                history.push((server.current_tick(), *s));
            }
        }
        for c in &mut clients {
            c.session.pump(now);
        }
    }
    let auth = history.iter().find(|(t, _)| *t == tick).unwrap().1;
    assert!(
        move_state_bits_eq(&predicted, &auth),
        "predicted {predicted:?}\nserver    {auth:?}"
    );

    // --- B drew A only where A really was (no glide across the teleport gap). ---
    assert!(drawn_a.len() > 100, "B saw A: {}", drawn_a.len());
    let worst = drawn_a
        .iter()
        .map(|p| {
            history
                .iter()
                .map(|(_, s)| s.position.distance(*p))
                .fold(f32::INFINITY, f32::min)
        })
        .fold(0.0f32, f32::max);
    eprintln!("B: worst distance from A's real path: {worst:.3} m");
    assert!(
        worst < 0.5,
        "B drew A {worst} m away from anywhere A has been (interpolated across a teleport?)"
    );
}

/// `scenes/arena_demo.json`: loads, has 2 pads + 2 teleporters with resolved
/// destinations and 6 pickups, survives a save/load round trip unchanged, and its platform pad really
/// throws a player onto the platform.
#[test]
fn arena_demo_scene_round_trips_and_its_pad_reaches_the_platform() {
    use lg_engine::reflect::register_world_types;
    use lg_engine::{VolumeEffect, step_with_volumes};

    let path = lg_game::project_root().join("scenes/arena_demo.json");
    let level = lg_game::load_level(&path).expect("arena_demo.json loads");
    let (collision, volumes) = lg_game::level_simulation(&level).unwrap();
    assert!(volumes.unresolved.is_empty(), "{:?}", volumes.unresolved);
    let pads = volumes
        .volumes
        .iter()
        .filter(|v| matches!(v.effect, VolumeEffect::JumpPad { .. }))
        .count();
    let teleports = volumes
        .volumes
        .iter()
        .filter(|v| matches!(v.effect, VolumeEffect::Teleport { .. }))
        .count();
    assert_eq!((pads, teleports), (2, 2));

    // Round trip: spawn, save, load the saved scene into a fresh world: same volumes.
    let mut world = World::new();
    register_world_types(&mut world);
    lg_game::spawn_level(&mut world, &level).unwrap();
    let saved = lg_command::save_scene(&mut world, &lg_command::EntityFilter::default())
        .unwrap()
        .to_json();
    let reloaded = lg_command::Scene::from_json(&saved).unwrap();
    let mut world2 = World::new();
    register_world_types(&mut world2);
    lg_command::load_scene(&mut world2, &reloaded).unwrap();
    let again = volumes_from_world(&world2);
    assert_eq!(
        again
            .volumes
            .iter()
            .map(|v| (v.aabb, v.effect))
            .collect::<Vec<_>>(),
        volumes
            .volumes
            .iter()
            .map(|v| (v.aabb, v.effect))
            .collect::<Vec<_>>()
    );
    let tp = world2
        .query_ref::<&Teleporter>()
        .next()
        .expect("teleporter saved");
    assert!(tp.destination.ends_with("_exit"));

    // Pickups: 2 health, 1 armor, 1 rocket launcher, 2 ammo; same after the round trip.
    let items = lg_game::level_pickups(&level).unwrap();
    let count =
        |f: fn(&lg_engine::PickupKind) -> bool| items.items.iter().filter(|i| f(&i.kind)).count();
    use lg_engine::PickupKind as K;
    assert_eq!(count(|k| matches!(k, K::Health { .. })), 2);
    assert_eq!(count(|k| matches!(k, K::Armor { .. })), 1);
    assert_eq!(count(|k| matches!(k, K::Weapon { slot: 1 })), 1);
    assert_eq!(count(|k| matches!(k, K::Ammo { .. })), 2);
    let items2 = lg_engine::PickupItems::from_world(&world2, lg_game::TICK_RATE_HZ);
    assert_eq!(
        items2
            .items
            .iter()
            .map(|i| (i.position, i.kind))
            .collect::<Vec<_>>(),
        items
            .items
            .iter()
            .map(|i| (i.position, i.kind))
            .collect::<Vec<_>>()
    );

    // Stand on the platform pad (8.75, -4) and do nothing: launched onto the platform,
    // whose top is at y = 1.5 (x 6.5..11, z -16..-11).
    let cfg = MoveConfig::default();
    let dt = 1.0 / lg_game::TICK_RATE_HZ as f32;
    let mut s = MoveState::new(Vec3::new(8.75, 0.5, -4.0), &cfg);
    let mut launched = false;
    for _ in 0..400 {
        s = step_with_volumes(&s, &PlayerInput::default(), &cfg, &collision, &volumes, dt);
        launched |= s.velocity.y > 5.0;
        if launched && s.on_ground {
            break;
        }
    }
    assert!(launched);
    assert!(s.on_ground);
    assert!(
        (s.position.y - 1.5).abs() < 0.05 && (-16.0..-11.0).contains(&s.position.z),
        "landed on the platform: {:?}",
        s.position
    );
}
