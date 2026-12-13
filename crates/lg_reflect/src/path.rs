//! Field paths: `"translation.x"`, `"waypoints[2].y"` (same as `"waypoints.2.y"`).
//!
//! How a path *write* works (see [`set_path`]), in three safe steps:
//! 1. `to_value()` the whole object, giving a tree;
//! 2. replace the node at the path in that tree;
//! 3. `apply()` the whole tree to a *clone* of the object, which type-checks every node
//!    (including the new one) and range-checks fields; if it succeeds, check read-only
//!    fields did not change, then swap the clone in.
//!
//! The clone makes the write all-or-nothing, and `apply` (instead of `from_value`) keeps
//! `#[reflect(skip)]` fields, which are not in the tree, untouched.

use crate::Reflect;
use crate::error::{ReflectError, suggestion_suffix};
use crate::schema::{FieldSchema, Schema, SchemaKind, VariantData};
use crate::value::Value;

/// Split a path into segments. `""` is the root (the whole value).
///
/// # Errors
/// On empty segments (`"a..b"`) or unbalanced brackets.
pub fn parse_path(path: &str) -> Result<Vec<String>, ReflectError> {
    let path = path.trim();
    if path.is_empty() {
        return Ok(Vec::new());
    }
    // `a[2].b` -> `a.2.b`: brackets are just another way to write a segment.
    let normalized = path.replace('[', ".").replace(']', "");
    if path.matches('[').count() != path.matches(']').count() {
        return Err(ReflectError::new(format!(
            "invalid path `{path}`: unbalanced brackets"
        )));
    }
    let segs: Vec<String> = normalized.split('.').map(|s| s.trim().to_owned()).collect();
    if segs.iter().any(String::is_empty) {
        return Err(ReflectError::new(format!(
            "invalid path `{path}`: empty segment (paths look like `translation.x` or `items[2].name`)"
        )));
    }
    Ok(segs)
}

/// The node at `segs` inside `value`.
///
/// # Errors
/// If a segment does not exist, naming the valid alternatives.
pub fn value_at<'a>(mut value: &'a Value, segs: &[String]) -> Result<&'a Value, ReflectError> {
    for (depth, seg) in segs.iter().enumerate() {
        value = step(value, seg).map_err(|e| e.at_path(&segs[..depth]))?;
    }
    Ok(value)
}

/// Mutable version of [`value_at`].
///
/// # Errors
/// Same as [`value_at`].
pub fn value_at_mut<'a>(
    mut value: &'a mut Value,
    segs: &[String],
) -> Result<&'a mut Value, ReflectError> {
    for (depth, seg) in segs.iter().enumerate() {
        // Check with a shared borrow first (for the error message), then descend.
        step(value, seg).map_err(|e| e.at_path(&segs[..depth]))?;
        value = match value {
            Value::Map(m) => m.get_mut(seg).expect("checked by step"),
            Value::List(l) => &mut l[seg.parse::<usize>().expect("checked by step")],
            _ => unreachable!("checked by step"),
        };
    }
    Ok(value)
}

fn step<'a>(value: &'a Value, seg: &str) -> Result<&'a Value, ReflectError> {
    match value {
        Value::Map(m) => m.get(seg).ok_or_else(|| {
            ReflectError::new(format!(
                "no field `{seg}`{}; available: {}",
                suggestion_suffix(seg, m.keys()),
                m.keys().collect::<Vec<_>>().join(", ")
            ))
        }),
        Value::List(l) => {
            let index: usize = seg.parse().map_err(|_| {
                ReflectError::new(format!(
                    "`{seg}` is not a list index (this is an array of {})",
                    l.len()
                ))
            })?;
            l.get(index).ok_or_else(|| {
                ReflectError::new(format!(
                    "index {index} is out of bounds (array has {} element(s))",
                    l.len()
                ))
            })
        }
        Value::Null => Err(ReflectError::new(format!(
            "cannot go into `{seg}`: the value here is null (None); set the whole field instead"
        ))),
        other => Err(ReflectError::new(format!(
            "cannot go into `{seg}`: {} has no fields",
            other.describe()
        ))),
    }
}

/// Read the field at `path`, e.g. `get_path(&transform, "translation.x")`.
///
/// # Errors
/// If the path does not exist.
pub fn get_path<T: Reflect>(target: &T, path: &str) -> Result<Value, ReflectError> {
    let segs = parse_path(path)?;
    let root = target.to_value();
    value_at(&root, &segs).cloned()
}

/// Write `new` at `path` with full type, range and read-only checking; returns the old
/// value at that path (what an undo needs). All-or-nothing: on error `target` is unchanged.
///
/// # Errors
/// If the path does not exist, the value has the wrong type or range, or a read-only
/// field would change.
pub fn set_path<T: Reflect + Clone>(
    target: &mut T,
    path: &str,
    new: Value,
) -> Result<Value, ReflectError> {
    let segs = parse_path(path)?;
    let before = target.to_value();
    let mut tree = before.clone();
    let slot = value_at_mut(&mut tree, &segs)?;
    let old = std::mem::replace(slot, new);

    let mut candidate = target.clone();
    candidate.apply(&tree)?;
    check_readonly(&T::schema(), &before, &candidate.to_value())?;
    *target = candidate;
    Ok(old)
}

