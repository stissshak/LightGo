//! The [`Reflect`] trait and its implementations for built-in and glam types.

use lg_math::{Quat, Transform, Vec2, Vec3, Vec4};

use crate::__private::{apply_field, check_keys, check_required, expect_list, expect_map, field};
use crate::error::ReflectError;
use crate::rotation;
use crate::schema::{FieldSchema, Schema, SchemaKind};
use crate::value::{Map, Value};

/// A type that can describe itself ([`Reflect::schema`]) and convert to and from a
/// [`Value`] tree.
///
/// Normally you `#[derive(Reflect)]` it (see the crate docs for the attributes). The
/// derive generates exactly these four functions, field by field.
///
/// Why no `&dyn Reflect` / `get_field_mut(&str) -> &mut dyn Reflect` like some engines?
/// Going through `Value` keeps everything safe and simple: a field edit is "read the
/// value tree, change one node, write it back" (see [`crate::path`]). It costs a few
/// allocations per edit, which is nothing for editor/LLM commands that happen a few
/// times per second, not per entity per frame.
pub trait Reflect: Sized {
    /// Describe the type as data.
    fn schema() -> Schema;

    /// Convert to a value tree. Fields marked `#[reflect(skip)]` are left out.
    fn to_value(&self) -> Value;

    /// Build a new instance from a value tree, checking shapes, types and ranges.
    ///
    /// # Errors
    /// With a path to the offending node and a message saying what was expected.
    fn from_value(value: &Value) -> Result<Self, ReflectError>;

    /// Update `self` in place from a (possibly partial) value: for structs only the keys
    /// present in `patch` are changed, and skipped fields are never touched. Leaves and
    /// lists are simply replaced.
    ///
    /// Not atomic: on error some fields may already have changed. Callers that need
    /// all-or-nothing (the registry, the command API) apply to a clone first.
    ///
    /// # Errors
    /// Same as [`Reflect::from_value`].
    fn apply(&mut self, patch: &Value) -> Result<(), ReflectError> {
        *self = Self::from_value(patch)?;
        Ok(())
    }
}

// ---- primitives ----------------------------------------------------------------------

impl Reflect for bool {
    fn schema() -> Schema {
        Schema::new("bool", SchemaKind::Bool)
    }
    fn to_value(&self) -> Value {
        Value::Bool(*self)
    }
    fn from_value(value: &Value) -> Result<Self, ReflectError> {
        match value {
            Value::Bool(b) => Ok(*b),
            other => Err(ReflectError::type_mismatch("a boolean", other)),
        }
    }
}

macro_rules! reflect_int {
    ($($t:ty: $signed:expr, $bits:expr;)*) => {$(
        impl Reflect for $t {
            fn schema() -> Schema {
                Schema::new(stringify!($t), SchemaKind::Int { signed: $signed, bits: $bits })
            }
            fn to_value(&self) -> Value {
                // Only a u64/usize above i64::MAX doesn't fit; fall back to a float.
                i64::try_from(*self).map_or(Value::Float(*self as f64), Value::Int)
            }
            fn from_value(value: &Value) -> Result<Self, ReflectError> {
                let expected = || concat!("an integer (", stringify!($t), ")");
                let i: i64 = match *value {
                    Value::Int(i) => i,
                    // JSON writers (and LLMs) sometimes write `3.0` for an integer.
                    // Accept it if it really is a whole number.
                    Value::Float(f) if f.fract() == 0.0 && f.abs() < 9.2e18 => f as i64,
                    Value::Float(f) if f.fract() == 0.0 => {
                        return Err(ReflectError::new(format!(
                            "integer {f} is out of range for {} ({}..={})",
                            stringify!($t), <$t>::MIN, <$t>::MAX
                        )));
                    }
                    ref other => return Err(ReflectError::type_mismatch(expected(), other)),
                };
                <$t>::try_from(i).map_err(|_| {
                    ReflectError::new(format!(
                        "integer {i} is out of range for {} ({}..={})",
                        stringify!($t), <$t>::MIN, <$t>::MAX
                    ))
                })
            }
        }
    )*};
}

reflect_int! {
    i8: true, 8; i16: true, 16; i32: true, 32; i64: true, 64;
    u8: false, 8; u16: false, 16; u32: false, 32; u64: false, 64;
    usize: false, 64; isize: true, 64;
}

