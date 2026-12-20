//! The server's combat rules: weapons firing, lag-compensated hitscan, rockets, splash
//! damage + knockback, health, deaths and respawns.
//!
//! Only the server runs this. The client predicts its own *weapon* (ammo, cooldown, reload,
//! via the same `lg_engine::combat::weapon_step`) and its own rockets' flight, but it never
//! applies damage: who got hurt is decided here and arrives as snapshot state and events.
//!
//! # One server tick, combat-wise
//!
//! ```text
//! before_tick(t):  dead players whose respawn tick is t respawn (teleport, full health,
//!                  fresh weapons, unfreeze) BEFORE movement runs, so their input for t
//!                  already moves them from the spawn point.
//! (movement for t: ServerReplication::tick)
//! after_tick(t):   1. record everyone's hitbox pose for lag compensation
//!                  2. step existing rockets (current positions, not rewound) -> explosions
//!                  3. every player's weapon_step with the input just simulated -> shots
//!                     (hitscan: rewound check; launcher: spawn a rocket)
//!                  -> returns this tick's damage as a list of `DamageEvent`s
//! (the caller, `GameServer`, runs the game's `on_damage` hooks on each one: modify,
//!  cancel; see `crate::rules`)
//! apply_damage(t): 4. each surviving event -> hit/hurt events, deaths, kill feed
//! finish_tick(t):  5. knockback of the surviving events (changes velocity: the next
//!                     movement tick uses it)
//!                  6. publish combat state + projectiles to replication for snapshots
//! ```
//!
//! The weapon numbers come from the game's [`WeaponTable`] (an `Arc`, shared with the
//! welcome message the clients predict from).
//!
//! Why collect damage first and apply it in step 4? Fairness: two players who shoot each
//! other on the same tick both hit (a "trade"), no matter whose id is lower. Everyone's
//! weapon fires based on the state at the *start* of the tick.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lg_core::Tick;
use lg_engine::combat::{
    FireMode, Hitboxes, ImpactKind, Loadout, MAX_HEALTH, Projectile, RESPAWN_TICKS, WeaponState,
    WeaponTable, absorb_damage, hitboxes, raycast_world, shot_direction, splash_factor,
    step_projectile, weapon_step,
};
use lg_engine::{AabbWorld, MoveConfig, MoveState};
use lg_math::Vec3;
use lg_net::replication::{
    GameEvent, GameEventKind, OwnCombat, ProjectileState, PublicCombat, ReliableMessage,
    ServerReplication, quant,
};

use crate::lagcomp::{LagCompensation, Pose};
use crate::rules::{DamageEvent, DamageKind, KillEvent};
use crate::spawn::respawn_point;

/// Knockback can't push anyone faster than this (m/s): stacked explosions would otherwise
/// launch players across the map.
const MAX_KNOCKBACK_SPEED: f32 = 30.0;

/// One player's fighting state on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fighter {
    /// 0..=200 (above 100: overheal, decaying 1/s).
    pub health: u8,
    /// 0..=100, absorbs 2/3 of damage. 0 on every spawn.
    pub armor: u8,
    /// `Some(t)`: dead, respawns at the start of tick `t`.
    pub respawn_tick: Option<Tick>,
    pub weapon: WeaponState,
    pub kills: u16,
    pub deaths: u16,
    /// Shots fired (wrapping), replicated so others can draw tracers.
    pub fire_seq: u8,
}

impl Default for Fighter {
    fn default() -> Self {
        Self {
            health: MAX_HEALTH,
            armor: 0,
            respawn_tick: None,
            weapon: WeaponState::default(),
            kills: 0,
            deaths: 0,
            fire_seq: 0,
        }
    }
}

impl Fighter {
    #[must_use]
    pub fn alive(&self) -> bool {
        self.respawn_tick.is_none()
    }

    /// A fresh fighter with `loadout`'s weapons from `table`.
    #[must_use]
    pub fn spawn(table: &WeaponTable, loadout: &Loadout) -> Self {
        Self {
            weapon: WeaponState::spawn_with(table, loadout),
            ..Self::default()
        }
    }

