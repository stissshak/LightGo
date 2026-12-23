//! The client's side of combat: predicting its own weapon, its own rockets and its own
//! shots' visuals, and turning server snapshots/messages into HUD data and effects.
//!
//! # What is predicted, what is not
//!
//! | thing                         | predicted? | why                                         |
//! |-------------------------------|------------|---------------------------------------------|
//! | ammo, fire cooldown, reload   | yes        | firing must feel instant; pure integer math |
//! | own tracer / muzzle effect    | yes        | cosmetic, from the predicted shot           |
//! | own rocket's flight           | yes        | deterministic; replaced by the server's     |
//! | damage, hits, deaths          | **never**  | only the server knows where everyone was    |
//! | knockback                     | no         | needs the server's explosion: one correction|
//! | item pickups                  | no         | contested: only the server knows who won    |
//!
//! Pickups that change the *weapon* state (ammo, weapons) would make the predicted weapon
//! state disagree with the server's from the pickup tick on. We know exactly what the
//! server did (the `Pickup` event names the tick and the item; the grant is integer math),
//! so before comparing we replay that grant on our predicted history at that tick
//! ([`ClientCombat::on_snapshot`]): a pickup never counts as a misprediction.
//!
//! The weapon state is reconciled like movement: each snapshot carries the server's
//! [`WeaponState`] after the snapshot tick; we keep our own predicted state per tick, and
//! when the server's differs we take it and replay our stored inputs after it.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use lg_core::Tick;
use lg_engine::combat::{
    FireMode, Loadout, MAX_HEALTH, Projectile, Shot, WeaponState, WeaponTable, hitboxes,
    raycast_world, shot_direction, step_projectile, view_direction, weapon_step,
};
use lg_engine::{AabbWorld, MoveConfig, MoveState, PlayerInput};
use lg_math::Vec3;
use lg_net::replication::{
    GameEventKind, OwnCombat, ProjectileState, ReliableMessage, RemoteView, Snapshot, quant,
};

use crate::hud::{
    CombatHud, DAMAGE_TAKEN_SECS, DamageTaken, HIT_MARKER_SECS, HitMarker, KILL_FEED_LINES,
    KILL_FEED_SECS, KillFeedEntry,
};

/// How long a tracer is drawn (s).
pub const TRACER_SECS: f32 = 0.08;
/// How long an explosion effect is drawn (s).
pub const EXPLOSION_SECS: f32 = 0.35;
/// Predicted ticks remembered for weapon replays (4 s, like movement).
const RING: usize = 256;
/// A predicted rocket the server hasn't confirmed this many ticks after its newest
/// snapshot passed the rocket's spawn tick was a misprediction: drop it.
const PREDICTED_ROCKET_GRACE: u32 = 8;

#[derive(Debug, Clone, Copy)]
struct WeaponEntry {
    tick: Tick,
    input: PlayerInput,
    state: WeaponState,
}

/// Most queued [`GameSound`]s kept when nobody drains them (the headless bot, tests).
const MAX_QUEUED_SOUNDS: usize = 64;

/// Something the player should *hear* this frame, for the client's audio
/// (`crates/lg_audio`). Presentation only: produced from the same predicted / received
/// data as the visual effects, never read back by the simulation. Drained with
/// [`ClientCombat::drain_sounds`] (via `NetSession::drain_sounds`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GameSound {
    /// We fired (predicted: heard the instant we click, like the tracer).
    OwnShot { weapon: u8 },
    /// Another player fired, at the moment the interpolated view shows it.
    RemoteShot { weapon: u8, position: Vec3 },
    /// A rocket exploded (anyone's), from the server.
    Explosion { position: Vec3 },
    /// The server confirmed one of our hits.
    HitConfirmed { headshot: bool, killed: bool },
    /// We took damage.
    Hurt { damage: u8 },
    /// We came back to life.
    Respawned,
    /// An item was taken at `position`; `own`: by us (play it loud, 2D), otherwise by
    /// someone else (positional, quieter). From the server's event: not predicted.
    Pickup { position: Vec3, own: bool },
}

/// A line to draw for a hitscan shot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tracer {
    pub from: Vec3,
    pub to: Vec3,
    pub age_secs: f32,
}

/// A projectile to draw.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProjectileView {
    pub position: Vec3,
    pub velocity: Vec3,
    pub owner: u32,
    pub weapon: u8,
    /// Still our local prediction (the server's copy hasn't arrived yet).
    pub predicted: bool,
}

