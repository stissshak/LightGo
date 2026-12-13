//! [`Schema`]: a type described as data.
//!
//! Where [`Value`](crate::Value) is "some data of an unknown type", `Schema` is "the
//! shape of a type": its name, doc comment, fields and their types, which fields are
//! read-only or range-limited. Editors use it to pick widgets (checkbox for `bool`, a
//! slider for a ranged `f32`, a dropdown for an enum); LLMs use it (via
//! [`Schema::to_json_schema`]) to know what JSON to send.
//!
//! A schema is plain owned data, built by [`Reflect::schema`](crate::Reflect::schema).
//! Nested structs are *inlined* (a `Transform` schema contains the full `Vec3` schema
//! three times). That is wasteful but self-contained: one schema answers everything
//! about one component. (Recursive types, e.g. a tree node containing `Vec<Self>`, would
//! recurse forever and are not supported; components never need them.)

use serde::Serialize;

/// Description of one type. Serializes to our own compact format; use
/// [`Schema::to_json_schema`] for standard JSON Schema.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Schema {
    /// Short type name: `Transform`, `f32`, `Option<Vec3>`.
    pub name: String,
    /// The type's `///` doc comment, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
    #[serde(flatten)]
    pub kind: SchemaKind,
}

/// What kind of type it is. Mirrors the shapes a [`Value`](crate::Value) can take.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SchemaKind {
    Bool,
    /// Integer with `bits` bits; `signed` tells i32 from u32.
    Int {
        signed: bool,
        bits: u8,
    },
    Float {
        bits: u8,
    },
    String,
    /// `Option<T>`: `null` or a `T`.
    Option {
        some: Box<Schema>,
    },
    /// `Vec<T>`.
    List {
        item: Box<Schema>,
    },
    /// A struct with named fields (also glam vectors: `Vec3` is `{x, y, z}`).
    Struct {
        fields: Vec<FieldSchema>,
        /// `true` if missing fields are filled from `Default` when building a new value
        /// (`#[reflect(default)]`), so a partial object like `{"translation": [0,1,0]}`
        /// is a valid `Transform`.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        partial: bool,
    },
    /// A tuple struct with 2+ fields, written as a JSON array.
    Tuple {
        items: Vec<Schema>,
    },
    Enum {
        variants: Vec<VariantSchema>,
    },
}

/// One field of a struct.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FieldSchema {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
    /// `#[reflect(readonly)]`: shown, saved and loaded, but editing commands refuse to
    /// change it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub readonly: bool,
    /// `#[reflect(range(min, max))]`: inclusive numeric limits, checked on every write.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<Range>,
    #[serde(rename = "type")]
    pub schema: Schema,
}

/// Inclusive numeric range.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Range {
    pub min: f64,
    pub max: f64,
}

/// One enum variant.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VariantSchema {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
    pub data: VariantData,
}

/// What a variant carries. JSON shapes (serde's "externally tagged" convention):
/// unit `"Idle"`, newtype `{"Hit": 25}`, tuple `{"Move": [1, 2]}`,
/// struct `{"Explode": {"radius": 3.0}}`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "shape", content = "items", rename_all = "snake_case")]
pub enum VariantData {
    Unit,
    /// One or more unnamed fields. One field is written without the array.
    Tuple(Vec<Schema>),
    Struct(Vec<FieldSchema>),
}

impl Schema {
    /// A schema with no docs.
    #[must_use]
    pub fn new(name: impl Into<String>, kind: SchemaKind) -> Self {
        Self {
            name: name.into(),
            docs: None,
            kind,
        }
    }

    #[must_use]
    pub fn with_docs(mut self, docs: impl Into<String>) -> Self {
        self.docs = Some(docs.into());
        self
    }

