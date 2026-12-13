//! Combat end to end, in one process: the real [`GameServer`] and two real
//! [`NetSession`] clients over the in-memory network with ~100 ms RTT, on a fake clock
//! (see `online.rs` for why a fake clock).
//!
//! Player A is an [`AimBot`] with perfect aim *at where its client draws the target*;
//! player B strafes left and right. Without lag compensation A would miss nearly every
//! shot (B moves ~1.2 m in the ~180 ms between what A sees and what the server has); with
//! it, A must hit almost always, kill B, and B must respawn. Both clients must get the
//! kill feed over the reliable channel.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use lg_core::Tick;
use lg_engine::combat::{LAUNCHER, Loadout, NUM_WEAPONS, WeaponState};
use lg_engine::demo::box_room;
use lg_engine::{MoveConfig, PlayerInput, sim_math};
use lg_game::{AimBot, BotConfig, GameServer, MAX_PLAYERS, NetSession, NetStatus};
use lg_math::{Vec2, Vec3};
use lg_net::replication::{
    GameEvent, GameEventKind, OwnCombat, ProjectileState, PublicCombat, ServerConfig,
    ServerReplication, quant,
};
use lg_net::transport::{
    LinkConditions, MAX_MESSAGE_SIZE, MemoryNetwork, Server, ServerConfig as TransportConfig,
    SimConfig, SimulatedSocket, Socket,
};

const SERVER_ADDR: ([u8; 4], u16) = ([10, 0, 0, 1], 27015);
const STEP: Duration = Duration::from_millis(1);
const TICK: Duration = Duration::from_micros(15_625);
const FRAME: Duration = Duration::from_micros(6_944); // 144 Hz clients

/// Server + two clients over a ~100 ms RTT, 1% loss link.
fn setup() -> (GameServer, Vec<NetSession>) {
    lg_core::log_init::init();
    let net = MemoryNetwork::new();
    let server_addr = SocketAddr::from(SERVER_ADDR);
    // 50 ms each way on the server socket = ~100 ms RTT for every client; 1% loss.
    let sim = SimConfig::symmetric(
        LinkConditions {
            latency: Duration::from_millis(50),
            jitter: Duration::from_millis(3),
            loss: 0.01,
            ..LinkConditions::default()
        },
        7,
    );
    let transport = Server::with_socket(
        Box::new(SimulatedSocket::new(net.socket(server_addr), sim)),
        TransportConfig {
            max_clients: MAX_PLAYERS,
            ..TransportConfig::default()
        },
    );
    let world = box_room();
    let mut server = GameServer::new(transport, world.clone());
    // These tests are about weapons, not pickups: everyone owns every weapon from the
    // start (the pre-pickup rules). Server and clients must agree on the loadout.
    server.set_loadout(Loadout::all());

    let sessions: Vec<NetSession> = (0..2)
        .map(|i| {
            let addr = SocketAddr::from(([10, 0, 0, 2 + i], 40_000));
            let socket: Box<dyn Socket> = Box::new(net.socket(addr));
            let mut s = NetSession::with_socket(socket, server_addr, world.clone());
            s.set_loadout(Loadout::all());
            s
        })
        .collect();
    (server, sessions)
}

