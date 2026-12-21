//! Prefabs: reusable groups of entities stored in their own file, placed in scenes as
//! *instances* with per-instance *overrides*.
//!
//! ```text
//! prefabs/pillar.prefab.json            scenes/level.json
//! +--------------------------+          "instances": [
//! | 1 "base"  Transform ...  |  <------ {"id": 12, "name": "pillar_1",
//! | 2 "shaft" Transform ...  |           "prefab": "prefabs/pillar.prefab.json",
//! | 3 "cap"   MaterialOverr. |           "transform": {...placement...},
//! +--------------------------+           "overrides": [{"entity": 3, "component":
//!                                          "MaterialOverride", "path": "base_color",
//!                                          "value": [1, 0, 0, 1]}]}]
//! ```
//!
//! ## The model (read this first)
//!
//! - **In the World an instance is expanded**: every prefab entity becomes an ordinary
//!   entity with world-space components, so the renderer, collision, the server and
//!   every tool see plain entities and need no prefab knowledge. Two small components
//!   remember where they came from: [`PrefabMember`] (on every expanded entity: which
//!   instance, which prefab entity) and [`PrefabInstance`] (on the instance *root*, the
//!   prefab's first entity: which file).
//! - **In files an instance is collapsed** into an [`InstanceRecord`]: prefab path,
//!   placement, and only what differs from the prefab. Overrides are *computed by
//!   diffing* the live entities against the prefab ([`collapse`]), so any ordinary edit
//!   (`set_field`, a gizmo drag, `add_component`) of an expanded entity simply becomes an
//!   override when the scene is saved. No special "override mode" anywhere.
//! - **Placement**: the root's world `Transform` *is* the instance's placement (prefab
//!   space -> world). Members are stored in prefab space; on expansion their `Transform`
//!   is composed with the placement. Moving the root with any command moves the whole
//!   instance (the command layer carries the members along: a one-level transform
//!   hierarchy limited to instances, so nothing downstream needs parent/child transforms;
//!   `docs/learn/23-prefabs-and-hot-reload.md` explains why not a general hierarchy).
//! - **Editing a prefab** (file changed on disk, `save_prefab`, `apply_overrides_to_prefab`)
//!   refreshes every instance: collapse each instance against the *old* prefab (its
//!   overrides), switch to the new prefab, expand again with the same overrides
//!   ([`refresh_prefab`]). Overrides of fields that no longer exist are dropped.
//! - **Nested prefabs**: a prefab may contain instances of other prefabs. They are
//!   *flattened* when the outer prefab is used ([`PrefabLibrary::flatten`]); a cycle
//!   (`a` contains `b` contains `a`) is an error naming the chain.
//!
//! ## Stable ids and names
//!
//! The instance root keeps the instance's own id (an ordinary id from the scene). Every
//! other member gets a *derived* id: `instance_id * 2^32 + member key`, where the member
//! key is the prefab entity's id (or, for a member of a nested prefab, a hash of the
//! nesting chain with bit 31 set). Deterministic: the same scene gives the same ids in
//! every process and after every reload, so undo steps, MCP calls and the editor's
//! selection keep pointing at the same entity. Derived ids are >= 2^32 and stay below
//! 2^53 (instance ids must be < 2^21) so JavaScript-based tool clients read them exactly.
//! Names: the root has the instance name (`pillar_3`), members
//! `pillar_3/<prefab entity name>` (`pillar_3/cap`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use lg_ecs::{Entity, World};
use lg_math::{Quat, Transform, Vec3};
use lg_reflect::{Map, Reflect, TypeRegistry, Value, path};
use serde::{Deserialize, Serialize};

use crate::command::{Command, EntityRef};
use crate::error::CommandError;
use crate::event::ChangeEvent;
use crate::identity::{EntityId, Name, find_by_id, id_of, name_of};
use crate::scene::{SceneEntity, ScenePaths, check_header};

// ---- components ------------------------------------------------------------------------

/// On the root entity of an expanded prefab instance: which prefab file it comes from.
/// Read-only for tools (unpack the instance with `unpack_prefab` to make it plain).
#[derive(Debug, Clone, PartialEq, Default, Reflect)]
#[reflect(default)]
pub struct PrefabInstance {
    /// Project-relative prefab path, e.g. `prefabs/pillar.prefab.json`.
    #[reflect(readonly)]
    pub prefab: String,
}

/// On every entity of an expanded prefab instance (the root too): which instance and
/// which entity of the (flattened) prefab it is. Read-only for tools.
#[derive(Debug, Clone, PartialEq, Default, Reflect)]
#[reflect(default)]
pub struct PrefabMember {
    /// Id of the instance root entity.
    #[reflect(readonly)]
    pub instance: u64,
    /// The prefab entity's key (its id in the prefab file, or a nested key).
    #[reflect(readonly)]
    pub local: u64,
}

/// Names of the prefab bookkeeping components (left out of diffs and prefab files).
pub const BOOKKEEPING: [&str; 2] = ["PrefabInstance", "PrefabMember"];

/// Register [`PrefabInstance`] and [`PrefabMember`]. The command layer calls this itself
/// before every command, so apps do not have to.
pub fn register_types(registry: &mut TypeRegistry) {
    if registry.get("PrefabMember").is_none() {
        registry
            .register::<PrefabInstance>()
            .register::<PrefabMember>();
    }
}

// ---- file formats ----------------------------------------------------------------------

/// Value of a prefab document's `format` field.
pub const PREFAB_FORMAT: &str = "lightgo.prefab";
/// The prefab format version this build writes.
pub const PREFAB_FORMAT_VERSION: u32 = 1;
/// Prefab files end with this (so the scene Open dialog can leave them out).
pub const PREFAB_SUFFIX: &str = ".prefab.json";

