//! Harness of the `replicator` target: replicated entities through the real pipeline,
//! `ServerReplicator::collect` -> snapshot encoder -> snapshot decoder ->
//! `ClientReplicator::apply`, comparing the client's mirror world with a simple model.
//!
//! `data[0] % 2` picks the direction:
//!
//! - 0, **hostile server**: first a component table for the welcome, then each frame is the raw *replicated section* of a snapshot (entity ids,
//!   component indices, bytes: all from the fuzzer). The harness adds the header, so every
//!   message is newer than the last and can be a delta against it.
//! - 1, **honest server, arbitrary game state**: each frame edits a server world (insert,
//!   remove, despawn; the component values come from the fuzzer), and what the server
//!   sends must decode on the client to the same world.

use std::collections::BTreeMap;

use lg_ecs::{Entity, World};
use lg_engine::MoveConfig;
use lg_game::replicate::{ClientReplicator, NetId, ServerReplicator};
use lg_game::rules::PlayerScore;
use lg_math::Vec3;
use lg_net::replication::messages::MSG_SNAPSHOT;
use lg_net::replication::{ComponentInfo, NetEntity, ServerConfig, ServerReplication, Snapshot};
use lg_reflect::ReplicaRegistry;
use lg_reflect::replicate::{Replicate, from_bytes};

use crate::components::{Kitchen, Marker, Spin, Tree, registry};
use crate::frames;

/// At most this many snapshots per input.
const MAX_STEPS: usize = 48;

/// What an input reached (the seed generator checks its seeds with this).
#[derive(Debug, Default, Clone, Copy)]
pub struct Reached {
    /// Snapshots applied to the mirror.
    pub applied: u32,
    /// Most entities the mirror held.
    pub entities: usize,
    /// Component values checked in the mirror.
    pub components: u32,
}

/// `(net id, component index)` -> the bytes the mirror must hold.
type Model = BTreeMap<(u32, u8), Vec<u8>>;

/// Everything in `world` that replicates, as `(net id, component id)` -> bytes.
fn world_bytes(world: &World, registry: &ReplicaRegistry) -> BTreeMap<(u32, u32), Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut buf = Vec::new();
    for reg in registry.iter() {
        reg.collect(world, &mut buf);
        for (e, bytes) in buf.drain(..) {
            let id = world
                .get::<NetId>(e)
                .expect("mirror entities have a NetId")
                .0;
            assert!(
                out.insert((id, reg.id()), bytes).is_none(),
                "two entities {id}"
            );
        }
    }
    out
}

/// Would these bytes decode as component type `id`? (Asked of a scratch world.)
fn decodes(registry: &ReplicaRegistry, id: u32, bytes: &[u8]) -> bool {
    let mut w = World::new();
    let e = w.spawn(());
    registry
        .get(id)
        .is_some_and(|r| r.apply(&mut w, e, bytes).is_ok())
}

/// The snapshot decoder promises lists sorted by id with unique ids (and the same for
/// component indices); `ClientReplicator::apply` relies on it for its binary searches.
fn assert_sorted_unique(list: &[NetEntity]) {
    assert!(list.windows(2).all(|w| w[0].id < w[1].id), "{list:?}");
    for e in list {
        assert!(e.components.windows(2).all(|w| w[0].0 < w[1].0), "{e:?}");
    }
}

/// Run one input.
///
/// # Panics
/// If the mirror and the model disagree, or a server's own snapshot does not decode.
pub fn run(data: &[u8]) -> Reached {
    match data.split_first() {
        Some((mode, rest)) if mode % 2 == 0 => hostile_server(rest),
        Some((_, rest)) => honest_server(rest),
        None => Reached::default(),
    }
}

