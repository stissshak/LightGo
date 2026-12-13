//! A whole online game in one process: the real [`GameServer`] loop and two real
//! [`NetSession`] clients, over the transport's in-memory network with simulated latency,
//! jitter and loss, on a fake clock.
//!
//! Why a fake clock? Everything in the network stack takes `now` as a parameter instead of
//! reading the wall clock, so we can step time in 1 ms increments ourselves: 8 simulated
//! seconds run in a fraction of a real second, and every run is identical (the network
//! simulator's random numbers are seeded), so a failure is reproducible.
//!
//! The clients deliberately render at different frame rates (144 Hz and 60 Hz) to exercise
//! the "frames are not ticks" logic of the client clock.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use lg_core::Tick;
use lg_engine::demo::{box_room, scripted_input};
use lg_engine::{MoveState, PlayerInput};
use lg_game::{GameServer, MAX_PLAYERS, NetSession, NetStatus};
use lg_math::Vec2;
use lg_net::replication::move_state_bits_eq;
use lg_net::transport::{
    LinkConditions, MemoryNetwork, Server, ServerConfig, SimConfig, SimulatedSocket, Socket,
};

const SERVER_ADDR: ([u8; 4], u16) = ([10, 0, 0, 1], 27015);
const STEP: Duration = Duration::from_millis(1);
const TICK: Duration = Duration::from_micros(15_625);
/// How long the clients play before draining.
const PLAY: Duration = Duration::from_secs(8);

/// Bad-but-playable link: 40-45 ms each way (~90 ms RTT), 2% loss each way. Same numbers
/// as the manual check with `LIGHTGO_NETSIM="latency=40,jitter=5,loss=2"`.
///
/// It wraps the *server's* socket (both directions, so every client gets this link). Why
/// not the clients' sockets? The simulator delays incoming packets from the moment they
/// are *read*. A client that stalls for a frame (see `HITCH_AT`) would then not find the
/// packets that arrived meanwhile waiting in its socket, as on a real network: they would
/// get a fresh 40 ms delay after the stall, as if the network had paused too.
fn netsim(seed: u64) -> SimConfig {
    SimConfig::symmetric(
        LinkConditions {
            latency: Duration::from_millis(40),
            jitter: Duration::from_millis(5),
            loss: 0.02,
            ..LinkConditions::default()
        },
        seed,
    )
}

struct Player {
    session: NetSession,
    /// Simulated time between rendered frames.
    frame_len: Duration,
    next_frame: Instant,
    last_frame: Instant,
    input: fn(Tick, Tick) -> PlayerInput,
    /// First tick this client predicted (scripts are relative to it).
    first_tick: Option<Tick>,
    /// Remote player ids this client has drawn, with how often.
    seen: BTreeMap<u32, u32>,
    /// Largest distance between where we drew a remote player and where the server had it.
    max_remote_error: f32,
    /// Prediction corrections when the start-up phase ended (see `SETTLED`).
    corrections_at_settle: Option<u64>,
    /// Largest |client clock - target| (ticks) seen after recovering from the hitch.
    max_clock_error_after_hitch: f64,
    /// Prediction resets at the start and at the end of the hitch window. A stalled client
    /// falls behind the server, so the snapshots after the stall *reset* its prediction to
    /// the server's state (expected; that is the recovery).
    resets_at_hitch: [Option<u64>; 2],
}

/// After this, the client clock has its RTT measurement and is on target. Before it,
/// corrections are expected: the first snapshot arrives before the transport has measured
/// the RTT, so the inputs of the first round trip are predicted too late (see
/// `ClockSync::set_rtt`).
const SETTLED: Duration = Duration::from_millis(1500);

/// At this time player 0's "renderer" stalls for `HITCH_LEN` (like a window resize or a
/// screenshot): no frames, so no network reads, then one long frame.
const HITCH_AT: Duration = Duration::from_secs(4);
const HITCH_LEN: Duration = Duration::from_millis(320);
/// Time after the hitch the clock gets to settle before we measure it.
const HITCH_RECOVERY: Duration = Duration::from_millis(200);

/// Player 0: the demo script (walk, air-strafe jumps, slide along a wall).
fn demo_script(tick: Tick, first: Tick) -> PlayerInput {
    PlayerInput {
        tick,
        ..scripted_input(Tick(tick.0 - first.0))
    }
}

/// Player 1: walk in a circle, hopping now and then.
fn circle_script(tick: Tick, first: Tick) -> PlayerInput {
    PlayerInput {
        tick,
        move_axis: Vec2::new(0.0, 1.0),
        look_delta: Vec2::new(0.02, 0.0),
        jump: (tick.0 - first.0) % 50 < 2,
        ..PlayerInput::default()
    }
    .quantized()
}

