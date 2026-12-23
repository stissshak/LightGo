//! Replicated components: the bridge between `#[derive(Replicate)]` types in an ECS world
//! and the opaque [`NetEntity`] lists in snapshots.
//!
//! - Server: [`ServerReplicator::collect`] walks the game world once per snapshot tick,
//!   encodes every registered replicated component, and gives each entity that has one a
//!   stable [`NetId`].
//! - Client: [`ClientReplicator::apply`] mirrors the newest snapshot's entities into its
//!   own small `World` (one entity per [`NetId`]), decoding with the same registry. Game
//!   code and the HUD read that world (`NetSession::replicated`).
//!
//! # The design, and what it costs (first version, on purpose simple)
//!
//! Each component is encoded whole (`NetField`: fields in order, raw floats, varint
//! integers). The snapshot then diffs **whole components** against the client's acked
//! baseline: a component is resent only when its bytes changed. That is always correct
//! (the baseline is what the client provably has) and needs no per-field bookkeeping.
//!
//! Bandwidth (measured by `replicated_bandwidth` in `tests/gameplay.rs`): a changed
//! component costs ~2 bytes of framing + its encoding (`PlayerScore` 4 bytes, `MatchState`
//! 8), a changed entity ~2-4 bytes more. 16 players' `PlayerInfo` + `PlayerScore` and the
//! match state: 233 bytes in a full snapshot, 21 bytes in the delta after a kill, 0 when
//! nothing changed. A `Transform`-like component that changes every tick would cost its
//! full 40 bytes in every snapshot.
//!
//! Next steps (docs/learn/24): per-field masks (send only the changed fields of a
//! component), quantized floats (`#[replicate(quantize = 0.01)]`), interpolation of
//! replicated transforms on the client, and real interest management (the
//! `GamePlugin::is_relevant` hook is the seam for it).

use std::collections::BTreeMap;

use lg_ecs::{Entity, World};
use lg_net::replication::{ComponentInfo, NetEntity};
use lg_reflect::ReplicaRegistry;

/// The network id of a replicated entity (on server and client entities). Assigned by
/// the server, never reused while it runs (so a client can't confuse a despawned entity
/// with a new one that took its slot).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NetId(pub u32);

/// Server half: encodes the game world's replicated components.
#[derive(Debug)]
pub struct ServerReplicator {
    registry: ReplicaRegistry,
    /// Index on the wire -> registration id (ascending ids: the order doesn't depend on
    /// plugin registration order).
    table: Vec<u32>,
    next_id: u32,
}

impl ServerReplicator {
    #[must_use]
    pub fn new(registry: ReplicaRegistry) -> Self {
        let table = registry.iter().map(|r| r.id()).take(255).collect();
        Self {
            registry,
            table,
            next_id: 1,
        }
    }

    /// The component table for the welcome message (index = position).
    #[must_use]
    pub fn components(&self) -> Vec<ComponentInfo> {
        self.table
            .iter()
            .filter_map(|&id| self.registry.get(id))
            .map(|r| ComponentInfo {
                id: r.id(),
                name: r.name().to_owned(),
            })
            .collect()
    }

    /// Every entity of `world` with at least one replicated component, encoded, sorted by
    /// net id. Entities seen for the first time get a [`NetId`] component here.
    pub fn collect(&mut self, world: &mut World) -> Vec<(Entity, NetEntity)> {
        let mut by_entity: BTreeMap<Entity, Vec<(u8, Vec<u8>)>> = BTreeMap::new();
        let mut buf = Vec::new();
        for (index, &id) in self.table.iter().enumerate() {
            let Some(reg) = self.registry.get(id) else {
                continue;
            };
            buf.clear();
            reg.collect(world, &mut buf);
            for (e, bytes) in buf.drain(..) {
                by_entity.entry(e).or_default().push((index as u8, bytes));
            }
        }
        let mut out = Vec::with_capacity(by_entity.len());
        for (e, components) in by_entity {
            let id = match world.get::<NetId>(e) {
                Some(n) => n.0,
                None => {
                    let id = self.next_id;
                    self.next_id = self.next_id.wrapping_add(1).max(1);
                    world.insert(e, NetId(id));
                    id
                }
            };
            out.push((e, NetEntity { id, components }));
        }
        out.sort_by_key(|(_, n)| n.id);
        out
    }
}