/// Entities and components the welcome's `table` gives a meaning to must be in the mirror
/// exactly as the model says; nothing else may be there.
fn check_mirror(
    client: &ClientReplicator,
    registry: &ReplicaRegistry,
    table: &[u32],
    snap: &[NetEntity],
    model: &Model,
    reached: &mut Reached,
) {
    let world = client.world();
    let ids: Vec<u32> = {
        let mut v: Vec<u32> = world.query_ref::<&NetId>().map(|n| n.0).collect();
        v.sort_unstable();
        v
    };
    let want: Vec<u32> = snap.iter().map(|e| e.id).collect();
    assert_eq!(ids, want, "the mirror has other entities than the snapshot");
    for &id in &want {
        let e = client.entity(NetId(id)).expect("mapped");
        assert_eq!(world.get::<NetId>(e), Some(&NetId(id)));
    }
    let have = world_bytes(world, registry);
    let want: BTreeMap<(u32, u32), Vec<u8>> = model
        .iter()
        .map(|(&(id, index), b)| ((id, table[usize::from(index)]), b.clone()))
        .collect();
    assert_eq!(have, want, "the mirror differs from the last snapshot");
    reached.applied += 1;
    reached.entities = reached.entities.max(ids.len());
    reached.components += have.len() as u32;
}

/// Mode 0. `data`: `n`, then `n` table bytes, then frames `[age] + replicated section`.
fn hostile_server(data: &[u8]) -> Reached {
    let mut reached = Reached::default();
    let registry = registry();
    let all: Vec<ComponentInfo> = ServerReplicator::new(registry.clone()).components();
    let Some((&n, rest)) = data.split_first() else {
        return reached;
    };
    // n = 0: the honest table. Otherwise the fuzzer picks the rows: any order, repeats.
    let n = usize::from(n % 16).min(rest.len());
    let (picks, rest) = rest.split_at(n);
    let components: Vec<ComponentInfo> = if picks.is_empty() {
        all
    } else {
        picks
            .iter()
            .map(|&p| all[usize::from(p) % all.len()].clone())
            .collect()
    };
    let Ok(mut client) = ClientReplicator::from_welcome(registry.clone(), &components) else {
        return reached;
    };
    let table: Vec<u32> = components.iter().map(|c| c.id).collect();

    let mut model = Model::new();
    let mut last: Option<Snapshot> = None;
    for (step, frame) in frames(rest).take(MAX_STEPS).enumerate() {
        let Some((&control, section)) = frame.split_first() else {
            continue;
        };
        let tick = step as u32 + 1;
        let base = last.as_ref().filter(|_| control & 1 != 0);
        let age = base.map_or(0, |b| tick - b.tick.0);
        // type, tick, age | input 0 ticks back | flags: only "has replicated".
        let mut msg = vec![MSG_SNAPSHOT];
        msg.extend(tick.to_le_bytes());
        msg.extend([age as u8, 0, 1 << 5]);
        msg.extend(section);
        msg.extend([0; 4]); // no removed players, players, projectiles, events
        let Ok(snap) = Snapshot::decode(&msg, base) else {
            continue;
        };
        assert_sorted_unique(&snap.replicated);
        client.apply(&snap.replicated);

        // The model: the snapshot's bytes, except that a component whose bytes don't
        // decode keeps its previous value while the server keeps sending the component.
        let mut next = Model::new();
        for ent in &snap.replicated {
            for (index, bytes) in &ent.components {
                let Some(&id) = table.get(usize::from(*index)) else {
                    continue; // not in the welcome's table: ignored
                };
                let key = (ent.id, *index);
                if decodes(&registry, id, bytes) {
                    next.insert(key, bytes.clone());
                } else if let Some(old) = model.get(&key) {
                    next.insert(key, old.clone());
                }
            }
        }
        model = next;
        check_mirror(
            &client,
            &registry,
            &table,
            &snap.replicated,
            &model,
            &mut reached,
        );
        last = Some(snap);
    }
    reached
}

/// Put `T` decoded from `bytes` on `e`; false if they don't decode.
fn insert<T: Replicate>(world: &mut World, e: Entity, bytes: &[u8]) -> bool {
    let Ok(v) = from_bytes::<T>(bytes) else {
        return false;
    };
    world.insert(e, v);
    true
}