    fn own(&self) -> OwnCombat {
        OwnCombat {
            health: self.health,
            armor: self.armor,
            respawn_tick: self.respawn_tick,
            weapon: self.weapon,
            kills: self.kills,
            deaths: self.deaths,
        }
    }

    fn public(&self) -> PublicCombat {
        PublicCombat {
            alive: self.alive(),
            weapon: self.weapon.slot,
            fire_seq: self.fire_seq,
        }
    }
}

/// Counters for the status log and tests.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CombatStats {
    pub hitscan_shots: u64,
    pub hitscan_hits: u64,
    pub headshots: u64,
    pub rockets_fired: u64,
    pub explosions: u64,
    /// Damage instances applied (one per hit or per player caught in an explosion).
    pub damage_events: u64,
    pub damage_total: u64,
    pub kills: u64,
    pub respawns: u64,
    /// Largest rewind used by a hitscan shot (ticks).
    pub max_rewind_ticks: f64,
}

/// Messages for the reliable channel produced by a combat step; the caller sends each to
/// every client.
#[derive(Debug, Default)]
pub struct CombatOutbox {
    pub reliable: Vec<ReliableMessage>,
}

/// All combat state of a running game.
pub struct Combat {
    fighters: BTreeMap<u32, Fighter>,
    projectiles: Vec<Projectile>,
    next_projectile_id: u16,
    history: LagCompensation,
    cfg: MoveConfig,
    dt: f32,
    tick_hz: u32,
    stats: CombatStats,
    loadout: Loadout,
    weapons: Arc<WeaponTable>,
    /// Ticks from death to respawn (game modes change it: `crate::rules::ModeConfig`).
    respawn_ticks: u32,
}

fn to_damage(x: f32) -> u8 {
    // `round` is exact (no platform math), the clamp keeps any hit at >= 1 point.
    x.round().clamp(1.0, 255.0) as u8
}

impl Combat {
    #[must_use]
    pub fn new(cfg: MoveConfig, tick_hz: u32) -> Self {
        Self {
            fighters: BTreeMap::new(),
            projectiles: Vec::new(),
            next_projectile_id: 1,
            history: LagCompensation::new(),
            cfg,
            dt: 1.0 / tick_hz.max(1) as f32,
            tick_hz: tick_hz.max(1),
            stats: CombatStats::default(),
            // The installed game's starting weapons (`crate::loadout`); clients get the
            // server's in the welcome message.
            loadout: crate::loadout(),
            weapons: crate::weapons(),
            respawn_ticks: RESPAWN_TICKS,
        }
    }

    /// Use this weapon table (default: [`crate::weapons`]). Set it before players join:
    /// clients learn the table in the welcome message.
    pub fn set_weapons(&mut self, weapons: Arc<WeaponTable>) {
        self.weapons = weapons;
    }

    /// The weapon table in use.
    #[must_use]
    pub fn weapons(&self) -> &Arc<WeaponTable> {
        &self.weapons
    }

    /// Ticks from death to respawn for future deaths (default 3 s).
    pub fn set_respawn_ticks(&mut self, ticks: u32) {
        self.respawn_ticks = ticks.max(1);
    }

    /// Respawn player `id` at the start of tick `at` (dead or alive: a living player is
    /// "killed" without a death being counted and freezes until then; used by game modes
    /// to restart a match). `None` respawns on the next tick (see `before_tick`).
    pub fn schedule_respawn(&mut self, id: u32, at: Tick, rep: &mut ServerReplication) {
        if let Some(f) = self.fighters.get_mut(&id) {
            f.respawn_tick = Some(at);
            rep.set_frozen(id, true);
            rep.set_combat(id, f.own(), f.public());
        }
    }

    /// Reset everyone's kill and death counters (a new match).
    pub fn reset_counters(&mut self, rep: &mut ServerReplication) {
        for (&id, f) in &mut self.fighters {
            f.kills = 0;
            f.deaths = 0;
            rep.set_combat(id, f.own(), f.public());
        }
    }

