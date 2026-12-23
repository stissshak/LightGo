//! `#[derive(Replicate)]`: components the server sends to clients automatically.
//!
//! [`Reflect`](crate::Reflect) describes a type as a JSON-like [`Value`](crate::Value)
//! tree for tools. Replication needs something else: a *compact, exact binary* form,
//! because it goes into snapshots 32 times a second under a 1174-byte budget. So a
//! replicated type gets a second, much simpler description: write each field in
//! declaration order with a fixed binary encoding ([`NetField`]), read them back in the
//! same order. No field names, no type tags: both sides compile the same type, and the
//! handshake checks they agree on *which* types exist (by [`net_id`]).
//!
//! ```
//! use lg_reflect::Replicate;
//!
//! /// Who holds a team's flag.
//! #[derive(Debug, Clone, PartialEq, Replicate)]
//! struct Flag {
//!     team: u8,
//!     /// Player id of the carrier, `None` = at its base.
//!     carried_by: Option<u32>,
//! }
//!
//! let f = Flag { team: 1, carried_by: Some(7) };
//! let bytes = lg_reflect::replicate::to_bytes(&f);
//! assert_eq!(bytes, [1, 1, 7]); // team, Some, varint 7: three bytes
//! assert_eq!(lg_reflect::replicate::from_bytes::<Flag>(&bytes).unwrap(), f);
//! assert_eq!(<Flag as lg_reflect::replicate::Replicate>::NET_NAME, "Flag");
//! ```
//!
//! The derive supports named structs, tuple structs, unit structs, and enums whose
//! variants have no fields (sent as one byte). Attributes: `#[replicate(name = "X")]` on
//! the type (the stable network name, default: the Rust type name) and
//! `#[replicate(skip)]` on a field (not sent; the receiver gets `Default::default()`).
//!
//! Encoding of field types ([`NetField`]): `bool`/`u8`/`i8` 1 byte; other integers as
//! varints (zigzag for signed: small magnitudes are small); `f32`/`f64` raw bits (exact,
//! never quantized: see "next steps" in `docs/learn/24-gameplay-framework.md`);
//! `String` and `Vec<T>` as a varint length + items (at most [`MAX_LEN`]); `Option<T>`
//! as a 0/1 byte + value; `Vec2`/`Vec3`/`Quat` as their floats; arrays `[T; N]` as N
//! items. Nested structs work if they derive `Replicate` too.
//!
//! What the derive does *not* do: decide which entities replicate, delta coding, or
//! talking to the network. That is `lg_game::replicate` (the [`ReplicaRegistry`] here
//! is the type-erased table it uses, like [`TypeRegistry`](crate::TypeRegistry) is for
//! tools).

use std::any::TypeId;
use std::collections::BTreeMap;

use lg_ecs::{Component, Entity, World};
use lg_math::{Quat, Vec2, Vec3};

/// Longest `String` (bytes) or `Vec` (items) a [`NetField`] decodes; longer input is
/// rejected (network bytes are untrusted, so every length is capped before allocating).
pub const MAX_LEN: usize = 1024;

/// Why bytes could not be decoded into a replicated value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetError {
    /// The bytes ended early.
    Truncated,
    /// A value that the type can't hold (bad bool, enum index, UTF-8, length, varint).
    BadValue,
    /// Bytes were left over after the value.
    Trailing,
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Truncated => "replicated value truncated",
            Self::BadValue => "replicated value out of range",
            Self::Trailing => "trailing bytes after a replicated value",
        })
    }
}

impl std::error::Error for NetError {}

/// Reads a replicated value's bytes front to back.
#[derive(Debug)]
pub struct NetReader<'a> {
    buf: &'a [u8],
}

