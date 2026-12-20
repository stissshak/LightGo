//! LightGo reflection: types that can describe themselves and be edited as data.
//!
//! *Reflection* = a program looking at its own types at runtime. Rust has almost none
//! built in (no "list the fields of this struct"), so we generate it: `#[derive(Reflect)]`
//! writes, at compile time, code that knows each field's name, type and doc comment.
//!
//! It is the foundation of the editor and of the LLM (MCP) interface, which both need to
//! show and change components *without knowing their Rust types*:
//!
//! - [`Reflect`]: `schema()` (the type as data), `to_value()` / `from_value()` / `apply()`
//!   (convert to and from a [`Value`] tree, which is JSON-shaped).
//! - [`Schema`]: name, docs, fields, read-only flags, ranges; [`Schema::to_json_schema`]
//!   gives standard JSON Schema for LLM tool definitions.
//! - [`path`]: get/set a field by path, `"translation.x"`, fully type-checked.
//! - [`TypeRegistry`]: component name -> type-erased operations on an `lg_ecs::World`
//!   (insert from a `Value`, read as a `Value`, list an entity's components); also
//!   reflected *resources* (`register_resource`), for tuning singletons like `MoveConfig`.
//! - [`rotation`]: yaw/pitch/roll in degrees <-> `Quat` for tool input and output.
//! - [`replicate`]: `#[derive(Replicate)]`, a compact binary encoding of components the
//!   server sends to clients in snapshots, and the [`ReplicaRegistry`] of such types
//!   (`docs/learn/24-gameplay-framework.md`).
//!
//! ```
//! use lg_reflect::{Reflect, Value, path};
//!
//! /// A health pool.
//! #[derive(Reflect, Clone, Debug, PartialEq)]
//! struct Health {
//!     /// Current hit points.
//!     #[reflect(range(0, 200))]
//!     current: i32,
//!     #[reflect(readonly)]
//!     max: i32,
//!     #[reflect(skip)]
//!     regen_timer: f32,
//! }
//!
//! let mut h = Health { current: 50, max: 100, regen_timer: 0.0 };
//! assert_eq!(h.to_value().to_string(), r#"{"current":50,"max":100}"#);
//!
//! path::set_path(&mut h, "current", Value::Int(75)).unwrap();
//! assert_eq!(h.current, 75);
//! // Out of range, read-only, wrong type: all rejected with a message saying why.
//! assert!(path::set_path(&mut h, "current", Value::Int(500)).is_err());
//! assert!(path::set_path(&mut h, "max", Value::Int(1)).is_err());
//! assert!(path::set_path(&mut h, "current", Value::from("lots")).is_err());
//! ```
//!
//! ## Derive attributes
//!
//! - container: `#[reflect(default)]`: when building a new value, missing fields come
//!   from `Default` (so `{"fov_y": 1.2}` is a complete `Camera`). Requires `Default`.
//!   `#[reflect(name = "Foo")]`: the stable name (defaults to the Rust type name).
//! - field: `#[reflect(skip)]` (not reflected; needs `Default` when building),
//!   `#[reflect(readonly)]`, `#[reflect(range(min, max))]` (inclusive, numbers only).
//! - `///` doc comments on the type, fields and variants become `docs` in the schema.
//!
//! Shapes: named structs are objects; one-field tuple structs ("newtypes") are
//! *transparent* (`PreviousTransform(Transform)` looks exactly like a `Transform`); other
//! tuple structs are arrays; unit structs are `{}`; enums follow serde's convention
//! (`"Idle"`, `{"Hit": 25}`, `{"Explode": {"radius": 3.0}}`).
//!
//! Walkthrough: `docs/learn/09-reflection-and-commands.md`.

// Lets the derive's generated `::lg_reflect::...` paths resolve inside this crate too
// (our own tests use the derive).
extern crate self as lg_reflect;

mod error;
pub mod path;
mod reflect;
mod registry;
pub mod replicate;
pub mod rotation;
mod schema;
mod value;

#[doc(hidden)]
pub mod __private;

#[cfg(test)]
mod tests;

pub use error::{ReflectError, did_you_mean, suggestion_suffix};
pub use lg_reflect_derive::{Reflect, Replicate};
pub use reflect::Reflect;
pub use registry::{ComponentRegistration, ReflectWorldExt, ResourceRegistration, TypeRegistry};
pub use replicate::ReplicaRegistry;
pub use schema::{FieldSchema, Range, Schema, SchemaKind, VariantData, VariantSchema};
pub use value::{Map, Value};

/// Serialize any reflected value to pretty JSON.
#[must_use]
pub fn to_json<T: Reflect>(v: &T) -> String {
    v.to_value().to_json_pretty()
}

/// Parse a reflected value from JSON.
///
/// # Errors
/// If `text` is not JSON, or does not fit `T`.
pub fn from_json<T: Reflect>(text: &str) -> Result<T, ReflectError> {
    let value =
        Value::parse_json(text).map_err(|e| ReflectError::new(format!("invalid JSON: {e}")))?;
    T::from_value(&value)
}