/// Client half: a mirror world of the server's replicated entities.
pub struct ClientReplicator {
    registry: ReplicaRegistry,
    /// Wire index -> local registration id (all known: checked in [`Self::from_welcome`]).
    table: Vec<u32>,
    world: World,
    map: BTreeMap<u32, Entity>,
    last: Vec<NetEntity>,
    /// Entries whose component index is outside the welcome's table (a buggy or hostile
    /// server): skipped and counted.
    unknown_components: u64,
    /// Components whose bytes didn't decode: skipped and counted.
    bad_components: u64,
}

impl std::fmt::Debug for ClientReplicator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientReplicator")
            .field("entities", &self.map.len())
            .field("unknown_components", &self.unknown_components)
            .field("bad_components", &self.bad_components)
            .finish_non_exhaustive()
    }
}

impl ClientReplicator {
    /// Accept the server's component table if every type is known locally (same id and
    /// name).
    ///
    /// # Errors
    /// A message naming the first unknown component (the client then rejects the
    /// welcome: it could not show that state), or one that is listed twice.
    pub fn from_welcome(
        registry: ReplicaRegistry,
        components: &[ComponentInfo],
    ) -> Result<Self, String> {
        let mut table = Vec::with_capacity(components.len());
        for c in components {
            match registry.get(c.id) {
                // Two indices for one type: an entity can hold it only once, so when a
                // snapshot dropped one index, `apply` would remove the component the other
                // index still describes. Our server never does this (its table comes from
                // a map).
                Some(r) if table.contains(&c.id) => {
                    return Err(format!(
                        "the server lists replicated component {:?} twice",
                        r.name()
                    ));
                }
                Some(r) if r.name() == c.name => table.push(c.id),
                Some(r) => {
                    return Err(format!(
                        "replicated component id {:#010x} is {:?} on the server but {:?} here",
                        c.id,
                        c.name,
                        r.name()
                    ));
                }
                None => {
                    return Err(format!(
                        "the server replicates component {:?} ({:#010x}), which this client \
                         does not know (different game or version?)",
                        c.name, c.id
                    ));
                }
            }
        }
        Ok(Self {
            registry,
            table,
            world: World::new(),
            map: BTreeMap::new(),
            last: Vec::new(),
            unknown_components: 0,
            bad_components: 0,
        })
    }

    /// Mirror `entities` (a snapshot's full list): spawn new ones, update changed
    /// components, remove dropped components and entities.
    ///
    /// The list must be sorted by id with no id twice, and so must each entity's components
    /// by index: lookups here are binary searches. `Snapshot::decode` guarantees it for any
    /// bytes (it rejects ids that don't ascend, and merges them into a baseline that was
    /// decoded the same way), so nothing is re-checked in release builds.
    pub fn apply(&mut self, entities: &[NetEntity]) {
        debug_assert!(
            entities.windows(2).all(|w| w[0].id < w[1].id)
                && entities
                    .iter()
                    .all(|e| e.components.windows(2).all(|w| w[0].0 < w[1].0)),
            "the snapshot decoder let an unsorted list through"
        );
        let find = |list: &[NetEntity], id: u32| list.binary_search_by_key(&id, |e| e.id).ok();
        // Gone entities.
        let gone: Vec<u32> = self
            .last
            .iter()
            .map(|e| e.id)
            .filter(|&id| find(entities, id).is_none())
            .collect();
        for id in gone {
            if let Some(e) = self.map.remove(&id) {
                self.world.despawn(e);
            }
        }
        for ent in entities {
            let old = find(&self.last, ent.id).map(|i| &self.last[i]);
            if old == Some(ent) {
                continue;
            }
            let e = *self
                .map
                .entry(ent.id)
                .or_insert_with(|| self.world.spawn((NetId(ent.id),)));
            for (index, bytes) in &ent.components {
                if old.and_then(|o| o.component(*index)) == Some(bytes.as_slice()) {
                    continue;
                }
                let Some(reg) = self
                    .table
                    .get(usize::from(*index))
                    .and_then(|&id| self.registry.get(id))
                else {
                    self.unknown_components += 1;
                    log::debug!(
                        "replicated entity {}: unknown component index {index}",
                        ent.id
                    );
                    continue;
                };
                if let Err(err) = reg.apply(&mut self.world, e, bytes) {
                    self.bad_components += 1;
                    log::debug!("replicated {} on entity {}: {err}", reg.name(), ent.id);
                }
            }
            if let Some(o) = old {
                for (index, _) in &o.components {
                    if ent.component(*index).is_none()
                        && let Some(reg) = self
                            .table
                            .get(usize::from(*index))
                            .and_then(|&id| self.registry.get(id))
                    {
                        reg.remove(&mut self.world, e);
                    }
                }
            }
        }
        self.last = entities.to_vec();
    }

