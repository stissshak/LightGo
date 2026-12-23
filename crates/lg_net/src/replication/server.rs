//! Server side: buffer each client's inputs by tick, apply exactly one per player per tick,
//! and build per-client, delta-compressed snapshots.
//!
//! # Tick-aligned inputs (why the server never "waits")
//!
//! Every input names the tick it is for, and the server applies the input for tick `t`
//! when it simulates tick `t`: no earlier, no later. The server never waits for a slow
//! client (that would let one bad connection stall everyone). Instead:
//!
//! - inputs that arrive early sit in a small per-client buffer keyed by tick (the client
//!   runs a couple of ticks ahead on purpose: that's the "jitter buffer", see
//!   [`ClockSync`](super::ClockSync));
//! - if the input for `t` hasn't arrived when `t` is simulated, the server **repeats the
//!   previous input** (the best guess: players usually hold keys for many ticks) and counts
//!   a *miss*. The client's prediction used its real input, so it will probably be
//!   corrected when the snapshot arrives;
//! - an input that arrives after its tick was simulated is *late*: dropped and counted.
//!
//! Redundancy: every [`InputMessage`] carries the last 8 inputs, so the same input arrives
//! up to 8 times. The buffer is keyed by tick and keeps the first copy (they are identical).
//!
//! # Snapshots and baselines
//!
//! The server remembers the last [`ServerConfig::snapshot_history`] snapshots it sent to
//! each client. When the client acknowledges one (via [`ServerReplication::on_snapshot_acked`]
//! or the `last_snapshot` field of its input message), the next snapshots are encoded as a
//! delta against the newest acknowledged one. Only acked snapshots can be baselines: the
//! client must already have the baseline to decode a delta, and a lost packet is exactly
//! a snapshot it doesn't have.
//!
//! # Game state that isn't movement
//!
//! This layer moves players; the *game rules* (weapons, damage, deaths) live in `lg_game`,
//! which hands the results in before snapshots are built: [`ServerReplication::set_combat`]
//! (per player), [`ServerReplication::set_projectiles`] (world) and
//! [`ServerReplication::push_event`] (per client). It also tells us when a player must not
//! act ([`ServerReplication::set_frozen`]: dead) and reads which input was applied
//! ([`ServerReplication::applied_input`]) to fire weapons.
//!
//! The game's replicated components (`#[derive(Replicate)]`, `lg_game::replicate`) come
//! in as opaque [`NetEntity`] lists ([`ServerReplication::set_replicated`]); each
//! client's snapshot carries the ones relevant to it
//! ([`ServerReplication::set_relevant`]), delta coded per component against the
//! client's acked baseline and limited to what fits the snapshot (see
//! [`ServerReplication::build_snapshot`]).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use lg_core::Tick;
use lg_engine::{
    CollisionWorld, GameplayVolumes, MoveConfig, MoveState, PlayerInput, step_with_volumes,
};
use lg_math::Vec3;

use super::DecodeError;
use super::messages::{
    GameEvent, InputMessage, ItemStates, MAX_NET_COMPONENT_BYTES, MAX_NET_COMPONENTS_PER_ENTITY,
    MAX_NET_ENTITIES, MAX_SNAPSHOT_EVENTS, NetEntity, OwnCombat, ProjectileState, PublicCombat,
    RemotePlayer, Snapshot,
};
use crate::transport::MAX_MESSAGE_SIZE;

/// Identifies a connected client (and its player). Assigned by the transport/integration.
pub type ClientId = u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerConfig {
    /// Simulation rate. Must match the clients'.
    pub tick_hz: u32,
    /// Send a snapshot every N ticks (1 = every tick = 64 Hz). Competitive shooters send
    /// every tick; 2 halves the bandwidth at the cost of one extra tick of interpolation
    /// delay on clients.
    pub snapshot_interval: u32,
    /// Inputs more than this many ticks in the future are dropped (bounds the buffer and
    /// stops a client from filling server memory). 128 ticks = 2 s.
    pub max_input_lead: u32,
    /// Sent snapshots remembered per client as possible delta baselines. 64 = 1 s at
    /// 64 Hz: an ack older than that (RTT > 1 s) just means a full snapshot.
    pub snapshot_history: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            tick_hz: 64,
            snapshot_interval: 1,
            max_input_lead: 128,
            snapshot_history: 64,
        }
    }
}