impl Reflect for f32 {
    fn schema() -> Schema {
        Schema::new("f32", SchemaKind::Float { bits: 32 })
    }
    fn to_value(&self) -> Value {
        // `*self as f64` would turn 0.1f32 into 0.10000000149011612 (the exact value of
        // the nearest f32), which is ugly in JSON and confusing for LLMs. Rust's `Display`
        // for f32 prints the *shortest* decimal that parses back to the same f32 ("0.1"),
        // so we widen through that string instead.
        if self.is_finite() {
            Value::Float(self.to_string().parse().unwrap_or(f64::from(*self)))
        } else {
            Value::Float(f64::from(*self))
        }
    }
    fn from_value(value: &Value) -> Result<Self, ReflectError> {
        match *value {
            // The inverse of `to_value`: parse the f64's shortest decimal as an f32. This
            // gives back *exactly* the original f32 (important: undo must restore bits),
            // and for arbitrary input it rounds correctly to the nearest f32.
            Value::Float(f) if f.is_finite() => Ok(f.to_string().parse().unwrap_or(f as f32)),
            Value::Float(f) => Ok(f as f32),
            Value::Int(i) => Ok(i as f32),
            ref other => Err(ReflectError::type_mismatch("a number (f32)", other)),
        }
    }
}

impl Reflect for f64 {
    fn schema() -> Schema {
        Schema::new("f64", SchemaKind::Float { bits: 64 })
    }
    fn to_value(&self) -> Value {
        Value::Float(*self)
    }
    fn from_value(value: &Value) -> Result<Self, ReflectError> {
        value
            .as_f64()
            .ok_or_else(|| ReflectError::type_mismatch("a number (f64)", value))
    }
}

impl Reflect for String {
    fn schema() -> Schema {
        Schema::new("String", SchemaKind::String)
    }
    fn to_value(&self) -> Value {
        Value::String(self.clone())
    }
    fn from_value(value: &Value) -> Result<Self, ReflectError> {
        match value {
            Value::String(s) => Ok(s.clone()),
            other => Err(ReflectError::type_mismatch("a string", other)),
        }
    }
}

// ---- containers ------------------------------------------------------------------------

impl<T: Reflect> Reflect for Option<T> {
    fn schema() -> Schema {
        let some = T::schema();
        Schema::new(
            format!("Option<{}>", some.name),
            SchemaKind::Option {
                some: Box::new(some),
            },
        )
    }
    fn to_value(&self) -> Value {
        self.as_ref().map_or(Value::Null, T::to_value)
    }
    fn from_value(value: &Value) -> Result<Self, ReflectError> {
        match value {
            Value::Null => Ok(None),
            v => T::from_value(v).map(Some),
        }
    }
    fn apply(&mut self, patch: &Value) -> Result<(), ReflectError> {
        // Patch the existing `Some` in place (keeps its skipped fields); otherwise build.
        match (self.as_mut(), patch) {
            (_, Value::Null) => *self = None,
            (Some(inner), v) => inner.apply(v)?,
            (None, v) => *self = Some(T::from_value(v)?),
        }
        Ok(())
    }
}

impl<T: Reflect> Reflect for Vec<T> {
    fn schema() -> Schema {
        let item = T::schema();
        Schema::new(
            format!("Vec<{}>", item.name),
            SchemaKind::List {
                item: Box::new(item),
            },
        )
    }
    fn to_value(&self) -> Value {
        Value::List(self.iter().map(T::to_value).collect())
    }
    fn from_value(value: &Value) -> Result<Self, ReflectError> {
        match value {
            Value::List(items) => items
                .iter()
                .enumerate()
                .map(|(i, v)| T::from_value(v).map_err(|e| e.at(i.to_string())))
                .collect(),
            other => Err(ReflectError::type_mismatch("an array", other)),
        }
    }
    fn apply(&mut self, patch: &Value) -> Result<(), ReflectError> {
        // Same length: patch element-wise (keeps skipped fields of the elements).
        // Different length: rebuild.
        match patch {
            Value::List(items) if items.len() == self.len() => {
                for (i, (slot, v)) in self.iter_mut().zip(items).enumerate() {
                    slot.apply(v).map_err(|e| e.at(i.to_string()))?;
                }
                Ok(())
            }
            _ => {
                *self = Self::from_value(patch)?;
                Ok(())
            }
        }
    }
}

// ---- glam ------------------------------------------------------------------------------
//
// glam types are foreign (defined in another crate), and so is... no: `Reflect` is *our*
// trait, so the orphan rule lets us implement it for glam's types here. What we could not
// do is `#[derive(Reflect)]` on them, because derive needs the type definition.
//
// Vectors are objects `{"x": .., "y": .., "z": ..}` (so paths like `translation.x`
// work), and also accept the array shorthand `[x, y, z]` as input.

