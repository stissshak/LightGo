//! World-level tests. Kept small enough to run under Miri
//! (`cargo +nightly miri test -p lg_ecs`), which checks the `unsafe` storage code
//! for undefined behaviour, leaks and double drops.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{Entity, Schedule, World};

#[derive(Debug, Clone, Copy, PartialEq)]
struct Pos(f32, f32);
#[derive(Debug, Clone, Copy, PartialEq)]
struct Vel(f32, f32);
#[derive(Debug, Clone, PartialEq)]
struct Name(String);
#[derive(Debug, Clone, Copy, PartialEq)]
struct Health(u32);
/// Zero-sized "tag" component.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Player;
#[derive(Debug, Clone, Copy, PartialEq)]
struct Enemy;

/// Counts how many times values of this type were dropped. Each test creates its
/// own counter so tests running in parallel don't interfere.
struct DropCounter {
    drops: Arc<AtomicUsize>,
    /// Some payload so the type isn't zero-sized and has a non-trivial layout.
    #[allow(dead_code)]
    payload: u64,
}

impl DropCounter {
    fn new(drops: &Arc<AtomicUsize>, payload: u64) -> Self {
        Self {
            drops: drops.clone(),
            payload,
        }
    }
}

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

fn counter() -> Arc<AtomicUsize> {
    Arc::new(AtomicUsize::new(0))
}

fn count(c: &Arc<AtomicUsize>) -> usize {
    c.load(Ordering::SeqCst)
}

// ---- entities ------------------------------------------------------------

#[test]
fn spawn_get_and_len() {
    let mut w = World::new();
    assert!(w.is_empty());
    let a = w.spawn((Pos(1.0, 2.0), Vel(3.0, 4.0)));
    let b = w.spawn((Pos(5.0, 6.0),));
    let c = w.spawn(());
    assert_eq!(w.len(), 3);
    assert_eq!(w.get::<Pos>(a), Some(&Pos(1.0, 2.0)));
    assert_eq!(w.get::<Vel>(a), Some(&Vel(3.0, 4.0)));
    assert_eq!(w.get::<Pos>(b), Some(&Pos(5.0, 6.0)));
    assert_eq!(w.get::<Vel>(b), None);
    assert!(w.is_alive(c));
    assert_eq!(w.get::<Pos>(c), None);
    assert!(w.contains::<Vel>(a) && !w.contains::<Vel>(b));
}

#[test]
fn bundle_order_does_not_matter() {
    let mut w = World::new();
    let a = w.spawn((Pos(1.0, 1.0), Vel(2.0, 2.0)));
    let b = w.spawn((Vel(3.0, 3.0), Pos(4.0, 4.0)));
    // Same archetype: one non-empty archetype besides the always-present empty one.
    assert_eq!(w.archetypes().filter(|a| !a.is_empty()).count(), 1);
    assert_eq!(w.get::<Pos>(b), Some(&Pos(4.0, 4.0)));
    assert_eq!(w.get::<Vel>(a), Some(&Vel(2.0, 2.0)));
}

#[test]
#[should_panic(expected = "more than once")]
fn duplicate_component_in_bundle_panics() {
    let mut w = World::new();
    w.spawn((Health(1), Health(2)));
}

#[test]
fn despawn_and_stale_handles() {
    let mut w = World::new();
    let a = w.spawn((Health(10),));
    let b = w.spawn((Health(20),));
    assert!(w.despawn(a));
    assert!(!w.is_alive(a));
    assert!(!w.despawn(a), "second despawn must report false");
    assert_eq!(w.get::<Health>(a), None);
    assert_eq!(w.len(), 1);
    // `b` was swapped into a's old row: its location must have been fixed up.
    assert_eq!(w.get::<Health>(b), Some(&Health(20)));

    // Slot reuse: same index, bumped generation; old handle stays dead.
    let c = w.spawn((Health(30),));
    assert_eq!(c.index(), a.index());
    assert_eq!(c.generation(), a.generation() + 1);
    assert!(!w.is_alive(a));
    assert!(w.is_alive(c));
    assert_eq!(
        w.get::<Health>(a),
        None,
        "stale handle must not see the new occupant"
    );
    assert!(!w.insert(a, Pos(0.0, 0.0)), "insert on stale handle fails");
    assert_eq!(w.remove::<Health>(a), None);
    assert!(!w.despawn(a));
    assert_eq!(w.get::<Health>(c), Some(&Health(30)));
}