/// Per-client counters, for debugging and the network graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClientStats {
    /// Ticks simulated with the client's real input.
    pub inputs_applied: u64,
    /// Ticks where the input was missing and the previous one was repeated.
    pub inputs_missed: u64,
    /// Inputs that arrived after their tick was simulated (with a repeated input).
    pub inputs_late: u64,
    /// Inputs dropped for being too far in the future.
    pub inputs_too_early: u64,
    /// Input messages that failed to decode.
    pub decode_errors: u64,
    pub snapshots_sent: u64,
    /// Snapshots sent without a baseline (first ones, or after a long loss streak).
    pub full_snapshots_sent: u64,
    pub snapshot_bytes: u64,
    /// Largest snapshot payload sent so far (bytes).
    pub max_snapshot_bytes: u64,
}

#[derive(Debug)]
struct ClientSlot {
    state: MoveState,
    /// Future inputs keyed by tick. Bounded by `max_input_lead`.
    inputs: BTreeMap<u32, PlayerInput>,
    /// The input applied on the previous tick (repeated when one is missing).
    last_input: PlayerInput,
    last_applied: Tick,
    last_repeated: bool,
    newest_received: Option<Tick>,
    /// Recently missed ticks, to recognize a late input (vs. a redundant duplicate).
    missed: VecDeque<u32>,
    /// Snapshots sent recently (logical form): the possible baselines.
    sent: VecDeque<Snapshot>,
    acked: Option<Tick>,
    /// Newest snapshot tick the client says it has received (for lag compensation).
    view_tick: Option<Tick>,
    stats: ClientStats,
    /// Dead (or otherwise not allowed to act): inputs lose everything but mouse look.
    frozen: bool,
    /// The input actually simulated on the last tick (after freezing).
    applied: PlayerInput,
    own_combat: Option<OwnCombat>,
    public: PublicCombat,
    /// Events not yet known to be received (see `GameEvent`), oldest first.
    events: VecDeque<GameEvent>,
    /// Replicated entity ids this client may see; `None` = all (see
    /// [`ServerReplication::set_relevant`]).
    relevant: Option<BTreeSet<u32>>,
}

/// The server half of replication. Owns each player's authoritative [`MoveState`].
pub struct ServerReplication {
    cfg: ServerConfig,
    move_cfg: MoveConfig,
    dt: f32,
    tick: Tick,
    // BTreeMap, not HashMap: iteration order is by id, so snapshots are reproducible.
    clients: BTreeMap<ClientId, ClientSlot>,
    projectiles: Vec<ProjectileState>,
    /// Jump pads / teleporters of the level, applied right after each player's movement
    /// step. The client's prediction holds the same volumes (built from the same level
    /// file), so launches and teleports are predicted, not corrected.
    volumes: GameplayVolumes,
    /// Pickup availability, the same for everyone (set by the game's pickup rules).
    items: ItemStates,
    /// The game's replicated entities, sorted by id (see [`NetEntity`]).
    replicated: Vec<NetEntity>,
    /// The warning in [`ServerReplication::set_replicated`] was logged (it would repeat
    /// every tick).
    warned_left_out: bool,
}

const MISSED_LOG: usize = 64;
/// Events older than this (ticks) are dropped even if never acked: 2 s. A client that
/// hasn't acked anything for that long is about to time out anyway.
const MAX_EVENT_AGE: u32 = 128;

impl ServerReplication {
    #[must_use]
    pub fn new(cfg: ServerConfig, move_cfg: MoveConfig) -> Self {
        let cfg = ServerConfig {
            tick_hz: cfg.tick_hz.max(1),
            snapshot_interval: cfg.snapshot_interval.max(1),
            snapshot_history: cfg.snapshot_history.max(1),
            ..cfg
        };
        Self {
            dt: 1.0 / cfg.tick_hz as f32,
            cfg,
            move_cfg,
            tick: Tick(0),
            clients: BTreeMap::new(),
            projectiles: Vec::new(),
            volumes: GameplayVolumes::default(),
            items: ItemStates::default(),
            replicated: Vec::new(),
            warned_left_out: false,
        }
    }

