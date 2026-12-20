//! Quake-style item pickups: health, armor, ammo and weapons lying on the floor, taken by
//! walking over them, back after a respawn timer.
//!
//! ## The pieces
//!
//! - [`Pickup`]: a reflected component. An entity with a `Transform` + `Pickup` *is* an
//!   item spawner: the item floats at the entity's position, a player whose box comes
//!   within `radius` of that point takes it, and it comes back `respawn_secs` later.
//! - [`PickupItems`]: every pickup of a level in a fixed order (entity order), built the
//!   same way by the server and every client from the same level file. The order matters:
//!   it is the item's *index*, which is all the network ever sends about an item (bit `i`
//!   of the availability bitset, `item: i` in pickup events). No positions or kinds go
//!   over the wire: the client already has them from the level file.
//! - The rules: [`apply_pickup`] (what taking an item does to health / armor / weapons),
//!   [`decay_overheal`], and `combat::absorb_damage` (armor).
//!
//! ## Who decides?
//!
//! Only the server (`lg_game::pickups`): two players can run for the same mega health,
//! and only one of them gets it. Clients never apply a pickup on their own; they show
//! what the snapshots say. See `docs/learn/16-arena-gameplay-volumes.md` ("Pickups") for
//! why pickups are not predicted and how ties and timing are made fair.
//!
//! Everything here is integer math or `+ - * /` (deterministic): the client replays
//! weapon/ammo grants on its predicted weapon state (see `lg_game::client_combat`), so
//! they must give bit-identical results on both sides.

use lg_ecs::{Entity, World};
use lg_math::{Transform, Vec3};

use crate::combat::{MAX_ARMOR, MAX_HEALTH, MAX_OVERHEAL, MAX_WEAPONS, WeaponState, WeaponTable};
use crate::movement::MoveConfig;

/// Most pickups a level may have: the availability state is one `u64` bitset (8 bytes at
/// worst in a snapshot). Pickups beyond this are ignored (with a warning by the builder).
pub const MAX_PICKUPS: usize = 64;

/// What an item gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, lg_reflect::Reflect)]
pub enum PickupKind {
    /// `amount` health, up to 100 ([`MAX_HEALTH`]); with `overheal` up to 200
    /// ([`MAX_OVERHEAL`], "mega health"), the excess decaying 1 point per second.
    Health { amount: u8, overheal: bool },
    /// `amount` armor, up to [`MAX_ARMOR`]. Armor absorbs 2/3 of damage.
    Armor { amount: u8 },
    /// `amount` reserve rounds for weapon index `weapon` (0 rifle, 1 launcher), up to
    /// the weapon's `max_reserve`.
    Ammo { weapon: u8, amount: u8 },
    /// The weapon in index `slot` (0 rifle, 1 launcher); ammo if already owned.
    Weapon { slot: u8 },
}

impl Default for PickupKind {
    fn default() -> Self {
        Self::Health {
            amount: 25,
            overheal: false,
        }
    }
}

impl PickupKind {
    /// Short name (logs, editor, HUD).
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Health { overheal: true, .. } => "mega health",
            Self::Health { .. } => "health",
            Self::Armor { .. } => "armor",
            Self::Ammo { .. } => "ammo",
            Self::Weapon { .. } => "weapon",
        }
    }

    /// Display color (linear RGB) used for the item mesh: green health, gold mega
    /// health, blue armor, grey-yellow ammo, red weapon. Cosmetic only.
    #[must_use]
    pub fn color(&self) -> [f32; 3] {
        match self {
            Self::Health {
                overheal: false, ..
            } => [0.1, 0.8, 0.15],
            Self::Health { overheal: true, .. } => [0.95, 0.65, 0.05],
            Self::Armor { .. } => [0.1, 0.35, 0.95],
            Self::Ammo { .. } => [0.7, 0.65, 0.3],
            Self::Weapon { .. } => [0.9, 0.12, 0.08],
        }
    }
}

/// An item spawner (see the module docs). Place it with the entity's `Transform`: the
/// item floats at the translation; rotation and scale are ignored by the rules.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct Pickup {
    pub kind: PickupKind,
    /// Seconds between being taken and coming back (rounded up to whole ticks).
    #[reflect(range(0.0, 600.0))]
    pub respawn_secs: f32,
    /// A player whose box comes within this distance (m) of the item's position takes it.
    #[reflect(range(0.05, 5.0))]
    pub radius: f32,
}

impl Default for Pickup {
    fn default() -> Self {
        Self {
            kind: PickupKind::default(),
            respawn_secs: 20.0,
            radius: 0.6,
        }
    }
}

/// One item of a level, in world space, ready for the rules.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PickupItem {
    /// The spawner entity (diagnostics, editor).
    pub entity: Entity,
    pub position: Vec3,
    pub kind: PickupKind,
    /// Respawn time in ticks (at least 1).
    pub respawn_ticks: u32,
    pub radius: f32,
}

