//! The type catalog: every registered component and resource with its JSON Schema and
//! example values, as one JSON document. Read-only; nothing here changes a world.
//!
//! Why: an LLM writing `spawn` / `add_component` calls needs to know the value *shapes*.
//! The schema alone answers "what is allowed", an example answers "what do I type". The
//! MCP server serves this document as the `lightgo://catalog` resource.
//!
//! Two kinds of example per type:
//! - `minimal_example`: generated from the JSON Schema with only the *required* fields
//!   ([`example_from_schema`]). For types marked partial (`#[reflect(default)]`) that is
//!   `{}`: every field falls back to its default.
//! - `default_value`: what that minimal value becomes after the type fills in its
//!   defaults, i.e. the complete value with every field ([`component_default`]). It is
//!   computed by really inserting the minimal example into a scratch `World` and reading
//!   it back, so it is exactly what `spawn` would create.
//!
//! ```
//! use lg_command::catalog::example_from_schema;
//! use serde_json::json;
//!
//! let schema = json!({"type": "object", "required": ["id"], "properties": {
//!     "id": {"type": "integer", "minimum": 1},
//!     "label": {"type": "string"}
//! }});
//! assert_eq!(example_from_schema(&schema), json!({"id": 1}));
//! ```

use lg_ecs::World;
use lg_reflect::{ReflectWorldExt, TypeRegistry, Value};
use serde_json::{Value as J, json};

use crate::CommandError;

/// A minimal value that fits `schema`: required object properties only, numbers at 0
/// (moved into `minimum..=maximum` when that excludes 0), empty strings, `false`, `null`
/// where allowed, the first `enum` entry, and the identity for quaternions (an all-zero
/// quaternion is not a rotation).
#[must_use]
pub fn example_from_schema(schema: &J) -> J {
    if let Some(c) = schema.get("const") {
        return c.clone();
    }
    if let Some(first) = schema
        .get("enum")
        .and_then(J::as_array)
        .and_then(|e| e.first())
    {
        return first.clone();
    }
    if schema.get("title").and_then(J::as_str) == Some("Quat") {
        return json!({"x": 0.0, "y": 0.0, "z": 0.0, "w": 1.0});
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(options) = schema.get(key).and_then(J::as_array) {
            // `null` is the smallest choice when allowed (an `Option` field).
            if options
                .iter()
                .any(|o| o.get("type") == Some(&json!("null")))
            {
                return J::Null;
            }
            return options.first().map_or(J::Null, example_from_schema);
        }
    }
    let ty = match schema.get("type") {
        Some(J::String(t)) => t.as_str(),
        Some(J::Array(types)) => {
            if types.iter().any(|t| t == "null") {
                return J::Null;
            }
            types.first().and_then(J::as_str).unwrap_or("null")
        }
        _ => return J::Null,
    };
    match ty {
        "object" => {
            let props = schema.get("properties").and_then(J::as_object);
            let mut out = serde_json::Map::new();
            for name in schema
                .get("required")
                .and_then(J::as_array)
                .into_iter()
                .flatten()
                .filter_map(J::as_str)
            {
                let sub = props.and_then(|p| p.get(name)).unwrap_or(&J::Null);
                out.insert(name.to_owned(), example_from_schema(sub));
            }
            J::Object(out)
        }
        "array" => match schema.get("prefixItems").and_then(J::as_array) {
            Some(items) => J::Array(items.iter().map(example_from_schema).collect()),
            None => {
                let n = schema.get("minItems").and_then(J::as_u64).unwrap_or(0);
                let item = schema.get("items").unwrap_or(&J::Null);
                J::Array((0..n).map(|_| example_from_schema(item)).collect())
            }
        },
        "number" | "integer" => {
            let min = schema.get("minimum").and_then(J::as_f64);
            let max = schema.get("maximum").and_then(J::as_f64);
            let mut v = 0.0f64;
            if let Some(min) = min.filter(|m| *m > v) {
                v = min;
            }
            if let Some(max) = max.filter(|m| *m < v) {
                v = max;
            }
            if ty == "integer" {
                // Whole numbers in a schema range are exact in f64; the cast cannot lose
                // anything that matters for an example.
                json!(v.round() as i64)
            } else {
                json!(v)
            }
        }
        "string" => json!(""),
        "boolean" => json!(false),
        _ => J::Null,
    }
}