    /// The game's replicated entities as of this tick (any order; sorted here, duplicate
    /// ids dropped, at most [`MAX_NET_ENTITIES`]).
    ///
    /// Clients reject a snapshot with a component over [`MAX_NET_COMPONENT_BYTES`] or an
    /// entity with more than [`MAX_NET_COMPONENTS_PER_ENTITY`]. The *whole* snapshot, so one
    /// long string in one component would freeze the game for everybody. Such components are
    /// left out instead (with a warning, once): the game's bug costs that component only.
    pub fn set_replicated(&mut self, mut entities: Vec<NetEntity>) {
        let mut left_out = 0;
        for e in &mut entities {
            let before = e.components.len();
            e.components
                .retain(|(_, bytes)| bytes.len() <= MAX_NET_COMPONENT_BYTES);
            e.components.truncate(MAX_NET_COMPONENTS_PER_ENTITY);
            left_out += before - e.components.len();
        }
        if left_out > 0 && !self.warned_left_out {
            self.warned_left_out = true;
            log::warn!(
                "{left_out} replicated component(s) not sent: over {MAX_NET_COMPONENT_BYTES} \
                 bytes encoded, or more than {MAX_NET_COMPONENTS_PER_ENTITY} on one entity"
            );
        }
        entities.sort_by_key(|e| e.id);
        entities.dedup_by_key(|e| e.id);
        entities.truncate(MAX_NET_ENTITIES);
        self.replicated = entities;
    }

    /// The replicated entities (sorted by id).
    #[must_use]
    pub fn replicated(&self) -> &[NetEntity] {
        &self.replicated
    }

    /// Interest management hook: client `id` only receives the replicated entities whose
    /// ids are in `ids` (`None` = everything, the default). An entity that stops being
    /// relevant is despawned on that client like a removed one. `lg_game` fills this from
    /// `GamePlugin::is_relevant` (a stub today: everything is relevant).
    pub fn set_relevant(&mut self, id: ClientId, ids: Option<BTreeSet<u32>>) {
        if let Some(c) = self.clients.get_mut(&id) {
            c.relevant = ids;
        }
    }

    /// Which pickup items are available; goes into every snapshot (delta coded: only
    /// when it changed since the client's baseline).
    pub fn set_items(&mut self, items: ItemStates) {
        self.items = items;
    }

    #[must_use]
    pub fn items(&self) -> ItemStates {
        self.items
    }

    /// Set the level's gameplay volumes (jump pads, teleporters). Call once after loading
    /// the level; clients must use the same volumes for their prediction.
    pub fn set_volumes(&mut self, volumes: GameplayVolumes) {
        self.volumes = volumes;
    }

    #[must_use]
    pub fn volumes(&self) -> &GameplayVolumes {
        &self.volumes
    }

    /// The last simulated tick.
    #[must_use]
    pub fn current_tick(&self) -> Tick {
        self.tick
    }

    #[must_use]
    pub fn config(&self) -> &ServerConfig {
        &self.cfg
    }

    /// Add a client with a player standing at `spawn` (feet). Reconnecting an existing id
    /// resets it.
    pub fn connect(&mut self, id: ClientId, spawn: Vec3) {
        let state = MoveState::new(spawn, &self.move_cfg);
        self.clients.insert(
            id,
            ClientSlot {
                state,
                inputs: BTreeMap::new(),
                last_input: PlayerInput::default(),
                last_applied: self.tick,
                last_repeated: false,
                newest_received: None,
                missed: VecDeque::new(),
                sent: VecDeque::new(),
                acked: None,
                view_tick: None,
                stats: ClientStats::default(),
                frozen: false,
                applied: PlayerInput::default(),
                own_combat: None,
                public: PublicCombat::default(),
                events: VecDeque::new(),
                relevant: None,
            },
        );
    }

    /// Freeze or unfreeze a player: a frozen player's inputs are reduced to mouse look
    /// ([`PlayerInput::without_actions`]) before simulating (dead players can look around,
    /// not move or shoot). The client applies the same rule while it knows it is dead, so
    /// its prediction keeps matching.
    pub fn set_frozen(&mut self, id: ClientId, frozen: bool) {
        if let Some(c) = self.clients.get_mut(&id) {
            c.frozen = frozen;
        }
    }