fn float_fields(names: &[&str]) -> Vec<FieldSchema> {
    names
        .iter()
        .map(|n| FieldSchema {
            name: (*n).to_owned(),
            docs: None,
            readonly: false,
            range: None,
            schema: f32::schema(),
        })
        .collect()
}

macro_rules! reflect_vec {
    ($t:ident, $doc:expr, [$($f:ident),*]) => {
        impl Reflect for $t {
            fn schema() -> Schema {
                Schema::new(stringify!($t), SchemaKind::Struct {
                    fields: float_fields(&[$(stringify!($f)),*]),
                    partial: false,
                })
                .with_docs($doc)
            }
            fn to_value(&self) -> Value {
                let mut m = Map::new();
                $(m.insert(stringify!($f), self.$f.to_value());)*
                Value::Map(m)
            }
            fn from_value(value: &Value) -> Result<Self, ReflectError> {
                const FIELDS: &[&str] = &[$(stringify!($f)),*];
                if let Value::List(_) = value {
                    let items = expect_list(value, FIELDS.len(), stringify!($t))?;
                    let mut it = items.iter().enumerate();
                    $(
                        let (i, v) = it.next().expect("length checked");
                        let $f = f32::from_value(v).map_err(|e| e.at(i.to_string()))?;
                    )*
                    // `new` rather than `Self { x, .. }`: SIMD-backed glam types (Vec4)
                    // are not plain structs with x/y/z fields.
                    return Ok(Self::new($($f),*));
                }
                let map = expect_map(value, stringify!($t))?;
                check_keys(map, FIELDS, stringify!($t))?;
                check_required(map, FIELDS, stringify!($t))?;
                $( let $f: f32 = field(map, stringify!($f))?; )*
                Ok(Self::new($($f),*))
            }
            fn apply(&mut self, patch: &Value) -> Result<(), ReflectError> {
                if let Value::Map(map) = patch {
                    // Partial update: `{"y": 2}` changes only y.
                    check_keys(map, &[$(stringify!($f)),*], stringify!($t))?;
                    $(apply_field(&mut self.$f, map, stringify!($f))?;)*
                    Ok(())
                } else {
                    *self = Self::from_value(patch)?;
                    Ok(())
                }
            }
        }
    };
}

reflect_vec!(Vec2, "2D vector. Also accepts [x, y].", [x, y]);
reflect_vec!(
    Vec3,
    "3D vector (meters for positions). Also accepts [x, y, z].",
    [x, y, z]
);
reflect_vec!(Vec4, "4D vector. Also accepts [x, y, z, w].", [x, y, z, w]);

impl Reflect for Quat {
    fn schema() -> Schema {
        Schema::new(
            "Quat",
            SchemaKind::Struct {
                fields: float_fields(&["x", "y", "z", "w"]),
                partial: false,
            },
        )
        .with_docs(
            "Rotation quaternion (x, y, z, w), should be unit length. Identity (no rotation) \
             is {x: 0, y: 0, z: 0, w: 1}. Easier input: {\"yaw_pitch_roll_deg\": [yaw, pitch, \
             roll]} in degrees (yaw turns left around +Y, pitch looks up, roll around the view \
             axis). Also accepts [x, y, z, w]. Output may include a read-only \"euler_deg\": \
             [yaw, pitch, roll], ignored on input.",
        )
    }
    fn to_value(&self) -> Value {
        Vec4::from(*self).to_value()
    }
    fn from_value(value: &Value) -> Result<Self, ReflectError> {
        if let Some(q) = quat_from_ypr(value)? {
            return Ok(q);
        }
        // glam's `Quat` has private fields, so go through `Vec4` (same x, y, z, w layout).
        // `from_vec4` does not normalize: we store exactly what we are given, which keeps
        // undo exact. Normalizing user input is the caller's (editor's) choice.
        Vec4::from_value(&strip_euler_helper(value))
            .map(Quat::from_vec4)
            .map_err(|e| retype(e, "Vec4", "Quat"))
    }
    fn apply(&mut self, patch: &Value) -> Result<(), ReflectError> {
        if let Some(q) = quat_from_ypr(patch)? {
            *self = q;
            return Ok(());
        }
        let mut v = Vec4::from(*self);
        v.apply(&strip_euler_helper(patch))
            .map_err(|e| retype(e, "Vec4", "Quat"))?;
        *self = Quat::from_vec4(v);
        Ok(())
    }
}