#[test]
fn many_spawn_despawn_cycles_keep_locations_consistent() {
    let mut w = World::new();
    let n = if cfg!(miri) { 50 } else { 2000 };
    let mut alive: Vec<(Entity, u32)> = Vec::new();
    for i in 0..n {
        alive.push((w.spawn((Health(i), Pos(i as f32, 0.0))), i));
        // Despawn every third entity, from a varying position.
        if i % 3 == 2 {
            let victim = alive.swap_remove((i as usize * 7) % alive.len());
            assert!(w.despawn(victim.0));
        }
    }
    assert_eq!(w.len(), alive.len());
    for (e, i) in &alive {
        assert_eq!(w.get::<Health>(*e), Some(&Health(*i)));
        assert_eq!(w.get::<Pos>(*e), Some(&Pos(*i as f32, 0.0)));
    }
}

// ---- archetype moves -------------------------------------------------------

#[test]
fn insert_moves_archetype_and_preserves_values() {
    let mut w = World::new();
    let a = w.spawn((Pos(1.0, 2.0), Name("alice".into())));
    let b = w.spawn((Pos(3.0, 4.0), Name("bob".into())));
    assert!(w.insert(a, Vel(9.0, 9.0)));
    assert_eq!(w.get::<Pos>(a), Some(&Pos(1.0, 2.0)));
    assert_eq!(w.get::<Name>(a), Some(&Name("alice".into())));
    assert_eq!(w.get::<Vel>(a), Some(&Vel(9.0, 9.0)));
    // `b` got swapped into a's old row in the source archetype.
    assert_eq!(w.get::<Pos>(b), Some(&Pos(3.0, 4.0)));
    assert_eq!(w.get::<Name>(b), Some(&Name("bob".into())));
    assert_eq!(w.get::<Vel>(b), None);
}

#[test]
fn insert_existing_replaces_in_place() {
    let drops = counter();
    let mut w = World::new();
    let e = w.spawn((DropCounter::new(&drops, 1), Health(5)));
    assert!(w.insert(e, DropCounter::new(&drops, 2)));
    assert_eq!(count(&drops), 1, "old value dropped exactly once");
    assert_eq!(w.get::<DropCounter>(e).unwrap().payload, 2);
    assert_eq!(w.get::<Health>(e), Some(&Health(5)));
    drop(w);
    assert_eq!(count(&drops), 2);
}

#[test]
fn remove_returns_value_and_preserves_others() {
    let mut w = World::new();
    let a = w.spawn((Pos(1.0, 2.0), Vel(3.0, 4.0), Name("a".into())));
    let b = w.spawn((Pos(5.0, 6.0), Vel(7.0, 8.0), Name("b".into())));
    assert_eq!(w.remove::<Vel>(a), Some(Vel(3.0, 4.0)));
    assert_eq!(w.remove::<Vel>(a), None, "already removed");
    assert_eq!(w.get::<Pos>(a), Some(&Pos(1.0, 2.0)));
    assert_eq!(w.get::<Name>(a), Some(&Name("a".into())));
    assert_eq!(w.get::<Vel>(b), Some(&Vel(7.0, 8.0)));
    assert_eq!(w.get::<Name>(b), Some(&Name("b".into())));

    // Remove down to the empty archetype and back up again.
    assert_eq!(w.remove::<Pos>(a), Some(Pos(1.0, 2.0)));
    assert_eq!(w.remove::<Name>(a), Some(Name("a".into())));
    assert!(w.is_alive(a));
    assert!(w.insert(a, Health(1)));
    assert_eq!(w.get::<Health>(a), Some(&Health(1)));
}

#[test]
fn repeated_moves_use_cached_edges() {
    let mut w = World::new();
    let e = w.spawn((Pos(0.0, 0.0),));
    for i in 0..10 {
        w.insert(e, Health(i));
        assert_eq!(w.remove::<Health>(e), Some(Health(i)));
    }
    // {}, {Pos}, {Pos, Health}: no archetype explosion from repeated moves.
    assert_eq!(w.archetypes().count(), 3);
}

