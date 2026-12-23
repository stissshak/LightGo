//! Shared pieces of the fuzz targets.
//!
//! The fuzz targets (`fuzz/fuzz_targets/*.rs`) and the seed generator (`gen_seeds`) must
//! agree on two things, so both live here:
//!
//! - **Fixtures.** A delta snapshot only decodes against the right baseline, so the
//!   `snapshot` target and the seeds written for it use the same [`baselines`], built by a
//!   deterministic server run.
//! - **Input framing.** Several targets take *a sequence* of messages from one fuzz input
//!   (datagrams for the transport, snapshots for the client, welcome parts). [`frames`]
//!   splits the input and [`push_frame`] writes it.
//!
//! Why a sequence instead of one message? Stateful code (reliable-channel windows, ack
//! bookkeeping, the snapshot history, the welcome assembler) only misbehaves after the
//! *right series* of inputs. libFuzzer mutates bytes, and with this framing a byte
//! mutation can change one message, the boundary between two, or how many there are.
//!
//! The harnesses of the game-level targets are modules here too ([`components`],
//! [`replicator`], [`client_dispatch`], [`server_dispatch`]) instead of living in the target
//! files. That way `gen_seeds` can run every seed through the same code and check that it
//! gets where it should (past the welcome, into the game): a seed that silently stopped
//! working would only show up as a fuzzer that finds nothing.

pub mod client_dispatch;
pub mod components;
pub mod replicator;
pub mod server_dispatch;

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lg_core::Tick;
use lg_engine::combat::{Loadout, WeaponState, WeaponTable};
use lg_engine::demo::{box_room, scripted_input};
use lg_engine::{AabbWorld, MoveConfig};
use lg_math::Vec3;
use lg_net::replication::{
    ComponentInfo, GameEvent, GameEventKind, InputMessage, ItemStates, NetEntity, OwnCombat,
    ProjectileState, PublicCombat, ServerConfig as ReplServerConfig, ServerReplication, Snapshot,
    Welcome,
};
use lg_net::transport::{
    Channel, Client, ClientConfig, MemoryNetwork, Server, ServerConfig, Socket,
};

// ---------------------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------------------

/// Split `data` into frames: `u16` little-endian length, then that many bytes. A length
/// that runs past the end is clamped to what is left (so every input means *something*,
/// which keeps the fuzzer from wasting time on inputs rejected by the harness itself).
pub fn frames(mut data: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        if data.len() < 2 {
            return None;
        }
        let len = usize::from(u16::from_le_bytes([data[0], data[1]])).min(data.len() - 2);
        let (frame, rest) = data[2..].split_at(len);
        data = rest;
        Some(frame)
    })
}

/// Append one frame in the format [`frames`] reads.
pub fn push_frame(out: &mut Vec<u8>, frame: &[u8]) {
    let len = u16::try_from(frame.len()).expect("frames are < 64 KiB");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(frame);
}

// ---------------------------------------------------------------------------------------
// Replication fixtures
// ---------------------------------------------------------------------------------------

pub const HZ: u32 = 64;
pub const DT: f32 = 1.0 / HZ as f32;

/// The level the movement code runs in (a closed room with a floor).
#[must_use]
pub fn world() -> AabbWorld {
    box_room()
}

fn entity(id: u32, comps: &[(u8, &[u8])]) -> NetEntity {
    NetEntity {
        id,
        components: comps.iter().map(|(i, b)| (*i, b.to_vec())).collect(),
    }
}

