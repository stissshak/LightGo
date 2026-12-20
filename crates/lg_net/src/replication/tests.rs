//! End-to-end replication tests over an in-memory fake link (no sockets).
//!
//! One loop iteration = one 1/64 s frame:
//!
//! 1. each client advances its clock, predicts 0..n ticks and sends an `InputMessage` per
//!    tick;
//! 2. the server receives whatever inputs the link delivers now, simulates one tick and
//!    sends each client a snapshot;
//! 3. each client receives whatever snapshots the link delivers now.
//!
//! A packet sent in frame `f` over a link with latency `d` is delivered in frame `f + d`
//! (plus random jitter, which also reorders), unless it is lost. With `d = 0` everything
//! arrives in the same frame.

use std::collections::{BTreeMap, BTreeSet};

use lg_core::Tick;
use lg_engine::demo::{SPAWN, box_room, scripted_input};
use lg_engine::{AabbWorld, MoveConfig, MoveState, PlayerInput};
use lg_math::{Vec2, Vec3};

use super::*;

const HZ: u32 = 64;
const DT: f32 = 1.0 / HZ as f32;

/// xorshift64*: tiny deterministic PRNG so test runs are reproducible.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn chance(&mut self, p: f64) -> bool {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64 <= p
    }

    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }
}

/// One direction of a fake network path.
struct FakeLink {
    latency: u64,
    jitter: u64,
    loss: f64,
    rng: Rng,
    /// (deliver frame, send order, payload)
    queue: Vec<(u64, u64, Vec<u8>)>,
    seq: u64,
    sent: u64,
    lost: u64,
}

impl FakeLink {
    fn new(latency: u64, jitter: u64, loss: f64, seed: u64) -> Self {
        Self {
            latency,
            jitter,
            loss,
            rng: Rng(seed | 1),
            queue: Vec::new(),
            seq: 0,
            sent: 0,
            lost: 0,
        }
    }

    fn send(&mut self, now: u64, bytes: Vec<u8>) {
        self.sent += 1;
        if self.rng.chance(self.loss) {
            self.lost += 1;
            return;
        }
        let at = now + self.latency + self.rng.below(self.jitter + 1);
        self.seq += 1;
        self.queue.push((at, self.seq, bytes));
    }

    fn recv(&mut self, now: u64) -> Vec<Vec<u8>> {
        let mut due: Vec<_> = Vec::new();
        self.queue.retain(|(at, seq, b)| {
            if *at <= now {
                due.push((*at, *seq, b.clone()));
                false
            } else {
                true
            }
        });
        due.sort_by_key(|(at, seq, _)| (*at, *seq));
        due.into_iter().map(|(_, _, b)| b).collect()
    }

    fn mean_latency(&self) -> f64 {
        self.latency as f64 + self.jitter as f64 / 2.0
    }
}

type InputFn = Box<dyn Fn(Tick) -> PlayerInput>;

struct SimClient {
    id: ClientId,
    rep: ClientReplication,
    up: FakeLink,
    down: FakeLink,
    input: InputFn,
    /// Prediction may run (false = the player stopped sending: used to drain).
    active: bool,
    /// Tick of the previous snapshot the client compared against (or started from).
    last_compared: Option<Tick>,
    /// (previous compared tick, corrected tick)
    corrections: Vec<(Tick, Tick)>,
    matches: u64,
    predicted_ticks: u64,
}

struct Sim {
    world: AabbWorld,
    server: ServerReplication,
    clients: Vec<SimClient>,
    frame: u64,
    /// Authoritative state of every player after every tick.
    history: BTreeMap<(ClientId, u32), MoveState>,
    /// Ticks at which the server had to repeat an input, per client.
    missed: BTreeMap<ClientId, BTreeSet<u32>>,
}

impl Sim {
    fn new(world: AabbWorld) -> Self {
        Self {
            world,
            server: ServerReplication::new(ServerConfig::default(), MoveConfig::default()),
            clients: Vec::new(),
            frame: 0,
            history: BTreeMap::new(),
            missed: BTreeMap::new(),
        }
    }