/// A prefab document: entities in *prefab space* (the first one is the root; it must
/// have a `Transform`), plus instances of other prefabs (nesting).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "serde_json::Value")]
pub struct Prefab {
    pub format: String,
    pub format_version: u32,
    /// Entity ids are local to the prefab (1, 2, ...; below 2^31).
    pub entities: Vec<SceneEntity>,
    /// Nested prefab instances, placed in this prefab's space.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<InstanceRecord>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrefabRepr {
    format: String,
    format_version: u32,
    entities: Vec<SceneEntity>,
    #[serde(default)]
    instances: Vec<InstanceRecord>,
}

impl TryFrom<serde_json::Value> for Prefab {
    type Error = CommandError;

    fn try_from(doc: serde_json::Value) -> Result<Self, CommandError> {
        // No migrations yet (version 1); the header check still refuses newer files.
        check_header(&doc, PREFAB_FORMAT, PREFAB_FORMAT_VERSION)?;
        let r: PrefabRepr =
            serde_json::from_value(doc).map_err(|e| CommandError::Scene(e.to_string()))?;
        Ok(Prefab {
            format: r.format,
            format_version: r.format_version,
            entities: r.entities,
            instances: r.instances,
        })
    }
}

impl Prefab {
    /// A current-version prefab.
    #[must_use]
    pub fn new(entities: Vec<SceneEntity>) -> Self {
        Self {
            format: PREFAB_FORMAT.to_owned(),
            format_version: PREFAB_FORMAT_VERSION,
            entities,
            instances: Vec::new(),
        }
    }

    /// Pretty JSON (current version) with a final newline: the exact file text.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default() + "\n"
    }

    /// Parse and validate.
    ///
    /// # Errors
    /// Not JSON, not a prefab, or a version this build does not read.
    pub fn from_json(text: &str) -> Result<Self, CommandError> {
        let raw: serde_json::Value =
            serde_json::from_str(text).map_err(|e| CommandError::Scene(e.to_string()))?;
        Prefab::try_from(raw)
    }
}

/// A placed prefab: what a scene (or an outer prefab) stores instead of the expanded
/// entities. See the module docs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceRecord {
    /// Id of the instance root (an ordinary entity id); members derive theirs from it.
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Project-relative prefab file.
    pub prefab: String,
    /// Placement: prefab space -> world (a `Transform` value; partial is fine).
    #[serde(default = "empty_map")]
    pub transform: Value,
    /// Changed fields, in prefab space.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<FieldOverride>,
    /// Components the instance has but the prefab entity does not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<AddedComponent>,
    /// Components of the prefab entity the instance removed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<RemovedComponent>,
    /// Prefab entities (keys) this instance deleted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_entities: Vec<u64>,
}

fn empty_map() -> Value {
    Value::Map(Map::new())
}

impl InstanceRecord {
    /// An instance without overrides.
    #[must_use]
    pub fn new(id: u64, name: Option<String>, prefab: &str, transform: &Transform) -> Self {
        Self {
            id,
            name,
            prefab: prefab.to_owned(),
            transform: transform.to_value(),
            overrides: Vec::new(),
            added: Vec::new(),
            removed: Vec::new(),
            removed_entities: Vec::new(),
        }
    }

    /// No overrides of any kind?
    #[must_use]
    pub fn is_pristine(&self) -> bool {
        self.overrides.is_empty()
            && self.added.is_empty()
            && self.removed.is_empty()
            && self.removed_entities.is_empty()
    }

    /// Overrides of one prefab entity (`entity` = its key), for the inspector.
    pub fn overrides_of(&self, entity: u64) -> impl Iterator<Item = &FieldOverride> {
        self.overrides.iter().filter(move |o| o.entity == entity)
    }
}

/// One overridden field: prefab entity key, component, field path (`""` = the whole
/// component) and the instance's value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldOverride {
    pub entity: u64,
    pub component: String,
    #[serde(default)]
    pub path: String,
    pub value: Value,
}

/// A component an instance entity has in addition to the prefab's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddedComponent {
    pub entity: u64,
    pub component: String,
    pub value: Value,
}

/// A prefab component an instance entity does not have.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemovedComponent {
    pub entity: u64,
    pub component: String,
}

// ---- ids -------------------------------------------------------------------------------

/// Ids at or above this are derived member ids (`instance << 32 | key`).
pub const DERIVED_ID_START: u64 = 1 << 32;
/// Instance ids must stay below this so derived ids stay below 2^53.
pub const MAX_INSTANCE_ID: u64 = 1 << 21;
/// Prefab entity ids (and nested record ids) must stay below this; keys at or above it
/// are nested keys.
pub const NESTED_KEY_BIT: u64 = 1 << 31;

/// The id of member `key` of instance `instance` (the root keeps `instance` itself).
#[must_use]
pub fn derived_id(instance: u64, key: u64) -> u64 {
    (instance << 32) | key
}

/// Key of member `inner` of the nested instance `record` inside a prefab: a 31-bit
/// FNV-1a hash of the chain with bit 31 set (so it never equals a plain prefab id).
/// Deterministic across runs and machines (unlike `std`'s randomly seeded hasher).
#[must_use]
pub fn nested_key(record: u64, inner: u64) -> u64 {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&record.to_le_bytes());
    bytes[8..].copy_from_slice(&inner.to_le_bytes());
    NESTED_KEY_BIT | (fnv1a(&bytes) & (NESTED_KEY_BIT - 1))
}

/// FNV-1a, 64 bit: a tiny, well-known, *stable* hash.
#[must_use]
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

// ---- transform math ----------------------------------------------------------------------
//
// Transforms here are translation + rotation + per-axis scale, composed like a parent and
// child: `compose(a, b)` = "b, given in a's space, expressed in a's parent space".
// `relative` is its exact inverse in the second argument and `placement_from` in the
// first, written out directly (no matrix inverse), so `relative(a, compose(a, b)) == b`
// up to rounding. Limitation: a non-uniformly scaled parent with a rotated child would
// need shear, which TRS cannot hold; the result is then an approximation (the same
// limitation as glTF node import).

