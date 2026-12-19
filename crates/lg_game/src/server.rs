//! The dedicated server's tick: the glue between the UDP transport
//! ([`lg_net::transport::Server`]) and game replication ([`ServerReplication`]).
//!
//! The binary (`apps/server`) only decides *when* to call [`GameServer::tick`] (64 times a
//! second, on the wall clock); everything that happens *in* a tick lives here, so the
//! in-process integration test runs exactly the same code with a fake clock.
//!
//! # One tick, in order (and why this order)
//!
//! 1. `transport.update(now)`: read every datagram that arrived, run handshakes and
//!    timeouts. Acks for our earlier packets arrive here too.
//! 2. Acked snapshots -> `on_snapshot_acked`: "client X has snapshot N" makes N a valid
//!    delta baseline. Done *before* building this tick's snapshots so they can already use
//!    the newest baseline (smaller packets).
//! 3. Events: joins, leaves, and input messages (`receive_input` buffers them by tick).
//! 4. Combat, before movement: respawns due this tick (see [`crate::combat`]).
//! 5. `replication.tick()`: every player moves by exactly one input.
//! 6. Combat, after movement: weapons fire with the input just simulated, lag-compensated
//!    hitscan, rockets, damage, deaths, knockback. Kill feed / spawns go out on the
//!    reliable channel; hit markers and explosions ride in the snapshots. Then pickups
//!    ([`crate::pickups`]): alive players touching available items take them (lowest
//!    id wins a tie); the availability bitset and pickup events ride in the snapshots.
//! 7. One snapshot per client (it differs per client: own state + delta baseline).
//! 8. `transport.flush(now)`: put everything queued this tick on the wire *now*, not a
//!    tick later.

use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

use lg_core::Tick;
use lg_engine::{AabbWorld, MoveConfig};
use lg_net::replication::{self, ReliableMessage, ServerReplication};
use lg_net::transport::{Channel, ClientId, SendTicket, Server, ServerEvent};

use crate::combat::{Combat, CombatOutbox, CombatStats};
use crate::pickups::{PickupTaken, ServerPickups};
use crate::spawn::spawn_point;
use crate::{TICK_RATE_HZ, move_config};

/// Snapshot tickets remembered per client, waiting for an ack. Acks normally come back
/// within one RTT (~10 snapshots at 64 Hz and 150 ms); 128 covers 2 s.
const MAX_PENDING_TICKETS: usize = 128;

/// Per-client bookkeeping on top of what replication keeps.
#[derive(Debug, Default)]
struct ClientBook {
    /// (transport ticket, snapshot tick) of snapshots sent and not acked yet, oldest first.
    /// The transport tells us *which message* was acked; replication wants *which snapshot
    /// tick*: this is the translation table.
    pending: VecDeque<(SendTicket, Tick)>,
    /// Counter values at the previous [`GameServer::reports`], to print per-second rates.
    last_snapshot_bytes: u64,
    last_missed: u64,
}

/// One line of the once-per-second status log.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayerReport {
    pub id: ClientId,
    pub rtt_ms: f32,
    /// Packet loss in percent (from the transport's ack tracking).
    pub loss_percent: f32,
    /// Ticks simulated with a guessed (repeated) input since the previous report.
    pub missed_inputs: u64,
    /// Total missed inputs since joining.
    pub missed_total: u64,
    /// Snapshot payload bytes sent since the previous report (≈ bytes/s when called once
    /// per second).
    pub snapshot_bytes: u64,
    /// Largest snapshot sent to this player so far (bytes; the limit is 1174).
    pub max_snapshot_bytes: u64,
    pub health: u8,
    pub kills: u16,
    pub deaths: u16,
}

/// The authoritative game server: transport + replication + collision.
pub struct GameServer {
    transport: Server,
    replication: ServerReplication,
    world: AabbWorld,
    move_cfg: MoveConfig,
    books: BTreeMap<ClientId, ClientBook>,
    /// Input messages that failed to decode (garbage, or a different game version).
    bad_inputs: u64,
    combat: Combat,
    pickups: ServerPickups,
    /// Items taken on the last tick (tests, logs).
    last_pickups: Vec<PickupTaken>,
}