/// Mode 1. Frames `[op, slot] + component bytes`: op 0-4 insert a component of that type,
/// 5 remove one, 6 despawn, 7 lose the snapshot (the client never acks it).
fn honest_server(data: &[u8]) -> Reached {
    let mut reached = Reached::default();
    let registry = registry();
    let mut server = ServerReplicator::new(registry.clone());
    let components = server.components();
    let mut client = ClientReplicator::from_welcome(registry.clone(), &components)
        .expect("our own table is accepted");
    let level = crate::world();
    let mut rep = ServerReplication::new(ServerConfig::default(), MoveConfig::default());
    rep.connect(1, Vec3::ZERO);
    let mut world = World::new();
    let mut slots: [Option<Entity>; 8] = [None; 8];
    let mut history: Vec<Snapshot> = Vec::new();

    for frame in frames(data).take(MAX_STEPS) {
        let [op, slot, bytes @ ..] = frame else {
            continue;
        };
        let slot = &mut slots[usize::from(*slot) % 8];
        let e = *slot.get_or_insert_with(|| world.spawn(()));
        let _ = match op % 8 {
            0 => insert::<Kitchen>(&mut world, e, bytes),
            1 => insert::<Tree>(&mut world, e, bytes),
            2 => insert::<Spin>(&mut world, e, bytes),
            3 => insert::<PlayerScore>(&mut world, e, bytes),
            4 => insert::<Marker>(&mut world, e, bytes),
            5 => world.remove::<Kitchen>(e).is_some(),
            6 => {
                world.despawn(e);
                *slot = None;
                true
            }
            _ => true,
        };
        let list: Vec<NetEntity> = server
            .collect(&mut world)
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        rep.set_replicated(list);
        rep.tick(&level);
        let (tick, bytes) = rep.build_snapshot(1).expect("client 1 is connected");
        if op % 8 == 7 {
            continue; // lost on the way
        }
        let (_, base) = Snapshot::peek_header(&bytes).expect("our own header");
        let base = base.map(|t| {
            history
                .iter()
                .find(|s| s.tick == t)
                .expect("deltas only against acked ones")
        });
        let snap = Snapshot::decode(&bytes, base).expect("the server's own snapshot decodes");
        client.apply(&snap.replicated);
        assert_eq!(client.bad_components() + client.unknown_components(), 0);
        rep.on_snapshot_acked(1, tick);

        // Changes that did not fit wait for a later snapshot, and a component too big for
        // the protocol is never sent. Everything the snapshot does carry must match the
        // server's world *now* when nothing had to wait.
        let sent = world_bytes(client.world(), &registry);
        let truth = world_bytes(&world, &registry);
        let carried: usize = snap.replicated.iter().map(|e| e.components.len()).sum();
        assert_eq!(sent.len(), carried, "the mirror misses a component");
        let sent_all = snap.replicated == rep.replicated();
        for (key, bytes) in &sent {
            if sent_all {
                assert_eq!(truth.get(key), Some(bytes), "sent {key:?} differs");
            }
            reached.components += 1;
        }
        reached.applied += 1;
        reached.entities = reached.entities.max(snap.replicated.len());
        history.push(snap);
    }
    reached
}

/// Component bytes for the seeds.
#[must_use]
pub fn sample_values() -> Vec<(u8, Vec<u8>)> {
    use crate::components::{sample_kitchen, sample_tree};
    use lg_reflect::replicate::to_bytes;
    // Fits a `String` (up to 1024 bytes) and a message (1174), but not the protocol's limit
    // for one component (512): the server must cope with its own game's data.
    let long = Kitchen {
        name: "long name ".repeat(60),
        ..Kitchen::default()
    };
    vec![
        (0, to_bytes(&long)),
        (0, to_bytes(&sample_kitchen(1))),
        (1, to_bytes(&sample_tree(3))),
        (
            2,
            to_bytes(&Spin {
                speed: 0.0,
                axis: Vec3::Y,
            }),
        ),
        (
            2,
            to_bytes(&Spin {
                speed: 2.5,
                axis: Vec3::NAN,
            }),
        ),
        (
            3,
            to_bytes(&PlayerScore {
                score: -3,
                kills: 2,
                deaths: 9,
                team: 1,
            }),
        ),
        (4, to_bytes(&Marker)),
    ]
}