impl<'a> NetReader<'a> {
    #[must_use]
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    /// The next `n` bytes.
    ///
    /// # Errors
    /// [`NetError::Truncated`] if fewer are left.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], NetError> {
        if n > self.buf.len() {
            return Err(NetError::Truncated);
        }
        let (head, tail) = self.buf.split_at(n);
        self.buf = tail;
        Ok(head)
    }

    /// One byte.
    ///
    /// # Errors
    /// [`NetError::Truncated`].
    pub fn u8(&mut self) -> Result<u8, NetError> {
        Ok(self.take(1)?[0])
    }

    /// An LEB128 varint (at most 10 bytes, canonical).
    ///
    /// # Errors
    /// Truncated or malformed (too long, over 64 bits, non-canonical).
    pub fn varint(&mut self) -> Result<u64, NetError> {
        let mut v = 0u64;
        for i in 0..10 {
            let b = self.u8()?;
            // Nine groups of 7 bits are 63 bits, so the tenth byte has room for one more.
            // Anything else in it would be shifted out of the u64 and silently lost: two
            // different byte strings would then mean the same number.
            if i == 9 && b > 1 {
                return Err(NetError::BadValue);
            }
            v |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                // One canonical encoding per value: no trailing zero groups.
                if i > 0 && b == 0 {
                    return Err(NetError::BadValue);
                }
                return Ok(v);
            }
        }
        Err(NetError::BadValue)
    }

    /// A length prefix, capped at [`MAX_LEN`].
    ///
    /// # Errors
    /// Malformed, or longer than the cap.
    pub fn read_len(&mut self) -> Result<usize, NetError> {
        let n = self.varint()?;
        usize::try_from(n)
            .ok()
            .filter(|&n| n <= MAX_LEN)
            .ok_or(NetError::BadValue)
    }

    /// Bytes not read yet.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.buf.len()
    }

    /// No bytes left?
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

/// Appends a value's bytes (just a `Vec<u8>`, with helpers).
pub type NetWriter = Vec<u8>;

/// Append an LEB128 varint: 7 bits per byte, small numbers take one byte.
pub fn write_varint(w: &mut NetWriter, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            w.push(b);
            return;
        }
        w.push(b | 0x80);
    }
}

/// A type with a fixed binary encoding for replication. Implemented for primitives, math
/// types, `String`, `Option`, `Vec`, arrays, and by `#[derive(Replicate)]`.
pub trait NetField: Sized {
    /// Append the encoding.
    fn net_write(&self, w: &mut NetWriter);
    /// Read one value.
    ///
    /// # Errors
    /// [`NetError`] on malformed input (never panics).
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError>;
}

impl NetField for bool {
    fn net_write(&self, w: &mut NetWriter) {
        w.push(u8::from(*self));
    }
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        match r.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(NetError::BadValue),
        }
    }
}

impl NetField for u8 {
    fn net_write(&self, w: &mut NetWriter) {
        w.push(*self);
    }
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        r.u8()
    }
}

impl NetField for i8 {
    fn net_write(&self, w: &mut NetWriter) {
        w.push(*self as u8);
    }
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        Ok(r.u8()? as i8)
    }
}

macro_rules! net_unsigned {
    ($($t:ty),*) => {$(
        impl NetField for $t {
            fn net_write(&self, w: &mut NetWriter) {
                write_varint(w, *self as u64);
            }
            fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
                <$t>::try_from(r.varint()?).map_err(|_| NetError::BadValue)
            }
        }
    )*};
}
net_unsigned!(u16, u32, u64);

macro_rules! net_signed {
    ($($t:ty),*) => {$(
        impl NetField for $t {
            fn net_write(&self, w: &mut NetWriter) {
                // Zigzag: 0, -1, 1, -2, ... -> 0, 1, 2, 3, ... so -1 is one byte too.
                let v = *self as i64;
                write_varint(w, ((v << 1) ^ (v >> 63)) as u64);
            }
            fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
                let z = r.varint()?;
                let v = ((z >> 1) as i64) ^ -((z & 1) as i64);
                <$t>::try_from(v).map_err(|_| NetError::BadValue)
            }
        }
    )*};
}
net_signed!(i16, i32, i64);

