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
//!    A new connection first gets the **welcome** (the game's weapons, movement tuning,
//!    loadout and replicated component table, `lg_net::replication::welcome`); the
//!    player joins the game (`on_player_join` hooks) only when the client answers
//!    `Hello::Ready` with the same content hash.
//! 4. Combat, before movement: respawns due this tick (see [`crate::combat`]).
//! 5. `replication.tick()`: every player moves by exactly one input.
//! 6. Combat, after movement: weapons fire with the input just simulated, lag-compensated
//!    hitscan, rockets. Each damage passes the game's `on_damage` hooks (modify, cancel),
//!    then deaths (`on_kill` hooks) and knockback. Kill feed / spawns go out on the
//!    reliable channel; hit markers and explosions ride in the snapshots. Then pickups
//!    ([`crate::pickups`], `on_pickup` hooks): alive players touching available items
//!    take them (lowest id wins a tie); the availability bitset and pickup events ride in
//!    the snapshots. Then gameplay volumes entered this tick (`on_trigger`), then the
//!    game's `on_tick`.
//! 7. One snapshot per client (it differs per client: own state + delta baseline + the
//!    replicated components of the game world, [`crate::replicate`]).
//! 8. `transport.flush(now)`: put everything queued this tick on the wire *now*, not a
//!    tick later.
//!
//! The server hooks (`crate::GamePlugin`, `crate::rules`) come from the installed game
//! (`crate::project`), or from [`GameServer::add_plugin`] in tests.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use lg_core::Tick;
use lg_ecs::{Entity, World};
use lg_engine::combat::WeaponTable;
use lg_engine::{AabbWorld, GameplayVolumes, MoveConfig, VolumeEffect};
use lg_math::Vec3;
use lg_net::replication::{self, Hello, MSG_HELLO, ReliableMessage, ServerReplication, Welcome};
use lg_net::transport::{Channel, ClientId, SendTicket, Server, ServerEvent};

use crate::combat::{Combat, CombatOutbox, CombatStats};
use crate::pickups::{PickupTaken, ServerPickups};
use crate::project::GamePlugin;
use crate::replicate::ServerReplicator;
use crate::rules::{
    DamageEvent, DamageVerdict, KillEvent, PlayerEntities, PlayerInfo, PlayerScore, ServerCtx,
    TriggerEvent, TriggerKind,
};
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

