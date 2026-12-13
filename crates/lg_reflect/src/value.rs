//! [`Value`]: a self-describing tree of data, the "lingua franca" of reflection.
//!
//! Why not just use Rust types? Because the code that edits a component (an editor
//! panel, an LLM talking JSON, a scene file loader) does not know the component's Rust
//! type at compile time. It only has a *name* ("Transform") and some data. `Value` is
//! that data in a type-erased form, with exactly the shapes JSON has:
//!
//! ```text
//! Transform { translation: Vec3(1,2,3), .. }
//!   <->  Value::Map { "translation": Map { "x": Float(1), "y": Float(2), "z": Float(3) }, .. }
//!   <->  {"translation": {"x": 1.0, "y": 2.0, "z": 3.0}, ..}
//! ```
//!
//! The [`Reflect`](crate::Reflect) trait converts between a concrete type and `Value`;
//! serde converts between `Value` and JSON (or any other serde format).
//!
//! Why our own enum instead of `serde_json::Value`? Two reasons: (1) [`Map`] keeps
//! insertion order, so fields come out in declaration order (`x, y, z`, not alphabetical),
//! which humans and LLMs read much more easily; (2) it keeps integers and floats apart
//! (`Int` vs `Float`), which helps produce precise type errors.

use std::fmt;

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A self-describing value. See the module docs.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Value {
    /// `None` for `Option`, JSON `null`.
    #[default]
    Null,
    Bool(bool),
    /// Any integer. `i64` covers every integer type we reflect except huge `u64`s, which
    /// are stored as [`Value::Float`] when read from JSON (and then rejected by the integer
    /// conversion with a clear message).
    Int(i64),
    /// Any float. `f32` fields are widened to `f64` via their shortest decimal form (see
    /// `impl Reflect for f32`), so `0.1f32` shows up as `0.1`, not `0.10000000149011612`.
    Float(f64),
    String(String),
    /// Lists (`Vec<T>`), tuple structs, `[x, y, z]` shorthands.
    List(Vec<Value>),
    /// Structs and enum variants with data.
    Map(Map),
}

impl Value {
    /// Short description used in error messages: `string "abc"`, `number 3`,
    /// `object {x, y}`. Error messages are read by LLMs, so they say what was *found*,
    /// not just what was expected.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Value::Null => "null".to_owned(),
            Value::Bool(b) => format!("boolean {b}"),
            Value::Int(i) => format!("integer {i}"),
            Value::Float(f) => format!("number {f}"),
            Value::String(s) => format!("string {s:?}"),
            Value::List(l) => format!("array of {} element(s)", l.len()),
            Value::Map(m) => {
                let keys: Vec<&str> = m.keys().collect();
                format!("object {{{}}}", keys.join(", "))
            }
        }
    }

    /// The value as a float if it is any kind of number.
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            Value::Int(i) => Some(i as f64),
            Value::Float(f) => Some(f),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_map(&self) -> Option<&Map> {
        match self {
            Value::Map(m) => Some(m),
            _ => None,
        }
    }

    /// Convert to JSON. Cannot fail: every `Value` has a JSON form (non-finite floats
    /// become `null`, as serde_json does). Note: `serde_json::Value` sorts object keys
    /// alphabetically; serialize the `Value` itself (it implements `Serialize`) to keep
    /// field order in text output.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }

    /// Convert from JSON. Cannot fail either: JSON is a subset of `Value`.
    #[must_use]
    pub fn from_json(json: &serde_json::Value) -> Self {
        Self::deserialize(json).unwrap_or(Value::Null)
    }

    /// Parse a JSON string.
    ///
    /// # Errors
    /// If `text` is not valid JSON.
    pub fn parse_json(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }

    /// Pretty-printed JSON.
    #[must_use]
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Value::Bool(v)
    }
}
impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Value::Int(v)
    }
}
impl From<f64> for Value {
    fn from(v: f64) -> Self {
        Value::Float(v)
    }
}
impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::String(v.to_owned())
    }
}
impl From<String> for Value {
    fn from(v: String) -> Self {
        Value::String(v)
    }
}
impl From<Map> for Value {
    fn from(v: Map) -> Self {
        Value::Map(v)
    }
}