    fn add_client(
        &mut self,
        id: ClientId,
        spawn: Vec3,
        up: FakeLink,
        down: FakeLink,
        input: InputFn,
    ) {
        self.server.connect(id, spawn);
        let mut rep = ClientReplication::new(ClientConfig::default(), MoveConfig::default());
        rep.set_rtt(((up.mean_latency() + down.mean_latency()) / f64::from(HZ)) as f32);
        self.clients.push(SimClient {
            id,
            rep,
            up,
            down,
            input,
            active: true,
            last_compared: None,
            corrections: Vec::new(),
            matches: 0,
            predicted_ticks: 0,
        });
    }

    fn frame(&mut self) {
        let now = self.frame;
        // 1. Clients predict and send.
        for c in &mut self.clients {
            let n = c.rep.advance(DT);
            if !c.active {
                continue;
            }
            for _ in 0..n {
                let t = c
                    .rep
                    .current_tick()
                    .expect("advance > 0 means predicting")
                    .next();
                c.rep.predict((c.input)(t), &self.world);
                c.predicted_ticks += 1;
                c.up.send(now, c.rep.input_message());
            }
        }
        // 2. Server receives, simulates, sends.
        for c in &mut self.clients {
            for bytes in c.up.recv(now) {
                self.server
                    .receive_input(c.id, &bytes)
                    .expect("valid input");
            }
        }
        let before: BTreeMap<_, _> = self
            .clients
            .iter()
            .map(|c| (c.id, self.server.stats(c.id).unwrap().inputs_missed))
            .collect();
        let t = self.server.tick(&self.world);
        for c in &self.clients {
            self.history
                .insert((c.id, t.0), *self.server.state(c.id).unwrap());
            if self.server.stats(c.id).unwrap().inputs_missed > before[&c.id] {
                self.missed.entry(c.id).or_default().insert(t.0);
            }
        }
        if self.server.is_snapshot_tick() {
            for c in &mut self.clients {
                let (_, bytes) = self.server.build_snapshot(c.id).unwrap();
                c.down.send(now, bytes);
            }
        }
        // 3. Clients receive snapshots.
        for c in &mut self.clients {
            for bytes in c.down.recv(now) {
                let ev = c
                    .rep
                    .receive_snapshot(&bytes, &self.world)
                    .expect("valid snapshot");
                if let SnapshotEvent::Applied { tick, reconcile } = ev {
                    match reconcile {
                        None => {}
                        Some(Reconcile::Match) => c.matches += 1,
                        Some(Reconcile::Corrected { .. }) => {
                            c.corrections.push((c.last_compared.unwrap(), tick));
                        }
                        // Two snapshots in one frame before the first prediction: the
                        // second simply re-bases us. Normal at start-up only.
                        Some(Reconcile::Reset { .. }) if c.predicted_ticks == 0 => {}
                        Some(r) => panic!("unexpected {r:?} at {tick:?}"),
                    }
                    if c.rep.prediction().is_some() {
                        c.last_compared = Some(tick);
                    }
                }
            }
        }
        self.frame += 1;
    }

    fn client(&self, id: ClientId) -> &SimClient {
        self.clients.iter().find(|c| c.id == id).unwrap()
    }
}

fn demo_input() -> InputFn {
    Box::new(scripted_input)
}

/// Bitwise check that, for every tick the client still remembers and the server has
/// simulated, prediction == server.
fn assert_prediction_matches_server(sim: &Sim, id: ClientId) {
    let c = sim.client(id);
    let p = c.rep.prediction().unwrap();
    let server_tick = sim.server.current_tick().0;
    let mut checked = 0;
    for t in 0..=server_tick {
        if let Some(pred) = p.state_at(Tick(t)) {
            let auth = sim.history[&(id, t)];
            assert!(
                move_state_bits_eq(&pred, &auth),
                "tick {t}: predicted {pred:?} != server {auth:?}"
            );
            checked += 1;
        }
    }
    assert!(checked > 0);
}

