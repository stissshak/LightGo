//! The server's pickup rules: who takes which item, respawn timers, and what the clients
//! are told. The item data and the per-player effects live in `lg_engine::pickup`.
//!
//! # One tick (after movement and combat)
//!
//! For each *available* item, in item order (= entity order in the level file):
//!
//! 1. collect the alive players touching it (their state after this tick's movement);
//! 2. try them in **ascending player id**; the first one for whom the item does
//!    something (not already at full health / armor / reserve) takes it;
//! 3. the item becomes unavailable until `tick + respawn_ticks`; everyone gets a
//!    `Pickup { item, player }` event, and the availability bitset in the next snapshots
//!    shows it gone.
//!
//! Items whose respawn tick has come are made available *before* step 1, so an item that
//! respawns under a player's feet is taken on that very tick.
//!
//! ## Ties
//!
//! Two players reaching the same item on the same tick: the lowest id wins. That is an
//! arbitrary but *deterministic* and documented rule; the alternatives are worse (the
//! order clients happened to connect in, hash map order, or "whoever's packet arrived
//! first", which rewards a low ping). Movement already resolved both players' positions
//! for this tick from their own inputs, so "same tick" really means "within 1/64 s":
//! below what anyone can perceive.
//!
//! ## Why after combat
//!
//! A player killed on this tick doesn't pick anything up (they are dead when we get
//! here), and health picked up now protects from the *next* tick's shots, never
//! retroactively from this one's. Simple, and the same order every tick.

use lg_core::Tick;
use lg_engine::pickup::{PickupItems, touches};
use lg_engine::{MoveConfig, PickupKind};
use lg_net::replication::{GameEvent, GameEventKind, ItemStates, ServerReplication};

use crate::combat::Combat;

/// One item taken (tests, logs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PickupTaken {
    pub tick: Tick,
    pub item: usize,
    pub player: u32,
    pub kind: PickupKind,
}

/// Server-side item state.
#[derive(Debug, Clone, Default)]
pub struct ServerPickups {
    items: PickupItems,
    /// `Some(t)`: taken, back at the start of tick `t`. `None`: available.
    respawn_at: Vec<Option<Tick>>,
    taken_total: u64,
}

impl ServerPickups {
    /// All items start available.
    #[must_use]
    pub fn new(items: PickupItems) -> Self {
        let n = items.len();
        Self {
            items,
            respawn_at: vec![None; n],
            taken_total: 0,
        }
    }

    #[must_use]
    pub fn items(&self) -> &PickupItems {
        &self.items
    }

    /// Items taken since start.
    #[must_use]
    pub fn taken_total(&self) -> u64 {
        self.taken_total
    }

    /// The availability bitset for snapshots.
    #[must_use]
    pub fn states(&self) -> ItemStates {
        let mut s = ItemStates::all(self.items.len());
        for (i, r) in self.respawn_at.iter().enumerate() {
            s.set(i, r.is_none());
        }
        s
    }