/// A server with 4 players, combat state, projectiles, events, pickup items and
/// replicated entities: every section of a snapshot is non-empty. Deterministic.
///
/// Returns the server after `ticks` ticks, plus every snapshot payload it built for
/// client 1 (client 1 acks each one, so after the first they are deltas).
#[must_use]
pub fn replication_run(ticks: u32) -> (ServerReplication, Vec<Vec<u8>>) {
    let world = world();
    let mut server = ServerReplication::new(ReplServerConfig::default(), MoveConfig::default());
    for id in 1..=4u32 {
        server.connect(id, Vec3::new(id as f32, 0.0, 2.0 * id as f32 - 6.0));
    }
    let mut items = ItemStates::all(12);
    items.set(3, false);
    server.set_items(items);
    let mut sent = Vec::new();
    for t in 1..=ticks {
        // Inputs for this tick (and a few redundant older ones, like a real client).
        for id in 1..=4u32 {
            let from = t.saturating_sub(3).max(1);
            let inputs: Vec<_> = (from..=t)
                .map(|k| {
                    let mut i = scripted_input(Tick(k + id * 40));
                    i.tick = Tick(k);
                    i
                })
                .collect();
            let msg = InputMessage::new(&inputs, None).encode();
            let _ = server.receive_input(id, &msg);
        }
        let mut weapon = WeaponState::spawn_with(&WeaponTable::builtin(), &Loadout::default());
        weapon.cooldown = (t % 5) as u8;
        weapon.ammo[0] = 30 - (t % 7) as u8;
        server.set_combat(
            1,
            OwnCombat {
                health: 100 - (t % 40) as u8,
                armor: (t % 3) as u8 * 10,
                respawn_tick: (t % 9 == 0).then_some(Tick(t + 128)),
                weapon,
                kills: t as u16 / 4,
                deaths: t as u16 / 7,
            },
            PublicCombat {
                alive: true,
                weapon: (t % 2) as u8,
                fire_seq: t as u8,
            },
        );
        server.set_projectiles(
            (0..(t % 4) as u16)
                .map(|i| ProjectileState {
                    id: 10 + i,
                    weapon: 1,
                    owner: 2,
                    spawn_tick: Tick(t.saturating_sub(u32::from(i))),
                    pos: [100 * i32::from(i), 512, -300 + t as i32],
                    vel: [64, -3, 1600],
                })
                .collect(),
        );
        if t % 3 == 0 {
            let kind = match t % 4 {
                0 => GameEventKind::Hit {
                    victim: 2,
                    damage: 25,
                    headshot: t % 2 == 0,
                    killed: false,
                },
                1 => GameEventKind::Hurt {
                    attacker: 3,
                    damage: 40,
                },
                2 => GameEventKind::Explosion {
                    pos: [1, -2, 300],
                    weapon: 1,
                },
                _ => GameEventKind::Pickup { item: 3, player: 4 },
            };
            server.push_event(
                1,
                GameEvent {
                    tick: Tick(t),
                    kind,
                },
            );
        }
        let flag = [t as u8];
        server.set_replicated(vec![
            entity(7, &[(0, &[1, 2, 3]), (3, &flag)]),
            entity(9, &[(1, &[4; 20])]),
            entity(100 + t % 3, &[(2, &flag)]),
        ]);
        server.tick(&world);
        if let Some((tick, bytes)) = server.build_snapshot(1) {
            server.on_snapshot_acked(1, tick);
            sent.push(bytes);
        }
    }
    (server, sent)
}

/// The baselines the `snapshot` target decodes deltas against. Index 0 means "no
/// baseline" (`None`), so a target picks one with `data[0] % baselines().len()`.
///
/// The target re-tags the chosen baseline with whatever tick the message header names, so
/// every delta reaches the body decoder instead of stopping at `MissingBaseline`.
#[must_use]
pub fn baselines() -> Vec<Option<Snapshot>> {
    let (server, _) = replication_run(12);
    let rich = server.snapshot_for(1).expect("client 1 exists");
    // Another shape: no own state or combat, only other players and entities.
    let sparse = Snapshot {
        own: None,
        own_combat: None,
        projectiles: Vec::new(),
        events: Vec::new(),
        ..rich.clone()
    };
    vec![None, Some(rich), Some(sparse)]
}

/// A plausible welcome. `big` adds enough component types that it needs several parts.
#[must_use]
pub fn sample_welcome(big: bool) -> Welcome {
    let n = if big { 120 } else { 3 };
    Welcome {
        game: "Arena".to_owned(),
        tick_hz: HZ,
        weapons: WeaponTable::builtin(),
        movement: MoveConfig::default(),
        loadout: Loadout::default(),
        components: (0..n)
            .map(|i| ComponentInfo {
                id: 0x1000_0000 + i,
                name: format!("game::components::Replicated{i}"),
            })
            .collect(),
    }
}

// ---------------------------------------------------------------------------------------
// Transport endpoints
// ---------------------------------------------------------------------------------------

pub const SERVER_ADDR: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 27015);
pub const CLIENT_ADDR: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 40000);
pub const ATTACKER_ADDR: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 666);

/// One frame of virtual time.
pub const TICK: Duration = Duration::from_micros(15_625);

/// Every datagram an endpoint sent: `(to, bytes)`.
pub type SendLog = Arc<Mutex<Vec<(SocketAddr, Vec<u8>)>>>;

/// A socket wrapper that records what goes out (to learn the session, and to capture real
/// packets for the seeds).
struct Tap<S: Socket> {
    inner: S,
    log: SendLog,
}