fn div_or_zero(a: Vec3, b: Vec3) -> Vec3 {
    let d = |x: f32, y: f32| if y.abs() > 1e-12 { x / y } else { 0.0 };
    Vec3::new(d(a.x, b.x), d(a.y, b.y), d(a.z, b.z))
}

/// `b` (in `a`'s space) in `a`'s parent space.
#[must_use]
pub fn compose(a: &Transform, b: &Transform) -> Transform {
    Transform {
        translation: a.translation + a.rotation * (a.scale * b.translation),
        rotation: (a.rotation * b.rotation).normalize(),
        scale: a.scale * b.scale,
    }
}

/// The `b` with `compose(a, b) == c`.
#[must_use]
pub fn relative(a: &Transform, c: &Transform) -> Transform {
    let inv: Quat = a.rotation.inverse();
    Transform {
        translation: div_or_zero(inv * (c.translation - a.translation), a.scale),
        rotation: (inv * c.rotation).normalize(),
        scale: div_or_zero(c.scale, a.scale),
    }
}

/// The `p` with `compose(p, local) == world`.
#[must_use]
pub fn placement_from(world: &Transform, local: &Transform) -> Transform {
    let scale = div_or_zero(world.scale, local.scale);
    let rotation = (world.rotation * local.rotation.inverse()).normalize();
    Transform {
        translation: world.translation - rotation * (scale * local.translation),
        rotation,
        scale,
    }
}

pub(crate) fn transform_of(v: &Value) -> Result<Transform, CommandError> {
    Transform::from_value(v).map_err(|error| CommandError::InvalidValue {
        component: "Transform".into(),
        error,
    })
}

// ---- value diffs -------------------------------------------------------------------------

/// Tolerance of [`nearly_equal`]: Transforms go through `relative(compose(..))` round
/// trips, which change the last bits of an f32; those must not become overrides.
const EPSILON: f64 = 1e-4;

/// A value compared and overridden as a whole: anything but a struct, and structs whose
/// fields are all numbers (vectors, quaternions, colors). Overriding `rotation.x` alone
/// would let a later prefab edit produce a non-unit quaternion.
fn is_atomic(v: &Value) -> bool {
    match v {
        Value::Map(m) => {
            !m.is_empty()
                && m.iter()
                    .all(|(_, v)| matches!(v, Value::Int(_) | Value::Float(_)))
        }
        _ => true,
    }
}

/// Equal up to a small tolerance (relative for large numbers). A quaternion `q` equals
/// `-q` (the same rotation).
#[must_use]
pub fn nearly_equal(a: &Value, b: &Value) -> bool {
    fn num(a: f64, b: f64) -> bool {
        (a - b).abs() <= EPSILON * a.abs().max(b.abs()).max(1.0)
    }
    fn same(a: &Value, b: &Value, sign: f64) -> bool {
        match (a, b) {
            (Value::Map(x), Value::Map(y)) => {
                x.len() == y.len()
                    && x.iter()
                        .all(|(k, v)| y.get(k).is_some_and(|w| same(v, w, sign)))
            }
            (Value::List(x), Value::List(y)) => {
                x.len() == y.len() && x.iter().zip(y).all(|(v, w)| same(v, w, 1.0))
            }
            _ => match (a.as_f64(), b.as_f64()) {
                (Some(x), Some(y)) => num(x, y * sign),
                _ => a == b,
            },
        }
    }
    if same(a, b, 1.0) {
        return true;
    }
    let is_quat = |v: &Value| {
        v.as_map()
            .is_some_and(|m| m.len() == 4 && ["x", "y", "z", "w"].iter().all(|k| m.contains_key(k)))
    };
    is_quat(a) && is_quat(b) && same(a, b, -1.0)
}

/// The field paths where `current` differs from `expected`, with `current`'s values.
pub fn diff_values(expected: &Value, current: &Value, at: &str, out: &mut Vec<(String, Value)>) {
    match (expected, current) {
        (Value::Map(e), Value::Map(c)) if !is_atomic(expected) || !is_atomic(current) => {
            for (key, cv) in c.iter() {
                let p = join_path(at, key);
                match e.get(key) {
                    Some(ev) => diff_values(ev, cv, &p, out),
                    None => out.push((p, cv.clone())),
                }
            }
        }
        _ => {
            if !nearly_equal(expected, current) {
                out.push((at.to_owned(), current.clone()));
            }
        }
    }
}

fn join_path(at: &str, key: &str) -> String {
    if at.is_empty() {
        key.to_owned()
    } else {
        format!("{at}.{key}")
    }
}

/// Set the node at `p` (which must exist) to `v`. `false` if the path does not exist
/// (a stale override: the field is gone from the prefab).
pub fn set_value_path(root: &mut Value, p: &str, v: Value) -> bool {
    let Ok(segs) = path::parse_path(p) else {
        return false;
    };
    match path::value_at_mut(root, &segs) {
        Ok(slot) => {
            *slot = v;
            true
        }
        Err(_) => false,
    }
}

/// The node at `p`, if it exists.
#[must_use]
pub fn value_path(root: &Value, p: &str) -> Option<Value> {
    let segs = path::parse_path(p).ok()?;
    path::value_at(root, &segs).ok().cloned()
}

// ---- the library -------------------------------------------------------------------------

/// A prefab flattened: its own entities plus the members of nested instances, all in
/// this prefab's space. `members[0]` is the root.
#[derive(Debug, Clone, PartialEq)]
pub struct FlatPrefab {
    /// Key of the root (the first entity's id).
    pub root: u64,
    pub members: Vec<FlatMember>,
}

/// One entity of a [`FlatPrefab`].
#[derive(Debug, Clone, PartialEq)]
pub struct FlatMember {
    pub key: u64,
    pub name: Option<String>,
    /// Component values in prefab space (no bookkeeping components).
    pub components: Map,
    /// For members of a nested instance: (that record's id, the member's key inside the
    /// nested prefab). `None` for the prefab's own entities.
    pub origin: Option<(u64, u64)>,
}