#[test]
fn zero_latency_prediction_is_exact() {
    let mut sim = Sim::new(box_room());
    sim.add_client(
        1,
        SPAWN,
        FakeLink::new(0, 0, 0.0, 1),
        FakeLink::new(0, 0, 0.0, 2),
        demo_input(),
    );
    // A second player so snapshots carry a remote too.
    sim.add_client(
        2,
        Vec3::new(4.0, 0.0, 0.0),
        FakeLink::new(0, 0, 0.0, 3),
        FakeLink::new(0, 0, 0.0, 4),
        Box::new(|t| PlayerInput {
            tick: t,
            move_axis: Vec2::new(1.0, 0.0),
            ..Default::default()
        }),
    );
    for _ in 0..400 {
        sim.frame();
        if sim.client(1).rep.prediction().is_some() {
            assert_prediction_matches_server(&sim, 1);
        }
    }
    for id in [1, 2] {
        let c = sim.client(id);
        let st = c.rep.stats();
        assert_eq!(c.corrections, vec![], "client {id}");
        assert_eq!((st.corrections, st.resets), (0, 0));
        assert!(c.matches > 390, "client {id}: {} matches", c.matches);
        // After the start, the server never had to guess an input.
        let start = c.last_compared.unwrap().0 - c.matches as u32;
        let late: Vec<_> = sim.missed[&id].iter().filter(|&&m| m > start).collect();
        assert!(late.is_empty(), "client {id} missed {late:?}");
    }
    // The script really moved the player (it's not trivially standing still).
    let s = sim.client(1).rep.own_state().unwrap();
    assert!(s.position.distance(SPAWN) > 3.0);
}

#[test]
fn rtt_100ms_with_loss_reconciles_bit_exact() {
    let mut sim = Sim::new(box_room());
    // 2..=5 frames each way (mean 3.5; the jitter also reorders packets) = ~110 ms RTT,
    // 5% loss in both directions.
    sim.add_client(
        1,
        SPAWN,
        FakeLink::new(2, 3, 0.05, 11),
        FakeLink::new(2, 3, 0.05, 12),
        demo_input(),
    );
    sim.add_client(
        2,
        Vec3::new(4.0, 0.0, -4.0),
        FakeLink::new(2, 3, 0.05, 13),
        FakeLink::new(2, 3, 0.05, 14),
        Box::new(|t| PlayerInput {
            tick: t,
            move_axis: Vec2::new(0.0, 1.0),
            look_delta: Vec2::new(0.02, 0.0),
            jump: t.0 % 40 < 2,
            ..Default::default()
        }),
    );
    // The demo script is 320 ticks; run it plus some.
    for _ in 0..420 {
        sim.frame();
    }

    // Drain: the client stops predicting, the network becomes clean, and the server
    // catches up to the client's newest predicted tick.
    for c in &mut sim.clients {
        c.active = false;
        c.up.loss = 0.0;
        c.down.loss = 0.0;
    }
    let newest = sim.client(1).rep.current_tick().unwrap();
    while sim.server.current_tick() < newest {
        sim.frame();
    }
    let predicted = sim.client(1).rep.own_state().unwrap();
    let auth = sim.history[&(1, newest.0)];
    assert!(
        move_state_bits_eq(&predicted, &auth),
        "final predicted state at {newest:?} differs from the server's:\n{predicted:?}\n{auth:?}"
    );

    for id in [1, 2] {
        let c = sim.client(id);
        let st = c.rep.stats();
        let missed = &sim.missed[&id];
        let first = c.corrections.first().map(|c| c.0);
        eprintln!(
            "client {id}: {} matches, {} corrections {:?}, server missed {} inputs {missed:?} \
             (late {}), first compare {first:?}, \
             up lost {}/{}, down lost {}/{}, client stats {st:?}",
            c.matches,
            c.corrections.len(),
            c.corrections,
            missed.len(),
            sim.server.stats(id).unwrap().inputs_late,
            c.up.lost,
            c.up.sent,
            c.down.lost,
            c.down.sent,
        );
        assert!(
            c.up.lost > 0 && c.down.lost > 0,
            "the test must actually lose packets"
        );
        assert!(st.resets <= 1, "only the start-up re-base");
        assert!(c.matches > 300);
        // Every correction is explained by an input the server didn't have in time
        // somewhere since the previous comparison.
        for &(prev, tick) in &c.corrections {
            assert!(
                missed.range(prev.0 + 1..=tick.0).next().is_some(),
                "client {id}: correction at {tick:?} without a missed input since {prev:?}"
            );
        }
    }
}