/// Apply a (partial) patch with the same guarantees as [`set_path`]: all-or-nothing and
/// read-only fields protected.
///
/// # Errors
/// Same as [`set_path`].
pub fn apply_checked<T: Reflect + Clone>(
    target: &mut T,
    patch: &Value,
) -> Result<(), ReflectError> {
    let before = target.to_value();
    let mut candidate = target.clone();
    candidate.apply(patch)?;
    check_readonly(&T::schema(), &before, &candidate.to_value())?;
    *target = candidate;
    Ok(())
}

/// Error if any `#[reflect(readonly)]` field differs between `old` and `new` (two value
/// trees of the type described by `schema`).
///
/// # Errors
/// Naming the first read-only field that changed.
pub fn check_readonly(schema: &Schema, old: &Value, new: &Value) -> Result<(), ReflectError> {
    match (&schema.kind, old, new) {
        (SchemaKind::Struct { fields, .. }, Value::Map(o), Value::Map(n)) => {
            for f in fields {
                let (Some(ov), Some(nv)) = (o.get(&f.name), n.get(&f.name)) else {
                    continue;
                };
                if f.readonly && ov != nv {
                    return Err(ReflectError::new(format!(
                        "field `{}` of {} is read-only",
                        f.name, schema.name
                    ))
                    .at(f.name.clone()));
                }
                check_readonly(&f.schema, ov, nv).map_err(|e| e.at(f.name.clone()))?;
            }
            Ok(())
        }
        (SchemaKind::Option { some }, o, n) if *o != Value::Null && *n != Value::Null => {
            check_readonly(some, o, n)
        }
        (SchemaKind::List { item }, Value::List(o), Value::List(n)) => {
            for (i, (ov, nv)) in o.iter().zip(n).enumerate() {
                check_readonly(item, ov, nv).map_err(|e| e.at(i.to_string()))?;
            }
            Ok(())
        }
        (SchemaKind::Tuple { items }, Value::List(o), Value::List(n)) => {
            for (i, ((s, ov), nv)) in items.iter().zip(o).zip(n).enumerate() {
                check_readonly(s, ov, nv).map_err(|e| e.at(i.to_string()))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// What lives at `path` inside a type: the schema, plus the field description if the
/// last segment is a struct field (for its docs / range / read-only flag). Lets an editor
/// or LLM ask "what is `translation.x`?" without having any data.
///
/// # Errors
/// If the path does not exist in the type.
pub fn schema_at<'a>(
    schema: &'a Schema,
    path: &str,
) -> Result<(&'a Schema, Option<&'a FieldSchema>), ReflectError> {
    let segs = parse_path(path)?;
    let mut cur = schema;
    let mut field: Option<&FieldSchema> = None;
    let mut i = 0;
    while i < segs.len() {
        let seg = &segs[i];
        let err = |msg: String| Err(ReflectError::new(msg).at_path(&segs[..i]));
        match &cur.kind {
            // Options are transparent in paths: `target.x` goes into the `Some`.
            SchemaKind::Option { some } => {
                cur = some;
                continue;
            }
            SchemaKind::Struct { fields, .. } => {
                let Some(f) = fields.iter().find(|f| f.name == *seg) else {
                    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
                    return err(format!(
                        "{} has no field `{seg}`{}; fields are: {}",
                        cur.name,
                        suggestion_suffix(seg, names.iter().copied()),
                        names.join(", ")
                    ));
                };
                field = Some(f);
                cur = &f.schema;
            }
            SchemaKind::List { item } => {
                if seg.parse::<usize>().is_err() {
                    return err(format!("`{seg}` is not a list index"));
                }
                field = None;
                cur = item;
            }
            SchemaKind::Tuple { items } => {
                let Some(s) = seg.parse::<usize>().ok().and_then(|n| items.get(n)) else {
                    return err(format!("{} has no element `{seg}`", cur.name));
                };
                field = None;
                cur = s;
            }
            SchemaKind::Enum { variants } => {
                let Some(v) = variants.iter().find(|v| v.name == *seg) else {
                    return err(format!("{} has no variant `{seg}`", cur.name));
                };
                // A one-field tuple variant (`{"Hit": 25}`) has no extra level: the
                // path continues directly inside its data.
                let single = match &v.data {
                    VariantData::Tuple(items) if items.len() == 1 => Some(&items[0]),
                    _ => None,
                };
                if let Some(only) = single {
                    field = None;
                    cur = only;
                    i += 1;
                    continue;
                }
                // Otherwise the next segment selects inside the variant's data.
                let Some(next) = segs.get(i + 1) else {
                    return err(format!(
                        "path ends at variant `{seg}`; describe the enum instead"
                    ));
                };
                match &v.data {
                    VariantData::Struct(fields) => {
                        let Some(f) = fields.iter().find(|f| f.name == *next) else {
                            return err(format!("variant `{seg}` has no field `{next}`"));
                        };
                        field = Some(f);
                        cur = &f.schema;
                    }
                    VariantData::Tuple(items) => {
                        let Some(s) = next.parse::<usize>().ok().and_then(|n| items.get(n)) else {
                            return err(format!("variant `{seg}` has no element `{next}`"));
                        };
                        field = None;
                        cur = s;
                    }
                    VariantData::Unit => return err(format!("variant `{seg}` has no data")),
                }
                i += 1;
            }
            _ => {
                return err(format!(
                    "{} has no fields (cannot go into `{seg}`)",
                    cur.name
                ));
            }
        }
        i += 1;
    }
    Ok((cur, field))
}