#[test]
fn aimbot_kills_a_strafing_target_at_100ms_rtt() {
    let (mut server, mut sessions) = setup();
    let mut shooter = AimBot::new(
        BotConfig {
            aim_error: 0.0,
            strafe: false,
            ..BotConfig::default()
        },
        1,
    );

    let t0 = Instant::now();
    let mut now = t0;
    let mut next_tick = t0;
    let mut next_frame = t0;
    let mut last_frame = t0;
    let mut first_b: Option<Tick> = None;
    let mut b_lowest_health = 100u8;
    let mut b_respawned = false;
    let mut b_died_at: Option<Instant> = None;
    // Shots/hits on ticks where B was alive on the server. Shots fired at B's corpse (A
    // still *sees* B alive for ~180 ms after the kill) correctly miss and don't count.
    let (mut live_shots, mut live_hits) = (0u64, 0u64);
    // Sounds each client would play (`GameSound`, drained every frame like the client).
    let mut heard: [Vec<lg_game::GameSound>; 2] = [Vec::new(), Vec::new()];
    while now - t0 < Duration::from_secs(25) {
        now += STEP;
        if now >= next_tick {
            let b_alive = match sessions[1].status() {
                NetStatus::Playing(id) => server
                    .combat()
                    .fighter(u32::from(id.0))
                    .is_some_and(lg_game::Fighter::alive),
                _ => false,
            };
            let before = server.combat_stats();
            server.tick(now);
            next_tick += TICK;
            if b_alive {
                let after = server.combat_stats();
                live_shots += after.hitscan_shots - before.hitscan_shots;
                live_hits += after.hitscan_hits - before.hitscan_hits;
            }
        }
        if now < next_frame {
            continue;
        }
        let dt = (now - last_frame).as_secs_f32();
        last_frame = now;
        next_frame += FRAME;

        shooter.plan(&sessions[0]);
        // Hold fire until the start-up is over: in the first round trip the client clock
        // isn't settled yet, the server repeats (guessed) inputs including mouse movement,
        // and the view the bot aims with isn't the one the server simulates.
        let settled = now - t0 >= Duration::from_millis(1500);
        sessions[0].frame(now, dt, &mut |tick, _| {
            let mut input = shooter.input(tick);
            if !settled {
                input.buttons = lg_engine::Buttons::NONE;
            }
            input
        });
        sessions[1].frame(now, dt, &mut |tick, _| {
            // Strafe: 40 ticks right, 40 left (7 m/s, the full running speed).
            let first = *first_b.get_or_insert(tick);
            let right = ((tick.0 - first.0) / 40).is_multiple_of(2);
            PlayerInput {
                tick,
                move_axis: Vec2::new(if right { 1.0 } else { -1.0 }, 0.0),
                ..PlayerInput::default()
            }
            .quantized()
        });
        for (h, s) in heard.iter_mut().zip(sessions.iter_mut()) {
            h.extend(s.drain_sounds());
        }

        if let NetStatus::Playing(id) = sessions[1].status() {
            if let Some(f) = server.combat().fighter(u32::from(id.0)) {
                b_lowest_health = b_lowest_health.min(f.health);
                if !f.alive() && b_died_at.is_none() {
                    b_died_at = Some(now);
                }
                if f.alive() && f.deaths > 0 {
                    b_respawned = true;
                }
            }
        }
        // Keep fighting for 3 kills (more shots = a meaningful hit rate), but stop early
        // if B respawned out of sight.
        let b_deaths = match sessions[1].status() {
            NetStatus::Playing(id) => server
                .combat()
                .fighter(u32::from(id.0))
                .map_or(0, |f| f.deaths),
            _ => 0,
        };
        if b_deaths >= 3 && b_respawned {
            break;
        }
    }

    let stats = server.combat_stats();
    let a = sessions[0].combat_stats();
    let b = sessions[1].combat_stats();
    let hud_a = sessions[0].hud();
    let hud_b = sessions[1].hud();
    let corr: Vec<u64> = sessions
        .iter()
        .map(|s| s.replication().stats().corrections)
        .collect();
    let max_snap = server
        .replication()
        .client_ids()
        .filter_map(|id| server.replication().stats(id))
        .map(|s| s.max_snapshot_bytes)
        .max()
        .unwrap_or(0);
    eprintln!(
        "server: {stats:?}\nshooter client: {a:?}\ntarget client: {b:?}\n\
         hud A: kills {} deaths {} ammo {}/{} kill feed {:?}\nhud B: health {} alive {} deaths {}\n\
         corrections {corr:?}, max snapshot {max_snap} B, B lowest health {b_lowest_health}",
        hud_a.kills,
        hud_a.deaths,
        hud_a.ammo,
        hud_a.magazine,
        hud_a.kill_feed,
        hud_b.health,
        hud_b.alive,
        hud_b.deaths,
    );

    assert!(stats.hitscan_shots >= 4, "the bot must have fired");
    assert!(b_lowest_health < 100, "damage happened on the server");
    let hit_rate = live_hits as f64 / live_shots.max(1) as f64;
    eprintln!("shots at a living target: {live_shots}, hits {live_hits}");
    assert!(
        hit_rate >= 0.9,
        "lag compensation: perfect aim at the drawn target must hit, got {hit_rate:.2}"
    );
    assert!(
        stats.max_rewind_ticks >= 8.0 && stats.max_rewind_ticks <= 16.0,
        "~100 ms RTT means ~11 ticks of rewind, got {}",
        stats.max_rewind_ticks
    );
    assert!(stats.kills >= 1, "B must die");
    assert!(b_respawned, "B must respawn");
    assert!(stats.respawns >= 1);
    assert!(
        a.kill_messages >= 1 && b.kill_messages >= 1,
        "kill feed reaches both"
    );
    assert!(a.hits_confirmed >= 1, "hit markers reach the shooter");
    assert!(hud_a.kills >= 1);
    assert!(b.deaths_seen >= 1);
    assert!(b.spawn_messages >= 1 || a.spawn_messages >= 1);
    // Sound events: the shooter hears its own (predicted) shots and hit confirmations;
    // the target hears the shots from where the shooter stands, its pain and respawn.
    use lg_game::GameSound as S;
    let count = |h: &[S], f: fn(&S) -> bool| h.iter().filter(|s| f(s)).count();
    assert!(count(&heard[0], |s| matches!(s, S::OwnShot { .. })) >= 4);
    assert!(count(&heard[0], |s| matches!(s, S::HitConfirmed { .. })) >= 1);
    assert!(count(&heard[1], |s| matches!(s, S::RemoteShot { .. })) >= 1);
    assert!(count(&heard[1], |s| matches!(s, S::Hurt { .. })) >= 1);
    assert!(count(&heard[1], |s| matches!(s, S::Respawned)) >= 1);
    assert_eq!(count(&heard[1], |s| matches!(s, S::OwnShot { .. })), 0);
    assert_eq!(
        a.weapon_corrections, 0,
        "weapon prediction matches the server"
    );
    assert!(max_snap as usize <= MAX_MESSAGE_SIZE);
    // A death and a respawn cost the victim a correction each (teleport / freeze); the
    // shooter's prediction is unaffected by combat.
    assert!(corr[0] <= 20, "shooter corrections {}", corr[0]);
    assert!(corr[1] <= 30, "target corrections {}", corr[1]);
}