/// An explosion to draw.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExplosionView {
    pub position: Vec3,
    pub weapon: u8,
    pub age_secs: f32,
}

/// Counters (tests, bot report).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClientCombatStats {
    pub shots_predicted: u64,
    pub weapon_corrections: u64,
    pub hits_confirmed: u64,
    pub kill_messages: u64,
    pub spawn_messages: u64,
    pub deaths_seen: u64,
    pub explosions_seen: u64,
    pub rockets_predicted: u64,
    pub rockets_confirmed: u64,
}

/// Client combat state; owned by [`NetSession`](crate::NetSession).
#[derive(Debug)]
pub struct ClientCombat {
    me: Option<u32>,
    cfg: MoveConfig,
    dt: f32,
    own: Option<OwnCombat>,
    /// Server-confirmed weapon state and its tick.
    base: Option<(Tick, WeaponState)>,
    ring: VecDeque<WeaponEntry>,
    last_event_tick: Option<Tick>,
    hit_markers: VecDeque<(Instant, HitMarker)>,
    kill_feed: VecDeque<(Instant, KillFeedEntry)>,
    damage_taken: VecDeque<(Instant, DamageTaken)>,
    tracers: VecDeque<(Instant, Vec3, Vec3)>,
    explosions: VecDeque<(Instant, Vec3, u8)>,
    predicted_rockets: Vec<Projectile>,
    remote_fire: BTreeMap<u32, u8>,
    /// Remote shots (player, weapon) waiting for the render time to reach their tick.
    pending_remote_shots: VecDeque<(Tick, u32, u8)>,
    stats: ClientCombatStats,
    /// Sounds for the client to play (see [`GameSound`]).
    sounds: Vec<GameSound>,
    /// Weapons we respawn with (the server's, from the welcome).
    loadout: Loadout,
    /// The weapon table we predict with (the server's, from the welcome).
    weapons: Arc<WeaponTable>,
    /// The level's pickup items (same numbering as the server's).
    items: lg_engine::PickupItems,
    /// Pickup events seen (tests): (tick, item, player).
    pickups_seen: Vec<(Tick, u8, u32)>,
}

impl ClientCombat {
    #[must_use]
    pub fn new(cfg: MoveConfig, tick_hz: u32) -> Self {
        Self {
            me: None,
            cfg,
            dt: 1.0 / tick_hz.max(1) as f32,
            own: None,
            base: None,
            ring: VecDeque::new(),
            last_event_tick: None,
            hit_markers: VecDeque::new(),
            kill_feed: VecDeque::new(),
            damage_taken: VecDeque::new(),
            tracers: VecDeque::new(),
            explosions: VecDeque::new(),
            predicted_rockets: Vec::new(),
            remote_fire: BTreeMap::new(),
            pending_remote_shots: VecDeque::new(),
            stats: ClientCombatStats::default(),
            sounds: Vec::new(),
            // The installed game's starting weapons (`crate::loadout`), the same value on
            // the server and every client of this build.
            loadout: crate::loadout(),
            weapons: crate::weapons(),
            items: lg_engine::PickupItems::default(),
            pickups_seen: Vec::new(),
        }
    }

    /// The weapons we respawn with: must equal the server's (the welcome carries it).
    pub fn set_loadout(&mut self, loadout: Loadout) {
        self.loadout = loadout;
    }

    /// The movement tuning (hitboxes, eye heights): the server's (from the welcome).
    pub fn set_move_config(&mut self, cfg: MoveConfig) {
        self.cfg = cfg;
    }

    /// The weapon table to predict with: the server's (the welcome carries it).
    pub fn set_weapons(&mut self, weapons: Arc<WeaponTable>) {
        self.weapons = weapons;
    }

    /// The weapon table in use.
    #[must_use]
    pub fn weapons(&self) -> &Arc<WeaponTable> {
        &self.weapons
    }

    /// The level's pickup items, built from the same file as the server's.
    pub fn set_pickups(&mut self, items: lg_engine::PickupItems) {
        self.items = items;
    }

    #[must_use]
    pub fn pickup_items(&self) -> &lg_engine::PickupItems {
        &self.items
    }

    /// Every pickup event received: (server tick, item, player). Tests and logs.
    #[must_use]
    pub fn pickups_seen(&self) -> &[(Tick, u8, u32)] {
        &self.pickups_seen
    }

