//! Harness of the `client_dispatch` target: a real client (`lg_game::NetSession`, what the
//! game window drives every frame) connected to a *fake server* that says whatever the
//! fuzzer wants, in any order: garbage, damaged welcomes, valid messages with absurd
//! values.
//!
//! The connection is the real transport over the in-memory network, so messages arrive the
//! way they do in the game and no private function had to be made public. The input is a
//! sequence of frames (`crate::frames`), each `[op] + arguments`, see [`op`].
//!
//! # Getting past the welcome
//!
//! Before an accepted welcome the client ignores snapshots, and a welcome is protected by a
//! hash a fuzzer cannot guess. So [`op::WELCOME`] sends a valid one, optionally with a few
//! bytes changed *before* the hash is computed: a hostile server hashes its lies correctly.
//! In the same way [`op::SNAPSHOT`] writes the snapshot header (a newer tick, a baseline the
//! client has), so the fuzzer's bytes land in the body.

use std::time::{Duration, Instant};

use lg_core::Tick;
use lg_ecs::Entity;
use lg_engine::pickup::PickupItem;
use lg_engine::{Buttons, PickupItems, PickupKind, PlayerInput};
use lg_game::replicate::{NetId, ServerReplicator};
use lg_game::{GameSound, NetSession, NetStatus, TICK_RATE_HZ};
use lg_math::{Vec2, Vec3};
use lg_net::replication::messages::{MSG_SNAPSHOT, MSG_WELCOME};
use lg_net::replication::welcome::{WELCOME_PART_BYTES, fnv1a64};
use lg_net::replication::{Snapshot, Welcome};
use lg_net::transport::{Channel, ClientId, MemoryNetwork, Server, ServerConfig};

use crate::components::registry;
use crate::{CLIENT_ADDR, SERVER_ADDR, TICK, frames};

/// The first byte of a frame, modulo [`op::COUNT`].
pub mod op {
    /// The rest is one message on the reliable channel.
    pub const RELIABLE: u8 = 0;
    /// The rest is one message on the unreliable channel.
    pub const UNRELIABLE: u8 = 1;
    /// A valid welcome with a correct hash; the rest is a list of changes to its body,
    /// each `u16 offset, u8 xor`.
    pub const WELCOME: u8 = 2;
    /// `[advance, age]` + a snapshot from its fourth field on: the harness writes the type,
    /// the tick (`advance` after the last one) and the baseline age.
    pub const SNAPSHOT: u8 = 3;
    /// `[count, keys]`: run up to 16 client frames with these keys held (see `keys`).
    pub const FRAMES: u8 = 4;
    pub const COUNT: u8 = 5;
}

/// Bits of the `keys` byte of [`op::FRAMES`].
pub mod keys {
    pub const FIRE: u8 = 1 << 0;
    pub const RELOAD: u8 = 1 << 1;
    pub const JUMP: u8 = 1 << 2;
    pub const CROUCH: u8 = 1 << 3;
    /// Bits 4-6: weapon slot request. Bit 7: walk forward.
    pub const SLOT_SHIFT: u8 = 4;
    pub const FORWARD: u8 = 1 << 7;
}

const MAX_OPS: usize = 96;

/// What an input reached (the seed generator checks its seeds with this).
#[derive(Debug, Default, Clone, Copy)]
pub struct Reached {
    pub welcomed: bool,
    pub rejected: bool,
    pub playing: bool,
    pub snapshots: u64,
    pub bad_snapshots: u64,
    pub entities: usize,
    pub predicted_ticks: u64,
    pub shots: u64,
    /// Pickup events that reached the level's item list (a sound plays there).
    pub pickups: u64,
    pub hits: u64,
    pub explosions: u64,
}

