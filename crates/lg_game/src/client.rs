//! The networked client's frame: the glue between the UDP transport
//! ([`lg_net::transport::Client`]) and game replication ([`ClientReplication`]).
//!
//! Used by the windowed client (`apps/client`, keyboard + mouse input), the headless test
//! bot (`apps/server/examples/bot_client.rs`, scripted input) and the integration test.
//! They differ only in where each tick's [`PlayerInput`] comes from, so that is a callback.
//!
//! # One frame, in order
//!
//! 0. (Once, right after connecting.) The server's **welcome** arrives on the reliable
//!    channel: its weapon table, movement tuning, loadout and replicated component table
//!    (`lg_net::replication::welcome`). We check it (hash, every component type known
//!    here), switch our prediction to exactly those rules, and answer `Hello::Ready`;
//!    only then does the server let our player join. If we can't play by those rules we
//!    answer `Hello::Reject` and disconnect ([`NetStatus::Rejected`]).
//! 1. `transport.update(now)`: read datagrams, finish the handshake, notice timeouts.
//! 2. `set_rtt`: the clock needs the round-trip time to know how far ahead of the server
//!    we must run (our input for tick `t` must reach the server *before* it simulates `t`).
//! 3. `advance(frame_dt)`: let the frame's time pass on the clock.
//! 4. Snapshots -> `receive_snapshot`: remote players get new interpolation samples, our
//!    own predicted state is checked against the server's (and corrected if needed), and
//!    the clock re-measures where the server is.
//! 5. `advance(0)`: how many ticks to predict now (usually 0, 1 or 2; the clock speeds up
//!    or slows down a few percent to stay on target). For each: sample input, `predict`
//!    (move our player immediately, no waiting for the server), send the input message
//!    (unreliable: it carries the last 8 inputs, so a lost packet is covered by the next).
//! 6. `transport.flush(now)`.
//!
//! Why advance the clock *before* reading the snapshots (3 before 4)? A snapshot that we
//! read now says "the server was at tick s about RTT/2 ago", measured at *now*. If we
//! applied it first and then added the frame time, the frame time would be counted twice.
//! For a normal 8 ms frame that's half a tick of error the clock smooths away, but after a
//! hitch (window resize, screenshot: measured 317 ms) it put the clock 20 ticks ahead of
//! the server and the client then froze for ~0.3 s waiting for the server to catch up.
//!
//! Combat (milestone 6) hooks in at two points: every newly *applied* snapshot updates
//! [`ClientCombat`] (own health/weapon reconciliation, events, rocket matching), and every
//! freshly predicted tick steps the predicted weapon (and makes our tracer or rocket right
//! away). Before predicting a tick we also stamp the input with `view_age` (how far in the
//! past remote players are drawn right now: the server's lag compensation needs it) and,
//! while dead, strip it down to mouse look exactly like the server does.
//!
//! Note the simulation is driven by the *replication clock*, not by `lg_engine::App`'s
//! `FixedClock`: online, which tick to simulate is decided by where the server is, not by
//! how much local time has passed.

use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use std::sync::Arc;

use lg_core::Tick;
use lg_ecs::World;
use lg_engine::combat::WeaponTable;
use lg_engine::{AabbWorld, MoveConfig, PlayerInput};
use lg_math::Vec3;
use lg_net::replication::{
    self, ClientReplication, Hello, MSG_WELCOME, ReliableMessage, RemoteView, SnapshotEvent,
    Welcome, WelcomeAssembler,
};
use lg_net::transport::{
    self, Channel, Client, ClientEvent, ClientId, ClientState, ConnectionStats, DisconnectReason,
    SimConfig, Socket,
};
use lg_reflect::ReplicaRegistry;

use crate::client_combat::{
    ClientCombat, ClientCombatStats, ExplosionView, ProjectileView, Tracer,
};
use crate::hud::CombatHud;
use crate::replicate::ClientReplicator;
use crate::rules::Scoreboard;
use crate::{TICK_RATE_HZ, move_config};