    /// Publish player `id`'s combat state after a change made through
    /// [`Combat::fighter_mut`].
    pub fn publish(&self, id: u32, rep: &mut ServerReplication) {
        if let Some(f) = self.fighters.get(&id) {
            rep.set_combat(id, f.own(), f.public());
        }
    }

    /// Ids of all fighters (ascending).
    pub fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.fighters.keys().copied()
    }

    /// The weapons players (re)spawn with. Clients must use the same loadout
    /// (`NetSession::set_loadout`), or their respawn-tick weapon prediction is corrected.
    pub fn set_loadout(&mut self, loadout: Loadout) {
        self.loadout = loadout;
    }

    #[must_use]
    pub fn loadout(&self) -> Loadout {
        self.loadout
    }

    /// Apply a pickup to player `id` if it is alive and the item would do something
    /// (see `lg_engine::pickup::apply_pickup`). Publishes the new state for snapshots.
    /// Returns whether the item was taken.
    pub fn apply_pickup(
        &mut self,
        id: u32,
        kind: &lg_engine::PickupKind,
        rep: &mut ServerReplication,
    ) -> bool {
        let Some(f) = self.fighters.get_mut(&id) else {
            return false;
        };
        if !f.alive() {
            return false;
        }
        let mut v = lg_engine::pickup::Vitals {
            health: f.health,
            armor: f.armor,
            weapon: f.weapon,
        };
        if !lg_engine::pickup::apply_pickup(&self.weapons, kind, &mut v) {
            return false;
        }
        f.health = v.health;
        f.armor = v.armor;
        f.weapon = v.weapon;
        rep.set_combat(id, f.own(), f.public());
        true
    }

    /// Mutable access for tests and tools (e.g. to hurt a player before a health pack).
    pub fn fighter_mut(&mut self, id: u32) -> Option<&mut Fighter> {
        self.fighters.get_mut(&id)
    }

    /// A new player joins, alive with full health. Publishes the state right away so the
    /// very first snapshot carries it.
    pub fn add_player(&mut self, id: u32, rep: &mut ServerReplication) {
        let f = Fighter::spawn(&self.weapons, &self.loadout);
        rep.set_combat(id, f.own(), f.public());
        self.fighters.insert(id, f);
    }

    pub fn remove_player(&mut self, id: u32) {
        self.fighters.remove(&id);
    }

    #[must_use]
    pub fn fighter(&self, id: u32) -> Option<&Fighter> {
        self.fighters.get(&id)
    }

    #[must_use]
    pub fn stats(&self) -> CombatStats {
        self.stats
    }

    #[must_use]
    pub fn projectiles(&self) -> &[Projectile] {
        &self.projectiles
    }

    /// Respawn everyone whose respawn tick is `next` (or earlier). Call before simulating
    /// tick `next`.
    pub fn before_tick(
        &mut self,
        next: Tick,
        rep: &mut ServerReplication,
        world: &AabbWorld,
        out: &mut CombatOutbox,
    ) {
        let due: Vec<u32> = self
            .fighters
            .iter()
            .filter(|(_, f)| f.respawn_tick.is_some_and(|t| t <= next))
            .map(|(&id, _)| id)
            .collect();
        for id in due {
            let enemies: Vec<Vec3> = self
                .fighters
                .iter()
                .filter(|&(&other, f)| other != id && f.alive())
                .filter_map(|(&other, _)| rep.state(other).map(|s| s.position))
                .collect();
            let (pos, yaw) = respawn_point(id as usize, world, &self.cfg, &enemies);
            rep.set_state(
                id,
                MoveState {
                    yaw,
                    ..MoveState::new(pos, &self.cfg)
                },
            );
            rep.set_frozen(id, false);
            if let Some(f) = self.fighters.get_mut(&id) {
                *f = Fighter {
                    kills: f.kills,
                    deaths: f.deaths,
                    fire_seq: f.fire_seq,
                    ..Fighter::spawn(&self.weapons, &self.loadout)
                };
                rep.set_combat(id, f.own(), f.public());
            }
            self.stats.respawns += 1;
            out.reliable.push(ReliableMessage::Spawn {
                tick: next,
                player: id,
            });
        }
    }

    /// Steps 1-3 after movement simulated `tick` (see the module docs): hitboxes,
    /// rockets, weapons. Returns this tick's damage, in a deterministic order (rocket
    /// explosions first, then hitscan hits, each in player-id order), for the caller to
    /// pass through the game's hooks and then to [`Combat::apply_damage`] +
    /// [`Combat::finish_tick`].
    pub fn after_tick(
        &mut self,
        tick: Tick,
        rep: &mut ServerReplication,
        world: &AabbWorld,
    ) -> Vec<DamageEvent> {
        let ids: Vec<u32> = rep.client_ids().collect();

        // 1. Poses for lag compensation (after movement, alive as of the tick's start).
        let poses: Vec<(u32, Pose)> = ids
            .iter()
            .filter_map(|&id| {
                let s = rep.state(id)?;
                Some((
                    id,
                    Pose {
                        feet: s.position,
                        crouched: s.crouched,
                        alive: self.fighters.get(&id).is_some_and(Fighter::alive),
                    },
                ))
            })
            .collect();
        let current: Vec<(u32, Hitboxes)> = poses
            .iter()
            .filter(|(_, p)| p.alive)
            .map(|&(id, p)| (id, hitboxes(p.feet, p.crouched, &self.cfg)))
            .collect();
        self.history.record(tick, poses);
        let alive_now: BTreeSet<u32> = current.iter().map(|&(id, _)| id).collect();

        let mut damage: Vec<DamageEvent> = Vec::new();

        // 2. Rockets in flight. They test the *current* hitboxes: a rocket is a server
        // entity everyone sees (late) at the same place, there is no single "what the
        // shooter saw" to rewind to. See docs/learn/07.
        let mut flying = Vec::with_capacity(self.projectiles.len());
        for p in std::mem::take(&mut self.projectiles) {
            let (moved, impact) =
                step_projectile(&self.weapons, &p, tick, world, &current, self.dt);
            match impact {
                None => flying.push(moved),
                Some(i) if i.kind == ImpactKind::Expired => {}
                Some(i) => {
                    self.explode(tick, i.point, &p, &current, world, rep, &mut damage);
                }
            }
        }
        self.projectiles = flying;

        // 3. Weapons.
        for &id in &ids {
            let (Some(state), Some(&input)) = (rep.state(id).copied(), rep.applied_input(id))
            else {
                continue;
            };
            let Some(f) = self.fighters.get_mut(&id) else {
                continue;
            };
            let (weapon, shot) = weapon_step(&self.weapons, &f.weapon, &input, f.alive());
            f.weapon = weapon;
            let Some(shot) = shot else {
                continue;
            };
            f.fire_seq = f.fire_seq.wrapping_add(1);
            let eye = state.eye_position();
            let dir = shot_direction(&self.weapons, state.yaw, state.pitch, shot, tick, id);
            let def = self.weapons.def(shot.weapon);
            match def.fire {
                FireMode::Hitscan(h) => {
                    self.stats.hitscan_shots += 1;
                    let rewind =
                        f64::from(tick.0) - LagCompensation::rewind_target(tick, input.view_age);
                    self.stats.max_rewind_ticks = self.stats.max_rewind_ticks.max(rewind);
                    let hit = self.history.hitscan(
                        world,
                        &self.cfg,
                        id,
                        eye,
                        dir,
                        h.range,
                        tick,
                        input.view_age,
                        &|v| alive_now.contains(&v),
                    );
                    if let Some(hit) = hit {
                        self.stats.hitscan_hits += 1;
                        let headshot = hit.zone == lg_engine::combat::HitZone::Head;
                        if headshot {
                            self.stats.headshots += 1;
                        }
                        let mult = if headshot {
                            def.headshot_multiplier
                        } else {
                            1.0
                        };
                        damage.push(DamageEvent {
                            tick,
                            attacker: id,
                            victim: hit.victim,
                            amount: to_damage(def.damage * mult * h.falloff(hit.distance)),
                            weapon: shot.weapon,
                            headshot,
                            kind: DamageKind::Hitscan,
                            knockback: Vec3::ZERO,
                        });
                    }
                }
                FireMode::Projectile(_) => {
                    let pid = self.allocate_projectile_id();
                    let p = Projectile::launch(&self.weapons, pid, shot.weapon, id, tick, eye, dir);
                    if let Some(p) = p {
                        self.stats.rockets_fired += 1;
                        self.projectiles.push(p);
                    }
                }
            }
        }

        damage
    }

    /// Steps 5-6 (see the module docs): knockback from the damage that was applied
    /// (`applied`: the events that survived the hooks, in order), overheal decay, and
    /// publishing the combat state for snapshots.
    pub fn finish_tick(
        &mut self,
        tick: Tick,
        applied: &[DamageEvent],
        rep: &mut ServerReplication,
    ) {
        // 5. Knockback: a velocity change, so it belongs to the authoritative movement
        // state. The owning client can't predict it (it doesn't know where the rocket
        // explodes until the server says), so it gets one correction per knockback.
        // Only explosions push (hitscan carries no knockback).
        let knockback = applied
            .iter()
            .filter(|d| d.kind == DamageKind::Splash)
            .map(|d| (d.victim, d.knockback));
        for (id, dv) in knockback {
            if let Some(&s) = rep.state(id) {
                let mut s = s;
                s.velocity += dv;
                let speed = s.velocity.length();
                if speed > MAX_KNOCKBACK_SPEED {
                    s.velocity *= MAX_KNOCKBACK_SPEED / speed;
                }
                if dv.y > 0.0 {
                    // Leave the ground, or the next ground move would zero the upward
                    // velocity (movement keeps grounded players on the floor).
                    s.on_ground = false;
                    s.ground_normal = Vec3::ZERO;
                }
                rep.set_state(id, s);
            }
        }

        // 6. Overheal decays (1 point per second above 100), then publish for snapshots.
        for f in self.fighters.values_mut() {
            f.health = lg_engine::pickup::decay_overheal(f.health, tick, self.tick_hz);
        }
        for (&id, f) in &self.fighters {
            rep.set_combat(id, f.own(), f.public());
        }
        rep.set_projectiles(
            self.projectiles
                .iter()
                .map(|p| ProjectileState {
                    id: p.id,
                    weapon: p.weapon,
                    owner: p.owner,
                    spawn_tick: p.spawn_tick,
                    pos: quant::quantize_pos(p.position),
                    vel: quant::quantize_vel(p.velocity),
                })
                .collect(),
        );
    }

    fn allocate_projectile_id(&mut self) -> u16 {
        loop {
            let id = self.next_projectile_id;
            self.next_projectile_id = self.next_projectile_id.wrapping_add(1).max(1);
            if !self.projectiles.iter().any(|p| p.id == id) {
                return id;
            }
        }
    }

    /// Splash damage + knockback around `center`, and an explosion event for everyone.
    #[allow(clippy::too_many_arguments)]
    fn explode(
        &mut self,
        tick: Tick,
        center: Vec3,
        p: &Projectile,
        targets: &[(u32, Hitboxes)],
        world: &AabbWorld,
        rep: &mut ServerReplication,
        damage: &mut Vec<DamageEvent>,
    ) {
        let weapons = Arc::clone(&self.weapons);
        let Some(def) = p.def(&weapons) else {
            return;
        };
        self.stats.explosions += 1;
        let weapon = weapons.def(p.weapon);
        for &(id, boxes) in targets {
            let f = splash_factor(center, &boxes, def);
            if f <= 0.0 {
                continue;
            }
            // Cover: walls between the explosion and the player's middle block it.
            let to = boxes.center() - center;
            let dist = to.length();
            if dist > 1e-4 {
                let dir = to / dist;
                if raycast_world(world, center, dir, dist).is_some_and(|t| t < dist - 0.05) {
                    continue;
                }
            }
            let own = id == p.owner;
            let scale = if own { def.self_damage_factor } else { 1.0 };
            // Push away from the explosion (straight up if it went off at their center).
            let push = if dist > 1e-4 { to / dist } else { Vec3::Y };
            damage.push(DamageEvent {
                tick,
                attacker: p.owner,
                victim: id,
                amount: to_damage(weapon.damage * f * scale),
                weapon: p.weapon,
                headshot: false,
                kind: DamageKind::Splash,
                knockback: push * (def.knockback * f),
            });
        }
        let pos = quant::quantize_pos(center);
        let ids: Vec<u32> = rep.client_ids().collect();
        for id in ids {
            rep.push_event(
                id,
                GameEvent {
                    tick,
                    kind: GameEventKind::Explosion {
                        pos,
                        weapon: p.weapon,
                    },
                },
            );
        }
    }

    /// Step 4 for one event (see the module docs): armor, health, hit/hurt events, and
    /// on a kill the death, kill feed message and respawn schedule. Returns the kill, if
    /// this damage killed. Damage to a dead or unknown player does nothing.
    pub fn apply_damage(
        &mut self,
        d: &DamageEvent,
        rep: &mut ServerReplication,
        out: &mut CombatOutbox,
    ) -> Option<KillEvent> {
        let tick = d.tick;
        let victim = self.fighters.get_mut(&d.victim)?;
        if !victim.alive() {
            return None; // already killed earlier this tick: no double kills
        }
        self.stats.damage_events += 1;
        // Armor first (it absorbs 2/3 of the hit while it lasts), the rest to health.
        let (to_health, to_armor) = absorb_damage(d.amount, victim.armor);
        victim.armor -= to_armor;
        self.stats.damage_total += u64::from(to_health.min(victim.health));
        victim.health = victim.health.saturating_sub(to_health);
        let killed = victim.health == 0;
        if killed {
            victim.respawn_tick = Some(Tick(tick.0 + self.respawn_ticks));
            victim.deaths = victim.deaths.saturating_add(1);
            // Dead players keep looking around but can't act (the client knows the rule
            // and applies it too, from the respawn tick in its snapshot).
            rep.set_frozen(d.victim, true);
        }
        rep.push_event(
            d.victim,
            GameEvent {
                tick,
                kind: GameEventKind::Hurt {
                    attacker: d.attacker,
                    damage: d.amount,
                },
            },
        );
        if d.attacker != d.victim {
            rep.push_event(
                d.attacker,
                GameEvent {
                    tick,
                    kind: GameEventKind::Hit {
                        victim: d.victim,
                        damage: d.amount,
                        headshot: d.headshot,
                        killed,
                    },
                },
            );
        }
        if killed {
            self.stats.kills += 1;
            if d.attacker != d.victim {
                if let Some(a) = self.fighters.get_mut(&d.attacker) {
                    a.kills = a.kills.saturating_add(1);
                }
            }
            out.reliable.push(ReliableMessage::Kill {
                tick,
                killer: d.attacker,
                victim: d.victim,
                weapon: d.weapon,
                headshot: d.headshot,
            });
            return Some(KillEvent {
                tick,
                killer: d.attacker,
                victim: d.victim,
                weapon: d.weapon,
                headshot: d.headshot,
            });
        }
        None
    }

    /// Set player `id`'s respawn tick (dead players only; a game mode's respawn rule).
    pub fn set_respawn_tick(&mut self, id: u32, at: Tick, rep: &mut ServerReplication) {
        if let Some(f) = self.fighters.get_mut(&id).filter(|f| !f.alive()) {
            f.respawn_tick = Some(at);
            rep.set_combat(id, f.own(), f.public());
        }
    }
}