    /// Run the rules for `tick` (see the module docs). `players` are `(id, feet,
    /// crouched)` of everyone; dead ones are skipped by [`Combat::apply_pickup`].
    pub fn tick(
        &mut self,
        tick: Tick,
        players: &[(u32, lg_math::Vec3, bool)],
        cfg: &MoveConfig,
        combat: &mut Combat,
        rep: &mut ServerReplication,
    ) -> Vec<PickupTaken> {
        let mut taken = Vec::new();
        // Respawns first: an item back on this tick can be taken on this tick.
        for r in &mut self.respawn_at {
            if r.is_some_and(|t| t <= tick) {
                *r = None;
            }
        }
        let mut sorted: Vec<(u32, lg_math::Vec3, bool)> = players.to_vec();
        sorted.sort_by_key(|p| p.0); // the tie rule: lowest id first
        for (i, item) in self.items.items.iter().enumerate() {
            if self.respawn_at[i].is_some() {
                continue;
            }
            let winner = sorted
                .iter()
                .filter(|(_, feet, crouched)| touches(item, *feet, *crouched, cfg))
                .find(|(id, _, _)| combat.apply_pickup(*id, &item.kind, rep))
                .map(|p| p.0);
            let Some(player) = winner else {
                continue;
            };
            self.respawn_at[i] = Some(Tick(tick.0 + item.respawn_ticks));
            self.taken_total += 1;
            taken.push(PickupTaken {
                tick,
                item: i,
                player,
                kind: item.kind,
            });
            let ids: Vec<u32> = rep.client_ids().collect();
            for id in ids {
                rep.push_event(
                    id,
                    GameEvent {
                        tick,
                        kind: GameEventKind::Pickup {
                            item: i as u8,
                            player,
                        },
                    },
                );
            }
        }
        rep.set_items(self.states());
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_engine::combat::MAX_HEALTH;
    use lg_engine::pickup::PickupItem;
    use lg_math::Vec3;
    use lg_net::replication::ServerConfig;

    fn item(x: f32, kind: PickupKind, respawn_ticks: u32) -> PickupItem {
        PickupItem {
            entity: lg_ecs::Entity::from_bits(0),
            position: Vec3::new(x, 0.5, 0.0),
            kind,
            respawn_ticks,
            radius: 0.5,
        }
    }

    fn setup(items: Vec<PickupItem>, ids: &[u32]) -> (ServerPickups, Combat, ServerReplication) {
        let cfg = MoveConfig::default();
        let mut rep = ServerReplication::new(ServerConfig::default(), cfg);
        let mut combat = Combat::new(cfg, 64);
        for &id in ids {
            rep.connect(id, Vec3::ZERO);
            combat.add_player(id, &mut rep);
        }
        (ServerPickups::new(PickupItems { items }), combat, rep)
    }

    const HEALTH: PickupKind = PickupKind::Health {
        amount: 25,
        overheal: false,
    };

    #[test]
    fn respawn_timer() {
        let (mut p, mut combat, mut rep) = setup(vec![item(0.0, HEALTH, 100)], &[1]);
        combat.fighter_mut(1).unwrap().health = 50;
        let me = [(1, Vec3::ZERO, false)];
        let cfg = MoveConfig::default();
        let t = p.tick(Tick(10), &me, &cfg, &mut combat, &mut rep);
        assert_eq!(t.len(), 1);
        assert_eq!(combat.fighter(1).unwrap().health, 75);
        assert!(!p.states().available(0));
        assert!(!rep.items().available(0), "published for snapshots");
        // Still standing on it: nothing until tick 110, then taken again on that tick.
        for tick in 11..110 {
            assert!(
                p.tick(Tick(tick), &me, &cfg, &mut combat, &mut rep)
                    .is_empty()
            );
            assert!(!p.states().available(0));
        }
        let t = p.tick(Tick(110), &me, &cfg, &mut combat, &mut rep);
        assert_eq!(t.len(), 1, "respawned under our feet and taken at once");
        assert_eq!(combat.fighter(1).unwrap().health, MAX_HEALTH);
        // Full health: the next respawn stays on the floor.
        let away = [(1, Vec3::new(10.0, 0.0, 0.0), false)];
        let _ = p.tick(Tick(209), &away, &cfg, &mut combat, &mut rep);
        assert!(
            p.tick(Tick(210), &me, &cfg, &mut combat, &mut rep)
                .is_empty()
        );
        assert!(
            p.states().available(0),
            "useless to a full-health player: stays"
        );
    }

    #[test]
    fn ties_go_to_the_lowest_id() {
        let (mut p, mut combat, mut rep) = setup(vec![item(0.0, HEALTH, 100)], &[7, 3, 5]);
        for id in [3, 5, 7] {
            combat.fighter_mut(id).unwrap().health = 10;
        }
        // Given in a scrambled order: the rule doesn't depend on it.
        let all = [
            (7, Vec3::ZERO, false),
            (5, Vec3::ZERO, false),
            (3, Vec3::ZERO, false),
        ];
        let cfg = MoveConfig::default();
        let t = p.tick(Tick(1), &all, &cfg, &mut combat, &mut rep);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].player, 3);
        assert_eq!(combat.fighter(5).unwrap().health, 10);
        // If the lowest id doesn't need it, the next one gets it.
        let (mut p, mut combat, mut rep) = setup(vec![item(0.0, HEALTH, 100)], &[3, 5]);
        combat.fighter_mut(5).unwrap().health = 10;
        let t = p.tick(Tick(1), &all, &cfg, &mut combat, &mut rep);
        assert_eq!(t[0].player, 5);
        // Every client is told.
        for id in [3, 5] {
            let ev = rep.snapshot_for(id).unwrap().events;
            assert!(
                ev.iter()
                    .any(|e| matches!(e.kind, GameEventKind::Pickup { item: 0, player: 5 }))
            );
        }
    }

    #[test]
    fn dead_players_and_far_players_take_nothing() {
        let (mut p, mut combat, mut rep) = setup(
            vec![item(0.0, PickupKind::Weapon { slot: 1 }, 100)],
            &[1, 2],
        );
        combat.fighter_mut(1).unwrap().respawn_tick = Some(Tick(500));
        let cfg = MoveConfig::default();
        let players = [(1, Vec3::ZERO, false), (2, Vec3::new(3.0, 0.0, 0.0), false)];
        assert!(
            p.tick(Tick(1), &players, &cfg, &mut combat, &mut rep)
                .is_empty()
        );
        let players = [(1, Vec3::ZERO, false), (2, Vec3::new(0.3, 0.0, 0.0), false)];
        let t = p.tick(Tick(2), &players, &cfg, &mut combat, &mut rep);
        assert_eq!(t[0].player, 2);
        assert!(combat.fighter(2).unwrap().weapon.owns(1));
    }

    #[test]
    fn armor_pickup_is_replicated() {
        let (mut p, mut combat, mut rep) =
            setup(vec![item(0.0, PickupKind::Armor { amount: 50 }, 100)], &[1]);
        let cfg = MoveConfig::default();
        let _ = p.tick(
            Tick(1),
            &[(1, Vec3::ZERO, false)],
            &cfg,
            &mut combat,
            &mut rep,
        );
        assert_eq!(combat.fighter(1).unwrap().armor, 50);
        assert_eq!(rep.snapshot_for(1).unwrap().own_combat.unwrap().armor, 50);
    }
}