impl FlatPrefab {
    #[must_use]
    pub fn member(&self, key: u64) -> Option<&FlatMember> {
        self.members.iter().find(|m| m.key == key)
    }

    /// The root's Transform (prefab space).
    ///
    /// # Errors
    /// If the root has no (valid) Transform.
    pub fn root_transform(&self, prefab: &str) -> Result<Transform, CommandError> {
        let t = self.members[0].components.get("Transform").ok_or_else(|| {
            CommandError::Scene(format!(
                "prefab {prefab}: its first entity (the root) has no Transform; the root \
                 places the whole prefab, so it needs one"
            ))
        })?;
        transform_of(t)
    }
}

/// World resource: the prefab documents this world uses, by project-relative path, and
/// where to read and write them.
///
/// Documents are loaded on first use and cached; hot reload ([`refresh_prefab`] with
/// [`PrefabSource::Disk`]) re-reads one. The cache also remembers a hash of each file's
/// text as last read or written by *us*, so a file-watcher event caused by our own save
/// is recognized and ignored (no reload loop).
#[derive(Debug, Clone, Default)]
pub struct PrefabLibrary {
    /// `None`: in memory only (tests, a world without a project).
    paths: Option<ScenePaths>,
    docs: BTreeMap<String, Prefab>,
    hashes: BTreeMap<String, u64>,
}

/// Normalize a prefab path (`./prefabs\x.prefab.json` -> `prefabs/x.prefab.json`) and
/// check its suffix.
///
/// # Errors
/// If the path does not end in [`PREFAB_SUFFIX`].
pub fn normalize_prefab_path(p: &str) -> Result<String, CommandError> {
    let mut s = p.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_owned();
    }
    if !s.ends_with(PREFAB_SUFFIX) || s.len() == PREFAB_SUFFIX.len() {
        return Err(CommandError::PathNotAllowed(format!(
            "{p:?}: prefab files end in {PREFAB_SUFFIX} (e.g. \"prefabs/pillar{PREFAB_SUFFIX}\")"
        )));
    }
    Ok(s)
}

/// `prefabs/pillar.prefab.json` -> `pillar`.
#[must_use]
pub fn prefab_stem(p: &str) -> String {
    let file = p.rsplit(['/', '\\']).next().unwrap_or(p);
    file.strip_suffix(PREFAB_SUFFIX).unwrap_or(file).to_owned()
}

impl PrefabLibrary {
    /// A library reading and writing files under `paths` (same allowlist as scenes).
    #[must_use]
    pub fn new(paths: ScenePaths) -> Self {
        Self {
            paths: Some(paths),
            ..Self::default()
        }
    }

    /// A library without files (tests; documents come from [`PrefabLibrary::insert`]).
    #[must_use]
    pub fn in_memory() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn paths(&self) -> Option<&ScenePaths> {
        self.paths.as_ref()
    }

    /// Give an in-memory library a folder to read prefab files from, keeping every cached
    /// document. Does nothing if it already has one. Why it exists: a world can end up
    /// with an in-memory library (e.g. [`with_library`] creates an empty one when the
    /// world has none), and then opening a scene that references `prefabs/x.prefab.json`
    /// fails with "not found" even though the file is right there.
    pub fn ensure_paths(&mut self, paths: ScenePaths) {
        if self.paths.is_none() {
            self.paths = Some(paths);
        }
    }

    /// Put a document in the cache without touching files.
    ///
    /// # Errors
    /// Bad path.
    pub fn insert(&mut self, p: &str, doc: Prefab) -> Result<(), CommandError> {
        let p = normalize_prefab_path(p)?;
        self.hashes
            .insert(p.clone(), fnv1a(doc.to_json().as_bytes()));
        self.docs.insert(p, doc);
        Ok(())
    }

    /// Drop a document from the cache (the next use reads the file again).
    pub fn forget(&mut self, p: &str) {
        if let Ok(p) = normalize_prefab_path(p) {
            self.docs.remove(&p);
            self.hashes.remove(&p);
        }
    }

    /// Is the document cached (loaded or inserted)?
    #[must_use]
    pub fn is_loaded(&self, p: &str) -> bool {
        normalize_prefab_path(p).is_ok_and(|p| self.docs.contains_key(&p))
    }

    /// The document, loading it on first use.
    ///
    /// # Errors
    /// Bad path, missing or invalid file.
    pub fn get(&mut self, p: &str) -> Result<&Prefab, CommandError> {
        let p = normalize_prefab_path(p)?;
        if !self.docs.contains_key(&p) {
            let (doc, hash) = self.read(&p)?;
            self.hashes.insert(p.clone(), hash);
            self.docs.insert(p.clone(), doc);
        }
        Ok(&self.docs[&p])
    }

    fn read(&self, p: &str) -> Result<(Prefab, u64), CommandError> {
        let Some(paths) = &self.paths else {
            return Err(CommandError::Scene(format!(
                "prefab {p:?} not found (this world has no prefab folder, only in-memory \
                 prefabs: {})",
                self.docs.keys().cloned().collect::<Vec<_>>().join(", ")
            )));
        };
        let file = paths.resolve(p, false)?;
        let text = std::fs::read_to_string(&file)
            .map_err(|e| CommandError::Scene(format!("prefab {p}: {e}")))?;
        let doc = Prefab::from_json(&text).map_err(|e| CommandError::Scene(format!("{p}: {e}")))?;
        Ok((doc, fnv1a(text.as_bytes())))
    }

    /// Write a document (file + cache). In-memory libraries only update the cache.
    ///
    /// # Errors
    /// Bad path or I/O.
    pub fn write(&mut self, p: &str, doc: &Prefab) -> Result<(), CommandError> {
        let p = normalize_prefab_path(p)?;
        let text = doc.to_json();
        if let Some(paths) = &self.paths {
            let file = paths.resolve(&p, true)?;
            std::fs::write(&file, &text)
                .map_err(|e| CommandError::Scene(format!("{}: {e}", file.display())))?;
        }
        self.hashes.insert(p.clone(), fnv1a(text.as_bytes()));
        self.docs.insert(p, doc.clone());
        Ok(())
    }