/// The complete value a component gets when spawned from its minimal example (every
/// default filled in), or `None` if the type cannot be built from it (e.g. a required
/// field whose zero value is out of range).
#[must_use]
pub fn component_default(registry: &TypeRegistry, name: &str) -> Option<J> {
    let reg = registry.get(name)?;
    let minimal = Value::from_json(&example_from_schema(&reg.schema().to_json_schema()));
    let mut scratch = World::new();
    let e = scratch.spawn(());
    reg.insert(&mut scratch, e, &minimal).ok()?;
    reg.get(&scratch, e).map(|v| v.to_json())
}

/// One catalog entry: name, docs, JSON Schema and the examples.
#[must_use]
pub fn catalog_entry(name: &str, docs: Option<&str>, schema: &J, default_value: Option<J>) -> J {
    let mut entry = json!({
        "name": name,
        "docs": docs,
        "minimal_example": example_from_schema(schema),
        "default_value": default_value,
        "schema": schema,
    });
    if docs.is_none() {
        if let Some(o) = entry.as_object_mut() {
            o.remove("docs");
        }
    }
    entry
}

/// The catalog of `world`'s registry: `{"components": [...], "resources": [...]}`, each
/// entry as [`catalog_entry`]. Resources show their *current* value as `default_value`
/// when the world has one (a resource is a single value, not something spawned), and a
/// `present` flag.
///
/// # Errors
/// [`CommandError::NoRegistry`] if the world has no type registry.
pub fn catalog(world: &World) -> Result<J, CommandError> {
    let registry = world.registry().ok_or(CommandError::NoRegistry)?;
    let components: Vec<J> = registry
        .iter()
        .map(|r| {
            catalog_entry(
                r.name(),
                r.schema().docs.as_deref(),
                &r.schema().to_json_schema(),
                component_default(registry, r.name()),
            )
        })
        .collect();
    let resources: Vec<J> = registry
        .resources()
        .map(|r| {
            let current = r.get(world).map(|v| v.to_json());
            let mut entry = catalog_entry(
                r.name(),
                r.schema().docs.as_deref(),
                &r.schema().to_json_schema(),
                current.clone(),
            );
            entry["present"] = json!(current.is_some());
            entry
        })
        .collect();
    Ok(json!({"components": components, "resources": resources}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_engine::reflect::register_world_types;

    fn engine_world() -> World {
        let mut w = World::new();
        register_world_types(&mut w);
        w.insert_resource(lg_engine::MoveConfig::default());
        w
    }

    #[test]
    fn every_engine_type_has_a_working_minimal_example() {
        let w = engine_world();
        let cat = catalog(&w).unwrap();
        let comps = cat["components"].as_array().unwrap();
        assert!(comps.len() >= 8, "{cat}");
        for c in comps {
            // Every minimal example is accepted by the type (default_value is computed
            // by inserting it), so an LLM can copy any of them into a spawn call.
            assert!(c["default_value"].is_object(), "{}", c["name"]);
            assert!(c["schema"]["type"] == "object", "{}", c["name"]);
        }
        let find = |n: &str| comps.iter().find(|c| c["name"] == n).unwrap().clone();
        assert_eq!(find("Transform")["minimal_example"], json!({}));
        assert_eq!(
            find("Transform")["default_value"]["rotation"]["w"],
            json!(1.0)
        );
        assert_eq!(
            find("BoxCollider")["default_value"]["half_extents"],
            json!({"x": 0.5, "y": 0.5, "z": 0.5})
        );
        // Player has a required read-only id.
        assert_eq!(find("Player")["minimal_example"], json!({"id": 0}));

        let res = cat["resources"].as_array().unwrap();
        let mc = res.iter().find(|r| r["name"] == "MoveConfig").unwrap();
        assert_eq!(mc["present"], true);
        assert_eq!(mc["default_value"]["step_height"], json!(0.45));
    }

    #[test]
    fn examples_respect_ranges_options_and_tuples() {
        assert_eq!(
            example_from_schema(&json!({"type": "number", "minimum": 0.1, "maximum": 3.0})),
            json!(0.1)
        );
        assert_eq!(
            example_from_schema(&json!({"type": "integer", "minimum": -5, "maximum": -2})),
            json!(-2)
        );
        assert_eq!(
            example_from_schema(&json!({"anyOf": [{"type": "string"}, {"type": "null"}]})),
            J::Null
        );
        assert_eq!(
            example_from_schema(&json!({"type": "array", "prefixItems": [
                {"type": "boolean"}, {"type": "string", "enum": ["A", "B"]}]})),
            json!([false, "A"])
        );
        assert_eq!(
            example_from_schema(&json!({"title": "Quat", "type": "object"})),
            json!({"x": 0.0, "y": 0.0, "z": 0.0, "w": 1.0})
        );
        assert!(catalog(&World::new()).is_err());
    }
}