/// The authoritative game server: transport + replication + collision + the game's rules.
pub struct GameServer {
    transport: Server,
    replication: ServerReplication,
    world: AabbWorld,
    move_cfg: MoveConfig,
    /// Joined players (welcome accepted).
    books: BTreeMap<ClientId, ClientBook>,
    /// Connected, welcome sent, waiting for the client's `Hello`.
    pending: BTreeSet<ClientId>,
    /// The game's rule state (players' entities, match, flags...; see `crate::rules`).
    game: World,
    plugins: Vec<Arc<dyn GamePlugin>>,
    replicator: ServerReplicator,
    /// `on_server_start` ran.
    started: bool,
    /// Gameplay volumes (a copy of replication's, for `on_trigger`) and their names.
    volumes: GameplayVolumes,
    volume_names: BTreeMap<Entity, String>,
    /// Volumes each player was inside after the previous tick (entry detection).
    inside: BTreeMap<u32, Vec<Entity>>,
    /// Number of `on_*` hook calls so far, by hook name (tests, logs).
    hook_calls: BTreeMap<&'static str, u64>,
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
    /// the binary, an in-memory one in tests). The installed game's plugins, weapons and
    /// movement tuning are used (engine defaults without a game).
    #[must_use]
    pub fn new(transport: Server, world: AabbWorld) -> Self {
        let move_cfg = move_config();
        let plugins = crate::project::plugins();
        let replicator = ServerReplicator::new(crate::project::replica_registry_with(&plugins));
        let mut game = World::new();
        game.insert_resource(PlayerEntities::default());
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
            pending: BTreeSet::new(),
            game,
            plugins,
            replicator,
            started: false,
            volumes: GameplayVolumes::default(),
            volume_names: BTreeMap::new(),
            inside: BTreeMap::new(),
            hook_calls: BTreeMap::new(),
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
        if !self.started {
            self.started = true;
            let tick = self.replication.current_tick();
            self.hooks(tick, "on_server_start", |p, ctx| p.on_server_start(ctx));
        }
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
                    self.remove_player(id);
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
                    if bytes.first() == Some(&MSG_HELLO) {
                        self.on_hello(id, &bytes, now);
                    } else {
                        // Clients send nothing else reliable yet (chat: later).
                        log::debug!("Player {}: ignoring {} reliable bytes", id.0, bytes.len());
                    }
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
        let damage = self
            .combat
            .after_tick(tick, &mut self.replication, &self.world);
        let applied = self.apply_damage(tick, damage, &mut out);
        self.combat
            .finish_tick(tick, &applied, &mut self.replication);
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
        let taken = self.last_pickups.clone();
        for t in &taken {
            self.hooks(tick, "on_pickup", |p, ctx| p.on_pickup(ctx, t));
        }
        // 6c. Triggers entered this tick, then the game's per-tick rules.
        for trigger in self.entered_triggers(tick) {
            self.hooks(tick, "on_trigger", |p, ctx| p.on_trigger(ctx, &trigger));
        }
        self.hooks(tick, "on_tick", |p, ctx| p.on_tick(ctx));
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
            self.publish_replicated();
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
                self.combat.weapons().name(weapon),
                if headshot { ", headshot" } else { "" }
            ),
            ReliableMessage::Spawn { player, .. } => {
                log::info!("Player {player} respawned");
            }
        }
    }

    /// The welcome this server sends: its game's rules as the clients must predict them.
    #[must_use]
    pub fn welcome(&self) -> Welcome {
        Welcome {
            game: crate::project::name().to_owned(),
            tick_hz: TICK_RATE_HZ,
            weapons: (**self.combat.weapons()).clone(),
            movement: self.move_cfg,
            loadout: self.combat.loadout(),
            components: self.replicator.components(),
        }
    }

    /// A transport connection: send the welcome; the player joins on `Hello::Ready`.
    fn on_connected(&mut self, id: ClientId) {
        for msg in self.welcome().to_messages() {
            if let Err(e) = self.transport.send(id, Channel::Reliable, &msg) {
                log::warn!("Player {}: welcome not sent: {e}", id.0);
            }
        }
        self.pending.insert(id);
        log::info!(
            "Client {} connected from {}: welcome sent",
            id.0,
            self.transport
                .client_addr(id)
                .map_or_else(|| "?".to_owned(), |a| a.to_string())
        );
    }

    /// The client's answer to the welcome.
    fn on_hello(&mut self, id: ClientId, bytes: &[u8], now: Instant) {
        if !self.pending.contains(&id) {
            return; // already joined (a repeat) or unknown
        }
        match Hello::decode(bytes) {
            Ok(Hello::Ready { content_hash }) if content_hash == self.welcome().content_hash() => {
                self.pending.remove(&id);
                self.join_player(id);
            }
            Ok(Hello::Ready { content_hash }) => {
                log::warn!(
                    "Client {} predicts with other rules (hash {content_hash:#018x} vs                      {:#018x}): disconnecting",
                    id.0,
                    self.welcome().content_hash()
                );
                self.pending.remove(&id);
                self.transport.disconnect(id, now);
            }
            Ok(Hello::Reject { reason }) => {
                log::warn!("Client {} rejected our rules: {reason}", id.0);
                self.pending.remove(&id);
                self.transport.disconnect(id, now);
            }
            Err(e) => log::debug!("Client {}: bad hello: {e}", id.0),
        }
    }

    fn remove_player(&mut self, id: ClientId) {
        self.pending.remove(&id);
        if self.books.contains_key(&id) {
            let pid = player_id(id);
            let tick = self.replication.current_tick();
            self.hooks(tick, "on_player_leave", |p, ctx| {
                p.on_player_leave(ctx, pid)
            });
            if let Some(e) = self
                .game
                .resource_mut::<PlayerEntities>()
                .and_then(|m| m.0.remove(&pid))
            {
                self.game.despawn(e);
            }
            self.inside.remove(&pid);
        }
        self.replication.disconnect(player_id(id));
        self.combat.remove_player(player_id(id));
        self.books.remove(&id);
    }

    fn join_player(&mut self, id: ClientId) {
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
        let e = self
            .game
            .spawn((PlayerInfo { id: pid }, PlayerScore::default()));
        if let Some(m) = self.game.resource_mut::<PlayerEntities>() {
            m.0.insert(pid, e);
        }
        let tick = self.replication.current_tick();
        self.hooks(tick, "on_player_join", |p, ctx| p.on_player_join(ctx, pid));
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

    /// Run one hook on every plugin, in order, with a [`ServerCtx`] for `tick`.
    fn hooks(
        &mut self,
        tick: Tick,
        name: &'static str,
        mut f: impl FnMut(&dyn GamePlugin, &mut ServerCtx<'_>),
    ) {
        if self.plugins.is_empty() {
            return;
        }
        *self.hook_calls.entry(name).or_default() += 1;
        let plugins = self.plugins.clone();
        let mut ctx = ServerCtx {
            world: &mut self.game,
            tick,
            dt: 1.0 / TICK_RATE_HZ as f32,
            combat: &mut self.combat,
            rep: &mut self.replication,
            level: &self.world,
            move_cfg: &self.move_cfg,
        };
        for p in &plugins {
            f(p.as_ref(), &mut ctx);
        }
    }

    /// Damage through the `on_damage` hooks, then applied; kills counted and passed to
    /// `on_kill`. Returns the events that were applied (for knockback).
    fn apply_damage(
        &mut self,
        tick: Tick,
        damage: Vec<DamageEvent>,
        out: &mut CombatOutbox,
    ) -> Vec<DamageEvent> {
        let mut applied = Vec::with_capacity(damage.len());
        for mut d in damage {
            let mut verdict = DamageVerdict::Apply;
            if !self.plugins.is_empty() {
                *self.hook_calls.entry("on_damage").or_default() += 1;
                let plugins = self.plugins.clone();
                let mut ctx = ServerCtx {
                    world: &mut self.game,
                    tick,
                    dt: 1.0 / TICK_RATE_HZ as f32,
                    combat: &mut self.combat,
                    rep: &mut self.replication,
                    level: &self.world,
                    move_cfg: &self.move_cfg,
                };
                verdict = crate::rules::run_damage_hooks(&plugins, &mut ctx, &mut d);
            }
            if verdict == DamageVerdict::Cancel {
                continue;
            }
            if let Some(kill) = self.combat.apply_damage(&d, &mut self.replication, out) {
                self.count_kill(&kill);
                self.hooks(tick, "on_kill", |p, ctx| p.on_kill(ctx, &kill));
            }
            applied.push(d);
        }
        applied
    }

    /// The engine's own bookkeeping of a kill: kills/deaths on the players' scores.
    fn count_kill(&mut self, kill: &KillEvent) {
        let entities = self.game.resource::<PlayerEntities>().map(|m| {
            (
                m.0.get(&kill.killer).copied(),
                m.0.get(&kill.victim).copied(),
            )
        });
        let Some((killer, victim)) = entities else {
            return;
        };
        if let Some(s) = victim.and_then(|e| self.game.get_mut::<PlayerScore>(e)) {
            s.deaths = s.deaths.saturating_add(1);
        }
        if !kill.is_suicide()
            && let Some(s) = killer.and_then(|e| self.game.get_mut::<PlayerScore>(e))
        {
            s.kills = s.kills.saturating_add(1);
        }
    }

    /// Volumes that living players entered this tick (were not inside after the previous
    /// tick), in player-id then volume order.
    fn entered_triggers(&mut self, tick: Tick) -> Vec<TriggerEvent> {
        if self.volumes.volumes.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let ids: Vec<u32> = self.books.keys().map(|&id| player_id(id)).collect();
        for pid in ids {
            let alive = self.combat.fighter(pid).is_some_and(|f| f.alive());
            let now: Vec<Entity> = match self.replication.state(pid) {
                Some(s) if alive => {
                    let half = self.move_cfg.half_extents(s.crouched);
                    let min = s.position - Vec3::new(half.x, 0.0, half.z);
                    let max = s.position + Vec3::new(half.x, 2.0 * half.y, half.z);
                    self.volumes
                        .volumes
                        .iter()
                        .filter(|v| {
                            min.x < v.aabb.max.x
                                && max.x > v.aabb.min.x
                                && min.y < v.aabb.max.y
                                && max.y > v.aabb.min.y
                                && min.z < v.aabb.max.z
                                && max.z > v.aabb.min.z
                        })
                        .map(|v| v.entity)
                        .collect()
                }
                _ => Vec::new(),
            };
            let before = self.inside.get(&pid).cloned().unwrap_or_default();
            for v in self
                .volumes
                .volumes
                .iter()
                .filter(|v| now.contains(&v.entity))
            {
                if before.contains(&v.entity) {
                    continue;
                }
                out.push(TriggerEvent {
                    tick,
                    player: pid,
                    volume: v.entity,
                    name: self.volume_names.get(&v.entity).cloned(),
                    kind: match v.effect {
                        VolumeEffect::None => TriggerKind::Plain,
                        VolumeEffect::JumpPad { .. } => TriggerKind::JumpPad,
                        VolumeEffect::Teleport { .. } => TriggerKind::Teleporter,
                    },
                });
            }
            self.inside.insert(pid, now);
        }
        out
    }

    /// Encode the game world's replicated components for this tick's snapshots, and the
    /// per-player relevance (interest management stub: `GamePlugin::is_relevant`).
    fn publish_replicated(&mut self) {
        let list = self.replicator.collect(&mut self.game);
        let players: Vec<u32> = self.books.keys().map(|&id| player_id(id)).collect();
        for pid in players {
            let mut hidden = false;
            let relevant: BTreeSet<u32> = list
                .iter()
                .filter(|(e, _)| {
                    let ok = self
                        .plugins
                        .iter()
                        .all(|p| p.is_relevant(&self.game, *e, pid));
                    hidden |= !ok;
                    ok
                })
                .map(|(_, n)| n.id)
                .collect();
            self.replication
                .set_relevant(pid, hidden.then_some(relevant));
        }
        self.replication
            .set_replicated(list.into_iter().map(|(_, n)| n).collect());
    }

    /// Add a server plugin (tests and tools; a real game's plugins come from its `Game`).
    /// Add plugins before the first tick: `on_server_start` runs on the first tick. The
    /// plugin's replicated types are registered too.
    pub fn add_plugin(&mut self, plugin: Arc<dyn GamePlugin>) {
        self.plugins.push(plugin);
        self.replicator =
            ServerReplicator::new(crate::project::replica_registry_with(&self.plugins));
    }

    /// Use this weapon table (default: the installed game's). Before players join.
    pub fn set_weapons(&mut self, weapons: Arc<WeaponTable>) {
        self.combat.set_weapons(weapons);
    }

    /// Use this movement tuning (default: the installed game's). Before players join.
    pub fn set_move_config(&mut self, cfg: MoveConfig) {
        self.move_cfg = cfg;
        self.replication = ServerReplication::new(*self.replication.config(), cfg);
        let tick_hz = TICK_RATE_HZ;
        let mut combat = Combat::new(cfg, tick_hz);
        combat.set_weapons(Arc::clone(self.combat.weapons()));
        combat.set_loadout(self.combat.loadout());
        self.combat = combat;
    }

    /// Names of the level's volume entities (for [`TriggerEvent::name`]): see
    /// [`crate::level_volume_names`].
    pub fn set_volume_names(&mut self, names: BTreeMap<Entity, String>) {
        self.volume_names = names;
    }

    /// The server's game world (players' entities, match state, the game's own state).
    #[must_use]
    pub fn game_world(&self) -> &World {
        &self.game
    }

    /// Mutable game world (tests, tools).
    pub fn game_world_mut(&mut self) -> &mut World {
        &mut self.game
    }

    /// How many times each server hook was called (counted once per call over all
    /// plugins).
    #[must_use]
    pub fn hook_calls(&self) -> &BTreeMap<&'static str, u64> {
        &self.hook_calls
    }

    /// Players still in the welcome handshake.
    #[must_use]
    pub fn num_pending(&self) -> usize {
        self.pending.len()
    }

    /// Disconnect everyone (they get Disconnect packets right away) and flush.
    pub fn shutdown(&mut self, now: Instant) {
        self.transport.shutdown(now);
        self.transport.flush(now);
        // Drain the Disconnected events so replication forgets the players too.
        while let Some(event) = self.transport.receive() {
            if let ServerEvent::Disconnected(id, _) = event {
                self.remove_player(id);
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
        self.volumes = volumes.clone();
        self.replication.set_volumes(volumes);
    }

    /// Use the level's pickup items ([`crate::level_pickups`]). Clients must number the
    /// items the same way: they build them from the same file.
    pub fn set_pickups(&mut self, items: lg_engine::PickupItems) {
        self.pickups = ServerPickups::new(items);
        self.replication.set_items(self.pickups.states());
    }

    /// The weapons players spawn with (default: the installed game's loadout). Clients
    /// learn it in the welcome. Before players join.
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