#[test]
fn delta_snapshots_equal_full_and_are_small() {
    let world = AabbWorld::with_ground(0.0);
    let mut server = ServerReplication::new(ServerConfig::default(), MoveConfig::default());
    for id in 1..=8u32 {
        server.connect(id, Vec3::new(id as f32 * 2.0, 0.0, 0.0));
    }
    // Players 1-2 run around; 3-8 stand still (camping, typical for a few at any time).
    let mut baseline: Option<(Tick, Snapshot)> = None;
    let mut deltas = Vec::new();
    let mut fulls = Vec::new();
    for t in 1..=96u32 {
        for id in 1..=2 {
            let input = PlayerInput {
                tick: Tick(t),
                move_axis: Vec2::new(0.3, 1.0),
                look_delta: Vec2::new(0.01 * id as f32, 0.0),
                ..Default::default()
            };
            server
                .receive_input(id, &InputMessage::new(&[input], None).encode())
                .unwrap();
        }
        server.tick(&world);
        let full_snap = server.snapshot_for(1).unwrap();
        let full = full_snap.encode(None);
        let (tick, bytes) = server.build_snapshot(1).unwrap();
        let decoded = Snapshot::decode(&bytes, baseline.as_ref().map(|b| &b.1)).unwrap();
        assert_eq!(decoded, Snapshot::decode(&full, None).unwrap());
        assert_eq!(decoded, full_snap);
        if baseline.is_some() {
            deltas.push(bytes.len());
            fulls.push(full.len());
        }
        // The client acks every 4th snapshot (as if acks arrived ~RTT later).
        if t % 4 == 0 {
            server.on_snapshot_acked(1, tick);
            baseline = Some((tick, decoded));
        }
    }
    let avg = |v: &[usize]| v.iter().sum::<usize>() as f64 / v.len() as f64;
    eprintln!(
        "8 players, 2 moving: full {:.1} B, delta {:.1} B on average",
        avg(&fulls),
        avg(&deltas)
    );
    assert!(avg(&deltas) * 2.0 < avg(&fulls));

    // Nobody moves at all: a delta is just the header (+ the empty projectile and event
    // counts, one byte each since milestone 6).
    let still = Snapshot {
        tick: Tick(200),
        last_processed_input: Tick(200),
        own: server.state(1).copied(),
        players: server.snapshot_for(1).unwrap().players,
        ..Default::default()
    };
    let base = Snapshot {
        tick: Tick(190),
        ..still.clone()
    };
    let bytes = still.encode(Some(&base));
    eprintln!(
        "nothing changed: {} B (full {} B)",
        bytes.len(),
        still.encode(None).len()
    );
    assert!(bytes.len() <= 14);
    assert_eq!(Snapshot::decode(&bytes, Some(&base)).unwrap(), still);
}