/// Two items in the room; ammo and weapons change the predicted weapon state.
#[must_use]
pub fn items() -> PickupItems {
    let item = |x: f32, kind| PickupItem {
        entity: Entity::from_bits(0),
        position: Vec3::new(x, 0.5, 0.0),
        kind,
        respawn_ticks: 64,
        radius: 0.5,
    };
    PickupItems {
        items: vec![
            item(0.0, PickupKind::Weapon { slot: 1 }),
            item(
                2.0,
                PickupKind::Ammo {
                    weapon: 0,
                    amount: 30,
                },
            ),
            item(
                4.0,
                PickupKind::Health {
                    amount: 50,
                    overheal: true,
                },
            ),
        ],
    }
}

/// The player's input for `tick` with `keys` held.
#[must_use]
pub fn input(tick: Tick, held: u8) -> PlayerInput {
    let mut buttons = Buttons::NONE;
    if held & keys::FIRE != 0 {
        buttons = buttons | Buttons::FIRE;
    }
    if held & keys::RELOAD != 0 {
        buttons = buttons | Buttons::RELOAD;
    }
    PlayerInput {
        tick,
        move_axis: Vec2::new(0.0, if held & keys::FORWARD != 0 { 1.0 } else { 0.0 }),
        look_delta: Vec2::new(0.01, 0.0),
        jump: held & keys::JUMP != 0,
        crouch: held & keys::CROUCH != 0,
        buttons,
        weapon_slot: (held >> keys::SLOT_SHIFT) & 7,
        ..Default::default()
    }
}

/// The welcome an honest server of this "game" sends.
#[must_use]
pub fn welcome() -> Welcome {
    Welcome {
        components: ServerReplicator::new(registry()).components(),
        ..crate::sample_welcome(false)
    }
}

/// Split a welcome body into the reliable messages that carry it, with the right hash
/// (what `Welcome::to_messages` does, but for a body that may not be a valid welcome).
#[must_use]
pub fn welcome_messages(body: &[u8]) -> Vec<Vec<u8>> {
    let mut all = fnv1a64(body).to_le_bytes().to_vec();
    all.extend_from_slice(body);
    let parts = all.len().div_ceil(WELCOME_PART_BYTES);
    all.chunks(WELCOME_PART_BYTES)
        .enumerate()
        .map(|(i, c)| [&[MSG_WELCOME, i as u8, parts as u8], c].concat())
        .collect()
}

struct Rig {
    server: Server,
    client: NetSession,
    id: ClientId,
    now: Instant,
    /// Tick of the newest snapshot sent.
    tick: u32,
    /// Pickup sounds heard so far.
    pickups: u64,
}

impl Rig {
    fn connected() -> Self {
        let net = MemoryNetwork::new();
        let server =
            Server::with_socket(Box::new(net.socket(SERVER_ADDR)), ServerConfig::default());
        let mut client = NetSession::with_socket(
            Box::new(net.socket(CLIENT_ADDR)),
            SERVER_ADDR,
            crate::world(),
        );
        client.set_replica_registry(registry());
        client.set_pickups(items());
        let mut rig = Self {
            server,
            client,
            id: ClientId(0),
            now: Instant::now(),
            tick: 0,
            pickups: 0,
        };
        for _ in 0..10 {
            rig.frame(0);
            let id = rig.server.clients().next();
            if let Some(id) = id
                && matches!(rig.client.status(), NetStatus::Joining(_))
            {
                rig.id = id;
                return rig;
            }
        }
        panic!("the transport handshake did not complete");
    }

    fn frame(&mut self, held: u8) {
        self.now += TICK;
        self.server.update(self.now);
        while self.server.receive().is_some() {}
        self.server.flush(self.now);
        self.client
            .frame(self.now, TICK.as_secs_f32(), &mut |tick, _| {
                input(tick, held)
            });
        self.look();
    }

    fn send(&mut self, channel: Channel, bytes: &[u8]) {
        // Too large, or the client left: a real server could not send it either.
        let _ = self.server.send(self.id, channel, bytes);
    }

