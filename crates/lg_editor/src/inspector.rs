//! The Inspector panel: the selected entity's components as widgets, generated from their
//! reflection *schemas* (`lg_reflect::Schema`), not written per component.
//!
//! The editor knows nothing about `Transform` or `BoxCollider` at compile time. It asks the
//! type registry for each component's schema and its current [`Value`], and picks a widget
//! per schema kind: a checkbox for `bool`, a drag box for numbers (clamped to the field's
//! `#[reflect(range)]`), three drag boxes for a `Vec3`, yaw/pitch/roll in degrees for a
//! `Quat`, a color picker for a `Vec3`/`Vec4` field whose name contains "color"
//! ([`is_color_field`]: light colors, `base_color`), a combo box for
//! an enum, a collapsible section for a nested struct. A new component type with
//! `#[derive(Reflect)]` gets an inspector for free once it is registered.
//!
//! ## Edits are commands
//!
//! The panel never writes to the World. It edits a *copy* of the value, and when a widget
//! reports a change it returns an [`InspectorAction`]; `main.rs` turns that into a
//! `set_field` command ([`action_command`]) and runs it through the shared `History`. So an
//! inspector edit is undoable, validated, and visible to MCP clients exactly like an edit
//! an LLM makes. Drags use `History::execute_merge`: one drag = one undo step.
//!
//! Which *path* does an edit set? The smallest addressable one: `translation.x` for one
//! drag box of a `Vec3` (so two people editing x and y at once do not overwrite each
//! other), but the whole value for things inside an `Option`, an enum or a tuple (paths
//! cannot point inside those), see [`value_ui`].

use std::collections::HashMap;

use lg_command::Command;
use lg_ecs::{Entity, World};
use lg_math::Quat;
use lg_reflect::{
    FieldSchema, Map, ReflectWorldExt, Schema, SchemaKind, Value, VariantData, path, rotation,
};

/// Something the user did in the inspector.
#[derive(Debug, Clone, PartialEq)]
pub enum InspectorAction {
    /// Set `component`'s field at `path` (whole component if `path` is empty). Continuous
    /// edits (drags) arrive every frame; the caller merges them into one undo step.
    SetField {
        component: String,
        path: String,
        value: Value,
    },
    AddComponent {
        component: String,
    },
    RemoveComponent {
        component: String,
    },
    Rename {
        name: Option<String>,
    },
    /// Prefab instance: put `component` (all of the entity's overrides if `None`) or one
    /// field (`path`) back to the prefab's value.
    RevertOverride {
        component: Option<String>,
        path: String,
    },
}

/// Overridden-field marker color (the "this differs from the prefab" convention of other
/// engines: bold + colored).
const OVERRIDE_COLOR: egui::Color32 = egui::Color32::from_rgb(90, 170, 255);

/// What the inspector shows about the prefab instance an entity belongs to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrefabView {
    /// The prefab file.
    pub prefab: String,
    /// The instance root's id (the entity that carries the placement).
    pub root: u64,
    /// The inspected entity is the root.
    pub is_root: bool,
    /// Overridden field paths of the inspected entity, by component (`""` = whole
    /// component: added, or a value with no finer path).
    pub fields: std::collections::BTreeMap<String, Vec<String>>,
    /// Components the prefab has but this entity lost.
    pub removed: Vec<String>,
    /// Overrides of the whole instance (all entities).
    pub total: usize,
}

/// The prefab facts of `e`, if it is part of an instance: compares the instance with its
/// prefab (`lg_command::prefab::collapse`, the same diff saving uses).
#[must_use]
pub fn prefab_view(world: &World, e: Entity) -> Option<PrefabView> {
    use lg_command::prefab;
    let member = world.get::<lg_command::PrefabMember>(e)?;
    let (root, root_id) = prefab::instance_of(world, e)?;
    let registry = world.registry()?;
    // A copy of the cache: `collapse` may load the prefab file into it.
    let mut lib = world
        .resource::<lg_command::PrefabLibrary>()
        .cloned()
        .unwrap_or_default();
    let record = prefab::collapse(world, registry, &mut lib, root).ok()?;
    let mut view = PrefabView {
        prefab: record.prefab.clone(),
        root: root_id,
        is_root: root == e,
        ..PrefabView::default()
    };
    let key = member.local;
    for o in record.overrides.iter().filter(|o| o.entity == key) {
        view.fields
            .entry(o.component.clone())
            .or_default()
            .push(o.path.clone());
    }
    for a in record.added.iter().filter(|a| a.entity == key) {
        view.fields
            .entry(a.component.clone())
            .or_default()
            .push(String::new());
    }
    view.removed = record
        .removed
        .iter()
        .filter(|r| r.entity == key)
        .map(|r| r.component.clone())
        .collect();
    view.total = record.overrides.len()
        + record.added.len()
        + record.removed.len()
        + record.removed_entities.len();
    Some(view)
}

/// The command for an action on entity `id`.
///
/// `AddComponent` starts from `{}`: types marked "partial" (`#[reflect(default)]`) fill
/// every missing field from `Default`. For other types the caller retries with
/// [`default_value`] of the schema (see `main.rs`).
#[must_use]
pub fn action_command(id: u64, action: &InspectorAction) -> Command {
    let entity = lg_command::EntityRef::Id(id);
    match action {
        InspectorAction::SetField {
            component,
            path,
            value,
        } if path.is_empty() => Command::SetComponent {
            entity,
            component: component.clone(),
            value: value.clone(),
        },
        InspectorAction::SetField {
            component,
            path,
            value,
        } => Command::SetField {
            entity,
            component: component.clone(),
            path: path.clone(),
            value: value.clone(),
        },
        InspectorAction::AddComponent { component } => Command::AddComponent {
            entity,
            component: component.clone(),
            value: Value::Map(Map::new()),
        },
        InspectorAction::RemoveComponent { component } => Command::RemoveComponent {
            entity,
            component: component.clone(),
        },
        InspectorAction::Rename { name } => Command::Rename {
            entity,
            name: name.clone(),
        },
        InspectorAction::RevertOverride { component, path } => Command::RevertOverride {
            entity,
            component: component.clone(),
            path: path.clone(),
        },
    }
}