/// `{"yaw_pitch_roll_deg": [y, p, r]}` (plus, optionally, an ignored `euler_deg`) as a
/// quaternion; `Ok(None)` if `value` is not in that form. See [`crate::rotation`].
fn quat_from_ypr(value: &Value) -> Result<Option<Quat>, ReflectError> {
    let Value::Map(map) = value else {
        return Ok(None);
    };
    let Some(ypr) = map.get(rotation::YPR_INPUT_KEY) else {
        return Ok(None);
    };
    if let Some(other) = map
        .keys()
        .find(|k| *k != rotation::YPR_INPUT_KEY && *k != rotation::EULER_OUTPUT_KEY)
    {
        return Err(ReflectError::new(format!(
            "Quat: `{}` cannot be combined with `{other}`; give either \
             {{\"yaw_pitch_roll_deg\": [yaw, pitch, roll]}} or x, y, z, w",
            rotation::YPR_INPUT_KEY
        )));
    }
    let items = expect_list(ypr, 3, "yaw_pitch_roll_deg [yaw, pitch, roll]")
        .map_err(|e| e.at(rotation::YPR_INPUT_KEY))?;
    let mut deg = [0.0f32; 3];
    for (i, (slot, v)) in deg.iter_mut().zip(items).enumerate() {
        *slot = f32::from_value(v).map_err(|e| e.at(i.to_string()).at(rotation::YPR_INPUT_KEY))?;
        if !slot.is_finite() {
            return Err(ReflectError::new("angles must be finite numbers")
                .at(i.to_string())
                .at(rotation::YPR_INPUT_KEY));
        }
    }
    Ok(Some(rotation::quat_from_yaw_pitch_roll_deg(
        deg[0], deg[1], deg[2],
    )))
}

/// Drop the read-only `euler_deg` output helper so a value read from a tool can be sent
/// back unchanged.
fn strip_euler_helper(value: &Value) -> std::borrow::Cow<'_, Value> {
    match value {
        Value::Map(map) if map.contains_key(rotation::EULER_OUTPUT_KEY) => {
            let mut map = map.clone();
            map.remove(rotation::EULER_OUTPUT_KEY);
            std::borrow::Cow::Owned(Value::Map(map))
        }
        _ => std::borrow::Cow::Borrowed(value),
    }
}

/// Rename the type in an error message (`Quat` is implemented through `Vec4`).
fn retype(e: ReflectError, from: &str, to: &str) -> ReflectError {
    e.map_message(|m| m.replace(from, to))
}

// ---- lg_math::Transform ---------------------------------------------------------------
//
// Hand-written because `Transform` lives in `lg_math`, which must not depend on us (we
// depend on it for glam). Equivalent to `#[derive(Reflect)] #[reflect(default)]`.

impl Reflect for Transform {
    fn schema() -> Schema {
        let field = |name: &str, docs: &str, schema: Schema| FieldSchema {
            name: name.to_owned(),
            docs: Some(docs.to_owned()),
            readonly: false,
            range: None,
            schema,
        };
        Schema::new(
            "Transform",
            SchemaKind::Struct {
                fields: vec![
                    field(
                        "translation",
                        "Position in world space (meters, +Y up).",
                        Vec3::schema(),
                    ),
                    field("rotation", "Orientation.", Quat::schema()),
                    field("scale", "Scale per axis (1 = unscaled).", Vec3::schema()),
                ],
                partial: true,
            },
        )
        .with_docs(
            "Position, rotation and scale of an object in 3D space. Missing fields default \
             to identity (origin, no rotation, scale 1).",
        )
    }
    fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("translation", self.translation.to_value());
        m.insert("rotation", self.rotation.to_value());
        m.insert("scale", self.scale.to_value());
        Value::Map(m)
    }
    fn from_value(value: &Value) -> Result<Self, ReflectError> {
        let mut t = Transform::IDENTITY;
        t.apply(value)?;
        Ok(t)
    }
    fn apply(&mut self, patch: &Value) -> Result<(), ReflectError> {
        let map = expect_map(patch, "Transform")?;
        check_keys(map, &["translation", "rotation", "scale"], "Transform")?;
        apply_field(&mut self.translation, map, "translation")?;
        apply_field(&mut self.rotation, map, "rotation")?;
        apply_field(&mut self.scale, map, "scale")?;
        Ok(())
    }
}