impl NetField for f32 {
    fn net_write(&self, w: &mut NetWriter) {
        w.extend_from_slice(&self.to_bits().to_le_bytes());
    }
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let b = r.take(4)?;
        Ok(f32::from_bits(u32::from_le_bytes([b[0], b[1], b[2], b[3]])))
    }
}

impl NetField for f64 {
    fn net_write(&self, w: &mut NetWriter) {
        w.extend_from_slice(&self.to_bits().to_le_bytes());
    }
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let b = r.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(f64::from_bits(u64::from_le_bytes(a)))
    }
}

impl NetField for String {
    fn net_write(&self, w: &mut NetWriter) {
        let mut end = self.len().min(MAX_LEN);
        while !self.is_char_boundary(end) {
            end -= 1;
        }
        write_varint(w, end as u64);
        w.extend_from_slice(&self.as_bytes()[..end]);
    }
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let n = r.read_len()?;
        String::from_utf8(r.take(n)?.to_vec()).map_err(|_| NetError::BadValue)
    }
}

impl<T: NetField> NetField for Option<T> {
    fn net_write(&self, w: &mut NetWriter) {
        match self {
            None => w.push(0),
            Some(v) => {
                w.push(1);
                v.net_write(w);
            }
        }
    }
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        match r.u8()? {
            0 => Ok(None),
            1 => Ok(Some(T::net_read(r)?)),
            _ => Err(NetError::BadValue),
        }
    }
}

impl<T: NetField> NetField for Vec<T> {
    fn net_write(&self, w: &mut NetWriter) {
        let n = self.len().min(MAX_LEN);
        write_varint(w, n as u64);
        for v in &self[..n] {
            v.net_write(w);
        }
    }
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let n = r.read_len()?;
        // Each item takes at least one byte: never allocate more than the input could hold.
        let mut out = Vec::with_capacity(n.min(r.remaining()));
        for _ in 0..n {
            out.push(T::net_read(r)?);
        }
        Ok(out)
    }
}

impl<T: NetField, const N: usize> NetField for [T; N] {
    fn net_write(&self, w: &mut NetWriter) {
        for v in self {
            v.net_write(w);
        }
    }
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let mut items = Vec::with_capacity(N);
        for _ in 0..N {
            items.push(T::net_read(r)?);
        }
        items.try_into().map_err(|_| NetError::BadValue)
    }
}

impl NetField for Vec2 {
    fn net_write(&self, w: &mut NetWriter) {
        self.x.net_write(w);
        self.y.net_write(w);
    }
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        Ok(Self::new(f32::net_read(r)?, f32::net_read(r)?))
    }
}

impl NetField for Vec3 {
    fn net_write(&self, w: &mut NetWriter) {
        self.to_array().net_write(w);
    }
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        Ok(Self::from_array(<[f32; 3]>::net_read(r)?))
    }
}

impl NetField for Quat {
    fn net_write(&self, w: &mut NetWriter) {
        self.to_array().net_write(w);
    }
    fn net_read(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        Ok(Self::from_array(<[f32; 4]>::net_read(r)?))
    }
}

/// A component the server replicates to clients. Derive it: `#[derive(Replicate)]`
/// (which also implements [`NetField`], so replicated types can nest).
///
/// Requires `Clone + PartialEq`: the server compares each component's bytes with what
/// the client already has, and the client stores what it got.
pub trait Replicate: NetField + Component + Clone + PartialEq {
    /// The stable network name (the Rust type name unless `#[replicate(name = "...")]`).
    /// Renaming it is a protocol change for this game: old clients won't know the type.
    const NET_NAME: &'static str;

    /// The stable network id: [`net_id`] of [`Replicate::NET_NAME`].
    #[must_use]
    fn net_id() -> u32 {
        net_id(Self::NET_NAME)
    }
}

