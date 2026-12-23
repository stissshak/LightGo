//! Harness of the `server_dispatch` target: the real `lg_game::GameServer` with two hostile
//! clients that send whatever the fuzzer wants, and honest players (`NetSession`, the real
//! client) on the same server.
//!
//! The honest players are the interesting check. "The server did not crash" is only half of
//! what we want from it; the other half is that *nobody else notices* a bad client:
//!
//! - every honest player, also one that joins in the middle of the attack, ends up playing
//!   and never receives a snapshot it cannot decode;
//! - as long as no attacker has properly joined (a bad client must not count as a player),
//!   the first honest player, who stands still, is not moved by a single bit.
//!
//! The input is a sequence of frames (`crate::frames`): `[op] + arguments`, see [`op`].

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use lg_core::Tick;
use lg_engine::PlayerInput;
use lg_game::{GameServer, NetSession, NetStatus};
use lg_net::replication::messages::MAX_INPUTS_PER_MESSAGE;
use lg_net::replication::{Hello, InputMessage};
use lg_net::transport::{Channel, Client, ClientConfig, MemoryNetwork, Server, ServerConfig};

use crate::client_dispatch::{input, items};
use crate::{SERVER_ADDR, TICK, frames};

/// The first byte of a frame: bits 0-3 modulo [`op::COUNT`] are the operation, bit 4 is
/// which attacker does it.
pub mod op {
    /// The rest is one message on the reliable channel.
    pub const RELIABLE: u8 = 0;
    /// The rest is one message on the unreliable channel.
    pub const UNRELIABLE: u8 = 1;
    /// Answer the welcome correctly: join the game.
    pub const READY: u8 = 2;
    /// `[lead, ack back]` + 8 bytes per input: an input message for ticks the server will
    /// use (`lead` as i8: how far ahead of the server the newest one is).
    pub const INPUT: u8 = 3;
    /// `[count]`: up to 32 server ticks.
    pub const TICKS: u8 = 4;
    /// Leave (the rest, if any, is sent reliably just before) and connect again.
    pub const RECONNECT: u8 = 5;
    /// An honest player starts connecting.
    pub const HONEST_JOIN: u8 = 6;
    pub const COUNT: u8 = 7;
    pub const SECOND_ATTACKER: u8 = 1 << 4;
}

const MAX_OPS: usize = 96;
const MAX_HONEST: usize = 3;
/// More slots than anyone here can use: nobody is ever refused for lack of room.
const MAX_CLIENTS: usize = 8;

/// What an input reached (the seed generator checks its seeds with this).
#[derive(Debug, Default, Clone, Copy)]
pub struct Reached {
    /// Most players in the game at once.
    pub players: usize,
    pub bad_inputs: u64,
    pub ticks: u32,
    pub shots: u64,
    pub honest: usize,
}

struct Rig {
    net: MemoryNetwork,
    game: GameServer,
    honest: Vec<NetSession>,
    attackers: Vec<Client>,
    now: Instant,
    next_port: u16,
    /// An attacker was a player at some point (then it may shoot people: that is the game).
    attacker_joined: bool,
    reached: Reached,
}

impl Rig {
    fn new() -> Self {
        let net = MemoryNetwork::new();
        let transport = Server::with_socket(
            Box::new(net.socket(SERVER_ADDR)),
            ServerConfig {
                max_clients: MAX_CLIENTS,
                ..ServerConfig::default()
            },
        );
        let mut game = GameServer::new(transport, crate::world());
        game.set_pickups(items());
        let mut rig = Self {
            net,
            game,
            honest: Vec::new(),
            attackers: Vec::new(),
            now: Instant::now(),
            next_port: 1000,
            attacker_joined: false,
            reached: Reached::default(),
        };
        rig.join_honest();
        for _ in 0..12 {
            rig.tick();
        }
        assert!(matches!(rig.honest[0].status(), NetStatus::Playing(_)));
        for _ in 0..2 {
            let c = rig.attacker();
            rig.attackers.push(c);
        }
        for _ in 0..3 {
            rig.tick();
        }
        assert_eq!(rig.game.num_pending(), 2, "both attackers got a welcome");
        rig
    }

    fn addr(&mut self) -> SocketAddr {
        self.next_port += 1;
        SocketAddr::from(([10, 0, 0, 9], self.next_port))
    }

    fn attacker(&mut self) -> Client {
        let addr = self.addr();
        Client::with_socket(
            Box::new(self.net.socket(addr)),
            SERVER_ADDR,
            ClientConfig::default(),
        )
    }

    fn join_honest(&mut self) {
        let addr = self.addr();
        let mut s =
            NetSession::with_socket(Box::new(self.net.socket(addr)), SERVER_ADDR, crate::world());
        s.set_pickups(items());
        self.honest.push(s);
        self.reached.honest = self.honest.len();
    }