#[test]
fn remote_player_is_interpolated_smoothly() {
    // Wide open ground so player 2 runs in a straight line at a constant 7 m/s.
    let mut sim = Sim::new(AabbWorld::with_ground(0.0));
    sim.add_client(
        1,
        Vec3::ZERO,
        FakeLink::new(3, 1, 0.05, 21),
        FakeLink::new(3, 1, 0.05, 22),
        Box::new(|t| PlayerInput {
            tick: t,
            ..Default::default()
        }),
    );
    sim.add_client(
        2,
        Vec3::new(0.0, 0.0, 10.0),
        FakeLink::new(1, 0, 0.0, 23),
        FakeLink::new(1, 0, 0.0, 24),
        Box::new(|t| PlayerInput {
            tick: t,
            move_axis: Vec2::new(0.0, 1.0),
            ..Default::default()
        }),
    );
    // Get up to speed first.
    for _ in 0..120 {
        sim.frame();
    }
    let mut prev: Option<Vec3> = None;
    let mut max_err = 0.0f32;
    let mut max_step_dev = 0.0f32;
    for _ in 0..200 {
        sim.frame();
        let c = sim.client(1);
        let render = c.rep.clock().render_tick().unwrap();
        let views = c.rep.remote_players();
        assert_eq!(views.len(), 1);
        let drawn = views[0].state.position;
        // Ground truth: the server's (unquantized) position at that fractional tick.
        let (t0, a) = (render.floor() as u32, render.fract() as f32);
        let truth = sim.history[&(2, t0)]
            .position
            .lerp(sim.history[&(2, t0 + 1)].position, a);
        max_err = max_err.max(drawn.distance(truth));
        if let Some(p) = prev {
            // ~7 m/s * 1/64 s per frame; the render clock may run up to a few % off.
            max_step_dev = max_step_dev.max(((drawn - p).length() - 7.0 * DT).abs());
        }
        prev = Some(drawn);
        // Interpolation stays behind the newest snapshot, i.e. it is not guessing.
        assert!(render < f64::from(c.rep.newest_snapshot_tick().unwrap().0) + 0.5);
    }
    eprintln!(
        "interpolation: max error {max_err:.4} m, max per-frame step deviation {max_step_dev:.4} m"
    );
    assert!(max_err < 0.01, "max error {max_err}");
    assert!(max_step_dev < 0.03, "jerky: {max_step_dev}");
}

#[test]
fn interpolation_gaps_do_not_explode() {
    let mut b = InterpolationBuffer::new(InterpConfig::default());
    let v = 0.1; // m per tick
    for t in (0..20).chain(30..40) {
        // ticks 20..30 lost
        b.push(
            Tick(t),
            InterpState {
                position: Vec3::new(t as f32 * v, 0.0, 0.0),
                ..Default::default()
            },
        );
    }
    // Across the gap: still exact for linear motion.
    for i in 0..400 {
        let r = 15.0 + f64::from(i) * 0.05;
        let x = b.sample(r).unwrap().position.x;
        let expected = (r.min(39.0) * 0.1) as f32;
        if r <= 39.0 {
            assert!((x - expected).abs() < 1e-4, "at {r}: {x}");
        }
        // Starved (no data past 39): extrapolation capped at 4 ticks, then hold.
        assert!(x <= 39.0 * 0.1 + 4.0 * 0.1 + 1e-4, "at {r}: {x}");
    }
}

