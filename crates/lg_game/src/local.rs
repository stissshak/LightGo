//! Local play: the dedicated server's rules running **in-process**.
//!
//! # Why host a whole server inside the client?
//!
//! Offline play used to be a separate, simpler simulation: you could walk and jump, but
//! nothing hurt, nothing died and pickups were only decoration. Writing the rules a second
//! time for offline play would mean two copies of combat, lag compensation, pickups and
//! respawn that slowly drift apart. Instead, [`LocalHost`] runs the *real*
//! [`GameServer`] and connects the local player with a *real* [`NetSession`], over
//! [`MemoryNetwork`], an in-memory "network" whose packets are just byte buffers in a
//! shared queue (no sockets, no latency, no loss). That is exactly what the integration
//! tests (`tests/online.rs`, `tests/pickups.rs`) already do, so offline play gets:
//!
//! - identical rules (same code path as online, by construction);
//! - the same HUD, kill feed and sounds (they come from `NetSession`);
//! - real bots: each demo bot is one more `NetSession` driven by [`AimBot`], so they can
//!   be shot and they shoot back, through the same lag compensation as humans.
//!
//! The cost is encoding/decoding a few small packets per tick (measured in the
//! `local_overhead` test: well under 0.1 ms per tick for a player and 4 bots in a release
//! build), which is negligible next to a rendered frame.
//!
//! # Time
//!
//! Gameplay never reads the wall clock. The host keeps a *virtual* clock: it starts at an
//! arbitrary [`Instant`] and only moves forward by the frame times we feed it
//! ([`LocalHost::advance`]). Pausing is simply "advance by zero"; single-stepping is
//! "advance by exactly one tick". The transport's timeouts also run on this clock, so a
//! long pause never disconnects anyone.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use lg_engine::{AabbWorld, GameplayVolumes, PickupItems};
use lg_net::transport::{MemoryNetwork, Server, ServerConfig, Socket};

use crate::{AimBot, BotConfig, GameServer, MAX_PLAYERS, NetSession, TICK_RATE_HZ};

/// Made-up addresses on the in-memory network (nothing is bound on the real machine).
const SERVER_ADDR: ([u8; 4], u16) = ([10, 0, 0, 1], 27015);

/// Longest frame we simulate in one go. After a long hitch (a breakpoint, a window drag)
/// we'd rather lose time than run hundreds of ticks at once.
const MAX_FRAME: Duration = Duration::from_millis(250);

/// One in-process bot: a client session plus the aim logic that plays it.
struct LocalBot {
    session: NetSession,
    brain: AimBot,
}

/// The authoritative server and the bots, living in this process. See the module docs.
///
/// The local player's own [`NetSession`] is returned separately by [`LocalHost::new`], so
/// the caller drives it exactly like an online session (the client reuses all of its
/// online HUD / effects / camera code that way).
pub struct LocalHost {
    server: GameServer,
    bots: Vec<LocalBot>,
    /// Virtual time "now" (see the module docs).
    now: Instant,
    /// When the server runs its next tick.
    next_tick: Instant,
    tick: Duration,
}

impl LocalHost {
    /// A server for the level (`world` = collision, `volumes` = jump pads/teleporters,
    /// `items` = pickups) with `bots` bot players, and the session of the local player.
    ///
    /// The local player's session connects first, so it gets slot 0 (spawn point 0).
    #[must_use]
    pub fn new(
        world: AabbWorld,
        volumes: GameplayVolumes,
        items: PickupItems,
        bots: u32,
    ) -> (Self, NetSession) {
        let net = MemoryNetwork::new();
        let server_addr = SocketAddr::from(SERVER_ADDR);
        let transport = Server::with_socket(
            Box::new(net.socket(server_addr)),
            ServerConfig {
                max_clients: MAX_PLAYERS,
                ..ServerConfig::default()
            },
        );
        let mut server = GameServer::new(transport, world.clone());
        server.set_volumes(volumes.clone());
        server.set_pickups(items.clone());

        // Every client must see the same level data as the server (as online, where both
        // sides load the same file).
        let make_session = |i: u8| {
            let addr = SocketAddr::from(([10, 0, 1, i], 40_000));
            let socket: Box<dyn Socket> = Box::new(net.socket(addr));
            let mut s = NetSession::with_socket(socket, server_addr, world.clone());
            s.set_volumes(volumes.clone());
            s.set_pickups(items.clone());
            s
        };
        let own = make_session(0);
        // Bots aim worse and turn slower than the test bot defaults, so a human can win.
        let bot_cfg = BotConfig {
            aim_error: 0.06,
            max_turn: 0.05,
            ..BotConfig::default()
        };
        let max_bots = u32::try_from(MAX_PLAYERS - 1).unwrap_or(u32::MAX);
        let bots = (0..bots.min(max_bots))
            .map(|i| LocalBot {
                // Addresses 1.. (the player has 0); u8 is enough for MAX_PLAYERS.
                session: make_session(u8::try_from(i + 1).unwrap_or(u8::MAX)),
                brain: AimBot::new(bot_cfg, 0x9E37_79B9_7F4A_7C15 ^ u64::from(i)),
            })
            .collect();
        let now = Instant::now();
        let host = Self {
            server,
            bots,
            now,
            next_tick: now,
            tick: Duration::from_nanos(1_000_000_000 / u64::from(TICK_RATE_HZ)),
        };
        (host, own)
    }

    /// Let `dt` of game time pass: run every server tick that falls due and one frame of
    /// every bot. Returns the virtual "now" to pass to the local player's
    /// `NetSession::frame` (call it right after, with the same `dt`).
    ///
    /// `dt == 0` (paused) runs nothing and keeps everyone frozen.
    pub fn advance(&mut self, dt: Duration) -> Instant {
        let dt = dt.min(MAX_FRAME);
        if dt.is_zero() {
            return self.now;
        }
        self.now += dt;
        while self.next_tick <= self.now {
            self.server.tick(self.next_tick);
            self.next_tick += self.tick;
        }
        let now = self.now;
        let secs = dt.as_secs_f32();
        // Bots join only after the local player did, so the player always gets slot 0
        // (the first spawn point), whatever the bot count.
        let player_joined = self.server.num_players() > 0;
        for bot in self.bots.iter_mut().filter(|_| player_joined) {
            // Look at the world as this bot's client draws it, then produce inputs.
            bot.brain.plan(&bot.session);
            let brain = &mut bot.brain;
            bot.session
                .frame(now, secs, &mut |tick, _left| brain.input(tick));
            // Bots have no ears: drop their sounds so the queue doesn't grow.
            drop(bot.session.drain_sounds());
        }
        now
    }

    /// One tick of game time (for single-stepping a paused game).
    #[must_use]
    pub fn tick_duration(&self) -> Duration {
        self.tick
    }

    /// The in-process server (tests, tools: health, kills, pickups).
    #[must_use]
    pub fn server(&self) -> &GameServer {
        &self.server
    }

    /// Mutable server (tests: hurt a player).
    pub fn server_mut(&mut self) -> &mut GameServer {
        &mut self.server
    }

    /// How many bots were created.
    #[must_use]
    pub fn num_bots(&self) -> usize {
        self.bots.len()
    }

    /// Say goodbye cleanly (the server forgets everyone right away).
    pub fn shutdown(&mut self, own: &mut NetSession) {
        own.disconnect(self.now);
        for bot in &mut self.bots {
            bot.session.disconnect(self.now);
        }
        self.server.shutdown(self.now);
    }
}