    /// Replay a server-side weapon/ammo grant on our predicted weapon history: apply it
    /// to the predicted state at `tick` (the server applies it after that tick's weapon
    /// step, exactly where our ring entry for `tick` is), then re-step the later entries.
    /// If `tick` is no longer in the ring the server state we rebase on already has it.
    fn replay_grant(&mut self, tick: Tick, kind: &lg_engine::PickupKind) {
        let Some(i) = self.ring.iter().position(|e| e.tick == tick) else {
            return;
        };
        let mut v = lg_engine::pickup::Vitals {
            health: 0,
            armor: 0,
            weapon: self.ring[i].state,
        };
        if !lg_engine::pickup::apply_pickup(&self.weapons, kind, &mut v) {
            return;
        }
        self.ring[i].state = v.weapon;
        for j in i + 1..self.ring.len() {
            let e = self.ring[j];
            let (next, _) = self.step(&self.ring[j - 1].state, e.tick, &e.input);
            self.ring[j].state = next;
        }
    }

    /// Queue a sound; the oldest are dropped if nobody drains the queue.
    fn sound(&mut self, s: GameSound) {
        if self.sounds.len() >= MAX_QUEUED_SOUNDS {
            self.sounds.remove(0);
        }
        self.sounds.push(s);
    }

    /// The sounds produced since the last call (oldest first).
    pub fn drain_sounds(&mut self) -> Vec<GameSound> {
        std::mem::take(&mut self.sounds)
    }

    pub fn set_me(&mut self, id: u32) {
        self.me = Some(id);
    }

    #[must_use]
    pub fn stats(&self) -> ClientCombatStats {
        self.stats
    }

    /// Newest combat state from the server.
    #[must_use]
    pub fn own(&self) -> Option<&OwnCombat> {
        self.own.as_ref()
    }

    /// Must the input for `tick` be reduced to looking around (we are dead then)? The
    /// server applies exactly this rule from the tick after our death up to (excluding)
    /// the respawn tick, which the snapshot told us.
    #[must_use]
    pub fn frozen_at(&self, tick: Tick) -> bool {
        self.own
            .and_then(|o| o.respawn_tick)
            .is_some_and(|r| tick < r)
    }

    /// Our predicted weapon state now.
    #[must_use]
    pub fn weapon(&self) -> WeaponState {
        self.ring
            .back()
            .map(|e| e.state)
            .or(self.base.map(|b| b.1))
            .unwrap_or_default()
    }

    /// One weapon tick with the respawn rule: dead -> nothing; on the respawn tick the
    /// weapons are fresh (the server resets them right before that tick).
    fn step(
        &self,
        prev: &WeaponState,
        tick: Tick,
        input: &PlayerInput,
    ) -> (WeaponState, Option<Shot>) {
        match self.own.and_then(|o| o.respawn_tick) {
            Some(r) if tick < r => (*prev, None),
            Some(r) if tick == r => {
                let fresh = WeaponState::spawn_with(&self.weapons, &self.loadout);
                weapon_step(&self.weapons, &fresh, input, true)
            }
            _ => weapon_step(&self.weapons, prev, input, true),
        }
    }