    /// The input simulated for player `id` on the last tick (after freezing). Weapons fire
    /// from this, so movement and shooting always use the very same input.
    #[must_use]
    pub fn applied_input(&self, id: ClientId) -> Option<&PlayerInput> {
        self.clients.get(&id).map(|c| &c.applied)
    }

    /// Set the combat state sent in snapshots: `own` to the player itself, `public` to
    /// everyone else.
    pub fn set_combat(&mut self, id: ClientId, own: OwnCombat, public: PublicCombat) {
        if let Some(c) = self.clients.get_mut(&id) {
            c.own_combat = Some(own);
            c.public = public;
        }
    }

    /// The live projectiles, sent to everyone (sorted by id here).
    pub fn set_projectiles(&mut self, mut projectiles: Vec<ProjectileState>) {
        projectiles.sort_unstable_by_key(|p| p.id);
        projectiles.dedup_by_key(|p| p.id);
        self.projectiles = projectiles;
    }

    /// Queue an event for client `id`. It is repeated in every snapshot until the client
    /// acks one that contained it (see `GameEvent`).
    pub fn push_event(&mut self, id: ClientId, event: GameEvent) {
        if let Some(c) = self.clients.get_mut(&id) {
            c.events.push_back(event);
            // Bounded: the snapshot carries at most MAX_SNAPSHOT_EVENTS anyway.
            while c.events.len() > 2 * MAX_SNAPSHOT_EVENTS {
                c.events.pop_front();
            }
        }
    }

    /// Remove a client; its player disappears from everyone's next snapshot.
    pub fn disconnect(&mut self, id: ClientId) {
        self.clients.remove(&id);
    }