    /// The named field, if this is a struct.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&FieldSchema> {
        match &self.kind {
            SchemaKind::Struct { fields, .. } => fields.iter().find(|f| f.name == name),
            _ => None,
        }
    }

    /// Standard [JSON Schema](https://json-schema.org) (draft 2020-12 vocabulary) for
    /// this type: `type`, `properties`, `required`, `minimum`/`maximum`, `readOnly`,
    /// `description`, `enum`. This is what an LLM tool definition expects, so the MCP
    /// layer can hand it over verbatim.
    #[must_use]
    pub fn to_json_schema(&self) -> serde_json::Value {
        use serde_json::{Value as J, json};
        let mut out = match &self.kind {
            SchemaKind::Bool => json!({"type": "boolean"}),
            SchemaKind::Int { signed, bits } => {
                let (min, max): (i128, i128) = if *signed {
                    (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
                } else {
                    (0, (1i128 << bits) - 1)
                };
                // i128 has no direct JSON form; go through f64 for the 64-bit extremes.
                json!({"type": "integer", "minimum": min as f64, "maximum": max as f64})
            }
            SchemaKind::Float { .. } => json!({"type": "number"}),
            SchemaKind::String => json!({"type": "string"}),
            SchemaKind::Option { some } => {
                json!({"anyOf": [some.to_json_schema(), {"type": "null"}]})
            }
            SchemaKind::List { item } => json!({"type": "array", "items": item.to_json_schema()}),
            SchemaKind::Struct { fields, partial } => {
                let mut props = serde_json::Map::new();
                for f in fields {
                    props.insert(f.name.clone(), f.to_json_schema());
                }
                let required: Vec<&str> = if *partial {
                    Vec::new()
                } else {
                    fields.iter().map(|f| f.name.as_str()).collect()
                };
                json!({
                    "type": "object",
                    "properties": props,
                    "required": required,
                    "additionalProperties": false,
                })
            }
            SchemaKind::Tuple { items } => {
                let items: Vec<J> = items.iter().map(Schema::to_json_schema).collect();
                json!({
                    "type": "array",
                    "prefixItems": items,
                    "minItems": items.len(),
                    "maxItems": items.len(),
                })
            }
            SchemaKind::Enum { variants } => {
                if variants.iter().all(|v| v.data == VariantData::Unit) {
                    let names: Vec<&str> = variants.iter().map(|v| v.name.as_str()).collect();
                    json!({"type": "string", "enum": names})
                } else {
                    let options: Vec<J> =
                        variants.iter().map(VariantSchema::to_json_schema).collect();
                    json!({"oneOf": options})
                }
            }
        };
        if let J::Object(obj) = &mut out {
            obj.insert("title".into(), J::String(self.name.clone()));
            if let Some(docs) = &self.docs {
                obj.insert("description".into(), J::String(docs.clone()));
            }
        }
        out
    }
}

impl FieldSchema {
    /// JSON Schema of the field: its type's schema plus the field's docs, range and
    /// read-only flag.
    #[must_use]
    pub fn to_json_schema(&self) -> serde_json::Value {
        let mut out = self.schema.to_json_schema();
        if let serde_json::Value::Object(obj) = &mut out {
            // The field's own docs describe its meaning here; prefer them over the type's.
            if let Some(docs) = &self.docs {
                obj.insert("description".into(), docs.clone().into());
            }
            if self.readonly {
                obj.insert("readOnly".into(), true.into());
            }
            if let Some(r) = self.range {
                obj.insert("minimum".into(), r.min.into());
                obj.insert("maximum".into(), r.max.into());
            }
        }
        out
    }
}

impl VariantSchema {
    fn to_json_schema(&self) -> serde_json::Value {
        use serde_json::json;
        let mut out = match &self.data {
            VariantData::Unit => json!({"const": self.name}),
            VariantData::Tuple(items) => {
                let inner = if let [one] = items.as_slice() {
                    one.to_json_schema()
                } else {
                    let items: Vec<_> = items.iter().map(Schema::to_json_schema).collect();
                    json!({"type": "array", "prefixItems": items,
                           "minItems": items.len(), "maxItems": items.len()})
                };
                json!({"type": "object", "properties": {self.name.clone(): inner},
                       "required": [self.name], "additionalProperties": false})
            }
            VariantData::Struct(fields) => {
                let inner = Schema::new(
                    self.name.clone(),
                    SchemaKind::Struct {
                        fields: fields.clone(),
                        partial: false,
                    },
                )
                .to_json_schema();
                json!({"type": "object", "properties": {self.name.clone(): inner},
                       "required": [self.name], "additionalProperties": false})
            }
        };
        if let (Some(docs), serde_json::Value::Object(obj)) = (&self.docs, &mut out) {
            obj.insert("description".into(), docs.clone().into());
        }
        out
    }
}