/// Replication identifies players by `u32`; the transport by slot number. We simply use
/// the slot number as the player id, which is also what clients see in snapshots (and use
/// to pick a player's color).
fn player_id(id: ClientId) -> replication::ClientId {
    u32::from(id.0)
}

impl GameServer {
    /// A server simulating `world` and talking through `transport` (a real UDP socket in
    /// the binary, an in-memory one in tests).
    #[must_use]
    pub fn new(transport: Server, world: AabbWorld) -> Self {
        let move_cfg = move_config();
        let replication = ServerReplication::new(
            replication::ServerConfig {
                tick_hz: TICK_RATE_HZ,
                ..replication::ServerConfig::default()
            },
            move_cfg,
        );
        Self {
            transport,
            replication,
            world,
            move_cfg,
            books: BTreeMap::new(),
            bad_inputs: 0,
            combat: Combat::new(move_cfg, TICK_RATE_HZ),
            pickups: ServerPickups::default(),
            last_pickups: Vec::new(),
        }
    }

    /// Run one simulation tick at wall/fake time `now`. Returns the tick just simulated.
    pub fn tick(&mut self, now: Instant) -> Tick {
        // Profiler zones (`lg_profile`): one per part of the tick, so a Tracy capture of
        // the server shows where a slow tick went. Free unless built with `profile`.
        let _tick_zone = lg_profile::zone!("server tick");
        // 1. Network in.
        let net_in = lg_profile::zone!("server: net receive");
        self.transport.update(now);

        // 2. Acks -> delta baselines.
        for (&id, book) in &mut self.books {
            // Newest acked snapshot tick among this batch. Only the newest matters:
            // replication ignores acks older than the baseline it already has.
            let mut newest: Option<Tick> = None;
            for ticket in self.transport.drain_acked(id) {
                if let Some(&(_, tick)) = book.pending.iter().find(|(t, _)| *t == ticket) {
                    newest = newest.max(Some(tick));
                }
                // Tickets only grow, so everything up to an acked one is either acked too
                // or (much more likely to stay) lost: forget them.
                while book.pending.front().is_some_and(|(t, _)| *t <= ticket) {
                    book.pending.pop_front();
                }
            }
            if let Some(tick) = newest {
                self.replication.on_snapshot_acked(player_id(id), tick);
            }
        }

        // 3. Joins, leaves, inputs.
        while let Some(event) = self.transport.receive() {
            match event {
                ServerEvent::Connected(id) => self.on_connected(id),
                ServerEvent::Disconnected(id, why) => {
                    log::info!("Player {} left ({why:?})", id.0);
                    self.replication.disconnect(player_id(id));
                    self.combat.remove_player(player_id(id));
                    self.books.remove(&id);
                }
                ServerEvent::Message(id, Channel::Unreliable, bytes) => {
                    // Inputs. A bad message is the sender's problem: count it and move on,
                    // never crash (bytes from the network are untrusted).
                    if let Err(e) = self.replication.receive_input(player_id(id), &bytes) {
                        self.bad_inputs += 1;
                        log::debug!("Player {}: bad input message: {e}", id.0);
                    }
                }
                ServerEvent::Message(id, Channel::Reliable, bytes) => {
                    // Clients send nothing reliable yet (chat: later).
                    log::debug!("Player {}: ignoring {} reliable bytes", id.0, bytes.len());
                }
            }
        }

        lg_profile::end(net_in);

        // 4 + 5 + 6. Simulate: respawns, movement, combat.
        let mut out = CombatOutbox::default();
        let next = self.replication.current_tick().next();
        let zone = lg_profile::zone!("server: combat before tick (respawns)");
        self.combat
            .before_tick(next, &mut self.replication, &self.world, &mut out);
        lg_profile::end(zone);
        let zone = lg_profile::zone!("server: movement");
        let tick = self.replication.tick(&self.world);
        lg_profile::end(zone);
        // Hits, lag compensation (rewinding the other players to what the shooter saw),
        // projectiles.
        let zone = lg_profile::zone!("server: combat + lag compensation");
        self.combat
            .after_tick(tick, &mut self.replication, &self.world, &mut out);
        lg_profile::end(zone);
        // 6b. Pickups, with everyone's position after this tick's movement.
        let pickups_zone = lg_profile::zone!("server: pickups + reliable messages");
        let players: Vec<(u32, lg_math::Vec3, bool)> = self
            .replication
            .client_ids()
            .filter_map(|id| {
                let s = self.replication.state(id)?;
                Some((id, s.position, s.crouched))
            })
            .collect();
        self.last_pickups = self.pickups.tick(
            tick,
            &players,
            &self.move_cfg,
            &mut self.combat,
            &mut self.replication,
        );
        for t in &self.last_pickups {
            log::info!(
                "Player {} took item {} ({})",
                t.player,
                t.item,
                t.kind.label()
            );
        }
        for msg in &out.reliable {
            self.log_reliable(msg);
            if let Err(e) = self.transport.send_to_all(Channel::Reliable, &msg.encode()) {
                log::warn!("Reliable message not sent: {e}");
            }
        }

        lg_profile::end(pickups_zone);

        // 7. Snapshots.
        if self.replication.is_snapshot_tick() {
            let _zone = lg_profile::zone!("server: build + send snapshots");
            for (&id, book) in &mut self.books {
                let Some((snap_tick, bytes)) = self.replication.build_snapshot(player_id(id))
                else {
                    continue;
                };
                match self.transport.send(id, Channel::Unreliable, &bytes) {
                    Ok(ticket) => {
                        book.pending.push_back((ticket, snap_tick));
                        if book.pending.len() > MAX_PENDING_TICKETS {
                            book.pending.pop_front();
                        }
                    }
                    Err(e) => log::warn!("Player {}: snapshot not sent: {e}", id.0),
                }
            }
        }

        // 8. Network out.
        let _zone = lg_profile::zone!("server: net send");
        self.transport.flush(now);
        tick
    }