#[test]
fn get_mut_modifies() {
    let mut w = World::new();
    let e = w.spawn((Health(10),));
    w.get_mut::<Health>(e).unwrap().0 -= 3;
    assert_eq!(w.get::<Health>(e), Some(&Health(7)));
}

// ---- drops ----------------------------------------------------------------

#[test]
fn drops_exactly_once_across_all_operations() {
    let drops = counter();
    let mut w = World::new();
    let a = w.spawn((DropCounter::new(&drops, 1), Pos(0.0, 0.0)));
    let b = w.spawn((DropCounter::new(&drops, 2), Pos(1.0, 0.0)));
    let c = w.spawn((DropCounter::new(&drops, 3),));
    let _d = w.spawn((DropCounter::new(&drops, 4), Pos(2.0, 0.0)));

    // Archetype moves must not drop the moved value.
    w.insert(a, Vel(0.0, 0.0));
    w.remove::<Pos>(b);
    assert_eq!(count(&drops), 0);

    // remove() hands ownership to the caller.
    let taken = w.remove::<DropCounter>(c).unwrap();
    assert_eq!(count(&drops), 0);
    assert_eq!(taken.payload, 3);
    drop(taken);
    assert_eq!(count(&drops), 1);

    // despawn drops.
    assert!(w.despawn(a));
    assert_eq!(count(&drops), 2);
    assert!(!w.despawn(a));
    assert_eq!(count(&drops), 2);

    // Dropping the world drops the rest (b and _d).
    drop(w);
    assert_eq!(count(&drops), 4);
}

#[test]
fn insert_on_dead_entity_drops_component() {
    let drops = counter();
    let mut w = World::new();
    let e = w.spawn(());
    w.despawn(e);
    assert!(!w.insert(e, DropCounter::new(&drops, 0)));
    assert_eq!(count(&drops), 1);
}

#[test]
fn resources_are_dropped_with_world() {
    let drops = counter();
    let mut w = World::new();
    w.insert_resource(DropCounter::new(&drops, 0));
    let old = w.insert_resource(DropCounter::new(&drops, 1));
    assert_eq!(old.map(|o| o.payload), Some(0));
    assert_eq!(count(&drops), 1);
    drop(w);
    assert_eq!(count(&drops), 2);
}

// ---- zero-sized types -------------------------------------------------------

#[test]
fn zero_sized_components() {
    let mut w = World::new();
    let p = w.spawn((Player, Pos(1.0, 1.0)));
    let e = w.spawn((Enemy, Pos(2.0, 2.0)));
    let tag_only = w.spawn((Player,));
    assert_eq!(w.get::<Player>(p), Some(&Player));
    assert_eq!(w.get::<Player>(e), None);
    assert_eq!(w.query::<(&Player, &Pos)>().count(), 1);
    assert_eq!(w.query::<&Player>().count(), 2);

    assert!(w.insert(e, Player));
    assert_eq!(w.remove::<Enemy>(e), Some(Enemy));
    assert_eq!(w.query::<&Player>().count(), 3);
    assert!(w.despawn(tag_only));
    assert_eq!(w.query::<&mut Player>().count(), 2);
    assert_eq!(w.get::<Pos>(e), Some(&Pos(2.0, 2.0)));
}

#[test]
fn zero_sized_with_drop() {
    // A ZST that still has drop glue: must be dropped once per entity even though
    // it occupies no memory.
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    struct Zst;
    impl Drop for Zst {
        fn drop(&mut self) {
            DROPS.fetch_add(1, Ordering::SeqCst);
        }
    }
    let mut w = World::new();
    let a = w.spawn((Zst,));
    let _b = w.spawn((Zst, Health(1)));
    w.despawn(a);
    assert_eq!(DROPS.load(Ordering::SeqCst), 1);
    drop(w);
    assert_eq!(DROPS.load(Ordering::SeqCst), 2);
}

#[test]
fn over_aligned_components() {
    #[derive(Debug, PartialEq, Clone, Copy)]
    #[repr(align(32))]
    struct Simd([f32; 8]);
    let mut w = World::new();
    let es: Vec<_> = (0..20)
        .map(|i| w.spawn((Simd([i as f32; 8]), Health(i))))
        .collect();
    for (i, e) in es.iter().enumerate() {
        let r = w.get::<Simd>(*e).unwrap();
        assert_eq!(std::ptr::from_ref(r) as usize % 32, 0);
        assert_eq!(r.0[7], i as f32);
    }
}