    /// The mirror world (entities with [`NetId`] + their replicated components).
    #[must_use]
    pub fn world(&self) -> &World {
        &self.world
    }

    /// The local entity mirroring server entity `id`.
    #[must_use]
    pub fn entity(&self, id: NetId) -> Option<Entity> {
        self.map.get(&id.0).copied()
    }

    /// The replicated entity of player `player` (the one with `PlayerInfo { id: player }`).
    #[must_use]
    pub fn player_entity(&self, player: u32) -> Option<Entity> {
        self.world
            .query_ref::<(Entity, &crate::rules::PlayerInfo)>()
            .find(|(_, p)| p.id == player)
            .map(|(e, _)| e)
    }

    /// Entries skipped because their component index was not in the welcome's table.
    #[must_use]
    pub fn unknown_components(&self) -> u64 {
        self.unknown_components
    }

    /// Components skipped because their bytes didn't decode.
    #[must_use]
    pub fn bad_components(&self) -> u64 {
        self.bad_components
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A team's flag: the test component of the replication docs.
    #[derive(Debug, Clone, PartialEq, lg_reflect::Replicate)]
    struct Flag {
        team: u8,
        carried_by: Option<u32>,
    }

    #[derive(Debug, Clone, PartialEq, lg_reflect::Replicate)]
    struct Spinner {
        speed: f32,
    }

    fn registry() -> ReplicaRegistry {
        let mut r = ReplicaRegistry::new();
        r.register::<Flag>().register::<Spinner>();
        r
    }

    #[test]
    fn server_world_round_trips_to_a_client_mirror() {
        let mut server_world = World::new();
        let red = server_world.spawn((Flag {
            team: 1,
            carried_by: None,
        },));
        let deco = server_world.spawn((
            Spinner { speed: 2.0 },
            Flag {
                team: 2,
                carried_by: Some(4),
            },
        ));
        let _plain = server_world.spawn((5u32,)); // not replicated: no NetId
        let mut server = ServerReplicator::new(registry());
        let ents: Vec<NetEntity> = server
            .collect(&mut server_world)
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(ents.len(), 2);
        assert!(server_world.get::<NetId>(red).is_some());

        let mut client = ClientReplicator::from_welcome(registry(), &server.components()).unwrap();
        client.apply(&ents);
        let e = client
            .entity(*server_world.get::<NetId>(deco).unwrap())
            .unwrap();
        assert_eq!(
            client.world().get::<Spinner>(e),
            Some(&Spinner { speed: 2.0 })
        );
        assert_eq!(client.world().get::<Flag>(e).unwrap().carried_by, Some(4));

        // Change one, remove a component, despawn the other.
        server_world.get_mut::<Flag>(deco).unwrap().carried_by = None;
        server_world.remove::<Spinner>(deco);
        server_world.despawn(red);
        let ents: Vec<NetEntity> = server
            .collect(&mut server_world)
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        client.apply(&ents);
        assert_eq!(client.world().get::<Flag>(e).unwrap().carried_by, None);
        assert!(client.world().get::<Spinner>(e).is_none());
        assert_eq!(client.world().query_ref::<&Flag>().count(), 1);
        // Ids are never reused.
        let again = server_world.spawn((Flag {
            team: 3,
            carried_by: None,
        },));
        server.collect(&mut server_world);
        assert!(server_world.get::<NetId>(again).unwrap().0 > 2);
    }

    #[test]
    fn unknown_components_are_rejected_or_skipped() {
        let server = ServerReplicator::new(registry());
        let mut only_flag = ReplicaRegistry::new();
        only_flag.register::<Flag>();
        let err = ClientReplicator::from_welcome(only_flag, &server.components()).unwrap_err();
        assert!(err.contains("Spinner"), "{err}");

        // Found by fuzzing (`replicator`): with a type listed twice, dropping one of its
        // two indices removed the component that the other one still described.
        let mut twice = server.components();
        twice.push(twice[0].clone());
        let err = ClientReplicator::from_welcome(registry(), &twice).unwrap_err();
        assert!(err.contains("twice"), "{err}");

        // An index past the table in a snapshot is skipped and counted, never a panic.
        let mut client = ClientReplicator::from_welcome(registry(), &server.components()).unwrap();
        client.apply(&[NetEntity {
            id: 9,
            components: vec![(0, vec![0xff, 0xff]), (7, vec![1])],
        }]);
        assert_eq!(client.unknown_components(), 1);
        assert_eq!(client.bad_components(), 1);
    }
}