#[test]
fn two_clients_play_over_a_lossy_link() {
    lg_core::log_init::init();
    let net = MemoryNetwork::new();
    let server_addr = SocketAddr::from(SERVER_ADDR);
    let transport = Server::with_socket(
        Box::new(SimulatedSocket::new(net.socket(server_addr), netsim(100))),
        ServerConfig {
            max_clients: MAX_PLAYERS,
            ..ServerConfig::default()
        },
    );
    let world = box_room();
    let mut server = GameServer::new(transport, world.clone());

    let t0 = Instant::now();
    let mut players: Vec<Player> = [
        (
            Duration::from_micros(6_944),
            demo_script as fn(Tick, Tick) -> PlayerInput,
        ),
        (Duration::from_micros(16_667), circle_script),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (frame_len, input))| {
        let addr = SocketAddr::from(([10, 0, 0, 2 + i as u8], 40_000));
        let socket: Box<dyn Socket> = Box::new(net.socket(addr));
        Player {
            session: NetSession::with_socket(socket, server_addr, world.clone()),
            frame_len,
            next_frame: t0,
            last_frame: t0,
            input,
            first_tick: None,
            seen: BTreeMap::new(),
            max_remote_error: 0.0,
            corrections_at_settle: None,
            max_clock_error_after_hitch: 0.0,
            resets_at_hitch: [None; 2],
        }
    })
    .collect();

    // Authoritative state of every player after every server tick: (player id, tick).
    let mut history: BTreeMap<(u32, u32), MoveState> = BTreeMap::new();
    let mut next_tick = t0;
    let mut now = t0;

    let server_step =
        |server: &mut GameServer, now: Instant, history: &mut BTreeMap<(u32, u32), MoveState>| {
            let t = server.tick(now);
            let rep = server.replication();
            for id in rep.client_ids() {
                history.insert((id, t.0), *rep.state(id).unwrap());
            }
        };

    // --- Play ---
    while now - t0 < PLAY {
        now += STEP;
        if now >= next_tick {
            server_step(&mut server, now, &mut history);
            next_tick += TICK;
        }
        for (i, p) in players.iter_mut().enumerate() {
            if now < p.next_frame {
                continue;
            }
            let dt = (now - p.last_frame).as_secs_f32();
            p.last_frame = now;
            p.next_frame += p.frame_len;
            if i == 0 && now - t0 >= HITCH_AT && now - t0 < HITCH_AT + p.frame_len {
                p.next_frame += HITCH_LEN;
            }
            let first = &mut p.first_tick;
            let script = p.input;
            p.session.frame(now, dt, &mut |tick, _| {
                let f = *first.get_or_insert(tick);
                script(tick, f)
            });
            let resets = p.session.replication().stats().resets;
            if now - t0 >= HITCH_AT {
                p.resets_at_hitch[0].get_or_insert(resets);
            }
            if now - t0 >= HITCH_AT + HITCH_LEN + HITCH_RECOVERY {
                p.resets_at_hitch[1].get_or_insert(resets);
                let clock = p.session.replication().clock();
                if let (Some(c), Some(t)) = (clock.client_time(), clock.target_client_tick()) {
                    p.max_clock_error_after_hitch =
                        p.max_clock_error_after_hitch.max((c - t).abs());
                }
            }
            if now - t0 >= SETTLED && p.corrections_at_settle.is_none() {
                p.corrections_at_settle = Some(p.session.replication().stats().corrections);
            }
            // What would be drawn this frame.
            if let NetStatus::Playing(_) = p.session.status() {
                for r in p.session.remote_players() {
                    *p.seen.entry(r.id).or_default() += 1;
                    let auth = server.replication().state(r.id).unwrap().position;
                    // Not right after the hitch: then the picture is legitimately ~320 ms
                    // old (that's what a frozen frame is).
                    let since = (now - t0).saturating_sub(HITCH_AT);
                    if i != 0 || since.is_zero() || since > HITCH_LEN + HITCH_RECOVERY {
                        p.max_remote_error =
                            p.max_remote_error.max(auth.distance(r.state.position));
                    }
                }
            }
        }
    }

    let ids: Vec<u32> = players
        .iter()
        .map(|p| match p.session.status() {
            NetStatus::Playing(id) => u32::from(id.0),
            other => panic!("client not playing after {PLAY:?}: {other:?}"),
        })
        .collect();
    assert_eq!(server.num_players(), 2);

    // --- Drain ---
    // The clients stop predicting. Remember each one's newest predicted tick and state;
    // keep the connection pumping (and repeat the last input message a few times, as the
    // headless bot does) until the server has simulated that tick. Then the server's state
    // at that tick must be bit-identical to what the client predicted.
    let stops: Vec<(Tick, MoveState)> = players
        .iter()
        .map(|p| {
            let rep = p.session.replication();
            (rep.current_tick().unwrap(), rep.own_state().unwrap())
        })
        .collect();
    let mut verified = [false; 2];
    let mut resends = 0;
    while !verified.iter().all(|&v| v) {
        assert!(
            now - t0 < PLAY + Duration::from_secs(2),
            "drain never finished"
        );
        now += STEP;
        if now >= next_tick {
            server_step(&mut server, now, &mut history);
            next_tick += TICK;
            resends += 1;
            for (i, p) in players.iter_mut().enumerate() {
                if resends <= 4 {
                    p.session.send_inputs();
                }
                let (tick, predicted) = stops[i];
                if !verified[i] && server.current_tick() >= tick {
                    // Compare *now*, before the snapshot for `tick` has had time to reach
                    // the client (it would simply overwrite the prediction).
                    let auth = history[&(ids[i], tick.0)];
                    let current = p.session.replication().own_state().unwrap();
                    assert!(
                        move_state_bits_eq(&current, &auth),
                        "player {}: predicted state at {tick:?} differs from the server's\n\
                         at stop:   {predicted:?}\nafter acks: {current:?}\nserver:    {auth:?}",
                        ids[i]
                    );
                    verified[i] = true;
                }
            }
        }
        for p in &mut players {
            p.session.pump(now);
        }
    }

    // --- Report + sanity ---
    for (i, p) in players.iter().enumerate() {
        let id = ids[i];
        let other = ids[1 - i];
        let st = p.session.replication().stats();
        let server_st = server.replication().stats(id).unwrap();
        let net = p.session.transport_stats().unwrap();
        eprintln!(
            "player {id}: predicted {} ticks, {} corrections ({} after start-up), {} resets {:?}, snapshots {} \
             (rejected {}), server missed {} late {}, rtt {:?}, loss {:.1}%, saw {:?}, \
             max remote error {:.2} m, clock error after hitch {:.2} ticks",
            p.session.predicted_ticks(),
            st.corrections,
            st.corrections - p.corrections_at_settle.unwrap_or(0),
            st.resets,
            p.resets_at_hitch,
            st.snapshots_received,
            st.snapshots_rejected,
            server_st.inputs_missed,
            server_st.inputs_late,
            net.rtt,
            net.packet_loss * 100.0,
            p.seen,
            p.max_remote_error,
            p.max_clock_error_after_hitch,
        );
        assert!(
            p.seen.get(&other).copied().unwrap_or(0) > 100,
            "player {id} should have drawn player {other} for many frames: {:?}",
            p.seen
        );
        assert!(
            !p.seen.contains_key(&id),
            "own player is not a remote player"
        );
        // Drawn in the past by ~interp delay + half the RTT (~100 ms): at running speed that's
        // well under 1 m; 2 m leaves room for jump-strafe speed.
        assert!(p.max_remote_error < 2.0, "{}", p.max_remote_error);
        assert!(p.session.predicted_ticks() > 400);
        // Corrections only come from inputs the server didn't have in time. At start-up that
        // is the first round trip (~6 ticks here); afterwards, with 8x input redundancy and
        // a 2-tick jitter buffer, it is rare. A determinism bug would show up as a
        // correction on nearly every snapshot (~64/s).
        let settled = p.corrections_at_settle.unwrap();
        assert!(
            st.corrections <= 20,
            "player {id}: {} corrections is too many",
            st.corrections
        );
        assert!(
            st.corrections - settled <= 3,
            "player {id}: {} corrections after start-up",
            st.corrections - settled
        );
        let [Some(r0), Some(r1)] = p.resets_at_hitch else {
            panic!("hitch window not reached")
        };
        let resets_outside_hitch = st.resets - (r1 - r0);
        assert!(
            resets_outside_hitch <= 2,
            "player {id}: {resets_outside_hitch} resets outside the hitch"
        );
        // A long frame must not throw the clock off: the frame time and the late snapshot
        // arrivals describe the same elapsed time and must not be counted twice (see
        // `NetSession::frame`). Before that was fixed this was ~16 ticks (clock paused).
        assert!(
            p.max_clock_error_after_hitch < 3.0,
            "player {id}: clock {:.1} ticks off target after a hitch",
            p.max_clock_error_after_hitch
        );
    }
    assert_eq!(server.bad_inputs(), 0);
}
