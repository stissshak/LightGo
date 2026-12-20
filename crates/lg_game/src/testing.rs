//! A whole online match in one process, for testing game rules: the real [`GameServer`]
//! and real [`NetSession`] clients over the transport's in-memory network, on a fake
//! clock (1 ms steps: a simulated minute runs in about a second, and every run is
//! identical). Used by the engine's own tests and usable by game projects:
//!
//! ```
//! use std::time::Duration;
//! use lg_game::testing::{Brain, TestMatch};
//!
//! let mut m = TestMatch::new(2, |_server| {});
//! let mut brains: Vec<Box<dyn Brain>> = vec![Box::new(lg_game::testing::Idle), Box::new(lg_game::testing::Idle)];
//! assert!(m.run_until(Duration::from_secs(3), &mut brains, |m| m.all_playing()));
//! ```
//!
//! The link has a fixed 20 ms latency each way and no loss, so tests are about rules,
//! not about the network (`tests/online.rs` covers bad links).

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use lg_core::Tick;
use lg_engine::{AabbWorld, PlayerInput};
use lg_net::transport::{
    LinkConditions, MemoryNetwork, Server, ServerConfig, SimConfig, SimulatedSocket, Socket,
};

use crate::{AimBot, GameServer, MAX_PLAYERS, NetSession, NetStatus};

const SERVER_ADDR: ([u8; 4], u16) = ([10, 0, 0, 1], 27015);
const STEP: Duration = Duration::from_millis(1);
const TICK: Duration = Duration::from_micros(15_625);
/// Client frame length (~144 Hz: frames are deliberately not ticks).
const FRAME: Duration = Duration::from_micros(6_944);

/// What a test player does each frame.
pub trait Brain {
    /// Look at the session before the frame (an aim bot picks its target here).
    fn plan(&mut self, _session: &NetSession) {}
    /// The input for `tick`.
    fn input(&mut self, tick: Tick) -> PlayerInput;
}

/// Stands still.
#[derive(Debug, Clone, Copy, Default)]
pub struct Idle;

impl Brain for Idle {
    fn input(&mut self, _tick: Tick) -> PlayerInput {
        PlayerInput::default()
    }
}

impl Brain for AimBot {
    fn plan(&mut self, session: &NetSession) {
        AimBot::plan(self, session);
    }
    fn input(&mut self, tick: Tick) -> PlayerInput {
        AimBot::input(self, tick)
    }
}

/// Any `FnMut(Tick) -> PlayerInput` is a brain.
impl<F: FnMut(Tick) -> PlayerInput> Brain for F {
    fn input(&mut self, tick: Tick) -> PlayerInput {
        self(tick)
    }
}

/// See the module docs.
pub struct TestMatch {
    pub server: GameServer,
    pub clients: Vec<NetSession>,
    net: MemoryNetwork,
    world: AabbWorld,
    t0: Instant,
    now: Instant,
    next_tick: Instant,
    next_frame: Instant,
    last_frame: Instant,
}

impl TestMatch {
    /// `players` clients on the `lg_engine::demo::box_room` level. `setup` configures the
    /// server before anyone connects (plugins, weapons, loadout).
    pub fn new(players: usize, setup: impl FnOnce(&mut GameServer)) -> Self {
        Self::on_level(lg_engine::demo::box_room(), players, setup)
    }

    /// Like [`TestMatch::new`] on another level.
    pub fn on_level(world: AabbWorld, players: usize, setup: impl FnOnce(&mut GameServer)) -> Self {
        let net = MemoryNetwork::new();
        let sim = SimConfig::symmetric(
            LinkConditions {
                latency: Duration::from_millis(20),
                ..LinkConditions::default()
            },
            1,
        );
        let transport = Server::with_socket(
            Box::new(SimulatedSocket::new(
                net.socket(SocketAddr::from(SERVER_ADDR)),
                sim,
            )),
            ServerConfig {
                max_clients: MAX_PLAYERS,
                ..ServerConfig::default()
            },
        );
        let mut server = GameServer::new(transport, world.clone());
        setup(&mut server);
        let t0 = Instant::now();
        let mut m = Self {
            server,
            clients: Vec::new(),
            net,
            world,
            t0,
            now: t0,
            next_tick: t0,
            next_frame: t0,
            last_frame: t0,
        };
        for _ in 0..players {
            m.add_client(|_| {});
        }
        m
    }

    /// Connect one more client; `setup` configures its session first.
    pub fn add_client(&mut self, setup: impl FnOnce(&mut NetSession)) -> usize {
        let i = self.clients.len();
        let addr = SocketAddr::from(([10, 0, 1, 2 + i as u8], 40_000));
        let socket: Box<dyn Socket> = Box::new(self.net.socket(addr));
        let mut s =
            NetSession::with_socket(socket, SocketAddr::from(SERVER_ADDR), self.world.clone());
        setup(&mut s);
        self.clients.push(s);
        i
    }

    /// Simulated time since the start.
    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.now - self.t0
    }

    /// Every client is playing (welcome accepted, own player in a snapshot).
    #[must_use]
    pub fn all_playing(&self) -> bool {
        self.clients
            .iter()
            .all(|c| matches!(c.status(), NetStatus::Playing(_)))
    }

    /// Player id of client `i` once connected.
    #[must_use]
    pub fn player_id(&self, i: usize) -> Option<u32> {
        self.clients[i].player_id()
    }

    /// Advance 1 ms: a server tick and client frames when due.
    pub fn step(&mut self, brains: &mut [Box<dyn Brain>]) {
        self.now += STEP;
        if self.now >= self.next_tick {
            self.server.tick(self.now);
            self.next_tick += TICK;
        }
        if self.now >= self.next_frame {
            let dt = (self.now - self.last_frame).as_secs_f32();
            self.last_frame = self.now;
            self.next_frame += FRAME;
            for (c, b) in self.clients.iter_mut().zip(brains.iter_mut()) {
                b.plan(c);
                c.frame(self.now, dt, &mut |tick, _| b.input(tick));
            }
        }
    }

    /// Run for `time` of simulated time.
    pub fn run(&mut self, time: Duration, brains: &mut [Box<dyn Brain>]) {
        let end = self.now + time;
        while self.now < end {
            self.step(brains);
        }
    }

    /// Run until `done` (checked every server tick) or `max` passed; returns `done`.
    pub fn run_until(
        &mut self,
        max: Duration,
        brains: &mut [Box<dyn Brain>],
        mut done: impl FnMut(&Self) -> bool,
    ) -> bool {
        let end = self.now + max;
        while self.now < end {
            let tick = self.server.current_tick();
            self.step(brains);
            if self.server.current_tick() != tick && done(self) {
                return true;
            }
        }
        done(self)
    }
}