    /// Does the prefab exist (cached, or as a file)?
    #[must_use]
    pub fn exists(&self, p: &str) -> bool {
        let Ok(p) = normalize_prefab_path(p) else {
            return false;
        };
        self.docs.contains_key(&p)
            || self
                .paths
                .as_ref()
                .and_then(|paths| paths.resolve(&p, false).ok())
                .is_some_and(|f| f.is_file())
    }

    /// Re-read `p` from disk: `Ok(None)` if the text is what we last read or wrote (our
    /// own save echoing back through the file watcher), else the new document and the
    /// hash of its text (not cached yet: [`refresh_prefab`] swaps it in).
    ///
    /// # Errors
    /// Missing or invalid file.
    pub fn read_changed(&self, p: &str) -> Result<Option<(Prefab, u64)>, CommandError> {
        let p = normalize_prefab_path(p)?;
        let (doc, hash) = self.read(&p)?;
        Ok((self.hashes.get(&p) != Some(&hash)).then_some((doc, hash)))
    }

    /// Every cached prefab that nests `p`, directly or through another prefab.
    #[must_use]
    pub fn dependents(&self, p: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut frontier = vec![p.to_owned()];
        while let Some(target) = frontier.pop() {
            for (path, doc) in &self.docs {
                let nests = doc
                    .instances
                    .iter()
                    .any(|r| normalize_prefab_path(&r.prefab).is_ok_and(|rp| rp == target));
                if nests && out.insert(path.clone()) {
                    frontier.push(path.clone());
                }
            }
        }
        out
    }

    /// Prefab files on disk (`*.prefab.json` under the allowed folders) plus in-memory
    /// documents, project-relative, sorted.
    #[must_use]
    pub fn list(&self) -> Vec<String> {
        let mut out: BTreeSet<String> = self.docs.keys().cloned().collect();
        if let Some(paths) = &self.paths {
            for folder in paths.allowed() {
                collect_prefabs(paths.root(), &paths.root().join(folder), &mut out, 0);
            }
        }
        out.into_iter().collect()
    }

    /// The prefab with nested instances expanded (see [`FlatPrefab`]).
    ///
    /// # Errors
    /// Missing/invalid files, a root without Transform, bad ids, or a nesting cycle.
    ///
    /// Component values are normalized through `reg` (defaults filled in, `[x, y, z]`
    /// shorthands expanded), so overrides can address any field and diffs compare like
    /// with like. Components `reg` does not know are kept as written (spawning them
    /// reports the unknown type).
    pub fn flatten(&mut self, reg: &TypeRegistry, p: &str) -> Result<FlatPrefab, CommandError> {
        let mut stack = Vec::new();
        self.flatten_inner(reg, p, &mut stack)
    }

    fn flatten_inner(
        &mut self,
        reg: &TypeRegistry,
        p: &str,
        stack: &mut Vec<String>,
    ) -> Result<FlatPrefab, CommandError> {
        let p = normalize_prefab_path(p)?;
        if stack.contains(&p) {
            stack.push(p);
            return Err(CommandError::Scene(format!(
                "prefab cycle: {} (a prefab cannot contain itself, directly or through \
                 another prefab)",
                stack.join(" -> ")
            )));
        }
        let doc = self.get(&p)?.clone();
        let Some(root) = doc.entities.first() else {
            return Err(CommandError::Scene(format!(
                "prefab {p} has no entities (the first one is its root)"
            )));
        };
        let root_key = root.id;
        let mut members = Vec::new();
        for e in &doc.entities {
            members.push(FlatMember {
                key: e.id,
                name: e.name.clone(),
                components: normalize_components(reg, &strip_bookkeeping(&e.components)).map_err(
                    |err| CommandError::Scene(format!("prefab {p}, entity {}: {err}", e.id)),
                )?,
                origin: None,
            });
        }
        stack.push(p.clone());
        for record in &doc.instances {
            let inner = self.flatten_inner(reg, &record.prefab, stack)?;
            let prefix = record
                .name
                .clone()
                .unwrap_or_else(|| format!("#{}", record.id));
            members.extend(instantiate_members(record, &inner, &prefix)?);
        }
        stack.pop();
        // Keys must be unique (ids in the file, and nested hashes: a collision is
        // astronomically unlikely, but checked rather than assumed).
        let mut seen = BTreeSet::new();
        for m in &members {
            let plain = m.origin.is_none_or(|(rec, _)| m.key == rec);
            if m.key == 0 || (plain && m.key >= NESTED_KEY_BIT) {
                return Err(CommandError::Scene(format!(
                    "prefab {p}: entity/instance id {} must be between 1 and {}",
                    m.key,
                    NESTED_KEY_BIT - 1
                )));
            }
            if !seen.insert(m.key) {
                return Err(CommandError::Scene(format!(
                    "prefab {p}: two entities have the id/key {} (ids must be unique, \
                     nested instances included)",
                    m.key
                )));
            }
        }
        let flat = FlatPrefab {
            root: root_key,
            members,
        };
        flat.root_transform(&p)?;
        Ok(flat)
    }
}

fn collect_prefabs(root: &Path, dir: &Path, out: &mut BTreeSet<String>, depth: u32) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_prefabs(root, &p, out, depth + 1);
        } else if let Ok(rel) = p.strip_prefix(root) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            if rel.ends_with(PREFAB_SUFFIX) {
                out.insert(rel);
            }
        }
    }
}

/// Every component value in canonical form (see `ComponentRegistration::normalize`).
///
/// # Errors
/// A value that does not fit its type.
pub fn normalize_components(reg: &TypeRegistry, components: &Map) -> Result<Map, CommandError> {
    let mut out = Map::new();
    for (name, v) in components.iter() {
        let v = match reg.get(name) {
            Some(r) => r.normalize(v).map_err(|error| CommandError::InvalidValue {
                component: name.to_owned(),
                error,
            })?,
            None => v.clone(),
        };
        out.insert(name, v);
    }
    Ok(out)
}

