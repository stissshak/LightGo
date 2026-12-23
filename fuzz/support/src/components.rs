//! Replicated component types for the fuzz targets, and what must hold when hostile bytes
//! are decoded into them (`#[derive(Replicate)]`, `lg_reflect::replicate`).
//!
//! The engine's own replicated types (`PlayerScore`, `MatchState`, ...) use only some of
//! the field kinds. [`Kitchen`] ("everything but the kitchen sink") has one of each, so
//! the fuzzer reaches every `NetField` impl and everything the derive can generate.
//! There is no entity-reference field kind: games refer to players by `u32` id.

use lg_ecs::World;
use lg_math::{Quat, Vec2, Vec3};
use lg_reflect::ReplicaRegistry;
use lg_reflect::replicate::{Replicate, from_bytes, to_bytes};

/// An enum: one byte, only 0..=2 are valid.
#[derive(Debug, Clone, Copy, PartialEq, Default, lg_reflect::Replicate)]
pub enum Mood {
    #[default]
    Calm,
    Angry,
    Asleep,
}

/// A nested struct with variable-length parts.
#[derive(Debug, Clone, PartialEq, Default, lg_reflect::Replicate)]
pub struct Inner {
    pub hp: u16,
    pub tags: Vec<u8>,
    pub mood: Mood,
}

/// A tuple struct.
#[derive(Debug, Clone, PartialEq, Default, lg_reflect::Replicate)]
pub struct Pair(pub i16, pub Option<Quat>);

/// A unit struct: encoded as *zero* bytes, so a `Vec<Marker>` holds more items than bytes.
#[derive(Debug, Clone, PartialEq, Default, lg_reflect::Replicate)]
pub struct Marker;

/// Every kind of field the derive supports.
#[derive(Debug, Clone, PartialEq, Default, lg_reflect::Replicate)]
#[replicate(name = "FuzzKitchen")]
pub struct Kitchen {
    pub flag: bool,
    pub a: u8,
    pub b: i8,
    pub c: u16,
    pub d: i16,
    pub e: u32,
    pub f: i32,
    pub g: u64,
    pub h: i64,
    pub x: f32,
    pub y: f64,
    pub name: String,
    pub v2: Vec2,
    pub v3: Vec3,
    pub q: Quat,
    pub arr: [i16; 3],
    pub mood: Mood,
    pub inner: Inner,
    pub maybe: Option<Inner>,
    pub nested: Option<Option<u32>>,
    pub list: Vec<Inner>,
    pub names: Vec<String>,
    pub grid: Vec<Vec<i32>>,
    pub markers: Vec<Marker>,
    pub pair: Pair,
    /// Not sent: the receiver gets the default.
    #[replicate(skip)]
    pub local: u32,
}

/// A type that contains itself: how deep the decoder recurses is up to the sender.
#[derive(Debug, Clone, PartialEq, Default, lg_reflect::Replicate)]
#[replicate(name = "FuzzTree")]
pub struct Tree {
    pub value: i8,
    pub kids: Vec<Tree>,
}

/// A small component that is *all* floats: NaN, infinities, -0.0.
#[derive(Debug, Clone, PartialEq, Default, lg_reflect::Replicate)]
#[replicate(name = "FuzzSpin")]
pub struct Spin {
    pub speed: f32,
    pub axis: Vec3,
}

/// The engine's replicated types plus the ones above (what the "game" of the fuzz targets
/// registers, on both sides).
#[must_use]
pub fn registry() -> ReplicaRegistry {
    let mut r = lg_game::project::replica_registry();
    r.register::<Kitchen>()
        .register::<Tree>()
        .register::<Spin>()
        .register::<Marker>();
    r
}

/// A [`Kitchen`] with something in every field.
#[must_use]
pub fn sample_kitchen(n: u32) -> Kitchen {
    let inner = |hp: u16| Inner {
        hp,
        tags: vec![1, 2, hp as u8],
        mood: Mood::Angry,
    };
    Kitchen {
        flag: n.is_multiple_of(2),
        a: 200,
        b: -7,
        c: 60_000,
        d: -300,
        e: n,
        f: -70_000,
        g: u64::MAX,
        h: i64::MIN,
        x: -0.0,
        y: 1.0e300,
        name: "flag room \u{fc}".to_owned(),
        v2: Vec2::new(1.0, -2.0),
        v3: Vec3::new(f32::INFINITY, 0.5, f32::NAN),
        q: Quat::IDENTITY,
        arr: [1, -1, 300],
        mood: Mood::Asleep,
        inner: inner(5),
        maybe: Some(inner(500)),
        nested: Some(None),
        list: vec![inner(1), inner(2)],
        names: vec![String::new(), "red".to_owned()],
        grid: vec![vec![], vec![1, -2, 3]],
        markers: vec![Marker; 4],
        pair: Pair(-9, Some(Quat::IDENTITY)),
        local: 0,
    }
}

/// A [`Tree`] `depth` levels deep.
#[must_use]
pub fn sample_tree(depth: u32) -> Tree {
    Tree {
        value: depth as i8,
        kids: if depth == 0 {
            vec![]
        } else {
            vec![Tree::default(), sample_tree(depth - 1)]
        },
    }
}

/// Decode `first` then `second` as a `T`, alone and onto an entity, and check:
///
/// - **Exact round trip.** What decodes re-encodes to the *same bytes*. That is stronger
///   than "to an equal value" and also avoids a trap: a decoded NaN is not equal to
///   itself, so comparing values would report a false bug, while its bits compare fine.
/// - **Apply is all or nothing.** A component whose bytes don't decode leaves the entity
///   exactly as it was; one that decodes ends up there bit for bit.
///
/// Returns how many of the two decoded.
///
/// # Panics
/// If one of these does not hold (that is how a fuzz target reports a bug).
pub fn check_component<T: Replicate + std::fmt::Debug>(first: &[u8], second: &[u8]) -> u32 {
    let registry = registry();
    let reg = registry.get(T::net_id()).expect("T is registered");
    let mut world = World::new();
    // A neighbour of the same type, and another component on the same entity: neither may
    // ever change.
    let neighbour = world.spawn((7u32,));
    let e = world.spawn((9u32,));
    let bytes_of = |w: &World, e| w.get::<T>(e).map(|v| to_bytes(v));
    let mut decoded = 0;
    for bytes in [first, second] {
        let before = bytes_of(&world, e);
        let alone = from_bytes::<T>(bytes);
        if let Ok(v) = &alone {
            assert_eq!(to_bytes(v), bytes, "not canonical: {v:?}");
            decoded += 1;
        }
        let applied = reg.apply(&mut world, e, bytes);
        assert_eq!(applied.is_ok(), alone.is_ok());
        let after = bytes_of(&world, e);
        if applied.is_ok() {
            assert_eq!(after.as_deref(), Some(bytes), "applied something else");
        } else {
            assert_eq!(after, before, "a failed apply changed the entity");
        }
        assert_eq!(world.get::<u32>(e), Some(&9));
        assert!(world.get::<T>(neighbour).is_none());
    }
    reg.remove(&mut world, e);
    assert!(world.get::<T>(e).is_none());
    decoded
}