    pub fn client_ids(&self) -> impl Iterator<Item = ClientId> + '_ {
        self.clients.keys().copied()
    }

    /// Authoritative state of a player.
    #[must_use]
    pub fn state(&self, id: ClientId) -> Option<&MoveState> {
        self.clients.get(&id).map(|c| &c.state)
    }

    /// Overwrite a player's state (respawn, teleport). The client gets corrected.
    pub fn set_state(&mut self, id: ClientId, state: MoveState) {
        if let Some(c) = self.clients.get_mut(&id) {
            c.state = state;
        }
    }

    #[must_use]
    pub fn stats(&self, id: ClientId) -> Option<ClientStats> {
        self.clients.get(&id).map(|c| c.stats)
    }

    /// The newest snapshot tick client `id` reported having received: what that player
    /// saw when it sent its latest input. Lag compensation will rewind hit boxes to here.
    #[must_use]
    pub fn client_view_tick(&self, id: ClientId) -> Option<Tick> {
        self.clients.get(&id).and_then(|c| c.view_tick)
    }

    /// Handle an [`InputMessage`] payload from client `id`. Returns how many new inputs
    /// were buffered. Unknown clients are ignored (`Ok(0)`).
    ///
    /// # Errors
    /// [`DecodeError`] if the payload is malformed (also counted in the stats).
    pub fn receive_input(&mut self, id: ClientId, bytes: &[u8]) -> Result<usize, DecodeError> {
        let now = self.tick.0;
        let max_lead = self.cfg.max_input_lead;
        let Some(c) = self.clients.get_mut(&id) else {
            return Ok(0);
        };
        let msg = match InputMessage::decode(bytes) {
            Ok(m) => m,
            Err(e) => {
                c.stats.decode_errors += 1;
                return Err(e);
            }
        };
        let mut added = 0;
        for input in msg.inputs {
            let t = input.tick.0;
            if t <= now {
                // Already simulated. If we had to guess that tick, this input was late;
                // otherwise it's a redundant copy of one we used.
                if let Some(i) = c.missed.iter().position(|&m| m == t) {
                    c.missed.remove(i);
                    c.stats.inputs_late += 1;
                }
            } else if t - now > max_lead {
                c.stats.inputs_too_early += 1;
            } else if let std::collections::btree_map::Entry::Vacant(e) = c.inputs.entry(t) {
                e.insert(input);
                added += 1;
                if c.newest_received.is_none_or(|n| input.tick > n) {
                    c.newest_received = Some(input.tick);
                }
            }
        }
        if let Some(t) = msg.last_snapshot {
            if c.view_tick.is_none_or(|v| t > v) {
                c.view_tick = Some(t);
            }
            self.on_snapshot_acked(id, t);
        }
        Ok(added)
    }

    /// Simulate one tick: for every client apply its input for the new tick (or repeat the
    /// last one) with the deterministic `movement::step`, then the level's gameplay volumes. Returns the new tick.
    pub fn tick(&mut self, world: &dyn CollisionWorld) -> Tick {
        self.tick = self.tick.next();
        let t = self.tick;
        for c in self.clients.values_mut() {
            // Drop anything stale (can't normally happen: we never buffer past ticks).
            while c.inputs.first_key_value().is_some_and(|(&k, _)| k < t.0) {
                c.inputs.pop_first();
            }
            let input = if let Some(input) = c.inputs.remove(&t.0) {
                c.stats.inputs_applied += 1;
                c.last_repeated = false;
                input
            } else {
                c.stats.inputs_missed += 1;
                c.last_repeated = true;
                c.missed.push_back(t.0);
                if c.missed.len() > MISSED_LOG {
                    c.missed.pop_front();
                }
                // Repeat everything, including the mouse delta: a player turning steadily
                // keeps turning, which is the likelier guess. Either way the client gets
                // corrected if the guess was wrong.
                PlayerInput {
                    tick: t,
                    ..c.last_input
                }
            };
            // Repeat the *raw* input next time (a player who is unfrozen mid-hold keeps
            // running), but simulate the filtered one.
            c.last_input = input;
            let input = if c.frozen {
                input.without_actions()
            } else {
                input
            };
            c.state = step_with_volumes(
                &c.state,
                &input,
                &self.move_cfg,
                world,
                &self.volumes,
                self.dt,
            );
            c.applied = input;
            c.last_applied = t;
            // Forget events that are too old to matter.
            while c
                .events
                .front()
                .is_some_and(|e| t.0.saturating_sub(e.tick.0) > MAX_EVENT_AGE)
            {
                c.events.pop_front();
            }
        }
        t
    }

    /// True on ticks where snapshots should be sent (every `snapshot_interval` ticks).
    #[must_use]
    pub fn is_snapshot_tick(&self) -> bool {
        self.tick.0.is_multiple_of(self.cfg.snapshot_interval)
    }

    /// The logical snapshot of the current tick for client `id` (not encoded, not recorded).
    #[must_use]
    pub fn snapshot_for(&self, id: ClientId) -> Option<Snapshot> {
        let c = self.clients.get(&id)?;
        let players = self
            .clients
            .iter()
            .filter(|(other, _)| **other != id)
            .map(|(&other, oc)| RemotePlayer::from_state(other, &oc.state).with_combat(oc.public))
            .collect();
        // Events the client may not have yet: everything newer than the snapshot it last
        // acked (it has seen every event up to that one; see `GameEvent`).
        let events = c
            .events
            .iter()
            .filter(|e| c.acked.is_none_or(|a| e.tick > a))
            .copied()
            .collect();
        Some(Snapshot {
            tick: self.tick,
            last_processed_input: c.last_applied,
            input_repeated: c.last_repeated,
            input_slack: c
                .newest_received
                .map(|n| (i64::from(n.0) - i64::from(self.tick.0)).clamp(-128, 127) as i8),
            own: Some(c.state),
            players,
            own_combat: c.own_combat,
            projectiles: self.projectiles.clone(),
            events,
            items: self.items,
            replicated: self
                .replicated
                .iter()
                .filter(|e| c.relevant.as_ref().is_none_or(|r| r.contains(&e.id)))
                .cloned()
                .collect(),
        })
    }

    /// Build, encode and remember the snapshot of the current tick for client `id`.
    /// Returns `(snapshot tick, payload)`; the tick identifies the snapshot in
    /// [`ServerReplication::on_snapshot_acked`].
    ///
    /// Replicated components share the message with everything else, and a snapshot must
    /// fit one message ([`MAX_MESSAGE_SIZE`]). So when the replicated *changes* don't fit,
    /// only the first ones (by entity id) are sent this time, and the remembered snapshot
    /// says exactly what was sent: its replicated list is "the baseline's plus the changes
    /// that made it". The rest goes out in the next snapshots, which diff against it. The
    /// client always holds a consistent (if slightly behind) copy.
    pub fn build_snapshot(&mut self, id: ClientId) -> Option<(Tick, Vec<u8>)> {
        let mut snap = self.snapshot_for(id)?;
        let history = self.cfg.snapshot_history;
        let c = self.clients.get_mut(&id)?;
        let baseline = c.acked.and_then(|t| c.sent.iter().find(|s| s.tick == t));
        let mut bytes = snap.encode(baseline);
        if bytes.len() > MAX_MESSAGE_SIZE {
            // The baseline `encode` really used (it ignores baselines that are too old).
            let usable = baseline.filter(|b| {
                b.tick < snap.tick && snap.tick.0 - b.tick.0 <= super::messages::MAX_BASELINE_AGE
            });
            let base_ents: &[NetEntity] = usable.map_or(&[], |b| &b.replicated);
            let wanted = std::mem::replace(&mut snap.replicated, base_ents.to_vec());
            let without = snap.encode(baseline).len();
            let budget = MAX_MESSAGE_SIZE.saturating_sub(without + 16);
            snap.replicated = limit_changes(base_ents, &wanted, budget);
            bytes = snap.encode(baseline);
        }
        let is_full = super::Snapshot::peek_header(&bytes).is_ok_and(|(_, b)| b.is_none());
        c.stats.snapshots_sent += 1;
        c.stats.snapshot_bytes += bytes.len() as u64;
        c.stats.max_snapshot_bytes = c.stats.max_snapshot_bytes.max(bytes.len() as u64);
        if is_full {
            c.stats.full_snapshots_sent += 1;
        }
        let tick = snap.tick;
        if c.sent.back().is_some_and(|s| s.tick == tick) {
            c.sent.pop_back();
        }
        c.sent.push_back(snap);
        while c.sent.len() > history {
            c.sent.pop_front();
        }
        Some((tick, bytes))
    }

    /// Client `id` has received the snapshot of `tick` (the transport saw the packet acked,
    /// or the client said so in its input message). Integration: record the snapshot tick
    /// returned by [`ServerReplication::build_snapshot`] next to the transport's
    /// `SendTicket`, and call this for each ticket `drain_acked()` returns. Optional: the
    /// `last_snapshot` field of input messages already acks implicitly, just ~RTT/2 later. Future snapshots may be deltas against
    /// it. Unknown ticks (never sent, or forgotten) are ignored, so a lying client can only
    /// make its own snapshots bigger, never undecodable for someone else.
    pub fn on_snapshot_acked(&mut self, id: ClientId, tick: Tick) {
        let Some(c) = self.clients.get_mut(&id) else {
            return;
        };
        if c.acked.is_some_and(|a| a >= tick) {
            return;
        }
        if c.sent.iter().any(|s| s.tick == tick) {
            c.acked = Some(tick);
            // Every event up to that snapshot has arrived: stop repeating them.
            while c.events.front().is_some_and(|e| e.tick <= tick) {
                c.events.pop_front();
            }
        }
    }
}