    fn snapshot(&mut self, bytes: &[u8]) {
        if let Ok((tick, _)) = Snapshot::peek_header(bytes) {
            self.tick = tick.0;
        }
        self.send(Channel::Unreliable, bytes);
    }

    /// Everything the window asks the session for each frame: it must cope with whatever
    /// state the messages left behind.
    fn look(&mut self) {
        let c = &mut self.client;
        let hud = c.hud();
        assert!((0.0..=1.0).contains(&hud.reload_progress), "{hud:?}");
        assert!(hud.kill_feed.len() <= lg_game::hud::KILL_FEED_LINES);
        let _ = (c.own_view(), c.remote_players(), c.projectiles());
        let _ = (c.tracers(), c.explosions(), c.pickups());
        self.pickups += c
            .drain_sounds()
            .iter()
            .filter(|s| matches!(s, GameSound::Pickup { .. }))
            .count() as u64;
        let newest = c.replication().newest_snapshot_tick().unwrap_or_default();
        let _ = c.scoreboard().lines(newest, TICK_RATE_HZ, c.player_id());
        // The replicated world mirrors the newest snapshot.
        if let (Some(rep), Some(snap)) = (c.replicator(), c.replication().newest_snapshot()) {
            assert_eq!(
                rep.world().query_ref::<&NetId>().count(),
                snap.replicated.len()
            );
            for e in &snap.replicated {
                assert!(rep.entity(NetId(e.id)).is_some());
            }
        }
    }
}

/// Run one input.
///
/// # Panics
/// If the client breaks one of the checks (or panics itself).
pub fn run(data: &[u8]) -> Reached {
    let mut rig = Rig::connected();
    let mut reached = Reached::default();
    for frame in frames(data).take(MAX_OPS) {
        let Some((&code, args)) = frame.split_first() else {
            continue;
        };
        match code % op::COUNT {
            op::RELIABLE => rig.send(Channel::Reliable, args),
            op::UNRELIABLE => rig.snapshot(args),
            op::WELCOME => {
                let mut body = welcome().encode_body();
                for c in args.chunks_exact(3).take(16) {
                    let at = usize::from(u16::from_le_bytes([c[0], c[1]])) % body.len();
                    body[at] ^= c[2];
                }
                for m in welcome_messages(&body) {
                    rig.send(Channel::Reliable, &m);
                }
            }
            op::SNAPSHOT => {
                let [advance, age, body @ ..] = args else {
                    continue;
                };
                let tick = rig.tick.saturating_add(u32::from(*advance).max(1));
                let mut msg = vec![MSG_SNAPSHOT];
                msg.extend(tick.to_le_bytes());
                msg.push(*age);
                msg.extend(body);
                rig.snapshot(&msg);
            }
            _ => {
                let count = args.first().map_or(1, |c| 1 + c % 16);
                let held = args.get(1).copied().unwrap_or(0);
                for _ in 0..count {
                    rig.frame(held);
                    reached.playing |= matches!(rig.client.status(), NetStatus::Playing(_));
                }
            }
        }
    }
    // Let everything sent arrive, then a pause long enough for every effect to expire.
    for _ in 0..3 {
        rig.frame(keys::FIRE);
    }
    rig.now += Duration::from_secs(2);
    rig.frame(0);

    let c = &rig.client;
    reached.welcomed = c.welcome().is_some();
    reached.rejected = c.rejected().is_some();
    reached.snapshots = c.replication().stats().snapshots_received;
    reached.bad_snapshots = c.bad_snapshots();
    reached.entities = c
        .replicator()
        .map_or(0, |r| r.world().query_ref::<&NetId>().count());
    reached.predicted_ticks = c.predicted_ticks();
    let stats = c.combat_stats();
    reached.shots = stats.shots_predicted;
    reached.hits = stats.hits_confirmed;
    reached.explosions = stats.explosions_seen;
    reached.pickups = rig.pickups;
    reached.playing |= matches!(c.status(), NetStatus::Playing(_));
    reached
}