    fn log_reliable(&self, msg: &ReliableMessage) {
        match *msg {
            ReliableMessage::Kill {
                killer,
                victim,
                weapon,
                headshot,
                ..
            } => log::info!(
                "Kill: player {killer} -> player {victim} ({}{})",
                lg_engine::combat::WEAPONS
                    .get(usize::from(weapon))
                    .map_or("?", |w| w.name),
                if headshot { ", headshot" } else { "" }
            ),
            ReliableMessage::Spawn { player, .. } => {
                log::info!("Player {player} respawned");
            }
        }
    }

    fn on_connected(&mut self, id: ClientId) {
        let (spawn, yaw) = spawn_point(usize::from(id.0), &self.world, &self.move_cfg);
        let pid = player_id(id);
        self.replication.connect(pid, spawn);
        // `connect` creates a player looking down -Z; turn it toward the ring's center.
        if let Some(&state) = self.replication.state(pid) {
            self.replication
                .set_state(pid, lg_engine::MoveState { yaw, ..state });
        }
        self.combat.add_player(pid, &mut self.replication);
        self.books.insert(id, ClientBook::default());
        log::info!(
            "Player {} joined from {} -> spawn ({:.2}, {:.2}, {:.2})",
            id.0,
            self.transport
                .client_addr(id)
                .map_or_else(|| "?".to_owned(), |a| a.to_string()),
            spawn.x,
            spawn.y,
            spawn.z
        );
    }

    /// Disconnect everyone (they get Disconnect packets right away) and flush.
    pub fn shutdown(&mut self, now: Instant) {
        self.transport.shutdown(now);
        self.transport.flush(now);
        // Drain the Disconnected events so replication forgets the players too.
        while let Some(event) = self.transport.receive() {
            if let ServerEvent::Disconnected(id, _) = event {
                self.replication.disconnect(player_id(id));
                self.books.remove(&id);
            }
        }
    }

