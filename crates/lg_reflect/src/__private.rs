//! Helpers used by the code that `#[derive(Reflect)]` generates (and by the hand-written
//! impls in this crate). Public only because generated code lives in *other* crates and
//! must be able to call them; not part of the stable API, hence `#[doc(hidden)]`.

use crate::Reflect;
use crate::error::{ReflectError, suggestion_suffix};
use crate::value::{Map, Value};

/// `v` must be an object (a struct's value).
///
/// # Errors
/// If it is anything else.
pub fn expect_map<'a>(v: &'a Value, ty: &str) -> Result<&'a Map, ReflectError> {
    v.as_map()
        .ok_or_else(|| ReflectError::type_mismatch(&format!("an object for {ty}"), v))
}

/// `v` must be an array of exactly `len` elements.
///
/// # Errors
/// If it is not an array or has the wrong length.
pub fn expect_list<'a>(v: &'a Value, len: usize, ty: &str) -> Result<&'a [Value], ReflectError> {
    match v {
        Value::List(items) if items.len() == len => Ok(items),
        Value::List(items) => Err(ReflectError::new(format!(
            "expected an array of {len} element(s) for {ty}, found {}",
            items.len()
        ))),
        other => Err(ReflectError::type_mismatch(
            &format!("an array of {len} element(s) for {ty}"),
            other,
        )),
    }
}

/// Every key of `map` must be one of `fields`. Rejecting unknown keys (instead of
/// silently ignoring them) catches typos like `"tranlsation"`, which would otherwise
/// "succeed" while doing nothing: the most confusing outcome for a human or an LLM.
///
/// # Errors
/// On the first unknown key, listing the valid fields and the closest match.
pub fn check_keys(map: &Map, fields: &[&str], ty: &str) -> Result<(), ReflectError> {
    for key in map.keys() {
        if !fields.contains(&key) {
            return Err(ReflectError::new(format!(
                "unknown field `{key}` on {ty}{}; fields are: {}",
                suggestion_suffix(key, fields.iter().copied()),
                list_or_none(fields)
            )));
        }
    }
    Ok(())
}

/// All of `fields` must be present in `map`.
///
/// # Errors
/// Listing every missing field at once (so a caller can fix them in one go).
pub fn check_required(map: &Map, fields: &[&str], ty: &str) -> Result<(), ReflectError> {
    let missing: Vec<&str> = fields
        .iter()
        .copied()
        .filter(|f| !map.contains_key(f))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(ReflectError::new(format!(
            "missing field(s) {} for {ty} (all of {} are required)",
            missing
                .iter()
                .map(|f| format!("`{f}`"))
                .collect::<Vec<_>>()
                .join(", "),
            list_or_none(fields)
        )))
    }
}

fn list_or_none(fields: &[&str]) -> String {
    if fields.is_empty() {
        "(none)".to_owned()
    } else {
        fields.join(", ")
    }
}

/// Build field `name` of a struct from `map` (the caller checked it is present).
///
/// # Errors
/// If the field's value has the wrong shape; the error path gets `name` prepended.
pub fn field<T: Reflect>(map: &Map, name: &str) -> Result<T, ReflectError> {
    let v = map.get(name).unwrap_or(&Value::Null);
    T::from_value(v).map_err(|e| e.at(name))
}

/// Apply `map[name]` to `target` if present.
///
/// # Errors
/// If the field's value has the wrong shape.
pub fn apply_field<T: Reflect>(
    target: &mut T,
    map: &Map,
    name: &str,
) -> Result<bool, ReflectError> {
    match map.get(name) {
        Some(v) => {
            target.apply(v).map_err(|e| e.at(name))?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Numbers that a `#[reflect(range(..))]` can apply to.
pub trait AsF64 {
    fn as_f64(&self) -> f64;
}

macro_rules! as_f64 {
    ($($t:ty),*) => { $(impl AsF64 for $t { fn as_f64(&self) -> f64 { *self as f64 } })* };
}
as_f64!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize, f32, f64);

/// `#[reflect(range(min, max))]` check.
///
/// # Errors
/// If `v` is outside `min..=max` (or NaN).
pub fn check_range(v: f64, min: f64, max: f64) -> Result<(), ReflectError> {
    // `!(a && b)` rather than `v < min || v > max` so NaN is rejected too.
    if !(v >= min && v <= max) {
        return Err(ReflectError::new(format!(
            "value {v} is out of range {min}..={max}"
        )));
    }
    Ok(())
}

/// Error for an enum variant name that does not exist.
#[must_use]
pub fn unknown_variant(name: &str, variants: &[&str], ty: &str) -> ReflectError {
    ReflectError::new(format!(
        "unknown variant `{name}` of {ty}{}; variants are: {}",
        suggestion_suffix(name, variants.iter().copied()),
        variants.join(", ")
    ))
}

/// Error for a data-carrying variant given as a bare string.
#[must_use]
pub fn variant_needs_data(name: &str, ty: &str) -> ReflectError {
    ReflectError::new(format!(
        "variant `{name}` of {ty} carries data; write it as {{\"{name}\": <data>}}"
    ))
}

/// Error for a value that is neither a variant name nor `{"Variant": data}`.
#[must_use]
pub fn bad_enum_value(v: &Value, ty: &str) -> ReflectError {
    ReflectError::type_mismatch(
        &format!("a variant of {ty} (a string like \"Name\" or an object like {{\"Name\": data}})"),
        v,
    )
}

/// Schema range from the derive's `range(min, max)` expressions. Generic so that
/// `range(0, 200)` (integers) and `range(0.1, 3.0)` (floats) both work without casts.
#[must_use]
pub fn range(min: impl AsF64, max: impl AsF64) -> Option<crate::schema::Range> {
    Some(crate::schema::Range {
        min: min.as_f64(),
        max: max.as_f64(),
    })
}

/// Range check for a field value.
///
/// # Errors
/// See [`check_range`].
pub fn check_field_range(
    v: &impl AsF64,
    min: impl AsF64,
    max: impl AsF64,
) -> Result<(), ReflectError> {
    check_range(v.as_f64(), min.as_f64(), max.as_f64())
}