fn strip_bookkeeping(components: &Map) -> Map {
    let mut out = Map::new();
    for (k, v) in components.iter().filter(|(k, _)| !BOOKKEEPING.contains(k)) {
        out.insert(k, v.clone());
    }
    out
}

/// The members of `record` (an instance of `flat`) in the record's container space:
/// overrides applied, Transforms placed, keys as the container sees them (the root keeps
/// `record.id`, others get [`nested_key`]), names prefixed with `prefix`.
fn instantiate_members(
    record: &InstanceRecord,
    flat: &FlatPrefab,
    prefix: &str,
) -> Result<Vec<FlatMember>, CommandError> {
    let placement = transform_of(&record.transform)?;
    let mut out = Vec::new();
    for m in &flat.members {
        let is_root = m.key == flat.root;
        if !is_root && record.removed_entities.contains(&m.key) {
            continue;
        }
        out.push(FlatMember {
            key: if is_root {
                record.id
            } else {
                nested_key(record.id, m.key)
            },
            name: member_name(Some(prefix), m, is_root),
            components: member_values(record, m, &placement)?,
            origin: Some((record.id, m.key)),
        });
    }
    Ok(out)
}

fn member_name(prefix: Option<&str>, m: &FlatMember, is_root: bool) -> Option<String> {
    let prefix = prefix?;
    if is_root {
        Some(prefix.to_owned())
    } else {
        Some(format!(
            "{prefix}/{}",
            m.name.clone().unwrap_or_else(|| format!("#{}", m.key))
        ))
    }
}

/// One member's components with the record's removals, additions and overrides applied
/// (in prefab space), then its Transform placed into the container space.
fn member_values(
    record: &InstanceRecord,
    m: &FlatMember,
    placement: &Transform,
) -> Result<Map, CommandError> {
    let mut comps = m.components.clone();
    for r in record.removed.iter().filter(|r| r.entity == m.key) {
        comps.remove(&r.component);
    }
    for a in record.added.iter().filter(|a| a.entity == m.key) {
        comps.insert(a.component.clone(), a.value.clone());
    }
    for o in record.overrides_of(m.key) {
        if let Some(c) = comps.get_mut(&o.component) {
            // A stale override (field gone from the prefab) is dropped silently.
            set_value_path(c, &o.path, o.value.clone());
        }
    }
    if let Some(t) = comps.get_mut("Transform") {
        let local = transform_of(t)?;
        *t = compose(placement, &local).to_value();
    }
    Ok(comps)
}

/// The entities of `record` expanded into a world: world-space values, derived ids and
/// names, bookkeeping components. Root first.
///
/// # Errors
/// An instance id out of range for derived ids, or a bad Transform.
pub fn expand_record(
    record: &InstanceRecord,
    flat: &FlatPrefab,
) -> Result<Vec<SceneEntity>, CommandError> {
    if record.id == 0 || record.id >= MAX_INSTANCE_ID {
        return Err(CommandError::Scene(format!(
            "instance id {} must be between 1 and {} (member ids are derived from it)",
            record.id,
            MAX_INSTANCE_ID - 1
        )));
    }
    let prefab = normalize_prefab_path(&record.prefab)?;
    let placement = transform_of(&record.transform)?;
    let mut out = Vec::new();
    for m in &flat.members {
        let is_root = m.key == flat.root;
        if !is_root && record.removed_entities.contains(&m.key) {
            continue;
        }
        let mut components = member_values(record, m, &placement)?;
        components.insert(
            "PrefabMember",
            PrefabMember {
                instance: record.id,
                local: m.key,
            }
            .to_value(),
        );
        if is_root {
            components.insert(
                "PrefabInstance",
                PrefabInstance {
                    prefab: prefab.clone(),
                }
                .to_value(),
            );
        }
        out.push(SceneEntity {
            id: if is_root {
                record.id
            } else {
                derived_id(record.id, m.key)
            },
            name: member_name(record.name.as_deref(), m, is_root),
            components,
        });
    }
    Ok(out)
}

/// Spawn commands for `record`'s expansion.
///
/// # Errors
/// See [`expand_record`] and [`PrefabLibrary::flatten`].
pub fn spawn_commands(
    reg: &TypeRegistry,
    lib: &mut PrefabLibrary,
    record: &InstanceRecord,
) -> Result<Vec<Command>, CommandError> {
    let flat = lib.flatten(reg, &record.prefab)?;
    Ok(expand_record(record, &flat)?
        .into_iter()
        .map(|e| Command::Spawn {
            name: e.name,
            id: Some(e.id),
            components: e.components,
        })
        .collect())
}

// ---- world side ----------------------------------------------------------------------------

/// Run `f` with the world's [`PrefabLibrary`] taken out of it (an empty in-memory one if
/// the world has none), then put it back. Why take it out: `f` needs `&mut World` (to
/// read and spawn entities) *and* `&mut PrefabLibrary` (to load files), and the library
/// lives inside the world, so both cannot be borrowed at once.
pub fn with_library<R>(
    world: &mut World,
    f: impl FnOnce(&mut World, &mut PrefabLibrary) -> R,
) -> R {
    let mut lib = world.remove_resource::<PrefabLibrary>().unwrap_or_default();
    let r = f(world, &mut lib);
    world.insert_resource(lib);
    r
}

/// Instance roots in the world: (entity, id, prefab path), in id order.
#[must_use]
pub fn instance_roots(world: &World) -> Vec<(Entity, u64, String)> {
    let mut v: Vec<(Entity, u64, String)> = world
        .query_ref::<(Entity, &EntityId, &PrefabInstance)>()
        .map(|(e, id, p)| (e, id.0, p.prefab.clone()))
        .collect();
    v.sort_by_key(|(_, id, _)| *id);
    v
}