/// `base` moved toward `wanted`: whole-entity changes (new, changed or gone) in id order,
/// as long as their estimated size fits `budget` bytes. Entities not taken keep their
/// baseline version (or stay absent / present).
fn limit_changes(base: &[NetEntity], wanted: &[NetEntity], budget: usize) -> Vec<NetEntity> {
    let find = |list: &[NetEntity], id: u32| {
        list.binary_search_by_key(&id, |e| e.id)
            .ok()
            .map(|i| list[i].clone())
    };
    let mut ids: Vec<u32> = wanted.iter().chain(base).map(|e| e.id).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut spent = 0;
    let mut out = Vec::with_capacity(wanted.len());
    for id in ids {
        let (w, b) = (find(wanted, id), find(base, id));
        let keep = if w == b {
            w
        } else {
            let cost = w.as_ref().map_or(6, NetEntity::full_size);
            if spent + cost <= budget {
                spent += cost;
                w
            } else {
                b
            }
        };
        out.extend(keep);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_engine::AabbWorld;
    use lg_math::Vec2;

    fn fwd(t: u32) -> PlayerInput {
        PlayerInput {
            tick: Tick(t),
            move_axis: Vec2::new(0.0, 1.0),
            ..Default::default()
        }
        .quantized()
    }

    fn send(server: &mut ServerReplication, id: ClientId, ticks: std::ops::RangeInclusive<u32>) {
        let inputs: Vec<_> = ticks.map(fwd).collect();
        server
            .receive_input(id, &InputMessage::new(&inputs, None).encode())
            .unwrap();
    }

    #[test]
    fn applies_one_input_per_tick_and_dedupes() {
        let world = AabbWorld::with_ground(0.0);
        let mut s = ServerReplication::new(ServerConfig::default(), MoveConfig::default());
        s.connect(1, Vec3::ZERO);
        send(&mut s, 1, 1..=3);
        send(&mut s, 1, 1..=4); // redundant copies of 1..3
        for _ in 0..4 {
            s.tick(&world);
        }
        let st = s.stats(1).unwrap();
        assert_eq!(st.inputs_applied, 4);
        assert_eq!(st.inputs_missed, 0);
        // Tick 5 has no input: repeated, then the late input for 5 is counted.
        s.tick(&world);
        send(&mut s, 1, 2..=6);
        let st = s.stats(1).unwrap();
        assert_eq!((st.inputs_missed, st.inputs_late), (1, 1));
        s.tick(&world);
        assert_eq!(s.stats(1).unwrap().inputs_applied, 5);
    }

    #[test]
    fn rejects_far_future_and_garbage() {
        let mut s = ServerReplication::new(ServerConfig::default(), MoveConfig::default());
        s.connect(1, Vec3::ZERO);
        send(&mut s, 1, 1000..=1001);
        assert_eq!(s.stats(1).unwrap().inputs_too_early, 2);
        assert!(s.receive_input(1, &[1, 2, 3]).is_err());
        assert_eq!(s.stats(1).unwrap().decode_errors, 1);
        assert_eq!(s.receive_input(99, &[1, 2, 3]), Ok(0)); // unknown client
    }

    #[test]
    fn deltas_only_after_ack() {
        let world = AabbWorld::with_ground(0.0);
        let mut s = ServerReplication::new(ServerConfig::default(), MoveConfig::default());
        s.connect(1, Vec3::ZERO);
        s.connect(2, Vec3::new(3.0, 0.0, 0.0));
        s.tick(&world);
        let (t1, b1) = s.build_snapshot(1).unwrap();
        assert_eq!(Snapshot::peek_header(&b1).unwrap().1, None);
        s.tick(&world);
        let (_, b2) = s.build_snapshot(1).unwrap();
        assert_eq!(
            Snapshot::peek_header(&b2).unwrap().1,
            None,
            "nothing acked yet"
        );
        s.on_snapshot_acked(1, Tick(999)); // never sent: ignored
        s.on_snapshot_acked(1, t1);
        s.tick(&world);
        let (_, b3) = s.build_snapshot(1).unwrap();
        assert_eq!(Snapshot::peek_header(&b3).unwrap().1, Some(t1));
        assert!(b3.len() < b1.len());
    }

    #[test]
    fn frozen_players_only_look() {
        let world = AabbWorld::with_ground(0.0);
        let mut s = ServerReplication::new(ServerConfig::default(), MoveConfig::default());
        s.connect(1, Vec3::ZERO);
        s.set_frozen(1, true);
        let inputs: Vec<_> = (1..=10)
            .map(|t| PlayerInput {
                look_delta: Vec2::new(0.01, 0.0),
                buttons: lg_engine::Buttons::FIRE,
                ..fwd(t)
            })
            .collect();
        s.receive_input(1, &InputMessage::new(&inputs, None).encode())
            .unwrap();
        for _ in 0..10 {
            s.tick(&world);
        }
        let st = s.state(1).unwrap();
        assert!(st.position.x.abs() < 1e-6 && st.position.z.abs() < 1e-6);
        assert!(st.yaw > 0.09, "looking around still works");
        assert_eq!(
            s.applied_input(1).unwrap().buttons,
            lg_engine::Buttons::NONE
        );
        s.set_frozen(1, false);
        send(&mut s, 1, 11..=11);
        s.tick(&world);
        assert!(s.state(1).unwrap().velocity.length() > 0.0);
    }

    #[test]
    fn events_repeat_until_acked() {
        use crate::replication::{GameEvent, GameEventKind};
        let world = AabbWorld::with_ground(0.0);
        let mut s = ServerReplication::new(ServerConfig::default(), MoveConfig::default());
        s.connect(1, Vec3::ZERO);
        let ev = |t: u32| GameEvent {
            tick: Tick(t),
            kind: GameEventKind::Hurt {
                attacker: 2,
                damage: 10,
            },
        };
        let t1 = s.tick(&world);
        s.push_event(1, ev(t1.0));
        let (a, _) = s.build_snapshot(1).unwrap();
        let t2 = s.tick(&world);
        s.push_event(1, ev(t2.0));
        assert_eq!(
            s.snapshot_for(1).unwrap().events.len(),
            2,
            "first one not acked yet"
        );
        let (_, _) = s.build_snapshot(1).unwrap();
        s.on_snapshot_acked(1, a);
        s.tick(&world);
        let events = s.snapshot_for(1).unwrap().events;
        assert_eq!(
            events,
            vec![ev(t2.0)],
            "the acked snapshot carried the first"
        );
    }

    /// Found by fuzzing (`replicator`): the encoder wrote components of any size, the
    /// decoder rejects the snapshot above 512 bytes.
    #[test]
    fn components_over_the_protocol_limits_are_left_out() {
        let mut s = ServerReplication::new(ServerConfig::default(), MoveConfig::default());
        s.connect(1, Vec3::ZERO);
        let big = |n: usize| vec![7u8; n];
        s.set_replicated(vec![
            NetEntity {
                id: 1,
                components: vec![
                    (0, big(MAX_NET_COMPONENT_BYTES)),
                    (1, big(MAX_NET_COMPONENT_BYTES + 1)),
                    (2, big(1)),
                ],
            },
            NetEntity {
                id: 2,
                components: (0..40).map(|i| (i, vec![i])).collect(),
            },
        ]);
        s.tick(&AabbWorld::with_ground(0.0));
        let (_, bytes) = s.build_snapshot(1).unwrap();
        let snap = Snapshot::decode(&bytes, None).expect("clients can read it");
        let sent = |i: usize| -> Vec<u8> {
            let e: &NetEntity = &snap.replicated[i];
            e.components.iter().map(|(index, _)| *index).collect()
        };
        assert_eq!(sent(0), [0, 2]);
        assert_eq!(sent(1).len(), MAX_NET_COMPONENTS_PER_ENTITY);
    }

    #[test]
    fn replicated_changes_beyond_the_budget_arrive_over_several_snapshots() {
        let world = AabbWorld::with_ground(0.0);
        let mut server = ServerReplication::new(ServerConfig::default(), MoveConfig::default());
        server.connect(1, Vec3::ZERO);
        // 100 entities x ~40 bytes = ~4 KB of replicated state: 4 messages' worth.
        let all: Vec<NetEntity> = (0..100)
            .map(|id| NetEntity {
                id,
                components: vec![(0, vec![id as u8; 32])],
            })
            .collect();
        server.set_replicated(all.clone());
        let mut client_base: Option<Snapshot> = None;
        let mut rounds = 0;
        loop {
            server.tick(&world);
            let (tick, bytes) = server.build_snapshot(1).unwrap();
            assert!(bytes.len() <= MAX_MESSAGE_SIZE, "{} bytes", bytes.len());
            let snap = Snapshot::decode(&bytes, client_base.as_ref()).unwrap();
            server.on_snapshot_acked(1, tick);
            rounds += 1;
            let done = snap.replicated == all;
            client_base = Some(snap);
            if done {
                break;
            }
            assert!(rounds < 10, "never converged");
        }
        assert!((4..=6).contains(&rounds), "{rounds} snapshots");
        // Relevance: an entity filtered out disappears from that client's view.
        server.set_relevant(1, Some([3, 4].into_iter().collect()));
        server.tick(&world);
        let (_, bytes) = server.build_snapshot(1).unwrap();
        let snap = Snapshot::decode(&bytes, client_base.as_ref()).unwrap();
        assert_eq!(
            snap.replicated.iter().map(|e| e.id).collect::<Vec<_>>(),
            [3, 4]
        );
    }
}