/// Where the connection is, for the window title and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetStatus {
    Connecting,
    /// Connected, but not playing yet: waiting for the welcome, or for the first
    /// snapshot with our player (nothing to predict from).
    Joining(ClientId),
    /// We could not accept the server's rules (see [`NetSession::rejected`]) and left.
    Rejected,
    /// Connected and predicting our player.
    Playing(ClientId),
    Disconnected(DisconnectReason),
}

/// Where to put the camera for the local player.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OwnView {
    /// Eye position (world space).
    pub eye: Vec3,
    /// Radians; 0 looks down -Z, positive turns left.
    pub yaw: f32,
    /// Radians; positive looks up.
    pub pitch: f32,
}

/// Client transport + replication + collision for one connection to a server.
pub struct NetSession {
    transport: Client,
    replication: ClientReplication,
    /// Must be built exactly like the server's (`collision_from_scene` of the same level),
    /// otherwise prediction disagrees with the server at every wall.
    world: AabbWorld,
    /// Snapshots that failed to decode (corrupt, or delta against a baseline we lost).
    bad_snapshots: u64,
    /// Ticks predicted since the session started.
    predicted_ticks: u64,
    /// Last status we logged, so changes are logged once.
    logged_status: NetStatus,
    rtt_filter: RttFilter,
    combat: ClientCombat,
    /// `now` of the latest frame (for effect ages).
    last_now: Option<Instant>,
    /// Welcome parts received so far.
    assembler: WelcomeAssembler,
    /// The accepted welcome and its content hash.
    welcome: Option<(Welcome, u64)>,
    /// Why we refused the server's welcome.
    rejected: Option<String>,
    /// Our replicated component types (checked against the welcome's table).
    registry: ReplicaRegistry,
    /// Mirror of the server's replicated entities (after the welcome).
    replicator: Option<ClientReplicator>,
    /// The level's volumes (kept to rebuild the prediction with the welcome's rules).
    volumes: lg_engine::GameplayVolumes,
}

/// The clock gets the *lowest* RTT of the last [`RttFilter::WINDOW`], not the latest.
///
/// Why: an RTT sample is "ack processed" minus "packet sent", and we only process packets
/// once per frame. After a frame hitch (window resize, a screenshot: 300 ms) every ack
/// that waited in the socket looks 300 ms slower, and the transport's smoothed RTT jumps
/// from ~90 to ~220 ms for a while. The network didn't change; our reading did. Delays
/// only ever make samples *too high*, never too low, so the minimum over a short window
/// is a robust estimate (NTP-style clock sync uses the same trick). A real, lasting RTT
/// increase is adopted once it has lasted the whole window (and the server's input-slack
/// feedback covers the gap meanwhile).
#[derive(Debug, Default)]
struct RttFilter {
    samples: VecDeque<(Instant, Duration)>,
}

impl RttFilter {
    const WINDOW: Duration = Duration::from_secs(2);

    fn push(&mut self, now: Instant, rtt: Duration) -> Duration {
        if !rtt.is_zero() {
            self.samples.push_back((now, rtt));
        }
        while self
            .samples
            .front()
            .is_some_and(|&(t, _)| now.saturating_duration_since(t) > Self::WINDOW)
        {
            self.samples.pop_front();
        }
        self.samples
            .iter()
            .map(|&(_, r)| r)
            .min()
            .unwrap_or(Duration::ZERO)
    }
}

impl NetSession {
    /// Open a UDP socket and start connecting to `server` (the handshake runs during the
    /// next frames). `sim` wraps the socket in the network simulator (`LIGHTGO_NETSIM`).
    ///
    /// # Errors
    /// If no local UDP socket can be opened.
    pub fn connect(
        server: SocketAddr,
        sim: Option<SimConfig>,
        world: AabbWorld,
    ) -> io::Result<Self> {
        let cfg = transport::ClientConfig {
            sim,
            ..transport::ClientConfig::default()
        };
        Ok(Self::with_transport(Client::connect(server, cfg)?, world))
    }