/// The expanded entities of instance `instance` (root included), by member key.
#[must_use]
pub fn members_of(world: &World, instance: u64) -> BTreeMap<u64, Entity> {
    world
        .query_ref::<(Entity, &PrefabMember)>()
        .filter(|(_, m)| m.instance == instance)
        .map(|(e, m)| (m.local, e))
        .collect()
}

fn reflected_values(world: &World, reg: &TypeRegistry, e: Entity) -> Map {
    let mut out = Map::new();
    for (k, v) in reg.components_of(world, e).unwrap_or_default() {
        if !BOOKKEEPING.contains(&k.as_str()) {
            out.insert(k, v);
        }
    }
    out
}

/// The root entity and id of the instance `e` belongs to (`e` may be the root or any
/// member). `None` for plain entities and for members whose root is gone.
#[must_use]
pub fn instance_of(world: &World, e: Entity) -> Option<(Entity, u64)> {
    let m = world.get::<PrefabMember>(e)?;
    let root = find_by_id(world, m.instance)?;
    world.get::<PrefabInstance>(root)?;
    Some((root, m.instance))
}

/// The instance rooted at `root` as a record: placement, and every difference from the
/// prefab as overrides / added / removed components / removed entities. See the module
/// docs ("computed by diffing").
///
/// # Errors
/// `root` is not an instance root, its prefab cannot be loaded, or the root lost its
/// Transform.
pub fn collapse(
    world: &World,
    reg: &TypeRegistry,
    lib: &mut PrefabLibrary,
    root: Entity,
) -> Result<InstanceRecord, CommandError> {
    let id = id_of(world, root).unwrap_or_default();
    let prefab = world
        .get::<PrefabInstance>(root)
        .ok_or_else(|| {
            CommandError::InvalidCommand(format!("entity {id} is not a prefab instance root"))
        })?
        .prefab
        .clone();
    let flat = lib.flatten(reg, &prefab)?;
    let root_local = flat.root_transform(&prefab)?;
    let world_xf = world.get::<Transform>(root).copied().ok_or_else(|| {
        CommandError::InvalidCommand(format!(
            "instance {id} ({prefab}) has no Transform on its root any more; add one back \
             (revert_override) or unpack_prefab it"
        ))
    })?;
    let placement = placement_from(&world_xf, &root_local);
    let in_world = members_of(world, id);
    let mut record = InstanceRecord::new(id, name_of(world, root), &prefab, &placement);
    for m in &flat.members {
        let Some(&e) = in_world.get(&m.key) else {
            record.removed_entities.push(m.key);
            continue;
        };
        let current = reflected_values(world, reg, e);
        diff_member(
            &mut record,
            m,
            &m.components,
            current,
            &placement,
            m.key == flat.root,
        )?;
    }
    Ok(record)
}

/// Add the differences between `expected` (prefab space) and `current` (container
/// space, converted with `placement`) of member `m` to `record`.
fn diff_member(
    record: &mut InstanceRecord,
    m: &FlatMember,
    expected: &Map,
    mut current: Map,
    placement: &Transform,
    is_root: bool,
) -> Result<(), CommandError> {
    let mut expected = expected.clone();
    if is_root {
        // The root's Transform *is* the placement: never an override.
        current.remove("Transform");
        expected.remove("Transform");
    } else if let Some(t) = current.get_mut("Transform") {
        *t = relative(placement, &transform_of(t)?).to_value();
    }
    for (component, value) in current.iter() {
        match expected.get(component) {
            None => record.added.push(AddedComponent {
                entity: m.key,
                component: component.to_owned(),
                value: value.clone(),
            }),
            Some(ev) => {
                let mut diffs = Vec::new();
                diff_values(ev, value, "", &mut diffs);
                record
                    .overrides
                    .extend(diffs.into_iter().map(|(path, value)| FieldOverride {
                        entity: m.key,
                        component: component.to_owned(),
                        path,
                        value,
                    }));
            }
        }
    }
    for component in expected.keys().filter(|c| !current.contains_key(c)) {
        record.removed.push(RemovedComponent {
            entity: m.key,
            component: component.to_owned(),
        });
    }
    Ok(())
}

/// The expected (prefab) value of `component` on member `e` of an instance, placed into
/// world space for Transforms: what `revert_override` restores. `Ok(None)` if the
/// prefab entity has no such component (it was added by the instance).
///
/// # Errors
/// `e` is not an instance member, or its prefab cannot be loaded.
pub fn prefab_value(
    world: &World,
    reg: &TypeRegistry,
    lib: &mut PrefabLibrary,
    e: Entity,
    component: &str,
) -> Result<Option<Value>, CommandError> {
    let (root, _) = instance_of(world, e).ok_or_else(|| {
        CommandError::InvalidCommand(format!(
            "entity {} is not part of a prefab instance",
            id_of(world, e).unwrap_or_default()
        ))
    })?;
    let prefab = world
        .get::<PrefabInstance>(root)
        .expect("root")
        .prefab
        .clone();
    let key = world.get::<PrefabMember>(e).expect("member").local;
    let flat = lib.flatten(reg, &prefab)?;
    let Some(m) = flat.member(key) else {
        return Ok(None);
    };
    let Some(v) = m.components.get(component) else {
        return Ok(None);
    };
    if component == "Transform" {
        let root_xf = world.get::<Transform>(root).copied().unwrap_or_default();
        let placement = placement_from(&root_xf, &flat.root_transform(&prefab)?);
        return Ok(Some(compose(&placement, &transform_of(v)?).to_value()));
    }
    Ok(Some(v.clone()))
}

/// What [`refresh_prefab`] switches to.
#[derive(Debug, Clone)]
pub enum PrefabSource {
    /// This document; write it to the file too (`save_prefab`).
    Write(Prefab),
    /// Re-read the file (hot reload). Nothing happens if the text is what we last read
    /// or wrote.
    Disk,
}