impl<S: Socket> Socket for Tap<S> {
    fn send_to(&mut self, now: Instant, data: &[u8], to: SocketAddr) -> io::Result<()> {
        self.log.lock().unwrap().push((to, data.to_vec()));
        self.inner.send_to(now, data, to)
    }
    fn recv_from(
        &mut self,
        now: Instant,
        buf: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        self.inner.recv_from(now, buf)
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

/// A connected transport server + client on an in-memory network, with virtual time.
pub struct Endpoints {
    pub net: MemoryNetwork,
    pub server: Server,
    pub client: Client,
    pub now: Instant,
    /// The connection's session (the anti-spoofing token every payload must carry).
    pub session: u64,
    pub server_log: SendLog,
    pub client_log: SendLog,
    frame: u32,
}

impl Endpoints {
    /// Create both ends and run the handshake to completion.
    ///
    /// # Panics
    /// If the handshake does not finish (a bug in the transport, not in fuzz input).
    #[must_use]
    pub fn connected() -> Self {
        let net = MemoryNetwork::new();
        let server_log = SendLog::default();
        let client_log = SendLog::default();
        let server = Server::with_socket(
            Box::new(Tap {
                inner: net.socket(SERVER_ADDR),
                log: server_log.clone(),
            }),
            ServerConfig::default(),
        );
        let client = Client::with_socket(
            Box::new(Tap {
                inner: net.socket(CLIENT_ADDR),
                log: client_log.clone(),
            }),
            SERVER_ADDR,
            ClientConfig::default(),
        );
        // The attacker's port exists so datagrams the server sends there are accepted
        // (and ignored) instead of vanishing; it changes nothing for the endpoints.
        let mut e = Self {
            net,
            server,
            client,
            now: Instant::now(),
            session: 0,
            server_log,
            client_log,
            frame: 0,
        };
        for _ in 0..50 {
            if e.client.is_connected() {
                break;
            }
            e.step(TICK, false);
        }
        assert!(e.client.is_connected(), "handshake did not complete");
        // Packet type 3 = Accepted: protocol u32 | type u8 | session u64 | client id.
        e.session = e
            .server_log
            .lock()
            .unwrap()
            .iter()
            .find(|(_, p)| p.len() >= 13 && p[4] == 3)
            .map(|(_, p)| u64::from_le_bytes(p[5..13].try_into().unwrap()))
            .expect("server sent Accepted");
        e
    }

    /// One frame: both ends read, consume events, optionally send some traffic, flush.
    pub fn step(&mut self, dt: Duration, traffic: bool) {
        self.now += dt;
        self.frame = self.frame.wrapping_add(1);
        self.server.update(self.now);
        self.client.update(self.now);
        while self.server.receive().is_some() {}
        while self.client.receive().is_some() {}
        if traffic {
            let f = self.frame.to_le_bytes();
            let _ = self.server.send_to_all(Channel::Unreliable, &f);
            if self.frame.is_multiple_of(4) {
                let _ = self.server.send_to_all(Channel::Reliable, b"event");
                let _ = self.client.send(Channel::Reliable, b"chat");
            }
            let _ = self.client.send(Channel::Unreliable, &f);
        }
        self.server.flush(self.now);
        self.client.flush(self.now);
        let ids: Vec<_> = self.server.clients().collect();
        for id in ids {
            self.server.drain_acked(id).for_each(drop);
            self.server.drain_acked_packets(id).for_each(drop);
        }
        self.client.drain_acked().for_each(drop);
        self.client.drain_acked_packets().for_each(drop);
    }

    /// Put `bytes` on the wire from `from` to `to`, overwriting the session field
    /// (bytes 5..13) with the real one when `with_session` is set and there is room.
    pub fn inject(&self, from: SocketAddr, to: SocketAddr, bytes: &[u8], with_session: bool) {
        let mut p = bytes.to_vec();
        if with_session && p.len() >= 13 {
            p[5..13].copy_from_slice(&self.session.to_le_bytes());
        }
        self.net.inject(from, to, &p);
    }
}

/// The ops the `transport_endpoints` target reads (one per op byte):
///
/// ```text
/// op u8: bits 0-1 kind
///          0 = datagram client -> server     (then u16 len + bytes)
///          1 = datagram server -> client     (then u16 len + bytes)
///          2 = datagram attacker -> server   (then u16 len + bytes)
///          3 = run one frame; the next byte is its length in ms, bit 7 of `op` = send
///              some traffic too
///        bit 2: overwrite the datagram's session field with the real session
/// ```
pub mod endpoint_ops {
    pub const TO_SERVER: u8 = 0;
    pub const TO_CLIENT: u8 = 1;
    pub const FROM_ATTACKER: u8 = 2;
    pub const STEP: u8 = 3;
    pub const WITH_SESSION: u8 = 1 << 2;
    pub const WITH_TRAFFIC: u8 = 1 << 7;
}