    /// Like [`NetSession::connect`] over any [`Socket`] (tests use an in-memory network).
    #[must_use]
    pub fn with_socket(socket: Box<dyn Socket>, server: SocketAddr, world: AabbWorld) -> Self {
        let transport = Client::with_socket(socket, server, transport::ClientConfig::default());
        Self::with_transport(transport, world)
    }

    fn with_transport(transport: Client, world: AabbWorld) -> Self {
        let replication = ClientReplication::new(
            replication::ClientConfig {
                tick_hz: TICK_RATE_HZ,
                ..replication::ClientConfig::default()
            },
            move_config(),
        );
        Self {
            transport,
            replication,
            world,
            bad_snapshots: 0,
            predicted_ticks: 0,
            logged_status: NetStatus::Connecting,
            rtt_filter: RttFilter::default(),
            combat: ClientCombat::new(move_config(), TICK_RATE_HZ),
            last_now: None,
            assembler: WelcomeAssembler::default(),
            welcome: None,
            rejected: None,
            registry: crate::project::replica_registry(),
            replicator: None,
            volumes: lg_engine::GameplayVolumes::default(),
        }
    }

    /// Our replicated component types (default: the installed game's). Set before
    /// connecting completes (tests use it to play a client of another "game").
    pub fn set_replica_registry(&mut self, registry: ReplicaRegistry) {
        self.registry = registry;
    }

    /// The welcome arrived: check it, adopt its rules, answer.
    fn on_welcome(&mut self, welcome: Welcome, hash: u64) {
        let replicator =
            match ClientReplicator::from_welcome(self.registry.clone(), &welcome.components) {
                Ok(r) => r,
                Err(reason) => return self.reject(reason),
            };
        if welcome.tick_hz != TICK_RATE_HZ {
            return self.reject(format!(
                "server runs at {} Hz, this client at {TICK_RATE_HZ}",
                welcome.tick_hz
            ));
        }
        if welcome.game != crate::project::name() {
            log::warn!(
                "Server plays {:?}, this client is {:?}: using the server's rules",
                welcome.game,
                crate::project::name()
            );
        }
        // No snapshot has arrived yet (the server sends them only after our Ready), so
        // the prediction can simply start over with the server's movement tuning.
        self.replication = ClientReplication::new(
            replication::ClientConfig {
                tick_hz: TICK_RATE_HZ,
                ..replication::ClientConfig::default()
            },
            welcome.movement,
        );
        self.replication.set_volumes(self.volumes.clone());
        self.combat.set_move_config(welcome.movement);
        self.combat.set_weapons(Arc::new(welcome.weapons.clone()));
        self.combat.set_loadout(welcome.loadout);
        self.replicator = Some(replicator);
        log::info!(
            "Welcome from {:?}: {} weapon(s), {} replicated component type(s), rules {hash:#018x}",
            welcome.game,
            welcome.weapons.len(),
            welcome.components.len()
        );
        self.welcome = Some((welcome, hash));
        let msg = Hello::Ready { content_hash: hash }.encode();
        if let Err(e) = self.transport.send(Channel::Reliable, &msg) {
            log::warn!("Hello not sent: {e}");
        }
    }

    fn reject(&mut self, reason: String) {
        log::error!("Cannot play on this server: {reason}");
        let msg = Hello::Reject {
            reason: reason.clone(),
        }
        .encode();
        let _ = self.transport.send(Channel::Reliable, &msg);
        self.rejected = Some(reason);
        if let Some(now) = self.last_now {
            // Flush first so the Reject goes out before the Disconnect.
            self.transport.flush(now);
            self.transport.disconnect(now);
        }
    }

    /// Why we refused the server's rules, if we did.
    #[must_use]
    pub fn rejected(&self) -> Option<&str> {
        self.rejected.as_deref()
    }