/// A plausible "empty" value of a type: zeros, `false`, `""`, `null`, the first enum
/// variant, identity for `Quat`. Used for new list items, a freshly enabled `Option`, a
/// newly chosen enum variant, and components that cannot be built from `{}`.
#[must_use]
pub fn default_value(schema: &Schema) -> Value {
    match &schema.kind {
        SchemaKind::Bool => Value::Bool(false),
        SchemaKind::Int { .. } => Value::Int(0),
        SchemaKind::Float { .. } => Value::Float(0.0),
        SchemaKind::String => Value::String(String::new()),
        SchemaKind::Option { .. } => Value::Null,
        SchemaKind::List { .. } => Value::List(Vec::new()),
        SchemaKind::Struct { .. } if schema.name == "Quat" => quat_value(Quat::IDENTITY),
        SchemaKind::Struct { fields, .. } => Value::Map(
            fields
                .iter()
                .map(|f| (f.name.clone(), field_default(f)))
                .collect(),
        ),
        SchemaKind::Tuple { items } => Value::List(items.iter().map(default_value).collect()),
        SchemaKind::Enum { variants } => variants
            .first()
            .map_or(Value::Null, |v| variant_default(&v.name, &v.data)),
    }
}

/// A field's default: inside its range if it has one (a `range(0.1, 3.0)` field must not
/// start at 0).
fn field_default(f: &FieldSchema) -> Value {
    let v = default_value(&f.schema);
    match (f.range, &v) {
        (Some(r), Value::Int(i)) if (*i as f64) < r.min || (*i as f64) > r.max => {
            Value::Int(r.min.ceil() as i64)
        }
        (Some(r), Value::Float(x)) if *x < r.min || *x > r.max => Value::Float(r.min),
        _ => v,
    }
}

/// The value of enum variant `name` with default data.
#[must_use]
pub fn variant_default(name: &str, data: &VariantData) -> Value {
    match data {
        VariantData::Unit => Value::String(name.to_owned()),
        VariantData::Tuple(items) => {
            let payload = if let [one] = items.as_slice() {
                default_value(one)
            } else {
                Value::List(items.iter().map(default_value).collect())
            };
            Value::Map([(name.to_owned(), payload)].into_iter().collect())
        }
        VariantData::Struct(fields) => {
            let payload = Value::Map(
                fields
                    .iter()
                    .map(|f| (f.name.clone(), field_default(f)))
                    .collect(),
            );
            Value::Map([(name.to_owned(), payload)].into_iter().collect())
        }
    }
}

/// The name of the variant an enum value holds (`"Idle"` or `{"Chase": {...}}`).
#[must_use]
pub fn variant_of(value: &Value) -> Option<&str> {
    match value {
        Value::String(s) => Some(s),
        Value::Map(m) if m.len() == 1 => m.keys().next(),
        _ => None,
    }
}

/// A quaternion as a reflected value (`{x, y, z, w}`).
#[must_use]
pub fn quat_value(q: Quat) -> Value {
    lg_reflect::Reflect::to_value(&q)
}

fn quat_of(value: &Value) -> Option<Quat> {
    <Quat as lg_reflect::Reflect>::from_value(value).ok()
}

/// Which yaw/pitch/roll to *show* for quaternion `current`.
///
/// Converting a quaternion to angles is ambiguous (yaw 180 + pitch 0 is the same rotation
/// as yaw 0 + pitch 180 + roll 180), so recomputing the angles every frame while the user
/// drags "yaw" could make the numbers jump. The inspector therefore remembers the angles it
/// last *wrote* together with the quaternion they produced; as long as the component still
/// holds exactly that quaternion, it shows the remembered angles. Anything else changed the
/// rotation (undo, an MCP edit, gameplay), so the angles are recomputed.
#[must_use]
pub fn display_ypr(cached: Option<([f32; 3], Quat)>, current: Quat) -> [f32; 3] {
    match cached {
        Some((ypr, q)) if q == current => ypr,
        // `+ 0.0` turns -0.0 into 0.0 (IEEE: -0 + +0 = +0), so the UI never shows "-0.0°".
        _ => rotation::quat_to_yaw_pitch_roll_deg(current).map(|a| a + 0.0),
    }
}

/// Valid range of an integer type, clamped to what `Value::Int` (i64) holds.
fn int_bounds(signed: bool, bits: u8) -> (f64, f64) {
    if signed {
        let b = f64::from(bits.min(64) - 1);
        (-(2f64.powf(b)), 2f64.powf(b) - 1.0)
    } else {
        (0.0, 2f64.powf(f64::from(bits.min(63))) - 1.0)
    }
}

/// Inspector state that must survive between frames.
#[derive(Debug, Default)]
pub struct InspectorState {
    /// Quaternion angle display cache (see [`display_ypr`]), by widget key.
    ypr: HashMap<String, ([f32; 3], Quat)>,
    /// The text field being typed in: its key and the text so far. Text is committed on
    /// Enter or when the field loses focus, not per keystroke (one undo step per edit,
    /// and no half-typed names hitting the World).
    text: Option<(String, String)>,
}

impl InspectorState {
    /// Forget cached state (another entity got selected).
    pub fn clear(&mut self) {
        self.ypr.clear();
        self.text = None;
    }
}

/// The text a widget shows for a value that differs across the selection.
pub const MIXED: &str = "—";

/// Several entities' values of one component, merged for the inspector: the first
/// value, plus the paths of the *leaves* where the values differ ("mixed", shown as
/// "—"). Structs (maps with the same keys) and same-length lists are compared field by
/// field, so selecting three crates at different heights shows `translation.y` as "—"
/// but `translation.x` and `scale` normally. Anything else that differs (an enum
/// variant, a list length) is mixed as a whole.
///
/// Editing a mixed field sets it on every entity: that is how you line up a selection.
#[must_use]
pub fn merge_values(values: &[Value]) -> (Value, Vec<String>) {
    fn walk(values: &[&Value], path: &str, out: &mut Vec<String>) {
        let first = values[0];
        if values
            .iter()
            .all(|v| lg_command::prefab::nearly_equal(v, first))
        {
            return;
        }
        let join = |key: &str| {
            if path.is_empty() {
                key.to_owned()
            } else {
                format!("{path}.{key}")
            }
        };
        match first {
            Value::Map(m)
                if values.iter().all(|v| {
                    v.as_map()
                        .is_some_and(|o| o.len() == m.len() && m.keys().all(|k| o.get(k).is_some()))
                }) =>
            {
                for k in m.keys() {
                    let children: Vec<&Value> =
                        values.iter().filter_map(|v| v.as_map()?.get(k)).collect();
                    walk(&children, &join(k), out);
                }
            }
            Value::List(items)
                if values
                    .iter()
                    .all(|v| matches!(v, Value::List(o) if o.len() == items.len())) =>
            {
                for i in 0..items.len() {
                    let children: Vec<&Value> = values
                        .iter()
                        .filter_map(|v| match v {
                            Value::List(o) => o.get(i),
                            _ => None,
                        })
                        .collect();
                    walk(&children, &format!("{path}[{i}]"), out);
                }
            }
            _ => out.push(path.to_owned()),
        }
    }
    let Some(first) = values.first() else {
        return (Value::Null, Vec::new());
    };
    let refs: Vec<&Value> = values.iter().collect();
    let mut mixed = Vec::new();
    walk(&refs, "", &mut mixed);
    (first.clone(), mixed)
}