/// Encode a replicated value on its own.
#[must_use]
pub fn to_bytes<T: NetField>(v: &T) -> Vec<u8> {
    let mut w = Vec::new();
    v.net_write(&mut w);
    w
}

/// Decode a value that must use all of `bytes`.
///
/// # Errors
/// Malformed bytes or bytes left over.
pub fn from_bytes<T: NetField>(bytes: &[u8]) -> Result<T, NetError> {
    let mut r = NetReader::new(bytes);
    let v = T::net_read(&mut r)?;
    if r.is_empty() {
        Ok(v)
    } else {
        Err(NetError::Trailing)
    }
}

/// The stable 32-bit id of a replicated type: FNV-1a of its network name.
///
/// Why a hash of the *name* and not a registration index? Indices depend on the order
/// plugins register types in, which can differ between a client and a server built from
/// slightly different code; the name is what the programmer controls. The handshake
/// compares the ids (and names), and the registry refuses two names with the same id.
#[must_use]
pub const fn net_id(name: &str) -> u32 {
    let bytes = name.as_bytes();
    let mut h: u32 = 0x811c_9dc5;
    let mut i = 0;
    while i < bytes.len() {
        h ^= bytes[i] as u32;
        h = h.wrapping_mul(0x0100_0193);
        i += 1;
    }
    h
}

/// `ReplicaRegistration::collect`: appends `(entity, encoded component)` for every entity
/// with the component.
pub type CollectFn = fn(&World, &mut Vec<(Entity, Vec<u8>)>);

/// One registered replicated type: its id, name and type-erased operations on a World.
#[derive(Clone)]
pub struct ReplicaRegistration {
    id: u32,
    name: &'static str,
    type_id: TypeId,
    /// Every entity with this component and the component's bytes.
    collect: CollectFn,
    /// Decode bytes and insert (or replace) the component on an entity.
    apply: fn(&mut World, Entity, &[u8]) -> Result<(), NetError>,
    /// Remove the component from an entity.
    remove: fn(&mut World, Entity),
}

impl std::fmt::Debug for ReplicaRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplicaRegistration")
            .field("id", &format_args!("{:#010x}", self.id))
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

fn collect_impl<T: Replicate>(world: &World, out: &mut Vec<(Entity, Vec<u8>)>) {
    for (e, c) in world.query_ref::<(Entity, &T)>() {
        out.push((e, to_bytes(c)));
    }
}

fn apply_impl<T: Replicate>(world: &mut World, e: Entity, bytes: &[u8]) -> Result<(), NetError> {
    let value: T = from_bytes(bytes)?;
    // Only write when it changed: cheaper, and change detection later can rely on it.
    // "Changed" means other *bytes*, not `!=`: `-0.0 == 0.0`, so comparing values would
    // keep the old sign, and the client's copy would no longer be what the server sent.
    if world.get::<T>(e).is_none_or(|old| to_bytes(old) != bytes) {
        world.insert(e, value);
    }
    Ok(())
}

fn remove_impl<T: Replicate>(world: &mut World, e: Entity) {
    world.remove::<T>(e);
}

impl ReplicaRegistration {
    /// The stable id ([`net_id`] of the name).
    #[must_use]
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The network name.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The Rust type.
    #[must_use]
    pub fn type_id(&self) -> TypeId {
        self.type_id
    }

    /// Every entity of `world` with this component, with the component encoded.
    pub fn collect(&self, world: &World, out: &mut Vec<(Entity, Vec<u8>)>) {
        (self.collect)(world, out);
    }

    /// Decode `bytes` and put the component on `e` (replacing an older value).
    ///
    /// # Errors
    /// Malformed bytes (the entity is left unchanged).
    pub fn apply(&self, world: &mut World, e: Entity, bytes: &[u8]) -> Result<(), NetError> {
        (self.apply)(world, e, bytes)
    }