    /// The server's welcome (its rules), once accepted.
    #[must_use]
    pub fn welcome(&self) -> Option<&Welcome> {
        self.welcome.as_ref().map(|(w, _)| w)
    }

    /// The weapon table we predict with (the server's after the welcome).
    #[must_use]
    pub fn weapons(&self) -> &Arc<WeaponTable> {
        self.combat.weapons()
    }

    /// The movement tuning we predict with (the server's after the welcome).
    #[must_use]
    pub fn move_config(&self) -> MoveConfig {
        self.welcome
            .as_ref()
            .map_or_else(move_config, |(w, _)| w.movement)
    }

    /// The server's replicated entities as of the newest snapshot (empty world before
    /// the welcome).
    #[must_use]
    pub fn replicated(&self) -> Option<&World> {
        self.replicator.as_ref().map(ClientReplicator::world)
    }

    /// The replication mirror (counters, player lookups).
    #[must_use]
    pub fn replicator(&self) -> Option<&ClientReplicator> {
        self.replicator.as_ref()
    }

    /// The scoreboard from the replicated match state and scores.
    #[must_use]
    pub fn scoreboard(&self) -> Scoreboard {
        self.replicated()
            .map(Scoreboard::from_world)
            .unwrap_or_default()
    }

    /// Our player id once connected.
    #[must_use]
    pub fn player_id(&self) -> Option<u32> {
        self.transport.client_id().map(|id| u32::from(id.0))
    }

    /// Replace the level collision used for prediction (hot reload of the level file).
    /// Must match the server's (it reloads the same file), or prediction disagrees.
    pub fn set_level(&mut self, world: AabbWorld) {
        self.world = world;
    }

    /// Use the level's gameplay volumes for prediction. Must be the server's (both sides
    /// call [`crate::level_simulation`] on the same level file), or every jump pad use is
    /// a misprediction.
    pub fn set_volumes(&mut self, volumes: lg_engine::GameplayVolumes) {
        self.volumes = volumes.clone();
        self.replication.set_volumes(volumes);
    }

    /// Use the level's pickup items ([`crate::level_pickups`], same file as the server),
    /// so item indices in snapshots and events map to positions and kinds.
    pub fn set_pickups(&mut self, items: lg_engine::PickupItems) {
        self.combat.set_pickups(items);
    }

    /// The level's pickup items with their availability from the newest snapshot
    /// (`true` = on the floor). Not predicted: an item disappears when the server says
    /// someone took it (see `docs/learn/16`, "Pickups"). Before the first snapshot every
    /// item shows as available.
    #[must_use]
    pub fn pickups(&self) -> Vec<(lg_engine::PickupItem, bool)> {
        let states = self.replication.newest_snapshot().map(|s| s.items);
        self.combat
            .pickup_items()
            .items
            .iter()
            .enumerate()
            .map(|(i, it)| (*it, states.is_none_or(|s| s.available(i))))
            .collect()
    }