// ---- queries -----------------------------------------------------------------

#[test]
fn query_spans_multiple_archetypes() {
    let mut w = World::new();
    w.spawn((Pos(1.0, 0.0), Vel(1.0, 0.0)));
    w.spawn((Pos(2.0, 0.0), Vel(1.0, 0.0), Health(5)));
    w.spawn((Pos(3.0, 0.0), Vel(1.0, 0.0), Player));
    w.spawn((Pos(100.0, 0.0),)); // no Vel: must not match
    w.spawn((Vel(100.0, 0.0),)); // no Pos: must not match

    let mut xs: Vec<f32> = w.query::<(&Pos, &Vel)>().map(|(p, _)| p.0).collect();
    xs.sort_by(f32::total_cmp);
    assert_eq!(xs, vec![1.0, 2.0, 3.0]);
    assert_eq!(w.query::<&Pos>().len(), 4, "ExactSizeIterator");
    assert_eq!(w.query::<()>().count(), 5);
}

#[test]
fn query_mutation_is_visible() {
    let mut w = World::new();
    let a = w.spawn((Pos(0.0, 0.0), Vel(1.0, 2.0)));
    let b = w.spawn((Pos(10.0, 10.0), Vel(-1.0, 0.0), Health(3)));
    for (pos, vel) in w.query::<(&mut Pos, &Vel)>() {
        pos.0 += vel.0;
        pos.1 += vel.1;
    }
    assert_eq!(w.get::<Pos>(a), Some(&Pos(1.0, 2.0)));
    assert_eq!(w.get::<Pos>(b), Some(&Pos(9.0, 10.0)));
}

#[test]
fn query_with_entity_and_option() {
    let mut w = World::new();
    let a = w.spawn((Health(1),));
    let b = w.spawn((Health(2), Name("b".into())));
    let mut rows: Vec<(Entity, u32, Option<String>)> = w
        .query::<(Entity, &Health, Option<&Name>)>()
        .map(|(e, h, n)| (e, h.0, n.map(|n| n.0.clone())))
        .collect();
    rows.sort_by_key(|r| r.1);
    assert_eq!(rows, vec![(a, 1, None), (b, 2, Some("b".to_string()))]);

    // Option<&mut T> works too.
    for (h, name) in w.query::<(&Health, Option<&mut Name>)>() {
        if let Some(name) = name {
            name.0.push_str(&h.0.to_string());
        }
    }
    assert_eq!(w.get::<Name>(b), Some(&Name("b2".into())));
}

#[test]
fn query_ref_allows_concurrent_reads() {
    let mut w = World::new();
    w.spawn((Pos(1.0, 0.0), Health(1)));
    w.spawn((Pos(2.0, 0.0),));
    w.insert_resource(10u32);
    let r = &w;
    let total: f32 = r.query_ref::<&Pos>().map(|p| p.0).sum();
    let healths = r.query_ref::<&Health>().count();
    let res = r.resource::<u32>().copied();
    assert_eq!((total, healths, res), (3.0, 1, Some(10)));
}

#[test]
fn query_on_empty_world_and_skips_empty_archetypes() {
    let mut w = World::new();
    assert_eq!(w.query::<&Pos>().count(), 0);
    let e = w.spawn((Pos(0.0, 0.0),));
    w.despawn(e);
    assert_eq!(w.query::<&Pos>().count(), 0);
}

#[test]
fn eight_element_tuples() {
    #[derive(Debug, PartialEq)]
    struct C<const N: usize>(usize);
    let mut w = World::new();
    let e = w.spawn((
        C::<0>(0),
        C::<1>(1),
        C::<2>(2),
        C::<3>(3),
        C::<4>(4),
        C::<5>(5),
        C::<6>(6),
        C::<7>(7),
    ));
    let (a, _, _, _, _, _, _, h) = w
        .query::<(&C<0>, &C<1>, &C<2>, &C<3>, &C<4>, &C<5>, &C<6>, &mut C<7>)>()
        .next()
        .unwrap();
    assert_eq!((a.0, h.0), (0, 7));
    h.0 = 70;
    assert_eq!(w.get::<C<7>>(e), Some(&C::<7>(70)));
}