/// Per-component context of the widget recursion.
struct Cx<'a> {
    state: &'a mut InspectorState,
    /// `"<entity id>/<component>"`: prefix of widget keys.
    key: String,
    component: &'a str,
    meshes: &'a [String],
    readonly: bool,
    /// Overridden paths of this component (prefab instances), `""` = all of it.
    overridden: &'a [String],
    /// Multi-selection: paths whose values differ between the entities (`""` = all).
    mixed: &'a [String],
}

impl Cx<'_> {
    fn key(&self, path: &str) -> String {
        format!("{}/{path}", self.key)
    }

    /// Does the value at `path` (or something inside it) differ across the selection?
    fn is_mixed(&self, path: &str) -> bool {
        self.mixed.iter().any(|m| {
            m.is_empty()
                || m == path
                || m.starts_with(&format!("{path}."))
                || m.starts_with(&format!("{path}["))
                || path.starts_with(&format!("{m}."))
                || path.starts_with(&format!("{m}["))
        })
    }

    /// Does the field at `path` differ from the prefab? (It, a part of it, or the
    /// whole value it is in was overridden.)
    fn is_overridden(&self, path: &str) -> bool {
        self.overridden.iter().any(|o| {
            o.is_empty()
                || o == path
                || o.starts_with(&format!("{path}."))
                || o.starts_with(&format!("{path}["))
                || path.starts_with(&format!("{o}."))
        })
    }
}