/// The rocket launcher end to end: the shooter's client predicts its rocket, the server's
/// copy replaces it, the explosion hurts and pushes the (standing) target, and both
/// clients see the explosion.
#[test]
fn rockets_are_predicted_confirmed_and_explode() {
    let (mut server, mut sessions) = setup();
    let mut shooter = AimBot::new(
        BotConfig {
            aim_error: 0.0,
            strafe: false,
            weapon_slot: 2,
            ..BotConfig::default()
        },
        3,
    );
    let t0 = Instant::now();
    let (mut now, mut next_tick, mut next_frame, mut last_frame) = (t0, t0, t0, t0);
    let mut target_max_speed = 0.0f32;
    let mut weapon_corrections_at_settle = None;
    while now - t0 < Duration::from_secs(6) {
        now += STEP;
        if now >= next_tick {
            server.tick(now);
            next_tick += TICK;
            if let NetStatus::Playing(id) = sessions[1].status() {
                let v = server
                    .replication()
                    .state(u32::from(id.0))
                    .unwrap()
                    .velocity;
                target_max_speed = target_max_speed.max(v.length());
            }
        }
        if now < next_frame {
            continue;
        }
        let dt = (now - last_frame).as_secs_f32();
        last_frame = now;
        next_frame += FRAME;
        let settled = now - t0 >= Duration::from_millis(1500);
        if settled {
            weapon_corrections_at_settle
                .get_or_insert(sessions[0].combat_stats().weapon_corrections);
        }
        shooter.plan(&sessions[0]);
        sessions[0].frame(now, dt, &mut |tick, _| {
            let mut input = shooter.input(tick);
            if !settled {
                input.buttons = lg_engine::Buttons::NONE;
            }
            input
        });
        // The target stands still (so any speed it gets is knockback).
        sessions[1].frame(now, dt, &mut |tick, _| PlayerInput {
            tick,
            ..PlayerInput::default()
        });
    }
    let st = server.combat_stats();
    let a = sessions[0].combat_stats();
    let b = sessions[1].combat_stats();
    eprintln!("server {st:?}\nshooter {a:?}\ntarget {b:?}\ntarget max speed {target_max_speed}");
    assert!(st.rockets_fired >= 2);
    assert!(st.explosions >= 1);
    assert!(st.damage_events >= 1, "splash hurt someone");
    assert!(target_max_speed > 3.0, "knockback pushed the target");
    assert!(a.rockets_predicted >= 2);
    assert!(
        a.rockets_confirmed >= 1,
        "the server's rocket replaced the prediction"
    );
    assert!(a.explosions_seen >= 1 && b.explosions_seen >= 1);
    // The weapon switch at start-up may be corrected (inputs of the first round trip
    // arrive late, see online.rs); after that the weapon prediction must be exact.
    assert_eq!(
        Some(a.weapon_corrections),
        weapon_corrections_at_settle,
        "weapon mispredicted after start-up"
    );
}