impl fmt::Display for Value {
    /// Compact JSON.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&serde_json::to_string(self).map_err(|_| fmt::Error)?)
    }
}

/// An insertion-ordered string-keyed map.
///
/// A `Vec` of pairs, not a `HashMap`: structs have a handful of fields, so a linear
/// search is as fast as hashing, and the order stays the declaration order.
///
/// Equality ignores order (like JSON objects): `{a, b} == {b, a}`.
#[derive(Debug, Clone, Default)]
pub struct Map {
    entries: Vec<(String, Value)>,
}

impl PartialEq for Map {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().all(|(k, v)| other.get(k) == Some(v))
    }
}

impl Map {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or replace. A replaced key keeps its original position.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<Value>) -> Option<Value> {
        let key = key.into();
        let value = value.into();
        if let Some(slot) = self.get_mut(&key) {
            return Some(std::mem::replace(slot, value));
        }
        self.entries.push((key, value));
        None
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.entries
            .iter_mut()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    pub fn remove(&mut self, key: &str) -> Option<Value> {
        let index = self.entries.iter().position(|(k, _)| k == key)?;
        Some(self.entries.remove(index).1)
    }

    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(k, _)| k.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl<K: Into<String>, V: Into<Value>> FromIterator<(K, V)> for Map {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut map = Map::new();
        for (k, v) in iter {
            map.insert(k, v);
        }
        map
    }
}

impl IntoIterator for Map {
    type Item = (String, Value);
    type IntoIter = std::vec::IntoIter<(String, Value)>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

// ---- serde ------------------------------------------------------------------------
//
// Hand-written instead of `#[derive(Serialize)]` because we want the *untagged* JSON
// shapes (`3`, `"abc"`, `{..}`) rather than serde's default enum encoding
// (`{"Int": 3}`). A `Serialize` impl tells serde "here is my data model shape"; a
// `Deserialize` impl provides a `Visitor` that serde calls with whatever the input
// format (JSON here) actually contains.

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Value::Null => s.serialize_unit(),
            Value::Bool(b) => s.serialize_bool(*b),
            Value::Int(i) => s.serialize_i64(*i),
            Value::Float(f) => s.serialize_f64(*f),
            Value::String(v) => s.serialize_str(v),
            Value::List(l) => {
                let mut seq = s.serialize_seq(Some(l.len()))?;
                for v in l {
                    seq.serialize_element(v)?;
                }
                seq.end()
            }
            Value::Map(m) => m.serialize(s),
        }
    }
}

impl Serialize for Map {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.len()))?;
        for (k, v) in self.iter() {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // `deserialize_any`: "I am self-describing, tell me what you have". Works for
        // JSON (and RON, YAML, ...), not for non-self-describing formats like bincode.
        d.deserialize_any(ValueVisitor)
    }
}

impl<'de> Deserialize<'de> for Map {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match Value::deserialize(d)? {
            Value::Map(m) => Ok(m),
            other => Err(de::Error::custom(format!(
                "expected an object, found {}",
                other.describe()
            ))),
        }
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Int(v))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        // Integers above i64::MAX don't fit `Int`; keep them as (approximate) floats so
        // the integer conversion can report "out of range" instead of failing here.
        Ok(i64::try_from(v).map_or(Value::Float(v as f64), Value::Int))
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(Value::Float(v))
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }
    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        Value::deserialize(d)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(v) = seq.next_element()? {
            out.push(v);
        }
        Ok(Value::List(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
        let mut map = Map::new();
        while let Some((k, v)) = access.next_entry::<String, Value>()? {
            map.insert(k, v);
        }
        Ok(Value::Map(map))
    }
}