    /// Remove the component from `e` (no-op if absent).
    pub fn remove(&self, world: &mut World, e: Entity) {
        (self.remove)(world, e);
    }
}

/// The replicated component types of a game, ordered by id (so the server's table, and
/// the indices snapshots use, don't depend on registration order).
#[derive(Debug, Clone, Default)]
pub struct ReplicaRegistry {
    by_id: BTreeMap<u32, ReplicaRegistration>,
}

impl ReplicaRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `T`. Registering the same type twice is fine (no-op).
    ///
    /// # Panics
    /// If a *different* type already uses the same id (two names that hash alike, or two
    /// types with the same network name): rename one with `#[replicate(name = "...")]`.
    pub fn register<T: Replicate>(&mut self) -> &mut Self {
        let id = T::net_id();
        if let Some(old) = self.by_id.get(&id) {
            assert!(
                old.type_id == TypeId::of::<T>(),
                "replicated types {:?} and {:?} have the same network id {id:#010x}: \
                 give one a different #[replicate(name = \"...\")]",
                old.name,
                T::NET_NAME
            );
            return self;
        }
        self.by_id.insert(
            id,
            ReplicaRegistration {
                id,
                name: T::NET_NAME,
                type_id: TypeId::of::<T>(),
                collect: collect_impl::<T>,
                apply: apply_impl::<T>,
                remove: remove_impl::<T>,
            },
        );
        self
    }

    /// The registration with this id.
    #[must_use]
    pub fn get(&self, id: u32) -> Option<&ReplicaRegistration> {
        self.by_id.get(&id)
    }

    /// All registrations, ascending by id.
    pub fn iter(&self) -> impl Iterator<Item = &ReplicaRegistration> {
        self.by_id.values()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Default, crate::Replicate)]
    enum Phase {
        #[default]
        Warmup,
        Playing,
        Ended,
    }

    #[derive(Debug, Clone, PartialEq, Default, crate::Replicate)]
    #[replicate(name = "Match")]
    struct MatchInfo {
        phase: Phase,
        scores: Vec<i32>,
        name: String,
        #[replicate(skip)]
        local_only: f32,
        at: Vec3,
    }

    #[derive(Debug, Clone, PartialEq, crate::Replicate)]
    struct Pair(u16, Option<Quat>);

    #[derive(Debug, Clone, PartialEq, crate::Replicate)]
    struct Marker;

    #[test]
    fn primitives_round_trip_compactly() {
        assert_eq!(to_bytes(&-1i32), [1]);
        assert_eq!(to_bytes(&300u32), [0xac, 0x02]);
        assert_eq!(from_bytes::<i64>(&to_bytes(&i64::MIN)).unwrap(), i64::MIN);
        assert_eq!(from_bytes::<u64>(&to_bytes(&u64::MAX)).unwrap(), u64::MAX);
        let f = -0.0f32;
        assert_eq!(
            from_bytes::<f32>(&to_bytes(&f)).unwrap().to_bits(),
            f.to_bits()
        );
        assert_eq!(from_bytes::<u8>(&[1, 2]), Err(NetError::Trailing));
        assert_eq!(from_bytes::<bool>(&[2]), Err(NetError::BadValue));
        assert_eq!(
            from_bytes::<u16>(&to_bytes(&70_000u32)),
            Err(NetError::BadValue)
        );
        assert_eq!(from_bytes::<u32>(&[0x80, 0x00]), Err(NetError::BadValue));
    }

    /// Found by fuzzing (`replicate_component`): bits beyond the 64th were dropped, so
    /// these bytes decoded to `u64::MAX` just like its real encoding does.
    #[test]
    fn varints_over_64_bits_are_rejected() {
        let mut bytes = to_bytes(&u64::MAX);
        assert_eq!(bytes.len(), 10);
        assert_eq!(from_bytes::<u64>(&bytes), Ok(u64::MAX));
        for last in [0x02, 0x03, 0x7f, 0x81] {
            bytes[9] = last;
            assert_eq!(from_bytes::<u64>(&bytes), Err(NetError::BadValue));
            assert_eq!(from_bytes::<i64>(&bytes), Err(NetError::BadValue));
        }
    }

    #[test]
    fn derived_types_round_trip_and_skip_fields() {
        let m = MatchInfo {
            phase: Phase::Playing,
            scores: vec![3, -1, 40],
            name: "dm".to_owned(),
            local_only: 9.0,
            at: Vec3::new(1.0, 2.0, 3.0),
        };
        let bytes = to_bytes(&m);
        let back: MatchInfo = from_bytes(&bytes).unwrap();
        assert_eq!(back.local_only, 0.0, "skipped: the receiver gets Default");
        assert_eq!(
            MatchInfo {
                local_only: 9.0,
                ..back
            },
            m
        );
        assert_eq!(bytes[0], 1, "unit enum = one byte, the variant index");
        assert!(from_bytes::<Phase>(&[3]).is_err());
        let p = Pair(7, Some(Quat::IDENTITY));
        assert_eq!(from_bytes::<Pair>(&to_bytes(&p)).unwrap(), p);
        assert!(to_bytes(&Marker).is_empty());
        assert_eq!(MatchInfo::NET_NAME, "Match");
        assert_eq!(<Pair as Replicate>::net_id(), net_id("Pair"));
        // Garbage never panics.
        for len in 0..32 {
            let junk: Vec<u8> = (0..len).map(|i| (i * 91 + 13) as u8).collect();
            let _ = from_bytes::<MatchInfo>(&junk);
        }
    }

    #[test]
    fn registry_collects_and_applies() {
        let mut reg = ReplicaRegistry::new();
        reg.register::<MatchInfo>()
            .register::<Pair>()
            .register::<Pair>();
        assert_eq!(reg.len(), 2);
        let mut server = World::new();
        let e = server.spawn((Pair(1, None),));
        let r = reg.get(Pair::net_id()).unwrap();
        let mut out = Vec::new();
        r.collect(&server, &mut out);
        assert_eq!(out, vec![(e, vec![1, 0])]);
        let mut client = World::new();
        let c = client.spawn(());
        r.apply(&mut client, c, &out[0].1).unwrap();
        assert_eq!(client.get::<Pair>(c), Some(&Pair(1, None)));
        assert!(r.apply(&mut client, c, &[1]).is_err());
        r.remove(&mut client, c);
        assert!(client.get::<Pair>(c).is_none());
    }

    /// Found by fuzzing (`replicator`): the old value was compared with `==`, and
    /// `-0.0 == 0.0`, so this change never reached the component.
    #[test]
    fn a_change_of_only_the_sign_of_zero_is_applied() {
        let mut reg = ReplicaRegistry::new();
        reg.register::<Pair>();
        let r = reg.get(Pair::net_id()).unwrap();
        let mut world = World::new();
        let e = world.spawn(());
        let quat = |x: f32| to_bytes(&Pair(0, Some(Quat::from_xyzw(x, 0.0, 0.0, 1.0))));
        for x in [0.0, -0.0, f32::NAN, 0.0] {
            r.apply(&mut world, e, &quat(x)).unwrap();
            assert_eq!(to_bytes(world.get::<Pair>(e).unwrap()), quat(x), "{x}");
        }
        // Bytes that don't decode leave it alone.
        assert!(r.apply(&mut world, e, &[0, 1, 0, 0]).is_err());
        assert_eq!(to_bytes(world.get::<Pair>(e).unwrap()), quat(0.0));
    }

    #[test]
    #[should_panic(expected = "same network id")]
    fn id_collisions_are_refused() {
        #[derive(Debug, Clone, PartialEq, crate::Replicate)]
        #[replicate(name = "Pair")]
        struct Impostor;
        let mut reg = ReplicaRegistry::new();
        reg.register::<Pair>().register::<Impostor>();
    }
}