/// Worst case for the snapshot size: a full server (16 players), 20 rockets in flight,
/// the maximum number of events, 64 pickup items (the maximum, see `MAX_PICKUPS`), and
/// no delta baseline (a full snapshot).
#[test]
fn snapshot_fits_with_16_players_and_20_projectiles() {
    let cfg = MoveConfig::default();
    let mut rep = ServerReplication::new(ServerConfig::default(), cfg);
    let world = box_room();
    for id in 0..16u32 {
        // Spread over the whole level so coordinates need their full byte count.
        let angle = id as f32 * 0.39;
        let pos = Vec3::new(
            18.0 * sim_math::sin(angle * 1.3),
            0.0,
            -18.0 * sim_math::cos(angle),
        );
        rep.connect(id, pos);
        let mut weapon = WeaponState::spawn();
        weapon.ammo = [17; NUM_WEAPONS];
        weapon.reserve = [19; NUM_WEAPONS];
        weapon.owned = 0b11;
        weapon.cooldown = 5;
        rep.set_combat(
            id,
            OwnCombat {
                health: 163,
                armor: 99,
                respawn_tick: None,
                weapon,
                kills: 1234,
                deaths: 999,
            },
            PublicCombat {
                alive: id % 3 != 0,
                weapon: LAUNCHER,
                fire_seq: 200,
            },
        );
    }
    rep.set_projectiles(
        (0..20u16)
            .map(|i| ProjectileState {
                id: 1000 + i * 77,
                weapon: LAUNCHER,
                owner: u32::from(i % 16),
                spawn_tick: Tick(1),
                pos: quant::quantize_pos(Vec3::new(
                    -19.0 + f32::from(i) * 1.9,
                    3.5,
                    19.0 - f32::from(i),
                )),
                vel: quant::quantize_vel(Vec3::new(17.0, -4.0, -17.0)),
            })
            .collect(),
    );
    // 64 pickup items (the maximum), half of them taken: the bitset is sent in full
    // (no baseline): 9 bytes.
    let mut items = lg_net::replication::ItemStates::all(64);
    for i in (0..64).step_by(2) {
        items.set(i, false);
    }
    rep.set_items(items);
    for _ in 0..200 {
        rep.tick(&world);
    }
    let now = rep.current_tick();
    for i in 0..40u32 {
        let kind = if i % 5 == 4 {
            GameEventKind::Pickup {
                item: 63,
                player: 15,
            }
        } else if i % 2 == 0 {
            GameEventKind::Explosion {
                pos: quant::quantize_pos(Vec3::new(-19.5, 3.9, 19.5)),
                weapon: LAUNCHER,
            }
        } else {
            GameEventKind::Hit {
                victim: 15,
                damage: 100,
                headshot: true,
                killed: true,
            }
        };
        rep.push_event(
            0,
            GameEvent {
                tick: Tick(now.0 - i % 60),
                kind,
            },
        );
    }
    let (_, full) = rep.build_snapshot(0).unwrap();
    let snap = rep.snapshot_for(0).unwrap();
    eprintln!(
        "worst-case full snapshot: {} B ({} players, {} projectiles, {} events); limit {MAX_MESSAGE_SIZE} B",
        full.len(),
        snap.players.len() + 1,
        snap.projectiles.len(),
        snap.events.len().min(32),
    );
    assert_eq!(snap.players.len(), 15);
    assert_eq!(snap.projectiles.len(), 20);
    assert_eq!(snap.items.count, 64);
    assert!(full.len() <= MAX_MESSAGE_SIZE, "{} B", full.len());

    // A typical delta (everyone moved a little, no events) is far smaller.
    let (t, _) = rep.build_snapshot(0).unwrap();
    rep.on_snapshot_acked(0, t);
    for _ in 0..2 {
        rep.tick(&world);
    }
    let (_, delta) = rep.build_snapshot(0).unwrap();
    eprintln!("delta snapshot after 2 ticks: {} B", delta.len());
    assert!(delta.len() < full.len());
}