/// Every pickup of a level, in entity order; index `i` here is item `i` on the wire.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PickupItems {
    pub items: Vec<PickupItem>,
}

impl PickupItems {
    /// Build from every entity with a [`Pickup`] and a `Transform`, sorted by entity (so
    /// the server and every client number the items the same way), at most
    /// [`MAX_PICKUPS`].
    #[must_use]
    pub fn from_world(world: &World, tick_hz: u32) -> Self {
        let mut found: Vec<(Entity, Transform, Pickup)> = world
            .query_ref::<(Entity, &Transform, &Pickup)>()
            .map(|(e, t, p)| (e, *t, *p))
            .collect();
        found.sort_by_key(|(e, _, _)| *e);
        if found.len() > MAX_PICKUPS {
            log::warn!(
                "{} pickups in the level; only the first {MAX_PICKUPS} are used",
                found.len()
            );
            found.truncate(MAX_PICKUPS);
        }
        let items = found
            .into_iter()
            .map(|(entity, t, p)| PickupItem {
                entity,
                position: t.translation,
                kind: p.kind,
                respawn_ticks: respawn_ticks(p.respawn_secs, tick_hz),
                radius: p.radius.max(0.0),
            })
            .collect();
        Self { items }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// `respawn_secs` in ticks: `ceil(secs * hz)`, at least 1.
#[must_use]
pub fn respawn_ticks(secs: f32, tick_hz: u32) -> u32 {
    let t = (secs.max(0.0) * tick_hz as f32).ceil();
    (t as u32).max(1)
}

/// Does a player standing at `feet` (crouched or not) touch `item`? Sphere (item) vs box
/// (player): the distance from the item to the closest point of the box.
#[must_use]
pub fn touches(item: &PickupItem, feet: Vec3, crouched: bool, cfg: &MoveConfig) -> bool {
    let half = cfg.half_extents(crouched);
    let min = feet - Vec3::new(half.x, 0.0, half.z);
    let max = feet + Vec3::new(half.x, 2.0 * half.y, half.z);
    let closest = item.position.clamp(min, max);
    (item.position - closest).length_squared() <= item.radius * item.radius
}

/// A player's state as far as pickups are concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vitals {
    pub health: u8,
    pub armor: u8,
    pub weapon: WeaponState,
}

/// Apply `kind` to a player. Returns `false` if it would do nothing (full health, full
/// armor, full reserve): then the item is *not* taken and stays for someone who needs
/// it (the Quake rule; it stops a full-health player from "denying" health by walking
/// over it, which some games allow on purpose).
///
/// `table` is the game's weapon table (ammo caps, magazine sizes).
pub fn apply_pickup(table: &WeaponTable, kind: &PickupKind, v: &mut Vitals) -> bool {
    match *kind {
        PickupKind::Health { amount, overheal } => {
            let cap = if overheal { MAX_OVERHEAL } else { MAX_HEALTH };
            if v.health >= cap || amount == 0 {
                return false;
            }
            v.health = v.health.saturating_add(amount).min(cap);
            true
        }
        PickupKind::Armor { amount } => {
            if v.armor >= MAX_ARMOR || amount == 0 {
                return false;
            }
            v.armor = v.armor.saturating_add(amount).min(MAX_ARMOR);
            true
        }
        PickupKind::Ammo { weapon, amount } => v.weapon.grant_ammo(table, weapon, amount),
        PickupKind::Weapon { slot } => v.weapon.grant_weapon(table, slot),
    }
}

/// Does `kind` change the (predicted) weapon state? The client replays exactly these
/// grants on its weapon prediction.
#[must_use]
pub fn affects_weapons(kind: &PickupKind) -> bool {
    matches!(
        kind,
        PickupKind::Ammo { weapon, .. } | PickupKind::Weapon { slot: weapon }
            if usize::from(*weapon) < MAX_WEAPONS
    )
}

/// Overheal decay: health above [`MAX_HEALTH`] loses 1 point on every tick that is a
/// multiple of `tick_hz` (once per second of game time, counted on the global tick so
/// it doesn't depend on when you picked it up and costs no extra state).
#[must_use]
pub fn decay_overheal(health: u8, tick: lg_core::Tick, tick_hz: u32) -> u8 {
    if health > MAX_HEALTH && tick.0.is_multiple_of(tick_hz.max(1)) {
        health - 1
    } else {
        health
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::combat::{LAUNCHER, Loadout, RIFLE, absorb_damage};
    use lg_core::Tick;

    fn vitals(health: u8) -> Vitals {
        Vitals {
            health,
            armor: 0,
            weapon: WeaponState::spawn_with(&WeaponTable::builtin(), &Loadout::default()),
        }
    }

    #[test]
    fn health_caps_and_overheal() {
        let small = PickupKind::Health {
            amount: 25,
            overheal: false,
        };
        let mega = PickupKind::Health {
            amount: 100,
            overheal: true,
        };
        let mut v = vitals(90);
        assert!(apply_pickup(&WeaponTable::builtin(), &small, &mut v));
        assert_eq!(v.health, 100, "normal health caps at 100");
        assert!(
            !apply_pickup(&WeaponTable::builtin(), &small, &mut v),
            "full: not taken"
        );
        assert!(apply_pickup(&WeaponTable::builtin(), &mega, &mut v));
        assert_eq!(v.health, 200);
        assert!(!apply_pickup(&WeaponTable::builtin(), &mega, &mut v));
        let mut v = vitals(150);
        assert!(
            !apply_pickup(&WeaponTable::builtin(), &small, &mut v),
            "overhealed: small health useless"
        );
    }

    #[test]
    fn overheal_decays_one_per_second_down_to_100() {
        let mut h = 103u8;
        for t in 1..=64 * 10 {
            h = decay_overheal(h, Tick(t), 64);
        }
        assert_eq!(h, 100, "3 s of decay, then it stops at 100");
        let mut h = 150u8;
        for t in 1..=64 * 5 {
            h = decay_overheal(h, Tick(t), 64);
        }
        assert_eq!(h, 145);
        assert_eq!(decay_overheal(80, Tick(64), 64), 80);
    }

    #[test]
    fn armor_caps_and_absorbs_two_thirds() {
        let mut v = vitals(100);
        assert!(apply_pickup(
            &WeaponTable::builtin(),
            &PickupKind::Armor { amount: 50 },
            &mut v
        ));
        assert!(apply_pickup(
            &WeaponTable::builtin(),
            &PickupKind::Armor { amount: 80 },
            &mut v
        ));
        assert_eq!(v.armor, MAX_ARMOR);
        assert!(!apply_pickup(
            &WeaponTable::builtin(),
            &PickupKind::Armor { amount: 5 },
            &mut v
        ));
        assert_eq!(absorb_damage(25, 100), (8, 17));
        assert_eq!(absorb_damage(25, 5), (20, 5));
        assert_eq!(absorb_damage(25, 0), (25, 0));
        assert_eq!(absorb_damage(255, 255), (85, 170));
        assert_eq!(absorb_damage(1, 10), (0, 1), "rounded up: armor takes it");
    }

    #[test]
    fn ammo_and_weapon_pickups() {
        let mut v = vitals(100);
        assert!(!v.weapon.owns(LAUNCHER));
        assert!(apply_pickup(
            &WeaponTable::builtin(),
            &PickupKind::Ammo {
                weapon: LAUNCHER,
                amount: 5
            },
            &mut v
        ));
        assert_eq!(v.weapon.reserve[1], 5, "rockets without the launcher");
        assert!(apply_pickup(
            &WeaponTable::builtin(),
            &PickupKind::Weapon { slot: LAUNCHER },
            &mut v
        ));
        assert!(v.weapon.owns(LAUNCHER));
        assert_eq!(v.weapon.ammo[1], WeaponTable::builtin().weapons[1].magazine);
        assert_eq!(
            v.weapon.reserve[1],
            WeaponTable::builtin().weapons[1].spawn_reserve.max(5)
        );
        let rifle_max = WeaponTable::builtin().weapons[usize::from(RIFLE)].max_reserve;
        v.weapon.reserve[0] = rifle_max;
        assert!(!apply_pickup(
            &WeaponTable::builtin(),
            &PickupKind::Ammo {
                weapon: RIFLE,
                amount: 30
            },
            &mut v
        ));
        assert!(affects_weapons(&PickupKind::Weapon { slot: 1 }));
        assert!(!affects_weapons(&PickupKind::Armor { amount: 1 }));
    }

    #[test]
    fn touching_and_respawn_ticks() {
        let cfg = MoveConfig::default();
        let item = PickupItem {
            entity: Entity::from_bits(0),
            position: Vec3::new(0.0, 0.5, 0.0),
            kind: PickupKind::default(),
            respawn_ticks: 1,
            radius: 0.5,
        };
        assert!(touches(&item, Vec3::ZERO, false, &cfg));
        let w = cfg.half_extents(false).x;
        assert!(touches(&item, Vec3::new(w + 0.49, 0.0, 0.0), false, &cfg));
        assert!(!touches(&item, Vec3::new(w + 0.51, 0.0, 0.0), false, &cfg));
        assert_eq!(respawn_ticks(20.0, 64), 1280);
        assert_eq!(respawn_ticks(0.01, 64), 1);
        assert_eq!(respawn_ticks(0.0, 64), 1);
    }
}

#[cfg(test)]
mod json_tests {
    use super::*;

    /// The scene-file / MCP shape of a pickup (documented in docs/llm/mcp-guide.md).
    #[test]
    fn json_shape() {
        let p = Pickup {
            kind: PickupKind::Ammo {
                weapon: 1,
                amount: 5,
            },
            respawn_secs: 30.0,
            radius: 0.6,
        };
        let json = lg_reflect::to_json(&p);
        println!("{json}");
        let back: Pickup = lg_reflect::from_json(&json).unwrap();
        assert_eq!(back, p);
    }
}