/// Draw the inspector for entity `e` (stable id `id`) and return what the user did.
pub fn inspector_ui(
    ui: &mut egui::Ui,
    world: &World,
    e: Entity,
    id: u64,
    state: &mut InspectorState,
    meshes: &[String],
    prefab: Option<&PrefabView>,
) -> Vec<InspectorAction> {
    let mut actions = Vec::new();
    let Some(registry) = world.registry() else {
        ui.label("The world has no type registry.");
        return actions;
    };

    // Name, edited like a string field: committed on Enter / focus loss.
    let name = lg_command::identity::name_of(world, e);
    ui.horizontal(|ui| {
        ui.label("Name");
        let key = format!("{id}/name");
        if let Some(new) = text_field(ui, state, &key, name.as_deref().unwrap_or("")) {
            let new = new.trim().to_owned();
            actions.push(InspectorAction::Rename {
                name: (!new.is_empty()).then_some(new),
            });
        }
    });
    ui.label(egui::RichText::new(format!("id {id}")).weak());
    if let Some(p) = prefab
        && !p.removed.is_empty()
    {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(format!("Removed from the prefab: {}", p.removed.join(", ")))
                    .color(OVERRIDE_COLOR),
            );
            for c in &p.removed {
                if ui
                    .small_button(format!("Restore {c}"))
                    .on_hover_text("Add the component back with the prefab's value")
                    .clicked()
                {
                    actions.push(InspectorAction::RevertOverride {
                        component: Some(c.clone()),
                        path: String::new(),
                    });
                }
            }
        });
    }
    ui.separator();

    let components = registry.components_of(world, e).unwrap_or_default();
    let no_overrides: Vec<String> = Vec::new();
    for (cname, value) in &components {
        let Some(reg) = registry.get(cname) else {
            continue;
        };
        // The instance bookkeeping is shown by the prefab header instead.
        if lg_command::prefab::BOOKKEEPING.contains(&cname.as_str()) {
            continue;
        }
        let schema = reg.schema();
        let overridden = prefab
            .and_then(|p| p.fields.get(cname))
            .unwrap_or(&no_overrides);
        let title = if overridden.is_empty() {
            egui::RichText::new(cname).strong()
        } else {
            egui::RichText::new(format!("{cname}  (overridden)"))
                .strong()
                .color(OVERRIDE_COLOR)
        };
        let header = egui::CollapsingHeader::new(title)
            .id_salt(("component", id, cname))
            .default_open(true)
            .show(ui, |ui| {
                if let Some(docs) = &schema.docs {
                    // The full docs on hover: limitations live there (e.g. BoxCollider's
                    // "a rotated box collides as the axis-aligned box around it").
                    ui.label(egui::RichText::new(first_sentence(docs)).weak().small())
                        .on_hover_text(docs.replace("**", "").replace('`', ""));
                }
                if !overridden.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        for path in overridden {
                            let shown = if path.is_empty() {
                                "whole component"
                            } else {
                                path
                            };
                            if ui
                                .small_button(format!("Revert {shown}"))
                                .on_hover_text("Back to the prefab's value (undoable)")
                                .clicked()
                            {
                                actions.push(InspectorAction::RevertOverride {
                                    component: Some(cname.clone()),
                                    path: path.clone(),
                                });
                            }
                        }
                    });
                }
                let mut cx = Cx {
                    state,
                    key: format!("{id}/{cname}"),
                    component: cname,
                    meshes,
                    readonly: false,
                    overridden,
                    mixed: &[],
                };
                let mut edited = value.clone();
                if let Some(changed) = struct_body(ui, &mut cx, schema, &mut edited, "") {
                    let new = if changed.is_empty() {
                        Some(edited.clone())
                    } else {
                        path::parse_path(&changed)
                            .ok()
                            .and_then(|segs| path::value_at(&edited, &segs).ok().cloned())
                    };
                    if let Some(value) = new {
                        actions.push(InspectorAction::SetField {
                            component: cname.clone(),
                            path: changed,
                            value,
                        });
                    }
                }
                if ui.small_button("Remove component").clicked() {
                    actions.push(InspectorAction::RemoveComponent {
                        component: cname.clone(),
                    });
                }
            });
        header.header_response.context_menu(|ui| {
            if ui.button("Remove component").clicked() {
                actions.push(InspectorAction::RemoveComponent {
                    component: cname.clone(),
                });
                ui.close();
            }
        });
    }
    let unreflected = registry.unreflected_of(world, e);
    if !unreflected.is_empty() {
        ui.label(
            egui::RichText::new(format!(
                "Not editable (not reflected): {}",
                unreflected
                    .iter()
                    .map(|n| n.rsplit("::").next().unwrap_or(n))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
            .weak()
            .small(),
        );
    }

    ui.separator();
    let present: Vec<&str> = components.iter().map(|(n, _)| n.as_str()).collect();
    let mut addable: Vec<&str> = registry
        .names()
        .filter(|n| !present.contains(n))
        // Prefab bookkeeping is managed by the prefab commands only.
        .filter(|n| !lg_command::prefab::BOOKKEEPING.contains(n))
        .collect();
    addable.sort_unstable();
    ui.add_enabled_ui(!addable.is_empty(), |ui| {
        ui.menu_button("Add component", |ui| {
            for name in addable {
                let docs = registry
                    .get(name)
                    .and_then(|r| r.schema().docs.clone())
                    .unwrap_or_default();
                if ui
                    .button(name)
                    .on_hover_text(first_sentence(&docs))
                    .clicked()
                {
                    actions.push(InspectorAction::AddComponent {
                        component: name.to_owned(),
                    });
                    ui.close();
                }
            }
        });
    });
    actions
}

/// The inspector for several entities (`ids` with their entity handles): the
/// components *all* of them have, merged with [`merge_values`] (differing fields show
/// "—"). Every returned action is meant for *every* entity (the caller turns it into one
/// `batch`, merged per drag like a single edit). Prefab bookkeeping is hidden; per-entity
/// things (name, override marks) are left to the single-entity inspector. `custom` draws
/// a plugin's widget above a component's fields (see `plugin.rs`).
pub fn multi_inspector_ui(
    ui: &mut egui::Ui,
    world: &World,
    ids: &[(u64, Entity)],
    state: &mut InspectorState,
    meshes: &[String],
) -> Vec<InspectorAction> {
    let mut actions = Vec::new();
    let Some(registry) = world.registry() else {
        return actions;
    };
    ui.label(egui::RichText::new(format!("{} entities selected", ids.len())).strong());
    ui.label(
        egui::RichText::new(
            "Shared components only. \u{2014} = differs between them; editing it sets the \
             value on all (one undo step).",
        )
        .weak()
        .small(),
    );
    ui.separator();
    let per_entity: Vec<Vec<(String, Value)>> = ids
        .iter()
        .map(|(_, e)| registry.components_of(world, *e).unwrap_or_default())
        .collect();
    let Some(first) = per_entity.first() else {
        return actions;
    };
    for (cname, _) in first {
        if lg_command::prefab::BOOKKEEPING.contains(&cname.as_str()) {
            continue;
        }
        let values: Option<Vec<Value>> = per_entity
            .iter()
            .map(|comps| {
                comps
                    .iter()
                    .find(|(n, _)| n == cname)
                    .map(|(_, v)| v.clone())
            })
            .collect();
        let (Some(values), Some(reg)) = (values, registry.get(cname)) else {
            continue; // not shared by every entity
        };
        let (merged, mixed) = merge_values(&values);
        let schema = reg.schema();
        let title = if mixed.is_empty() {
            egui::RichText::new(cname).strong()
        } else {
            egui::RichText::new(format!("{cname}  (mixed)")).strong()
        };
        egui::CollapsingHeader::new(title)
            .id_salt(("multi_component", cname))
            .default_open(true)
            .show(ui, |ui| {
                let mut cx = Cx {
                    state,
                    key: format!("multi/{cname}"),
                    component: cname,
                    meshes,
                    readonly: false,
                    overridden: &[],
                    mixed: &mixed,
                };
                let mut edited = merged.clone();
                if let Some(changed) = struct_body(ui, &mut cx, schema, &mut edited, "") {
                    let new = if changed.is_empty() {
                        Some(edited.clone())
                    } else {
                        path::parse_path(&changed)
                            .ok()
                            .and_then(|segs| path::value_at(&edited, &segs).ok().cloned())
                    };
                    if let Some(value) = new {
                        actions.push(InspectorAction::SetField {
                            component: cname.clone(),
                            path: changed,
                            value,
                        });
                    }
                }
                if ui.small_button("Remove from all").clicked() {
                    actions.push(InspectorAction::RemoveComponent {
                        component: cname.clone(),
                    });
                }
            });
    }
    ui.separator();
    let mut addable: Vec<&str> = registry
        .names()
        .filter(|n| !lg_command::prefab::BOOKKEEPING.contains(n))
        .filter(|n| {
            per_entity
                .iter()
                .any(|c| !c.iter().any(|(name, _)| name == n))
        })
        .collect();
    addable.sort_unstable();
    ui.menu_button("Add component to all", |ui| {
        for name in addable {
            if ui.button(name).clicked() {
                actions.push(InspectorAction::AddComponent {
                    component: name.to_owned(),
                });
                ui.close();
            }
        }
    });
    actions
}

/// Is this field edited with a color picker? A `Vec3` (RGB, e.g. a light's `color`) or
/// `Vec4` (RGBA, `base_color`) whose name contains "color". A naming heuristic: the
/// schema has no "this is a color" type, and every color field in the engine is named
/// so (documented in AGENTS.md for new components).
#[must_use]
pub fn is_color_field(label: &str, schema_name: &str) -> bool {
    label.to_ascii_lowercase().contains("color") && matches!(schema_name, "Vec3" | "Vec4")
}

/// The reflected resource `resource` (e.g. `Environment`) as widgets, like a component
/// in the inspector. Returns the edited `(path, value)` for a `set_resource` command, if
/// the user changed something.
pub fn resource_ui(
    ui: &mut egui::Ui,
    world: &World,
    resource: &str,
    state: &mut InspectorState,
) -> Option<(String, Value)> {
    let reg = world.registry()?.resource(resource)?.clone();
    let Some(value) = reg.get(world) else {
        ui.label(format!("This world has no {resource} resource."));
        return None;
    };
    let schema = reg.schema();
    if let Some(docs) = &schema.docs {
        ui.label(egui::RichText::new(first_sentence(docs)).weak().small());
    }
    let mut cx = Cx {
        state,
        key: format!("resource/{resource}"),
        component: resource,
        meshes: &[],
        readonly: false,
        overridden: &[],
        mixed: &[],
    };
    let mut edited = value;
    let changed = struct_body(ui, &mut cx, schema, &mut edited, "")?;
    if changed.is_empty() {
        return Some((changed, edited));
    }
    let segs = path::parse_path(&changed).ok()?;
    let v = path::value_at(&edited, &segs).ok()?.clone();
    Some((changed, v))
}

/// The first sentence of a doc comment, without Markdown emphasis/code markers (egui
/// labels show plain text).
fn first_sentence(docs: &str) -> String {
    let line = docs.lines().next().unwrap_or("");
    let sentence = match line.find(". ") {
        Some(i) => &line[..=i],
        None => line,
    };
    sentence.replace("**", "").replace('`', "")
}

/// A struct's fields, one row (or section) each. Returns the changed path, if any.
fn struct_body(
    ui: &mut egui::Ui,
    cx: &mut Cx<'_>,
    schema: &Schema,
    value: &mut Value,
    path: &str,
) -> Option<String> {
    let SchemaKind::Struct { fields, .. } = &schema.kind else {
        return value_ui(ui, cx, "value", schema, None, value, path);
    };
    let Value::Map(map) = value else {
        ui.label(format!("(unexpected value {})", value.describe()));
        return None;
    };
    let mut changed = None;
    for f in fields {
        let child_path = if path.is_empty() {
            f.name.clone()
        } else {
            format!("{path}.{}", f.name)
        };
        let Some(v) = map.get_mut(&f.name) else {
            continue;
        };
        let readonly = cx.readonly;
        cx.readonly |= f.readonly;
        let r = value_ui(ui, cx, &f.name, &f.schema, Some(f), v, &child_path);
        cx.readonly = readonly;
        changed = changed.or(r);
    }
    changed
}

/// One value's widget(s). Edits `value` in place and returns the path to send if it
/// changed: the value's own path, or a deeper one (`translation.x`).
fn value_ui(
    ui: &mut egui::Ui,
    cx: &mut Cx<'_>,
    label: &str,
    schema: &Schema,
    field: Option<&FieldSchema>,
    value: &mut Value,
    path: &str,
) -> Option<String> {
    let readonly = cx.readonly;
    let hover = field
        .and_then(|f| f.docs.as_deref())
        .or(schema.docs.as_deref());
    // Overridden fields of a prefab instance: bold, colored label.
    let shown = if cx.is_overridden(path) {
        egui::RichText::new(label).strong().color(OVERRIDE_COLOR)
    } else {
        egui::RichText::new(label)
    };
    let mut out = None;
    ui.add_enabled_ui(!readonly, |ui| {
        out = match &schema.kind {
            SchemaKind::Struct { .. } if schema.name == "Quat" => {
                row(ui, shown.clone(), hover, |ui| quat_ui(ui, cx, value, path))
            }
            SchemaKind::Struct { fields, .. }
                if matches!(schema.name.as_str(), "Vec2" | "Vec3" | "Vec4") =>
            {
                let is_color = is_color_field(label, &schema.name);
                let mixed = cx.is_mixed(path);
                row(ui, shown.clone(), hover, |ui| {
                    if is_color {
                        let r = color_ui(ui, value, path);
                        if mixed {
                            ui.label(egui::RichText::new(MIXED).weak())
                                .on_hover_text("Differs between the selected entities");
                        }
                        r
                    } else {
                        vector_ui(ui, cx, fields, value, path)
                    }
                })
            }
            SchemaKind::Struct { .. } => {
                let mut r = None;
                egui::CollapsingHeader::new(shown.clone())
                    .id_salt(cx.key(path))
                    .default_open(true)
                    .show(ui, |ui| r = struct_body(ui, cx, schema, value, path));
                r
            }
            SchemaKind::Bool => row(ui, shown.clone(), hover, |ui| {
                let mut b = matches!(value, Value::Bool(true));
                let mixed = cx.is_mixed(path);
                ui.add(egui::Checkbox::new(&mut b, "").indeterminate(mixed))
                    .changed()
                    .then(|| {
                        *value = Value::Bool(b);
                        path.to_owned()
                    })
            }),
            SchemaKind::Int { signed, bits } => {
                let (lo, hi) = field
                    .and_then(|f| f.range)
                    .map_or_else(|| int_bounds(*signed, *bits), |r| (r.min, r.max));
                row(ui, shown.clone(), hover, |ui| {
                    let mut n = value.as_f64().unwrap_or(0.0) as i64;
                    let mut drag = egui::DragValue::new(&mut n).range(lo as i64..=hi as i64);
                    if cx.is_mixed(path) {
                        drag = drag.custom_formatter(|_, _| MIXED.to_owned());
                    }
                    let r = ui.add(drag);
                    r.changed().then(|| {
                        *value = Value::Int(n);
                        path.to_owned()
                    })
                })
            }
            SchemaKind::Float { .. } => {
                let range = field.and_then(|f| f.range);
                row(ui, shown.clone(), hover, |ui| {
                    let mut x = value.as_f64().unwrap_or(0.0);
                    let mut drag = egui::DragValue::new(&mut x).max_decimals(4);
                    drag = match range {
                        Some(r) => drag.range(r.min..=r.max).speed((r.max - r.min) / 300.0),
                        None => drag.speed(0.01),
                    };
                    if cx.is_mixed(path) {
                        drag = drag.custom_formatter(|_, _| MIXED.to_owned());
                    }
                    ui.add(drag).changed().then(|| {
                        *value = Value::Float(x);
                        path.to_owned()
                    })
                })
            }
            SchemaKind::String if cx.component == "StaticMesh" && path == "mesh" => {
                row(ui, shown.clone(), hover, |ui| {
                    mesh_combo(ui, cx, value, path)
                })
            }
            SchemaKind::String => row(ui, shown.clone(), hover, |ui| {
                let current = if cx.is_mixed(path) {
                    MIXED.to_owned()
                } else {
                    value.as_str().unwrap_or("").to_owned()
                };
                text_field(ui, cx.state, &cx.key(path), &current).map(|s| {
                    *value = Value::String(s);
                    path.to_owned()
                })
            }),
            SchemaKind::Option { some } => {
                let mut r = None;
                ui.horizontal(|ui| {
                    ui.label(label);
                    let mut is_some = *value != Value::Null;
                    if ui.checkbox(&mut is_some, "Some").changed() {
                        *value = if is_some {
                            default_value(some)
                        } else {
                            Value::Null
                        };
                        r = Some(path.to_owned());
                    }
                });
                if r.is_none() && *value != Value::Null {
                    ui.indent(cx.key(path), |ui| {
                        // Paths cannot point inside an Option: send the whole value.
                        if value_ui(ui, cx, label, some, None, value, path).is_some() {
                            r = Some(path.to_owned());
                        }
                    });
                }
                r
            }
            SchemaKind::Enum { variants } => enum_ui(ui, cx, label, variants, value, path),
            SchemaKind::List { item } => list_ui(ui, cx, label, item, value, path),
            SchemaKind::Tuple { items } => {
                let mut r = None;
                egui::CollapsingHeader::new(label)
                    .id_salt(cx.key(path))
                    .default_open(true)
                    .show(ui, |ui| {
                        if let Value::List(values) = value {
                            for (i, (s, v)) in items.iter().zip(values.iter_mut()).enumerate() {
                                let p = format!("{path}[{i}]");
                                if value_ui(ui, cx, &i.to_string(), s, None, v, &p).is_some() {
                                    r = Some(path.to_owned());
                                }
                            }
                        }
                    });
                r
            }
        };
    });
    out
}

/// `label: [widgets]` on one line.
fn row<R>(
    ui: &mut egui::Ui,
    label: impl Into<egui::WidgetText>,
    hover: Option<&str>,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    ui.horizontal(|ui| {
        let l = ui.label(label);
        if let Some(h) = hover {
            l.on_hover_text(h);
        }
        add(ui)
    })
    .inner
}

fn vector_ui(
    ui: &mut egui::Ui,
    cx: &Cx<'_>,
    fields: &[FieldSchema],
    value: &mut Value,
    path: &str,
) -> Option<String> {
    let Value::Map(map) = value else {
        return None;
    };
    let mut changed = None;
    for f in fields {
        let Some(v) = map.get_mut(&f.name) else {
            continue;
        };
        let mut x = v.as_f64().unwrap_or(0.0);
        let mut drag = egui::DragValue::new(&mut x)
            .speed(0.01)
            .max_decimals(3)
            .prefix(format!("{} ", f.name));
        if cx.is_mixed(&format!("{path}.{}", f.name)) {
            let name = f.name.clone();
            drag = drag.custom_formatter(move |_, _| format!("{name} {MIXED}"));
        }
        let r = ui.add(drag);
        if r.changed() {
            *v = Value::Float(x);
            changed = Some(format!("{path}.{}", f.name));
        }
    }
    changed
}

/// Linear RGB(A) color picker. Our colors are *linear* (glTF convention, see
/// `MaterialOverride`), and egui's `*_rgba_unmultiplied` picker takes linear values too,
/// so no conversion: the swatch shows what the renderer will use.
fn color_ui(ui: &mut egui::Ui, value: &mut Value, path: &str) -> Option<String> {
    let Value::Map(map) = value else {
        return None;
    };
    let get = |k: &str| map.get(k).and_then(Value::as_f64).unwrap_or(1.0) as f32;
    let has_w = map.contains_key("w");
    let mut rgba = [
        get("x"),
        get("y"),
        get("z"),
        if has_w { get("w") } else { 1.0 },
    ];
    let changed = if has_w {
        ui.color_edit_button_rgba_unmultiplied(&mut rgba).changed()
    } else {
        let mut rgb = [rgba[0], rgba[1], rgba[2]];
        let c = ui.color_edit_button_rgb(&mut rgb).changed();
        rgba[..3].copy_from_slice(&rgb);
        c
    };
    ui.label(
        egui::RichText::new(format!("{:.2} {:.2} {:.2}", rgba[0], rgba[1], rgba[2]))
            .weak()
            .small(),
    );
    if !changed {
        return None;
    }
    for (k, v) in ["x", "y", "z", "w"].into_iter().zip(rgba) {
        if k != "w" || has_w {
            map.insert(k, Value::Float(f64::from(v)));
        }
    }
    Some(path.to_owned())
}

/// A quaternion as yaw / pitch / roll in degrees (see [`display_ypr`]).
fn quat_ui(ui: &mut egui::Ui, cx: &mut Cx<'_>, value: &mut Value, path: &str) -> Option<String> {
    let current = quat_of(value)?;
    let key = cx.key(path);
    let mut ypr = display_ypr(cx.state.ypr.get(&key).copied(), current);
    let mut changed = false;
    let mixed = cx.is_mixed(path);
    for (i, name) in ["yaw", "pitch", "roll"].iter().enumerate() {
        let mut drag = egui::DragValue::new(&mut ypr[i])
            .speed(0.5)
            .max_decimals(2)
            .prefix(format!("{name} "))
            .suffix("°");
        if mixed {
            drag = drag.custom_formatter(move |_, _| format!("{name} {MIXED}"));
        }
        changed |= ui.add(drag).changed();
    }
    if !changed {
        return None;
    }
    let q = rotation::quat_from_yaw_pitch_roll_deg(ypr[0], ypr[1], ypr[2]);
    cx.state.ypr.insert(key, (ypr, q));
    *value = quat_value(q);
    Some(path.to_owned())
}

fn mesh_combo(ui: &mut egui::Ui, cx: &mut Cx<'_>, value: &mut Value, path: &str) -> Option<String> {
    let current = value.as_str().unwrap_or("").to_owned();
    let mut chosen = current.clone();
    let shown = if cx.is_mixed(path) {
        MIXED.to_owned()
    } else {
        current.clone()
    };
    egui::ComboBox::from_id_salt(cx.key(path))
        .selected_text(&shown)
        .show_ui(ui, |ui| {
            for m in cx.meshes {
                ui.selectable_value(&mut chosen, m.clone(), m);
            }
        });
    (chosen != current).then(|| {
        *value = Value::String(chosen);
        path.to_owned()
    })
}

fn enum_ui(
    ui: &mut egui::Ui,
    cx: &mut Cx<'_>,
    label: &str,
    variants: &[lg_reflect::VariantSchema],
    value: &mut Value,
    path: &str,
) -> Option<String> {
    let current = variant_of(value).unwrap_or("?").to_owned();
    let mut chosen = current.clone();
    let shown = if cx.is_mixed(path) {
        MIXED.to_owned()
    } else {
        current.clone()
    };
    ui.horizontal(|ui| {
        ui.label(label);
        egui::ComboBox::from_id_salt(cx.key(path))
            .selected_text(&shown)
            .show_ui(ui, |ui| {
                for v in variants {
                    let r = ui.selectable_value(&mut chosen, v.name.clone(), &v.name);
                    if let Some(d) = &v.docs {
                        r.on_hover_text(d);
                    }
                }
            });
    });
    if chosen != current {
        let v = variants.iter().find(|v| v.name == chosen)?;
        *value = variant_default(&v.name, &v.data);
        return Some(path.to_owned());
    }
    // The current variant's data, if any. Changes inside are sent as the whole enum.
    let variant = variants.iter().find(|v| v.name == current)?;
    let Value::Map(outer) = value else {
        return None;
    };
    let payload = outer.get_mut(&current)?;
    let mut changed = false;
    ui.indent(cx.key(path), |ui| match &variant.data {
        VariantData::Unit => {}
        VariantData::Tuple(items) if items.len() == 1 => {
            changed |= value_ui(ui, cx, "0", &items[0], None, payload, path).is_some();
        }
        VariantData::Tuple(items) => {
            if let Value::List(values) = payload {
                for (i, (s, v)) in items.iter().zip(values.iter_mut()).enumerate() {
                    changed |= value_ui(ui, cx, &i.to_string(), s, None, v, path).is_some();
                }
            }
        }
        VariantData::Struct(fields) => {
            if let Value::Map(map) = payload {
                for f in fields {
                    if let Some(v) = map.get_mut(&f.name) {
                        changed |= value_ui(ui, cx, &f.name, &f.schema, Some(f), v, path).is_some();
                    }
                }
            }
        }
    });
    changed.then(|| path.to_owned())
}

fn list_ui(
    ui: &mut egui::Ui,
    cx: &mut Cx<'_>,
    label: &str,
    item: &Schema,
    value: &mut Value,
    path: &str,
) -> Option<String> {
    let Value::List(items) = value else {
        return None;
    };
    let mut changed = None;
    egui::CollapsingHeader::new(format!("{label} [{}]", items.len()))
        .id_salt(cx.key(path))
        .show(ui, |ui| {
            for (i, v) in items.iter_mut().enumerate() {
                let p = format!("{path}[{i}]");
                if let Some(c) = value_ui(ui, cx, &format!("[{i}]"), item, None, v, &p) {
                    changed = Some(c);
                }
            }
            ui.horizontal(|ui| {
                if ui.small_button("+").on_hover_text("Add an item").clicked() {
                    items.push(default_value(item));
                    changed = Some(path.to_owned());
                }
                if ui
                    .add_enabled(!items.is_empty(), egui::Button::new("-").small())
                    .on_hover_text("Remove the last item")
                    .clicked()
                {
                    items.pop();
                    changed = Some(path.to_owned());
                }
            });
        });
    changed
}

/// A single-line text field that commits on Enter or focus loss. Returns the new text
/// once committed (and only if it differs from `current`).
fn text_field(
    ui: &mut egui::Ui,
    state: &mut InspectorState,
    key: &str,
    current: &str,
) -> Option<String> {
    let editing = state.text.as_ref().is_some_and(|(k, _)| k == key);
    let mut buffer = if editing {
        state
            .text
            .as_ref()
            .map(|(_, b)| b.clone())
            .unwrap_or_default()
    } else {
        current.to_owned()
    };
    let r = ui.add(egui::TextEdit::singleline(&mut buffer).desired_width(160.0));
    if r.has_focus() {
        state.text = Some((key.to_owned(), buffer.clone()));
    }
    if r.lost_focus() {
        // Enter or click elsewhere: commit (Escape: egui drops focus too; we commit then
        // as well, matching most editors' "leave the field = accept").
        if editing || r.changed() {
            state.text = None;
            return (buffer != current).then_some(buffer);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_command::History;
    use lg_engine::reflect::register_world_types;
    use lg_math::Vec3;
    use lg_reflect::Reflect;

    #[test]
    fn set_field_actions_become_set_field_or_set_component() {
        let a = InspectorAction::SetField {
            component: "Transform".into(),
            path: "translation.x".into(),
            value: Value::Float(2.0),
        };
        assert_eq!(
            action_command(5, &a).to_json(),
            r#"{"op":"set_field","entity":5,"component":"Transform","path":"translation.x","value":2.0}"#
        );
        let whole = InspectorAction::SetField {
            component: "BoxCollider".into(),
            path: String::new(),
            value: Value::Map(Map::new()),
        };
        assert!(matches!(
            action_command(5, &whole),
            Command::SetComponent { .. }
        ));
        assert_eq!(
            action_command(5, &InspectorAction::Rename { name: None }).to_json(),
            r#"{"op":"rename","entity":5,"name":null}"#
        );
    }

    /// Every action's command runs against a real world, with undo.
    #[test]
    fn actions_execute_with_undo() {
        let mut w = World::new();
        register_world_types(&mut w);
        let mut h = History::new();
        let spawn = Command::from_json(
            r#"{"op": "spawn", "name": "Crate", "components": {"Transform": {}}}"#,
        )
        .unwrap();
        h.execute(&mut w, &spawn).unwrap();
        let id = 1;
        for action in [
            InspectorAction::AddComponent {
                component: "MaterialOverride".into(),
            },
            InspectorAction::SetField {
                component: "MaterialOverride".into(),
                path: "base_color".into(),
                value: lg_math::Vec4::new(1.0, 0.0, 0.0, 1.0).to_value(),
            },
            InspectorAction::SetField {
                component: "Transform".into(),
                path: "rotation".into(),
                value: quat_value(rotation::quat_from_yaw_pitch_roll_deg(90.0, 0.0, 0.0)),
            },
            InspectorAction::Rename {
                name: Some("Box".into()),
            },
            InspectorAction::RemoveComponent {
                component: "MaterialOverride".into(),
            },
        ] {
            h.execute(&mut w, &action_command(id, &action))
                .unwrap_or_else(|e| panic!("{e} for {action:?}"));
        }
        assert!(lg_command::identity::find_by_name(&w, "Box").len() == 1);
        while h.can_undo() {
            h.undo(&mut w).unwrap();
        }
        assert!(lg_command::identity::find_by_name(&w, "Crate").is_empty());
    }

    /// Non-partial components cannot be built from `{}`; their schema default works.
    #[test]
    fn default_values_build_every_registered_component() {
        let mut w = World::new();
        register_world_types(&mut w);
        let reg = w.registry().unwrap().clone();
        for r in reg.iter() {
            let e = w.spawn(());
            let v = default_value(r.schema());
            r.insert(&mut w, e, &v)
                .unwrap_or_else(|err| panic!("{}: {err} (value {v})", r.name()));
        }
        // A ranged field starts inside its range (Camera.fov_y is 0.1..3.0).
        let cam = default_value(&lg_engine::Camera::schema());
        assert_eq!(cam.as_map().unwrap().get("fov_y"), Some(&Value::Float(0.1)));
    }

    #[test]
    fn enum_variants_and_defaults() {
        let unit = variant_default("Idle", &VariantData::Unit);
        assert_eq!(variant_of(&unit), Some("Idle"));
        let data = variant_default("Move", &VariantData::Tuple(vec![Vec3::schema()]));
        assert_eq!(data.to_string(), r#"{"Move":{"x":0.0,"y":0.0,"z":0.0}}"#);
        assert_eq!(variant_of(&data), Some("Move"));
        assert_eq!(default_value(&Quat::schema()), quat_value(Quat::IDENTITY));
    }

    #[test]
    fn ypr_display_is_stable_while_editing() {
        let ypr = [170.0, 10.0, 0.0];
        let q = rotation::quat_from_yaw_pitch_roll_deg(ypr[0], ypr[1], ypr[2]);
        // Our own write: show exactly what the user typed.
        assert_eq!(display_ypr(Some((ypr, q)), q), ypr);
        // Someone else changed the rotation: recompute from the quaternion.
        let other = rotation::quat_from_yaw_pitch_roll_deg(-30.0, 0.0, 0.0);
        let shown = display_ypr(Some((ypr, q)), other);
        assert!((shown[0] + 30.0).abs() < 1e-3, "{shown:?}");
        // The quaternion survives the trip through a Value bit for bit, so the cache hits
        // after the command round trip too.
        assert_eq!(quat_of(&quat_value(q)), Some(q));
    }

    #[test]
    fn color_fields_by_name_and_type() {
        // Light colors are Vec3 (RGB), material colors Vec4 (RGBA).
        assert!(is_color_field("color", "Vec3"));
        assert!(is_color_field("zenith_color", "Vec3"));
        assert!(is_color_field("base_color", "Vec4"));
        assert!(!is_color_field("color", "f32"));
        assert!(!is_color_field("translation", "Vec3"));
        assert!(!is_color_field("colour_count", "Vec3"));
        // Every color field of the registered types is caught (a new one named
        // otherwise would silently get three number boxes).
        let mut w = World::new();
        register_world_types(&mut w);
        let reg = w.registry().unwrap();
        let mut colors = Vec::new();
        let schemas = reg
            .iter()
            .map(|r| r.schema().clone())
            .chain(reg.resources().map(|r| r.schema().clone()));
        for schema in schemas {
            if let SchemaKind::Struct { fields, .. } = &schema.kind {
                for f in fields {
                    if is_color_field(&f.name, &f.schema.name) {
                        colors.push(format!("{}.{}", schema.name, f.name));
                    }
                }
            }
        }
        assert_eq!(
            colors,
            [
                "DirectionalLight.color",
                "MaterialOverride.base_color",
                "PointLight.color",
                "SpotLight.color",
                "Environment.zenith_color",
                "Environment.horizon_color",
                "Environment.ground_color",
                "Environment.ambient_sky_color",
                "Environment.ambient_ground_color",
            ]
        );
    }

    /// Mixed-value logic: equal fields are not mixed, differing leaves are, by path.
    #[test]
    fn merged_values_mark_differing_leaves() {
        let t =
            |x: f32, y: f32| lg_math::Transform::from_translation(Vec3::new(x, y, 0.0)).to_value();
        let (v, mixed) = merge_values(&[t(1.0, 2.0), t(1.0, 5.0), t(1.0, 2.0)]);
        assert_eq!(v, t(1.0, 2.0), "shows the first value");
        assert_eq!(mixed, ["translation.y"]);
        let (_, none) = merge_values(&[t(1.0, 2.0), t(1.0, 2.0)]);
        assert!(none.is_empty());
        // Lists of different length and different scalars: mixed as a whole.
        let (_, m) = merge_values(&[
            Value::List(vec![Value::Int(1)]),
            Value::List(vec![Value::Int(1), Value::Int(2)]),
        ]);
        assert_eq!(m, [""]);
        let (_, m) = merge_values(&[
            Value::List(vec![Value::Int(1), Value::Int(2)]),
            Value::List(vec![Value::Int(1), Value::Int(3)]),
        ]);
        assert_eq!(m, ["[1]"]);
        // Float noise is not "mixed" (the same tolerance prefab overrides use).
        let (_, m) = merge_values(&[Value::Float(1.0), Value::Float(1.000_01)]);
        assert!(m.is_empty());
        // The widget-side check: a vector is mixed if any of its fields is.
        let mut state = InspectorState::default();
        let mixed = vec!["translation.y".to_owned()];
        let cx = Cx {
            state: &mut state,
            key: String::new(),
            component: "Transform",
            meshes: &[],
            readonly: false,
            overridden: &[],
            mixed: &mixed,
        };
        assert!(cx.is_mixed("translation"));
        assert!(cx.is_mixed("translation.y"));
        assert!(!cx.is_mixed("translation.x"));
        assert!(!cx.is_mixed("scale"));
    }

    #[test]
    fn int_bounds_by_type() {
        assert_eq!(int_bounds(false, 8), (0.0, 255.0));
        assert_eq!(int_bounds(true, 8), (-128.0, 127.0));
    }
}