    /// A snapshot became the newest one. Returns the tick range `[from, to)` whose
    /// predicted *movement* inputs must be frozen (we just learned we are dead).
    pub fn on_snapshot(&mut self, snap: &Snapshot, now: Instant) -> Option<(Tick, Tick)> {
        let mut freeze = None;
        // A weapon state impossible with our table (a buggy or hostile server) is ignored.
        if let Some(c) = snap.own_combat.filter(|c| c.weapon.is_valid(&self.weapons)) {
            let was = self.own;
            self.own = Some(c);
            match (was.and_then(|o| o.respawn_tick), c.respawn_tick) {
                (None, Some(r)) if was.is_some() => {
                    self.stats.deaths_seen += 1;
                    log::info!(
                        "You died (deaths {}); respawn in {:.1} s",
                        c.deaths,
                        (r.0.saturating_sub(snap.tick.0)) as f32 * self.dt
                    );
                    freeze = Some((snap.tick.next(), r));
                }
                (Some(_), None) => {
                    log::info!("You respawned with {} health", c.health);
                    self.sound(GameSound::Respawned);
                }
                _ => {}
            }
            // Our own ammo/weapon pickups: replay them on the prediction first (see the
            // module docs), so they don't count as mispredictions.
            let since = self.last_event_tick;
            let grants: Vec<(Tick, lg_engine::PickupKind)> = snap
                .events
                .iter()
                .filter(|e| since.is_none_or(|t| e.tick > t))
                .filter_map(|e| match e.kind {
                    GameEventKind::Pickup { item, player } if Some(player) == self.me => self
                        .items
                        .items
                        .get(usize::from(item))
                        .filter(|it| lg_engine::pickup::affects_weapons(&it.kind))
                        .map(|it| (e.tick, it.kind)),
                    _ => None,
                })
                .collect();
            for (tick, kind) in grants {
                self.replay_grant(tick, &kind);
            }
            // Weapon reconciliation (see the module docs).
            let s = snap.last_processed_input;
            if self
                .ring
                .iter()
                .find(|e| e.tick == s)
                .is_some_and(|e| e.state != c.weapon)
            {
                self.stats.weapon_corrections += 1;
            }
            while self.ring.front().is_some_and(|e| e.tick <= s) {
                self.ring.pop_front();
            }
            self.base = Some((s, c.weapon));
            let mut ws = c.weapon;
            for i in 0..self.ring.len() {
                let e = self.ring[i];
                let (next, _) = self.step(&ws, e.tick, &e.input);
                ws = next;
                self.ring[i].state = ws;
            }
        }

        // Events newer than the previous newest snapshot (older ones were seen there).
        let since = self.last_event_tick;
        for e in snap
            .events
            .iter()
            .filter(|e| since.is_none_or(|t| e.tick > t))
        {
            match e.kind {
                GameEventKind::Hit {
                    victim,
                    damage,
                    headshot,
                    killed,
                } => {
                    self.stats.hits_confirmed += 1;
                    log::info!(
                        "Hit player {victim} for {damage}{}{}",
                        if headshot { " (headshot)" } else { "" },
                        if killed { ", killed" } else { "" }
                    );
                    self.sound(GameSound::HitConfirmed { headshot, killed });
                    self.hit_markers.push_back((
                        now,
                        HitMarker {
                            victim,
                            damage,
                            headshot,
                            killed,
                            age_secs: 0.0,
                        },
                    ));
                }
                GameEventKind::Hurt { attacker, damage } => {
                    log::debug!("Hurt by player {attacker} for {damage}");
                    self.sound(GameSound::Hurt { damage });
                    self.damage_taken.push_back((
                        now,
                        DamageTaken {
                            attacker,
                            damage,
                            age_secs: 0.0,
                        },
                    ));
                }
                GameEventKind::Explosion { pos, weapon } => {
                    self.stats.explosions_seen += 1;
                    let position = quant::dequantize_pos(pos);
                    self.sound(GameSound::Explosion { position });
                    self.explosions.push_back((now, position, weapon));
                }
                GameEventKind::Pickup { item, player } => {
                    self.pickups_seen.push((e.tick, item, player));
                    if self.pickups_seen.len() > 256 {
                        self.pickups_seen.remove(0);
                    }
                    let own = Some(player) == self.me;
                    if let Some(it) = self.items.items.get(usize::from(item)) {
                        if own {
                            log::info!("Picked up {}", it.kind.label());
                        }
                        self.sound(GameSound::Pickup {
                            position: it.position,
                            own,
                        });
                    }
                }
            }
        }
        self.last_event_tick = Some(snap.tick);

        // Our rockets: the server's copy replaces the prediction (match by spawn tick).
        let me = self.me;
        let before = self.predicted_rockets.len();
        self.predicted_rockets.retain(|p| {
            let confirmed = snap
                .projectiles
                .iter()
                .any(|s| Some(s.owner) == me && s.spawn_tick == p.spawn_tick);
            // Subtract, don't add: the server chooses the ticks, and near `u32::MAX` a sum
            // would overflow.
            let stale = snap.tick.0.saturating_sub(p.spawn_tick.0) > PREDICTED_ROCKET_GRACE;
            !confirmed && !stale
        });
        self.stats.rockets_confirmed += (before - self.predicted_rockets.len()) as u64;

        // Remote shots: a changed fire counter means they fired (when the render time
        // reaches this snapshot: a sound, and for hitscan weapons a tracer).
        for p in &snap.players {
            let prev = self.remote_fire.insert(p.id, p.fire_seq);
            if prev.is_some_and(|f| f != p.fire_seq) && p.alive {
                self.pending_remote_shots
                    .push_back((snap.tick, p.id, p.weapon));
            }
        }
        // Forget players who left. Otherwise a server that keeps inventing ids grows this map
        // forever, and a new player who gets a leaver's id "fires" a phantom shot on arrival
        // (their counter starts at 0, the remembered one did not).
        self.remote_fire
            .retain(|id, _| snap.players.iter().any(|p| p.id == *id));
        while self.pending_remote_shots.len() > 64 {
            self.pending_remote_shots.pop_front();
        }
        freeze
    }