    /// Run one rendered frame (see the module docs). `input(tick, ticks_left)` must return
    /// the input for `tick`; `ticks_left` counts the ticks this frame still predicts,
    /// including this one (what [`lg_engine::InputMapper::next_tick`] wants, to split mouse
    /// movement evenly). Returns how many ticks were predicted.
    pub fn frame(
        &mut self,
        now: Instant,
        frame_dt: f32,
        input: &mut dyn FnMut(Tick, u32) -> PlayerInput,
    ) -> u32 {
        // 1. Network in (the packets, not their meaning yet).
        let net_in = lg_profile::zone!("net: receive + snapshots");
        self.last_now = Some(now);
        self.transport.update(now);
        if self.transport.is_connected() {
            // 2 + 3. RTT (reads 0 until the transport's first sample), then elapsed time.
            self.set_rtt_from_transport(now);
            self.replication.advance(frame_dt);
        }
        // 4. Snapshots.
        self.handle_events(now);
        lg_profile::end(net_in);
        let predict_zone = lg_profile::zone!("net: predict + send inputs");

        let mut predicted = 0;
        // Inputs only once we play by the server's rules (it ignores them before).
        let connected = self.transport.is_connected() && self.welcome.is_some();
        if connected && self.replication.prediction().is_none() {
            // Joining: nothing to predict yet, but send an (empty) input message every
            // frame. Its ack gives the transport its first RTT sample quickly (the clock
            // needs the RTT to know how far ahead of the server to run: see
            // `ClockSync::set_rtt`), and it tells the server which snapshot we have (the
            // delta baseline).
            self.send_inputs();
        }
        if connected {
            // 5. Predict and send. `advance(0.0)` moves no time, it just asks "how many
            // ticks are due now?" with this frame's snapshots taken into account.
            let ticks = self.replication.advance(0.0);
            // `RUST_LOG=lg_game::client=trace` shows the clock every frame.
            let clock = self.replication.clock();
            log::trace!(
                "clock: dt {:.1} ms | rtt {:.2} ticks | server est {:?} | target {:?} | client {:?} | scale {:.3} | predict {ticks}",
                frame_dt * 1000.0,
                clock.rtt_ticks(),
                clock.server_tick_estimate(),
                clock.target_client_tick(),
                clock.client_time(),
                clock.time_scale(),
            );
            for i in 0..ticks {
                // `advance > 0` implies prediction is running, so `current_tick` is Some.
                let Some(tick) = self.replication.current_tick().map(Tick::next) else {
                    break;
                };
                let mut tick_input = input(tick, ticks - i);
                if self.combat.frozen_at(tick) {
                    tick_input = tick_input.without_actions();
                }
                tick_input.view_age = self.view_age(tick);
                let Some(used) = self.replication.predict(tick_input, &self.world) else {
                    break;
                };
                if let Some(state) = self.replication.own_state() {
                    let remotes = self.replication.remote_players();
                    self.combat
                        .on_predicted(tick, &used, &state, &self.world, &remotes, now);
                }
                self.send_inputs();
                predicted += 1;
            }
        }
        self.predicted_ticks += u64::from(predicted);
        let remotes = self.replication.remote_players();
        self.combat.update_effects(
            self.replication.clock().render_tick(),
            &remotes,
            &self.world,
            now,
        );

        lg_profile::end(predict_zone);

        // 6. Network out.
        let _zone = lg_profile::zone!("net: send");
        self.transport.flush(now);
        predicted
    }

    /// `view_age` for an input of `tick`: how many quarter ticks before `tick` the remote
    /// players are drawn right now (see `PlayerInput::view_age` and `lagcomp`).
    fn view_age(&self, tick: Tick) -> u8 {
        self.replication.clock().render_tick().map_or(0, |r| {
            ((f64::from(tick.0) - r) * 4.0).round().clamp(0.0, 255.0) as u8
        })
    }

    /// Step 4: hand received snapshots to replication, reliable messages to combat.
    fn handle_events(&mut self, now: Instant) {
        while let Some(event) = self.transport.receive() {
            match event {
                ClientEvent::Connected(id) => self.combat.set_me(u32::from(id.0)),
                ClientEvent::Disconnected(_) => {}
                ClientEvent::Message(Channel::Unreliable, bytes) => {
                    self.apply_snapshot(&bytes, now);
                }
                ClientEvent::Message(Channel::Reliable, bytes)
                    if bytes.first() == Some(&MSG_WELCOME) =>
                {
                    if self.welcome.is_some() || self.rejected.is_some() {
                        continue; // a second welcome: ignore
                    }
                    match self.assembler.push(&bytes) {
                        Ok(Some((welcome, hash))) => self.on_welcome(welcome, hash),
                        Ok(None) => {}
                        Err(e) => self.reject(e.to_string()),
                    }
                }
                ClientEvent::Message(Channel::Reliable, bytes) => {
                    match ReliableMessage::decode(&bytes) {
                        Ok(msg) => self.combat.on_reliable(&msg, now),
                        Err(e) => log::debug!("Bad reliable message: {e}"),
                    }
                }
            }
        }
        self.log_status_change();
    }