#[test]
#[should_panic(expected = "accesses component")]
fn aliasing_mut_and_ref_panics() {
    let mut w = World::new();
    w.spawn((Pos(0.0, 0.0),));
    let _ = w.query::<(&mut Pos, &Pos)>();
}

#[test]
#[should_panic(expected = "accesses component")]
fn aliasing_mut_and_mut_panics() {
    let mut w = World::new();
    let _ = w.query::<(&mut Pos, Entity, &mut Pos)>();
}

#[test]
#[should_panic(expected = "accesses component")]
fn aliasing_through_option_panics() {
    let mut w = World::new();
    let _ = w.query::<(&Pos, Option<&mut Pos>)>();
}

#[test]
fn shared_duplicate_reads_are_allowed() {
    let mut w = World::new();
    w.spawn((Pos(1.0, 0.0),));
    assert_eq!(w.query::<(&Pos, &Pos)>().count(), 1);
}

// ---- resources & schedule ---------------------------------------------------

#[test]
fn resources_roundtrip() {
    struct Clock {
        tick: u32,
    }
    let mut w = World::new();
    assert!(w.resource::<Clock>().is_none());
    w.insert_resource(Clock { tick: 0 });
    w.resource_mut::<Clock>().unwrap().tick += 1;
    assert_eq!(w.resource::<Clock>().unwrap().tick, 1);
    assert_eq!(w.remove_resource::<Clock>().map(|c| c.tick), Some(1));
    assert!(w.resource::<Clock>().is_none());
}

#[test]
fn schedule_runs_systems_in_order() {
    let mut w = World::new();
    w.insert_resource(Vec::<&'static str>::new());
    let e = w.spawn((Pos(0.0, 0.0), Vel(1.0, 0.0)));

    let mut schedule = Schedule::new();
    schedule
        .add_system(|w: &mut World| w.resource_mut::<Vec<&str>>().unwrap().push("input"))
        .add_system(|w: &mut World| {
            for (p, v) in w.query::<(&mut Pos, &Vel)>() {
                p.0 += v.0;
            }
            w.resource_mut::<Vec<&str>>().unwrap().push("movement");
        });
    // FnMut with captured state: the closure keeps `runs` between calls.
    let mut runs = 0u32;
    schedule.add_system(move |w: &mut World| {
        runs += 1;
        w.insert_resource(runs);
    });
    assert_eq!(schedule.len(), 3);

    schedule.run(&mut w);
    schedule.run(&mut w);
    assert_eq!(w.get::<Pos>(e), Some(&Pos(2.0, 0.0)));
    assert_eq!(
        w.resource::<Vec<&str>>().unwrap().as_slice(),
        ["input", "movement", "input", "movement"]
    );
    assert_eq!(w.resource::<u32>(), Some(&2));
}

// ---- snapshot foundation ----------------------------------------------------

#[test]
fn archetype_column_slices_match_entities() {
    let mut w = World::new();
    let a = w.spawn((Health(1), Pos(0.0, 0.0)));
    let b = w.spawn((Health(2), Pos(0.0, 0.0)));
    let arch = w
        .archetypes()
        .find(|a| a.column_slice::<Health>().is_some() && !a.is_empty())
        .unwrap();
    assert_eq!(arch.entities(), &[a, b]);
    assert_eq!(
        arch.column_slice::<Health>().unwrap(),
        &[Health(1), Health(2)]
    );
    assert!(arch.column_slice::<Vel>().is_none());
}

#[test]
fn world_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    fn assert_send<T: Send>() {}
    assert_send_sync::<World>();
    // Schedule is only `Send`: systems are `FnMut`, which can't be shared and called
    // from two threads at once anyway.
    assert_send::<Schedule>();
}

#[test]
fn component_infos_of_lists_the_entity_archetype() {
    let mut world = World::new();
    let e = world.spawn((Pos(1.0, 2.0), Health(3)));
    let mut names: Vec<&str> = world
        .component_infos_of(e)
        .unwrap()
        .map(|info| info.name())
        .collect();
    names.sort_unstable();
    assert_eq!(names.len(), 2);
    assert!(names.iter().any(|n| n.ends_with("Pos")));
    assert!(names.iter().any(|n| n.ends_with("Health")));

    let empty = world.spawn(());
    assert_eq!(world.component_infos_of(empty).unwrap().count(), 0);
    world.despawn(e);
    assert!(world.component_infos_of(e).is_none());
}