#[test]
fn malformed_bytes_never_panic() {
    let mut rng = Rng(0xfeed_beef);
    let world = AabbWorld::with_ground(0.0);
    let mut server = ServerReplication::new(ServerConfig::default(), MoveConfig::default());
    for id in 1..=4 {
        server.connect(id, Vec3::new(id as f32, 0.0, 0.0));
    }
    // Replicated components too, so the fuzzing reaches that section's decoder.
    let ent = |id, bytes: Vec<u8>| NetEntity {
        id,
        components: vec![(0, bytes), (3, vec![9])],
    };
    server.set_replicated(vec![ent(7, vec![1, 2, 3]), ent(9, vec![4])]);
    server.tick(&world);
    let (_, full) = server.build_snapshot(1).unwrap();
    let base_snap = server.snapshot_for(1).unwrap();
    server.on_snapshot_acked(1, base_snap.tick);
    server.set_replicated(vec![ent(7, vec![1, 2, 4]), ent(11, vec![5])]);
    server.tick(&world);
    let (_, delta) = server.build_snapshot(1).unwrap();
    let input = InputMessage::new(
        &(1..=8).map(|t| scripted_input(Tick(t))).collect::<Vec<_>>(),
        Some(Tick(3)),
    )
    .encode();
    let mut client = ClientReplication::new(ClientConfig::default(), MoveConfig::default());
    client.receive_snapshot(&full, &world).unwrap();

    let seeds = [full, delta, input];
    let mut ok = 0;
    for i in 0..30_000 {
        let mut bytes = if i % 4 == 0 {
            // Pure noise, of random length.
            let n = rng.below(80) as usize;
            (0..n).map(|_| rng.next_u64() as u8).collect::<Vec<u8>>()
        } else {
            // A valid message with a few random byte flips / truncation.
            let mut b = seeds[i % 3].clone();
            for _ in 0..=rng.below(3) {
                let j = rng.below(b.len() as u64) as usize;
                b[j] ^= 1 << rng.below(8);
            }
            if rng.chance(0.3) {
                b.truncate(rng.below(b.len() as u64 + 1) as usize);
            }
            b
        };
        if rng.chance(0.1) && !bytes.is_empty() {
            bytes[0] = (rng.below(2) + 1) as u8; // valid type byte, garbage after
        }
        ok += usize::from(InputMessage::decode(&bytes).is_ok());
        ok += usize::from(Snapshot::decode(&bytes, None).is_ok());
        ok += usize::from(Snapshot::decode(&bytes, Some(&base_snap)).is_ok());
        let _ = server.receive_input(2, &bytes);
        let _ = client.receive_snapshot(&bytes, &world);
        let _ = client.advance(DT);
    }
    // The server is still sane afterwards.
    server.tick(&world);
    assert!(server.state(2).unwrap().position.is_finite());
    eprintln!("fuzz: {ok} of 90000 decodes happened to succeed");
}

#[test]
fn bandwidth_for_2_8_16_players() {
    let world = AabbWorld::with_ground(0.0);
    for n in [2u32, 8, 16] {
        let mut server = ServerReplication::new(ServerConfig::default(), MoveConfig::default());
        for id in 1..=n {
            // Spread players over a 60 x 60 m area (a typical arena).
            server.connect(
                id,
                Vec3::new(
                    (id % 4) as f32 * 20.0 - 30.0,
                    0.0,
                    (id / 4) as f32 * 15.0 - 30.0,
                ),
            );
        }
        let mut delta_total = 0usize;
        let mut delta_count = 0usize;
        let mut full_max = 0usize;
        let mut sent_ticks = Vec::new();
        for t in 1..=192u32 {
            // Everyone moving and turning: the worst realistic case for deltas.
            for id in 1..=n {
                let input = PlayerInput {
                    tick: Tick(t),
                    move_axis: Vec2::new(((t / 32 + id) % 3) as f32 - 1.0, 1.0),
                    look_delta: Vec2::new(0.02, if t % 64 < 32 { 0.005 } else { -0.005 }),
                    jump: (t + id) % 50 == 0,
                    crouch: (t / 64 + id) % 5 == 0,
                    ..Default::default()
                };
                server
                    .receive_input(id, &InputMessage::new(&[input], None).encode())
                    .unwrap();
            }
            server.tick(&world);
            full_max = full_max.max(server.snapshot_for(1).unwrap().encode(None).len());
            let (tick, bytes) = server.build_snapshot(1).unwrap();
            sent_ticks.push(tick);
            // Acks come back ~7 ticks (110 ms) later.
            if sent_ticks.len() > 7 {
                server.on_snapshot_acked(1, sent_ticks[sent_ticks.len() - 8]);
                delta_total += bytes.len();
                delta_count += 1;
            }
        }
        let delta_avg = delta_total as f64 / delta_count as f64;
        eprintln!(
            "{n:>2} players: full snapshot {full_max} B, delta (everyone moving, 110 ms acks) \
             {delta_avg:.0} B avg = {:.1} KB/s per client at 64 Hz",
            delta_avg * 64.0 / 1000.0
        );
        // 1174 B: the transport's max unfragmented payload (no fragmentation).
        assert!(
            full_max <= 1174,
            "{n} players: full snapshot {full_max} B > 1174"
        );
    }
}