    /// A reliable message arrived.
    pub fn on_reliable(&mut self, msg: &ReliableMessage, now: Instant) {
        match *msg {
            ReliableMessage::Kill {
                killer,
                victim,
                weapon,
                headshot,
                ..
            } => {
                self.stats.kill_messages += 1;
                let name = self.weapons.name(weapon).to_owned();
                let involves_you = self.me.is_some_and(|m| m == killer || m == victim);
                log::info!(
                    "Kill feed: player {killer} [{name}{}] player {victim}{}",
                    if headshot { ", headshot" } else { "" },
                    if involves_you { "  <- you" } else { "" }
                );
                self.kill_feed.push_back((
                    now,
                    KillFeedEntry {
                        killer,
                        victim,
                        weapon: name,
                        headshot,
                        involves_you,
                        age_secs: 0.0,
                    },
                ));
                while self.kill_feed.len() > KILL_FEED_LINES {
                    self.kill_feed.pop_front();
                }
            }
            ReliableMessage::Spawn { player, .. } => {
                self.stats.spawn_messages += 1;
                log::debug!("Player {player} respawned");
            }
        }
    }

    /// We just predicted `tick` (fresh, not a replay) with `input`; `state` is our
    /// predicted movement state after it. Steps the weapon and makes the local effects.
    pub fn on_predicted(
        &mut self,
        tick: Tick,
        input: &PlayerInput,
        state: &MoveState,
        world: &AabbWorld,
        remotes: &[RemoteView],
        now: Instant,
    ) {
        let prev = self.weapon();
        let (ws, shot) = self.step(&prev, tick, input);
        self.ring.push_back(WeaponEntry {
            tick,
            input: *input,
            state: ws,
        });
        while self.ring.len() > RING {
            self.ring.pop_front();
        }

        // Our rockets in flight move one tick (level only: the server decides hits).
        let dt = self.dt;
        let weapons = Arc::clone(&self.weapons);
        self.predicted_rockets.retain_mut(|p| {
            if p.spawn_tick >= tick {
                return true;
            }
            let (moved, impact) = step_projectile(&weapons, p, tick, world, &[], dt);
            *p = moved;
            impact.is_none()
        });

        let Some(shot) = shot else {
            return;
        };
        let me = self.me.unwrap_or(0);
        self.stats.shots_predicted += 1;
        self.sound(GameSound::OwnShot {
            weapon: shot.weapon,
        });
        let eye = state.eye_position();
        let dir = shot_direction(&weapons, state.yaw, state.pitch, shot, tick, me);
        match weapons.def(shot.weapon).fire {
            FireMode::Hitscan(h) => {
                let mut dist = raycast_world(world, eye, dir, h.range).unwrap_or(h.range);
                // Stop at remote players as we see them (cosmetic only).
                for r in remotes.iter().filter(|r| r.state.alive) {
                    let b = hitboxes(r.state.position, r.state.crouched, &self.cfg);
                    if let Some((d, _)) = b.ray_hit(eye, dir, dist) {
                        dist = d;
                    }
                }
                // Start a little below and ahead of the eye, where a gun would be, so the
                // tracer is visible from first person.
                let muzzle = eye + dir * 0.4 - Vec3::Y * 0.12;
                self.tracers.push_back((now, muzzle, eye + dir * dist));
            }
            FireMode::Projectile(_) => {
                if let Some(p) = Projectile::launch(&weapons, 0, shot.weapon, me, tick, eye, dir) {
                    self.stats.rockets_predicted += 1;
                    self.predicted_rockets.push(p);
                }
            }
        }
    }