    fn apply_snapshot(&mut self, bytes: &[u8], now: Instant) {
        if self.welcome.is_none() {
            return; // the server only sends snapshots after our Ready
        }
        match self.replication.receive_snapshot(bytes, &self.world) {
            Ok(SnapshotEvent::Applied { tick, .. }) => {
                if let (Some(rep), Some(snap)) =
                    (self.replicator.as_mut(), self.replication.snapshot(tick))
                {
                    rep.apply(&snap.replicated);
                }
                let freeze = self
                    .replication
                    .snapshot(tick)
                    .and_then(|snap| self.combat.on_snapshot(snap, now));
                if let Some((from, to)) = freeze {
                    // We died: the server freezes our inputs from the next tick to the
                    // respawn. Rewrite our stored predictions the same way, so the next
                    // replay matches (one correction per death, not one per snapshot).
                    self.replication.map_predicted_inputs(|t, input| {
                        if t >= from && t < to {
                            *input = input.without_actions();
                        }
                    });
                }
            }
            Ok(_) => {}
            Err(e) => {
                // A delta against a snapshot we never got, or garbage: drop it. The server
                // keeps encoding against the last snapshot we *acked*, so the next one
                // decodes again.
                self.bad_snapshots += 1;
                log::debug!("Dropped snapshot: {e}");
            }
        }
    }

    fn set_rtt_from_transport(&mut self, now: Instant) {
        if let Some(stats) = self.transport.stats() {
            let rtt = self.rtt_filter.push(now, stats.rtt);
            self.replication.set_rtt(rtt.as_secs_f32());
        }
    }

    /// Send the newest inputs again without predicting a new tick. Only the headless bot
    /// and the tests use this (to make sure the last inputs arrive before they stop); the
    /// server keeps the first copy of each tick's input and ignores repeats.
    pub fn send_inputs(&mut self) {
        let msg = self.replication.input_message();
        if let Err(e) = self.transport.send(Channel::Unreliable, &msg) {
            log::debug!("Input not sent: {e}");
        }
    }

    /// Network-only frame: keep the connection alive and receive snapshots, but predict
    /// nothing (used to let the server catch up at the end of a test).
    pub fn pump(&mut self, now: Instant) {
        self.transport.update(now);
        self.handle_events(now);
        self.transport.flush(now);
    }

    fn log_status_change(&mut self) {
        let status = self.status();
        if status == self.logged_status {
            return;
        }
        match status {
            NetStatus::Connecting => {}
            NetStatus::Joining(id) => log::info!(
                "Connected to {} as player {}",
                self.transport.server_addr(),
                id.0
            ),
            NetStatus::Playing(_) => log::info!(
                "In game: predicting from tick {}",
                self.replication.current_tick().map_or(0, |t| t.0)
            ),
            NetStatus::Rejected => {}
            NetStatus::Disconnected(why) => {
                log::warn!(
                    "Disconnected from {}: {why:?}",
                    self.transport.server_addr()
                );
            }
        }
        self.logged_status = status;
    }

    /// Tell the server we leave (best effort: Disconnect packets are not acked).
    pub fn disconnect(&mut self, now: Instant) {
        if self.transport.is_connected() {
            self.transport.disconnect(now);
            self.transport.flush(now);
        }
    }

    #[must_use]
    pub fn status(&self) -> NetStatus {
        if self.rejected.is_some() {
            return NetStatus::Rejected;
        }
        match self.transport.state() {
            ClientState::Connecting => NetStatus::Connecting,
            ClientState::Connected(id) if self.replication.prediction().is_some() => {
                NetStatus::Playing(id)
            }
            ClientState::Connected(id) => NetStatus::Joining(id),
            ClientState::Disconnected(why) => NetStatus::Disconnected(why),
        }
    }