    /// One server tick. Honest clients first: what attackers sent since the last tick is
    /// already in the server's inbox, ahead of it.
    fn tick(&mut self) {
        self.now += TICK;
        for c in &mut self.honest {
            c.frame(self.now, TICK.as_secs_f32(), &mut |tick, _| PlayerInput {
                look_delta: lg_math::Vec2::ZERO,
                ..input(tick, 0)
            });
        }
        for c in &mut self.attackers {
            c.update(self.now);
            while c.receive().is_some() {}
            c.flush(self.now);
        }
        self.game.tick(self.now);
        self.reached.ticks += 1;
        self.check();
    }

    fn check(&mut self) {
        let playing = self.game.num_players();
        self.reached.players = self.reached.players.max(playing);
        // Honest clients the server counts as players are at most the ones we started.
        let honest = self.honest.len();
        self.attacker_joined |= playing > honest;
        let rep = self.game.replication();
        for id in rep.client_ids() {
            let s = rep.state(id).expect("listed");
            assert!(
                s.position.is_finite() && s.velocity.is_finite(),
                "{id}: {s:?}"
            );
            assert!(s.yaw.is_finite() && s.pitch.is_finite(), "{id}: {s:?}");
            assert!(
                self.game.combat().fighter(id).is_some(),
                "{id} has no fighter"
            );
        }
        for (i, c) in self.honest.iter().enumerate() {
            assert_eq!(c.bad_snapshots(), 0, "honest client {i} got a bad snapshot");
            assert!(
                !matches!(c.status(), NetStatus::Disconnected(_) | NetStatus::Rejected),
                "honest client {i} was thrown out: {:?}",
                c.status()
            );
        }
    }

    fn send(&mut self, who: usize, channel: Channel, bytes: &[u8]) {
        let c = &mut self.attackers[who];
        let _ = c.send(channel, bytes); // too large or not connected: nothing to send
        c.flush(self.now);
    }
}

/// Run one input.
///
/// # Panics
/// If an honest player is disturbed (or the server panics itself).
pub fn run(data: &[u8]) -> Reached {
    let mut rig = Rig::new();
    let first = rig.honest[0].player_id().expect("playing");
    let start = *rig.game.replication().state(first).expect("playing");

    for frame in frames(data).take(MAX_OPS) {
        let Some((&code, args)) = frame.split_first() else {
            continue;
        };
        let who = usize::from(code & op::SECOND_ATTACKER != 0);
        match (code & 15) % op::COUNT {
            op::RELIABLE => rig.send(who, Channel::Reliable, args),
            op::UNRELIABLE => rig.send(who, Channel::Unreliable, args),
            op::READY => {
                let content_hash = rig.game.welcome().content_hash();
                rig.send(
                    who,
                    Channel::Reliable,
                    &Hello::Ready { content_hash }.encode(),
                );
            }
            op::INPUT => {
                let [lead, back, raw @ ..] = args else {
                    continue;
                };
                let now = rig.game.current_tick().0;
                let newest = now.wrapping_add_signed(i32::from(*lead as i8));
                let inputs: Vec<PlayerInput> = raw
                    .as_chunks::<{ PlayerInput::ENCODED_LEN - 4 }>()
                    .0
                    .iter()
                    .take(MAX_INPUTS_PER_MESSAGE)
                    .filter_map(|b| {
                        let bytes = [&newest.to_le_bytes(), b.as_slice()].concat();
                        PlayerInput::from_bytes(&bytes).ok()
                    })
                    .collect();
                let ack = Tick(now.wrapping_sub(u32::from(*back)));
                let msg = InputMessage::new(&inputs, Some(ack)).encode();
                rig.send(who, Channel::Unreliable, &msg);
            }
            op::TICKS => {
                let count = args.first().map_or(1, |c| 1 + c % 32);
                for _ in 0..count {
                    rig.tick();
                }
            }
            op::RECONNECT => {
                if !args.is_empty() {
                    rig.send(who, Channel::Reliable, args);
                }
                let now = rig.now;
                rig.attackers[who].disconnect(now);
                rig.attackers[who] = rig.attacker();
            }
            _ => {
                if rig.honest.len() < MAX_HONEST {
                    rig.join_honest();
                }
            }
        }
    }

    // Everyone honest gets to play, whatever happened before.
    for _ in 0..40 {
        rig.tick();
    }
    for (i, c) in rig.honest.iter().enumerate() {
        assert!(
            matches!(c.status(), NetStatus::Playing(_)),
            "honest client {i} is {:?}",
            c.status()
        );
    }
    if !rig.attacker_joined {
        let now = rig.game.replication().state(first).expect("still playing");
        assert_eq!(*now, start, "a client that never joined moved a player");
        assert_eq!(rig.honest[0].replication().stats().corrections, 0);
    }
    let _ = rig.game.reports();
    // Silence: the attackers' connections time out, the server cleans up after them.
    rig.attackers.clear();
    rig.now += Duration::from_secs(60);
    rig.game.tick(rig.now);
    assert_eq!(
        rig.game.num_players() + rig.game.num_pending(),
        0,
        "left-over players"
    );

    rig.reached.bad_inputs = rig.game.bad_inputs();
    rig.reached.shots = rig.game.combat_stats().hitscan_shots;
    rig.reached
}
