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
//!                  4. apply all damage of this tick -> hit/hurt events, deaths, kill feed
//!                  5. knockback (changes velocity: the next movement tick uses it)
//!                  6. publish combat state + projectiles to replication for snapshots
//! ```
//!
//! Why collect damage first and apply it in step 4? Fairness: two players who shoot each
//! other on the same tick both hit (a "trade"), no matter whose id is lower. Everyone's
//! weapon fires based on the state at the *start* of the tick.

use std::collections::{BTreeMap, BTreeSet};

use lg_core::Tick;
use lg_engine::combat::{
    FireMode, Hitboxes, ImpactKind, Loadout, MAX_HEALTH, Projectile, RESPAWN_TICKS, WEAPONS,
    WeaponState, absorb_damage, hitboxes, raycast_world, shot_direction, splash_factor,
    step_projectile, weapon_step,
};
use lg_engine::{AabbWorld, MoveConfig, MoveState};
use lg_math::Vec3;
use lg_net::replication::{
    GameEvent, GameEventKind, OwnCombat, ProjectileState, PublicCombat, ReliableMessage,
    ServerReplication, quant,
};

use crate::lagcomp::{LagCompensation, Pose};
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
            weapon: WeaponState::spawn(),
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

    /// A fresh fighter with `loadout`'s weapons.
    #[must_use]
    pub fn spawn(loadout: &Loadout) -> Self {
        Self {
            weapon: WeaponState::spawn_with(loadout),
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

#[derive(Debug, Clone, Copy)]
struct Damage {
    attacker: u32,
    victim: u32,
    amount: u8,
    weapon: u8,
    headshot: bool,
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
            // The installed game's starting weapons (`crate::loadout`), the same value on
            // the server and every client of this build.
            loadout: crate::loadout(),
        }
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
        if !lg_engine::pickup::apply_pickup(kind, &mut v) {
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
        let f = Fighter::spawn(&self.loadout);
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
                    ..Fighter::spawn(&self.loadout)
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

    /// Everything combat does after movement simulated `tick`: see the module docs.
    pub fn after_tick(
        &mut self,
        tick: Tick,
        rep: &mut ServerReplication,
        world: &AabbWorld,
        out: &mut CombatOutbox,
    ) {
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

        let mut damage: Vec<Damage> = Vec::new();
        let mut knockback: Vec<(u32, Vec3)> = Vec::new();

        // 2. Rockets in flight. They test the *current* hitboxes: a rocket is a server
        // entity everyone sees (late) at the same place, there is no single "what the
        // shooter saw" to rewind to. See docs/learn/07.
        let mut flying = Vec::with_capacity(self.projectiles.len());
        for p in std::mem::take(&mut self.projectiles) {
            let (moved, impact) = step_projectile(&p, tick, world, &current, self.dt);
            match impact {
                None => flying.push(moved),
                Some(i) if i.kind == ImpactKind::Expired => {}
                Some(i) => {
                    self.explode(
                        tick,
                        i.point,
                        &p,
                        &current,
                        world,
                        rep,
                        &mut damage,
                        &mut knockback,
                    );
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
            let (weapon, shot) = weapon_step(&f.weapon, &input, f.alive());
            f.weapon = weapon;
            let Some(shot) = shot else {
                continue;
            };
            f.fire_seq = f.fire_seq.wrapping_add(1);
            let eye = state.eye_position();
            let dir = shot_direction(state.yaw, state.pitch, shot, tick, id);
            let def = &WEAPONS[usize::from(shot.weapon)];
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
                        damage.push(Damage {
                            attacker: id,
                            victim: hit.victim,
                            amount: to_damage(def.damage * mult * h.falloff(hit.distance)),
                            weapon: shot.weapon,
                            headshot,
                        });
                    }
                }
                FireMode::Projectile(_) => {
                    let pid = self.allocate_projectile_id();
                    if let Some(p) = Projectile::launch(pid, shot.weapon, id, tick, eye, dir) {
                        self.stats.rockets_fired += 1;
                        self.projectiles.push(p);
                    }
                }
            }
        }

        // 4. Damage, deaths, kill feed.
        for d in damage {
            self.apply_damage(tick, d, rep, out);
        }

        // 5. Knockback: a velocity change, so it belongs to the authoritative movement
        // state. The owning client can't predict it (it doesn't know where the rocket
        // explodes until the server says), so it gets one correction per knockback.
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
        damage: &mut Vec<Damage>,
        knockback: &mut Vec<(u32, Vec3)>,
    ) {
        let Some(def) = p.def() else {
            return;
        };
        self.stats.explosions += 1;
        let weapon = &WEAPONS[usize::from(p.weapon)];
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
            damage.push(Damage {
                attacker: p.owner,
                victim: id,
                amount: to_damage(weapon.damage * f * scale),
                weapon: p.weapon,
                headshot: false,
            });
            // Push away from the explosion (straight up if it went off at their center).
            let push = if dist > 1e-4 { to / dist } else { Vec3::Y };
            knockback.push((id, push * (def.knockback * f)));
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

    fn apply_damage(
        &mut self,
        tick: Tick,
        d: Damage,
        rep: &mut ServerReplication,
        out: &mut CombatOutbox,
    ) {
        let Some(victim) = self.fighters.get_mut(&d.victim) else {
            return;
        };
        if !victim.alive() {
            return; // already killed earlier this tick: no double kills
        }
        self.stats.damage_events += 1;
        // Armor first (it absorbs 2/3 of the hit while it lasts), the rest to health.
        let (to_health, to_armor) = absorb_damage(d.amount, victim.armor);
        victim.armor -= to_armor;
        self.stats.damage_total += u64::from(to_health.min(victim.health));
        victim.health = victim.health.saturating_sub(to_health);
        let killed = victim.health == 0;
        if killed {
            victim.respawn_tick = Some(Tick(tick.0 + RESPAWN_TICKS));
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
        }
    }
}