    /// Turn remote shots whose tick the render time has reached into tracers, and expire
    /// old effects. Call once per frame after the snapshots.
    pub fn update_effects(
        &mut self,
        render_tick: Option<f64>,
        remotes: &[RemoteView],
        world: &AabbWorld,
        now: Instant,
    ) {
        if let Some(render) = render_tick {
            while let Some(&(tick, id, weapon)) = self.pending_remote_shots.front() {
                if f64::from(tick.0) > render {
                    break;
                }
                self.pending_remote_shots.pop_front();
                let Some(r) = remotes.iter().find(|r| r.id == id) else {
                    continue;
                };
                let eye_h = if r.state.crouched {
                    self.cfg.crouch_eye_height
                } else {
                    self.cfg.stand_eye_height
                };
                let eye = r.state.position + Vec3::Y * eye_h;
                self.sound(GameSound::RemoteShot {
                    weapon,
                    position: eye,
                });
                let hitscan = match self.weapons.get(weapon).map(|w| w.fire) {
                    Some(FireMode::Hitscan(h)) => Some(h),
                    _ => None,
                };
                let Some(h) = hitscan else {
                    continue;
                };
                let dir = view_direction(r.state.yaw, r.state.pitch);
                let range = h.range;
                let dist = raycast_world(world, eye, dir, range).unwrap_or(range);
                self.tracers
                    .push_back((now, eye + dir * 0.5, eye + dir * dist));
            }
        }
        let age = |t: Instant| now.saturating_duration_since(t).as_secs_f32();
        while self.tracers.front().is_some_and(|t| age(t.0) > TRACER_SECS) {
            self.tracers.pop_front();
        }
        while self
            .explosions
            .front()
            .is_some_and(|e| age(e.0) > EXPLOSION_SECS)
        {
            self.explosions.pop_front();
        }
        while self
            .hit_markers
            .front()
            .is_some_and(|h| age(h.0) > HIT_MARKER_SECS)
        {
            self.hit_markers.pop_front();
        }
        while self
            .kill_feed
            .front()
            .is_some_and(|k| age(k.0) > KILL_FEED_SECS)
        {
            self.kill_feed.pop_front();
        }
        while self
            .damage_taken
            .front()
            .is_some_and(|d| age(d.0) > DAMAGE_TAKEN_SECS)
        {
            self.damage_taken.pop_front();
        }
    }

    #[must_use]
    pub fn tracers(&self, now: Instant) -> Vec<Tracer> {
        self.tracers
            .iter()
            .map(|&(t, from, to)| Tracer {
                from,
                to,
                age_secs: now.saturating_duration_since(t).as_secs_f32(),
            })
            .collect()
    }

    #[must_use]
    pub fn explosions(&self, now: Instant) -> Vec<ExplosionView> {
        self.explosions
            .iter()
            .map(|&(t, position, weapon)| ExplosionView {
                position,
                weapon,
                age_secs: now.saturating_duration_since(t).as_secs_f32(),
            })
            .collect()
    }

    /// Projectiles to draw. Our own (server-confirmed or predicted) are shown on *our*
    /// timeline (`client_time`, where our predicted self is), everyone else's at the
    /// interpolation `render_tick`, like remote players: a rocket must come out of the
    /// barrel the player sees. Positions are extrapolated from the snapshot sample along
    /// the velocity and stopped at walls (the server's explosion arrives later).
    #[must_use]
    pub fn projectiles(
        &self,
        snap: Option<&Snapshot>,
        client_time: Option<f64>,
        render_tick: Option<f64>,
        world: &AabbWorld,
    ) -> Vec<ProjectileView> {
        let mut out = Vec::new();
        if let Some(snap) = snap {
            for p in &snap.projectiles {
                let own = Some(p.owner) == self.me;
                let at = if own { client_time } else { render_tick };
                let dt_ticks = at.map_or(0.0, |t| t - f64::from(snap.tick.0)) as f32;
                out.push(ProjectileView {
                    position: extrapolate(p, dt_ticks * self.dt, world),
                    velocity: p.velocity(),
                    owner: p.owner,
                    weapon: p.weapon,
                    predicted: false,
                });
            }
        }
        for p in &self.predicted_rockets {
            out.push(ProjectileView {
                position: p.position,
                velocity: p.velocity,
                owner: p.owner,
                weapon: p.weapon,
                predicted: true,
            });
        }
        out
    }