/// The records of every instance of `p` or of a prefab nesting it, collapsed against the
/// library as it is now (before a change).
pub(crate) fn affected_records(
    world: &World,
    reg: &TypeRegistry,
    lib: &mut PrefabLibrary,
    p: &str,
) -> Result<Vec<InstanceRecord>, CommandError> {
    let mut affected = lib.dependents(p);
    affected.insert(p.to_owned());
    let mut records = Vec::new();
    for (root, _, prefab) in instance_roots(world) {
        if normalize_prefab_path(&prefab).is_ok_and(|n| affected.contains(&n)) {
            records.push(collapse(world, reg, lib, root)?);
        }
    }
    Ok(records)
}

/// Commands that rebuild the instances of `records` from the library as it is now:
/// despawn each root (its members follow), spawn the expansion.
pub(crate) fn rebuild_commands(
    reg: &TypeRegistry,
    lib: &mut PrefabLibrary,
    records: &[InstanceRecord],
) -> Result<Vec<Command>, CommandError> {
    let mut commands = Vec::new();
    for record in records {
        commands.push(Command::Despawn {
            entity: EntityRef::Id(record.id),
        });
        commands.extend(spawn_commands(reg, lib, record)?);
    }
    Ok(commands)
}

/// Switch prefab `p` to a new version (see [`PrefabSource`]) and rebuild every instance
/// of it, and of prefabs nesting it, keeping each instance's overrides. Not undoable by
/// itself (hot reload is an outside change; `save_prefab` wraps it with an inverse).
/// All-or-nothing: on failure the old document and instances stay.
///
/// Returns the change events, or `None` if nothing changed (a [`PrefabSource::Disk`]
/// echo of our own save).
///
/// # Errors
/// Bad path, unreadable file, or an instance that cannot be expanded with the new
/// version (a nesting cycle, a value that no longer fits its type, ...).
pub fn refresh_prefab(
    world: &mut World,
    p: &str,
    source: PrefabSource,
) -> Result<Option<Vec<ChangeEvent>>, CommandError> {
    let p = normalize_prefab_path(p)?;
    crate::exec::with_registry(world, |world, reg| {
        with_library(world, |world, lib| {
            let (new_doc, disk_hash) = match source {
                PrefabSource::Write(doc) => (doc, None),
                PrefabSource::Disk => match lib.read_changed(&p)? {
                    Some((doc, hash)) => (doc, Some(hash)),
                    None => return Ok(None),
                },
            };
            let records = affected_records(world, reg, lib, &p)?;
            let old_doc = lib.docs.insert(p.clone(), new_doc.clone());
            let result = rebuild_commands(reg, lib, &records)
                .and_then(|commands| crate::exec::run_batch(world, reg, &commands));
            let events = match result {
                Ok(events) => events,
                Err(e) => {
                    match old_doc {
                        Some(d) => lib.docs.insert(p.clone(), d),
                        None => lib.docs.remove(&p),
                    };
                    return Err(e);
                }
            };
            match disk_hash {
                Some(hash) => {
                    lib.hashes.insert(p.clone(), hash);
                }
                None => lib.write(&p, &new_doc)?,
            }
            Ok(Some(events))
        })
    })
}

// ---- creating and changing prefab documents ---------------------------------------------------

/// `doc` (the prefab of instance `record`, flattened as `flat`) with the instance's
/// differences applied: what `apply_overrides_to_prefab` writes. The prefab's own
/// entities get the instance's values; for members of nested prefabs the nested
/// record's overrides are rebuilt (in the nested prefab's space).
pub(crate) fn apply_record_to_doc(
    reg: &TypeRegistry,
    lib: &mut PrefabLibrary,
    doc: &Prefab,
    flat: &FlatPrefab,
    record: &InstanceRecord,
) -> Result<Prefab, CommandError> {
    let mut doc = doc.clone();
    // Full prefab-space values of every member as the instance has them.
    let mut wanted: HashMap<u64, Map> = HashMap::new();
    for m in &flat.members {
        if m.key != flat.root && record.removed_entities.contains(&m.key) {
            continue;
        }
        let mut values = member_values(record, m, &Transform::IDENTITY)?;
        if m.key == flat.root {
            // The root keeps its prefab Transform (placement is per instance).
            if let Some(t) = m.components.get("Transform") {
                values.insert("Transform", t.clone());
            }
        }
        wanted.insert(m.key, values);
    }
    doc.entities
        .retain(|e| e.id == flat.root || !record.removed_entities.contains(&e.id));
    for e in &mut doc.entities {
        if let Some(values) = wanted.get(&e.id) {
            e.components = values.clone();
        }
    }
    let mut new_records = Vec::new();
    for rec in &doc.instances {
        let Some(root_values) = wanted.get(&rec.id) else {
            continue; // the instance deleted the nested root: drop that nested instance
        };
        let inner = lib.flatten(reg, &rec.prefab)?;
        let inner_root = inner.root_transform(&rec.prefab)?;
        let root_xf = root_values
            .get("Transform")
            .map(transform_of)
            .transpose()?
            .unwrap_or(Transform::IDENTITY);
        let placement = placement_from(&root_xf, &inner_root);
        let mut new_rec = InstanceRecord::new(rec.id, rec.name.clone(), &rec.prefab, &placement);
        for im in &inner.members {
            let is_root = im.key == inner.root;
            let outer_key = if is_root {
                rec.id
            } else {
                nested_key(rec.id, im.key)
            };
            match wanted.get(&outer_key) {
                None => new_rec.removed_entities.push(im.key),
                Some(values) => diff_member(
                    &mut new_rec,
                    im,
                    &im.components,
                    values.clone(),
                    &placement,
                    is_root,
                )?,
            }
        }
        new_records.push(new_rec);
    }
    doc.instances = new_records;
    Ok(doc)
}

/// The first free name `stem_1`, `stem_2`, ... in `world`.
#[must_use]
pub fn unique_instance_name(world: &World, stem: &str) -> String {
    let used: BTreeSet<String> = world.query_ref::<&Name>().map(|n| n.0.clone()).collect();
    (1..)
        .map(|n| format!("{stem}_{n}"))
        .find(|n| !used.contains(n))
        .unwrap_or_else(|| stem.to_owned())
}