    /// Keep the socket serviced without simulating (e.g. after [`GameServer::shutdown`], so
    /// a network simulator still delivers its delayed Disconnect packets).
    pub fn pump(&mut self, now: Instant) {
        self.transport.update(now);
        while self.transport.receive().is_some() {}
        self.transport.flush(now);
    }

    /// One report per connected player; also resets the per-report counters. Call once
    /// per second for the status log.
    pub fn reports(&mut self) -> Vec<PlayerReport> {
        let mut out = Vec::with_capacity(self.books.len());
        for (&id, book) in &mut self.books {
            let net = self.transport.stats(id).unwrap_or_default();
            let rep = self.replication.stats(player_id(id)).unwrap_or_default();
            let fighter = self
                .combat
                .fighter(player_id(id))
                .copied()
                .unwrap_or_default();
            out.push(PlayerReport {
                id,
                rtt_ms: net.rtt.as_secs_f32() * 1000.0,
                loss_percent: net.packet_loss * 100.0,
                missed_inputs: rep.inputs_missed - book.last_missed,
                missed_total: rep.inputs_missed,
                snapshot_bytes: rep.snapshot_bytes - book.last_snapshot_bytes,
                max_snapshot_bytes: rep.max_snapshot_bytes,
                health: fighter.health,
                kills: fighter.kills,
                deaths: fighter.deaths,
            });
            book.last_missed = rep.inputs_missed;
            book.last_snapshot_bytes = rep.snapshot_bytes;
        }
        out
    }

    /// Replace the level's collision (hot reload of the level file, see
    /// `crate::hot_reload`). Players keep their state; anyone standing inside new geometry
    /// is pushed out by the next movement step like after a teleport. Clients predict
    /// with their own copy of the level, so they must reload the same file (offline/local
    /// play does; remote clients see corrections until they do).
    pub fn set_level(&mut self, world: AabbWorld) {
        self.world = world;
    }

    /// Use the level's gameplay volumes (jump pads, teleporters; see
    /// [`crate::level_simulation`]). Clients must get the same ones from the same file.
    pub fn set_volumes(&mut self, volumes: lg_engine::GameplayVolumes) {
        self.replication.set_volumes(volumes);
    }

    /// Use the level's pickup items ([`crate::level_pickups`]). Clients must number the
    /// items the same way: they build them from the same file.
    pub fn set_pickups(&mut self, items: lg_engine::PickupItems) {
        self.pickups = ServerPickups::new(items);
        self.replication.set_items(self.pickups.states());
    }

    /// The weapons players spawn with (default: rifle only). Clients must use the same
    /// (`NetSession::set_loadout`).
    pub fn set_loadout(&mut self, loadout: lg_engine::combat::Loadout) {
        self.combat.set_loadout(loadout);
    }

    #[must_use]
    pub fn pickups(&self) -> &ServerPickups {
        &self.pickups
    }

    /// Items taken during the last [`GameServer::tick`].
    #[must_use]
    pub fn last_pickups(&self) -> &[PickupTaken] {
        &self.last_pickups
    }

    /// Mutable combat state (tests and tools: hurt a player, give armor).
    pub fn combat_mut(&mut self) -> &mut Combat {
        &mut self.combat
    }

    /// The newest simulated tick.
    #[must_use]
    pub fn current_tick(&self) -> Tick {
        self.replication.current_tick()
    }

    #[must_use]
    pub fn num_players(&self) -> usize {
        self.books.len()
    }

    /// Input messages rejected since start.
    #[must_use]
    pub fn bad_inputs(&self) -> u64 {
        self.bad_inputs
    }

    #[must_use]
    pub fn replication(&self) -> &ServerReplication {
        &self.replication
    }

    #[must_use]
    pub fn transport(&self) -> &Server {
        &self.transport
    }

    #[must_use]
    pub fn world(&self) -> &AabbWorld {
        &self.world
    }

    #[must_use]
    pub fn combat(&self) -> &Combat {
        &self.combat
    }

    #[must_use]
    pub fn combat_stats(&self) -> CombatStats {
        self.combat.stats()
    }
}