    /// The camera for our own player, smoothed between the last two predicted ticks.
    ///
    /// Why interpolate? Ticks are 64 Hz but frames may be 144 Hz: drawing only the newest
    /// tick would move the camera in visible 15.6 ms steps. Like the offline game, we draw
    /// a blend between the previous and the newest tick (up to one tick of visual delay).
    /// The clock's fractional client time says how far we are between them. On top comes
    /// the decaying correction offset, so a reconciliation glides instead of snapping.
    #[must_use]
    pub fn own_view(&self) -> Option<OwnView> {
        let prediction = self.replication.prediction()?;
        let now_tick = prediction.current_tick();
        let current = prediction.current_state();
        let previous = Tick(now_tick.0.saturating_sub(1));
        let prev = prediction.state_at(previous).unwrap_or(current);
        // Across a teleport there is nothing to blend: draw the new place right away
        // (otherwise one frame shows the camera halfway, possibly inside a wall).
        let prev = if prev.teleport_seq == current.teleport_seq {
            prev
        } else {
            current
        };
        let alpha = self
            .replication
            .clock()
            .client_time()
            .map_or(1.0, |t| (t - f64::from(now_tick.0)).clamp(0.0, 1.0) as f32);
        let feet = prev.position.lerp(current.position, alpha) + prediction.error_offset();
        let eye_height = prev.eye_height + (current.eye_height - prev.eye_height) * alpha;
        Some(OwnView {
            eye: feet + Vec3::Y * eye_height,
            // Angles are not blended: the newest aim is what the player expects to see.
            yaw: current.yaw,
            pitch: current.pitch,
        })
    }

    /// Other players to draw this frame (interpolated in the past, see `lg_net` docs).
    #[must_use]
    pub fn remote_players(&self) -> Vec<RemoteView> {
        self.replication.remote_players()
    }

    /// HUD data for this frame (health, ammo, hit markers, kill feed, ...).
    #[must_use]
    pub fn hud(&self) -> CombatHud {
        let now = self.last_now.unwrap_or_else(Instant::now);
        self.combat
            .hud(now, self.replication.newest_snapshot_tick())
    }

    /// Projectiles to draw this frame (see `ClientCombat::projectiles`).
    #[must_use]
    pub fn projectiles(&self) -> Vec<ProjectileView> {
        let clock = self.replication.clock();
        self.combat.projectiles(
            self.replication.newest_snapshot(),
            clock.client_time(),
            clock.render_tick(),
            &self.world,
        )
    }

    /// Hitscan tracers to draw this frame (ours and others').
    #[must_use]
    pub fn tracers(&self) -> Vec<Tracer> {
        self.combat
            .tracers(self.last_now.unwrap_or_else(Instant::now))
    }

    /// Explosions to draw this frame.
    #[must_use]
    pub fn explosions(&self) -> Vec<ExplosionView> {
        self.combat
            .explosions(self.last_now.unwrap_or_else(Instant::now))
    }

    /// Sounds since the last call (shots, explosions, hits, ...): see
    /// [`GameSound`](crate::client_combat::GameSound).
    pub fn drain_sounds(&mut self) -> Vec<crate::client_combat::GameSound> {
        self.combat.drain_sounds()
    }

    #[must_use]
    pub fn combat(&self) -> &ClientCombat {
        &self.combat
    }

    #[must_use]
    pub fn combat_stats(&self) -> ClientCombatStats {
        self.combat.stats()
    }

    #[must_use]
    pub fn replication(&self) -> &ClientReplication {
        &self.replication
    }

    #[must_use]
    pub fn transport_stats(&self) -> Option<ConnectionStats> {
        self.transport.stats()
    }

    #[must_use]
    pub fn world(&self) -> &AabbWorld {
        &self.world
    }

    #[must_use]
    pub fn bad_snapshots(&self) -> u64 {
        self.bad_snapshots
    }

    #[must_use]
    pub fn predicted_ticks(&self) -> u64 {
        self.predicted_ticks
    }
}