    /// The HUD data for this frame.
    #[must_use]
    pub fn hud(&self, now: Instant, newest_tick: Option<Tick>) -> CombatHud {
        let age = |t: Instant| now.saturating_duration_since(t).as_secs_f32();
        let own = self.own.unwrap_or_default();
        let ws = self.weapon();
        let def = ws.def(&self.weapons);
        let respawn_in_secs = own.respawn_tick.map(|r| {
            let left = r.0.saturating_sub(newest_tick.map_or(0, |t| t.0));
            left as f32 * self.dt
        });
        CombatHud {
            player_id: self.me,
            health: own.health,
            max_health: MAX_HEALTH,
            alive: own.alive(),
            respawn_in_secs,
            weapon_slot: ws.slot,
            weapon_name: def.name.clone(),
            ammo: ws.current_ammo(),
            magazine: def.magazine,
            reserve: ws.current_reserve(),
            armor: own.armor,
            owned_weapons: ws.owned,
            reloading: ws.reload_left > 0,
            reload_progress: if ws.reload_left > 0 {
                1.0 - f32::from(ws.reload_left) / f32::from(def.reload_ticks.max(1))
            } else {
                0.0
            },
            kills: own.kills,
            deaths: own.deaths,
            hit_markers: self
                .hit_markers
                .iter()
                .map(|&(t, h)| HitMarker {
                    age_secs: age(t),
                    ..h
                })
                .collect(),
            kill_feed: self
                .kill_feed
                .iter()
                .map(|(t, k)| KillFeedEntry {
                    age_secs: age(*t),
                    ..k.clone()
                })
                .collect(),
            damage_taken: self
                .damage_taken
                .iter()
                .map(|&(t, d)| DamageTaken {
                    age_secs: age(t),
                    ..d
                })
                .collect(),
        }
    }
}

/// `p` moved `secs` seconds along its velocity (negative = back in time), not through
/// walls. Rendering only.
fn extrapolate(p: &ProjectileState, secs: f32, world: &AabbWorld) -> Vec3 {
    let from = p.position();
    let delta = p.velocity() * secs;
    let len = delta.length();
    if len < 1e-5 {
        return from;
    }
    let dir = delta / len;
    let stop = raycast_world(world, from, dir, len).unwrap_or(len);
    from + dir * stop
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_engine::combat::LAUNCHER;
    use lg_net::replication::RemotePlayer;

    fn combat() -> ClientCombat {
        ClientCombat::new(MoveConfig::default(), 64)
    }

    /// Found by fuzzing (`client_dispatch`): "is this rocket's grace period over?" added to
    /// a tick the server chose, which overflowed for ticks near `u32::MAX`.
    #[test]
    fn rockets_at_the_end_of_time_do_not_overflow() {
        let mut c = combat();
        let spawn = Tick(u32::MAX - 2);
        let table = WeaponTable::builtin();
        let rocket = Projectile::launch(&table, 0, LAUNCHER, 1, spawn, Vec3::Y, Vec3::X).unwrap();
        c.predicted_rockets.push(rocket);
        let at = |tick: u32| Snapshot {
            tick: Tick(tick),
            ..Snapshot::default()
        };
        c.on_snapshot(&at(u32::MAX - 1), Instant::now());
        assert_eq!(
            c.predicted_rockets.len(),
            1,
            "still within its grace period"
        );
        // The rule itself is unchanged: kept 8 ticks past its spawn tick, not 9.
        c.predicted_rockets[0].spawn_tick = Tick(100);
        c.on_snapshot(&at(108), Instant::now());
        assert_eq!(c.predicted_rockets.len(), 1);
        c.on_snapshot(&at(109), Instant::now());
        assert!(c.predicted_rockets.is_empty());
    }

    /// The fire counters of players who left were kept forever.
    #[test]
    fn players_who_left_are_forgotten() {
        let mut c = combat();
        let snap = |tick: u32, id: u32, fire_seq: u8| Snapshot {
            tick: Tick(tick),
            players: vec![RemotePlayer {
                fire_seq,
                alive: true,
                ..RemotePlayer::from_state(id, &MoveState::default())
            }],
            ..Snapshot::default()
        };
        for t in 1..500 {
            c.on_snapshot(&snap(t, 1000 + t, 9), Instant::now());
            assert_eq!(c.remote_fire.len(), 1);
        }
        assert!(c.pending_remote_shots.is_empty());
        // Somebody new with an old id has not fired yet; their next shot counts.
        c.on_snapshot(&snap(500, 1001, 0), Instant::now());
        assert!(c.pending_remote_shots.is_empty(), "phantom shot");
        c.on_snapshot(&snap(501, 1001, 1), Instant::now());
        assert_eq!(c.pending_remote_shots.len(), 1);
    }
}
