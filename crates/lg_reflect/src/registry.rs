//! [`TypeRegistry`]: component *names* -> type-erased operations on a [`World`].
//!
//! The problem: an editor or LLM says `{"Transform": {...}}`. The world stores components
//! by Rust type (`world.insert::<Transform>(..)`), and generics need the type at compile
//! time. The registry bridges the two: when we `register::<Transform>()`, the compiler
//! generates copies of a few small generic functions *for `Transform`* (e.g.
//! `get_impl::<Transform>`), and we store plain function pointers to them under the name
//! `"Transform"`. Later, given only the string, we look up the pointers and call them.
//! This "table of function pointers per type" is called a *vtable* (it is what `dyn Trait`
//! does behind the scenes, too).
//!
//! The registry lives in the World as a resource (see [`ReflectWorldExt`]), so anything
//! holding a `&mut World` (a system, the command API, the server) can use it.

use std::any::TypeId;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use lg_ecs::{Component, Entity, World};

use crate::Reflect;
use crate::error::{ReflectError, suggestion_suffix};
use crate::path;
use crate::schema::Schema;
use crate::value::Value;

/// Everything the registry knows about one component type.
pub struct ComponentRegistration {
    name: String,
    type_id: TypeId,
    rust_name: &'static str,
    schema: Schema,
    // The vtable. Plain `fn` pointers (not closures): they capture nothing, are `Copy`,
    // `Send + Sync`, and cost one indirect call.
    get: fn(&World, Entity) -> Option<Value>,
    insert: fn(&mut World, Entity, &Value) -> Result<(), ReflectError>,
    patch: fn(&mut World, Entity, &Value) -> Result<(), ReflectError>,
    set_path: fn(&mut World, Entity, &str, Value) -> Result<Value, ReflectError>,
    remove: fn(&mut World, Entity) -> bool,
    contains: fn(&World, Entity) -> bool,
    normalize: fn(&Value) -> Result<Value, ReflectError>,
}

// The generic functions the vtable points to. One copy of each is compiled per registered
// `T` ("monomorphization").

fn get_impl<T: Reflect + Component>(world: &World, e: Entity) -> Option<Value> {
    world.get::<T>(e).map(T::to_value)
}

fn insert_impl<T: Reflect + Component>(
    world: &mut World,
    e: Entity,
    v: &Value,
) -> Result<(), ReflectError> {
    if !world.is_alive(e) {
        return Err(ReflectError::new("entity is not alive"));
    }
    // Build fully before touching the world: on error, nothing changed.
    let component = T::from_value(v)?;
    world.insert(e, component);
    Ok(())
}

fn patch_impl<T: Reflect + Component + Clone>(
    world: &mut World,
    e: Entity,
    v: &Value,
) -> Result<(), ReflectError> {
    let c = world
        .get_mut::<T>(e)
        .ok_or_else(|| ReflectError::new("entity does not have this component"))?;
    path::apply_checked(c, v)
}

fn set_path_impl<T: Reflect + Component + Clone>(
    world: &mut World,
    e: Entity,
    p: &str,
    v: Value,
) -> Result<Value, ReflectError> {
    let c = world
        .get_mut::<T>(e)
        .ok_or_else(|| ReflectError::new("entity does not have this component"))?;
    path::set_path(c, p, v)
}

fn remove_impl<T: Component>(world: &mut World, e: Entity) -> bool {
    world.remove::<T>(e).is_some()
}

fn contains_impl<T: Component>(world: &World, e: Entity) -> bool {
    world.contains::<T>(e)
}

fn normalize_impl<T: Reflect>(v: &Value) -> Result<Value, ReflectError> {
    T::from_value(v).map(|t| t.to_value())
}

impl ComponentRegistration {
    fn of<T: Reflect + Component + Clone>(name: String) -> Self {
        Self {
            name,
            type_id: TypeId::of::<T>(),
            rust_name: std::any::type_name::<T>(),
            schema: T::schema(),
            get: get_impl::<T>,
            insert: insert_impl::<T>,
            patch: patch_impl::<T>,
            set_path: set_path_impl::<T>,
            remove: remove_impl::<T>,
            contains: contains_impl::<T>,
            normalize: normalize_impl::<T>,
        }
    }

    /// The stable name used in commands and scene files (e.g. `Transform`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn type_id(&self) -> TypeId {
        self.type_id
    }

    /// Full Rust path, for debugging only (`lg_math::Transform`).
    #[must_use]
    pub fn rust_name(&self) -> &'static str {
        self.rust_name
    }

    #[must_use]
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// `value` in canonical form: built into the type (defaults filled in, shorthands like
    /// `[x, y, z]` expanded, ranges checked) and converted back. Two values that build the
    /// same component normalize to the same tree, so they can be compared field by field
    /// (prefab overrides do).
    ///
    /// # Errors
    /// If the value does not fit the type.
    pub fn normalize(&self, value: &Value) -> Result<Value, ReflectError> {
        (self.normalize)(value)
    }

    /// The entity's component as a value, `None` if dead or absent.
    #[must_use]
    pub fn get(&self, world: &World, e: Entity) -> Option<Value> {
        (self.get)(world, e)
    }

    /// Build the component from `value` and insert it (replacing any existing one).
    ///
    /// # Errors
    /// If the entity is dead or `value` does not fit the type.
    pub fn insert(&self, world: &mut World, e: Entity, value: &Value) -> Result<(), ReflectError> {
        (self.insert)(world, e, value)
    }

    /// Update the existing component from a partial value (all-or-nothing, read-only
    /// fields protected, skipped fields kept).
    ///
    /// # Errors
    /// If the component is absent or the patch does not fit.
    pub fn patch(&self, world: &mut World, e: Entity, value: &Value) -> Result<(), ReflectError> {
        (self.patch)(world, e, value)
    }

    /// Set one field by path; returns the old value there.
    ///
    /// # Errors
    /// If the component is absent, the path is wrong, or the value does not fit.
    pub fn set_path(
        &self,
        world: &mut World,
        e: Entity,
        path: &str,
        value: Value,
    ) -> Result<Value, ReflectError> {
        (self.set_path)(world, e, path, value)
    }

    /// Read one field by path.
    ///
    /// # Errors
    /// If the component is absent or the path is wrong.
    pub fn get_path(&self, world: &World, e: Entity, p: &str) -> Result<Value, ReflectError> {
        let root = self
            .get(world, e)
            .ok_or_else(|| ReflectError::new("entity does not have this component"))?;
        let segs = path::parse_path(p)?;
        path::value_at(&root, &segs).cloned()
    }

    /// Remove the component; `false` if it was not there.
    pub fn remove(&self, world: &mut World, e: Entity) -> bool {
        (self.remove)(world, e)
    }

    #[must_use]
    pub fn contains(&self, world: &World, e: Entity) -> bool {
        (self.contains)(world, e)
    }
}

// ---- resources ---------------------------------------------------------------------------
//
// Resources are the World's singletons (`world.insert_resource(MoveConfig { .. })`): one
// value per type, no entity. Tools want to tune them too ("raise gravity"), so they get
// the same treatment as components: a vtable of monomorphized functions, by name.

/// Everything the registry knows about one resource type.
pub struct ResourceRegistration {
    name: String,
    type_id: TypeId,
    rust_name: &'static str,
    schema: Schema,
    get: fn(&World) -> Option<Value>,
    patch: fn(&mut World, &Value) -> Result<(), ReflectError>,
    set_path: fn(&mut World, &str, Value) -> Result<Value, ReflectError>,
    insert: fn(&mut World, &Value) -> Result<(), ReflectError>,
    /// Saved in scene files (see [`TypeRegistry::register_scene_resource`]).
    in_scenes: bool,
}

fn res_insert_impl<T: Reflect + Component + Clone>(
    world: &mut World,
    v: &Value,
) -> Result<(), ReflectError> {
    world.insert_resource(T::from_value(v)?);
    Ok(())
}

fn res_get_impl<T: Reflect + Component>(world: &World) -> Option<Value> {
    world.resource::<T>().map(T::to_value)
}

fn res_patch_impl<T: Reflect + Component + Clone>(
    world: &mut World,
    v: &Value,
) -> Result<(), ReflectError> {
    let r = world
        .resource_mut::<T>()
        .ok_or_else(|| ReflectError::new("the resource is not present in this world"))?;
    path::apply_checked(r, v)
}

fn res_set_path_impl<T: Reflect + Component + Clone>(
    world: &mut World,
    p: &str,
    v: Value,
) -> Result<Value, ReflectError> {
    let r = world
        .resource_mut::<T>()
        .ok_or_else(|| ReflectError::new("the resource is not present in this world"))?;
    path::set_path(r, p, v)
}

impl ResourceRegistration {
    fn of<T: Reflect + Component + Clone>(name: String) -> Self {
        Self {
            name,
            type_id: TypeId::of::<T>(),
            rust_name: std::any::type_name::<T>(),
            schema: T::schema(),
            get: res_get_impl::<T>,
            patch: res_patch_impl::<T>,
            set_path: res_set_path_impl::<T>,
            insert: res_insert_impl::<T>,
            in_scenes: false,
        }
    }

    /// The stable name used in commands (e.g. `MoveConfig`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn type_id(&self) -> TypeId {
        self.type_id
    }

    /// Full Rust path, for debugging only.
    #[must_use]
    pub fn rust_name(&self) -> &'static str {
        self.rust_name
    }

    #[must_use]
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// The resource as a value; `None` if the world does not have it.
    #[must_use]
    pub fn get(&self, world: &World) -> Option<Value> {
        (self.get)(world)
    }

    /// Update from a partial value (all-or-nothing, read-only fields protected).
    ///
    /// # Errors
    /// If the resource is absent or the patch does not fit.
    pub fn patch(&self, world: &mut World, value: &Value) -> Result<(), ReflectError> {
        (self.patch)(world, value)
    }

    /// Set one field by path; returns the old value there.
    ///
    /// # Errors
    /// If the resource is absent, the path is wrong, or the value does not fit.
    pub fn set_path(
        &self,
        world: &mut World,
        path: &str,
        value: Value,
    ) -> Result<Value, ReflectError> {
        (self.set_path)(world, path, value)
    }

    /// Insert (or replace) the resource, built from `value` (types with
    /// `#[reflect(default)]` accept partial values).
    ///
    /// # Errors
    /// If the value does not fit the type.
    pub fn insert(&self, world: &mut World, value: &Value) -> Result<(), ReflectError> {
        (self.insert)(world, value)
    }

    /// Is this resource part of a scene (saved and loaded with scene files)?
    #[must_use]
    pub fn saved_in_scenes(&self) -> bool {
        self.in_scenes
    }

    /// Read one field by path.
    ///
    /// # Errors
    /// If the resource is absent or the path is wrong.
    pub fn get_path(&self, world: &World, p: &str) -> Result<Value, ReflectError> {
        let root = self
            .get(world)
            .ok_or_else(|| ReflectError::new("the resource is not present in this world"))?;
        let segs = path::parse_path(p)?;
        path::value_at(&root, &segs).cloned()
    }
}

/// Name <-> type table of reflected components. Cheap to clone (entries are `Arc`s), which
/// is how callers get it *out* of the World before mutating the World.
#[derive(Clone, Default)]
pub struct TypeRegistry {
    // BTreeMap: listing types gives a stable, alphabetical order (nice for LLM prompts
    // and diffs of the schema output).
    by_name: BTreeMap<String, Arc<ComponentRegistration>>,
    by_type: HashMap<TypeId, Arc<ComponentRegistration>>,
    /// Reflected resources, by name (a separate namespace from components).
    resources: BTreeMap<String, Arc<ResourceRegistration>>,
}

impl TypeRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `T` under its schema name (`T::schema().name`).
    ///
    /// # Panics
    /// If a *different* type is already registered under that name. Re-registering the
    /// same type is a no-op, so several plugins may register shared types.
    pub fn register<T: Reflect + Component + Clone>(&mut self) -> &mut Self {
        let name = T::schema().name;
        self.register_as::<T>(name)
    }

    /// Register `T` under an explicit name (to resolve a clash between two crates'
    /// `Health` types, say).
    ///
    /// # Panics
    /// See [`TypeRegistry::register`].
    pub fn register_as<T: Reflect + Component + Clone>(
        &mut self,
        name: impl Into<String>,
    ) -> &mut Self {
        let name = name.into();
        if let Some(existing) = self.by_name.get(&name) {
            assert!(
                existing.type_id == TypeId::of::<T>(),
                "component name `{name}` is already registered for {}; cannot register {} \
                 under the same name (use register_as)",
                existing.rust_name,
                std::any::type_name::<T>()
            );
            return self;
        }
        let reg = Arc::new(ComponentRegistration::of::<T>(name.clone()));
        self.by_type.insert(reg.type_id, reg.clone());
        self.by_name.insert(name, reg);
        self
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Arc<ComponentRegistration>> {
        self.by_name.get(name)
    }

    /// Like [`TypeRegistry::get`], with an error message listing the registered names and
    /// the closest match.
    ///
    /// # Errors
    /// If `name` is not registered.
    pub fn get_or_err(&self, name: &str) -> Result<&Arc<ComponentRegistration>, ReflectError> {
        self.by_name.get(name).ok_or_else(|| {
            ReflectError::new(format!(
                "unknown component type `{name}`{}; registered types: {}",
                suggestion_suffix(name, self.names()),
                self.names().collect::<Vec<_>>().join(", ")
            ))
        })
    }

    #[must_use]
    pub fn get_by_type_id(&self, id: TypeId) -> Option<&Arc<ComponentRegistration>> {
        self.by_type.get(&id)
    }

    /// Registered names, alphabetical.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.by_name.keys().map(String::as_str)
    }

    /// All registrations, alphabetical by name.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<ComponentRegistration>> {
        self.by_name.values()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    /// Register resource type `R` under its schema name, so `get_resource` /
    /// `set_resource` commands can read and tune it. Same rules as
    /// [`TypeRegistry::register`]: re-registering the same type is a no-op.
    ///
    /// # Panics
    /// If a *different* resource type is already registered under that name.
    pub fn register_resource<R: Reflect + Component + Clone>(&mut self) -> &mut Self {
        self.register_resource_impl::<R>(false)
    }

    /// Like [`TypeRegistry::register_resource`], and the resource is part of the *scene*:
    /// scene export writes it and scene import restores it (e.g. the sky and ambient
    /// light of a level). Tuning that belongs to the game rather than to one level (like
    /// movement settings) should use `register_resource`.
    ///
    /// # Panics
    /// If a *different* resource type is already registered under that name.
    pub fn register_scene_resource<R: Reflect + Component + Clone>(&mut self) -> &mut Self {
        self.register_resource_impl::<R>(true)
    }

    fn register_resource_impl<R: Reflect + Component + Clone>(
        &mut self,
        in_scenes: bool,
    ) -> &mut Self {
        let name = R::schema().name;
        if let Some(existing) = self.resources.get(&name) {
            assert!(
                existing.type_id == TypeId::of::<R>(),
                "resource name `{name}` is already registered for {}; cannot register {}",
                existing.rust_name,
                std::any::type_name::<R>()
            );
            return self;
        }
        let mut reg = ResourceRegistration::of::<R>(name.clone());
        reg.in_scenes = in_scenes;
        self.resources.insert(name, Arc::new(reg));
        self
    }

    #[must_use]
    pub fn resource(&self, name: &str) -> Option<&Arc<ResourceRegistration>> {
        self.resources.get(name)
    }

    /// Like [`TypeRegistry::resource`], with a helpful error.
    ///
    /// # Errors
    /// If `name` is not a registered resource.
    pub fn resource_or_err(&self, name: &str) -> Result<&Arc<ResourceRegistration>, ReflectError> {
        self.resources.get(name).ok_or_else(|| {
            let names = self.resources.keys().map(String::as_str);
            ReflectError::new(format!(
                "unknown resource type `{name}`{}; registered resources: {}",
                suggestion_suffix(name, names.clone()),
                if self.resources.is_empty() {
                    "(none)".to_owned()
                } else {
                    names.collect::<Vec<_>>().join(", ")
                }
            ))
        })
    }

    /// All registered resources, alphabetical by name.
    pub fn resources(&self) -> impl Iterator<Item = &Arc<ResourceRegistration>> {
        self.resources.values()
    }

    /// The reflected components `e` has, as `(name, value)` in alphabetical order.
    /// `None` if `e` is dead.
    #[must_use]
    pub fn components_of(&self, world: &World, e: Entity) -> Option<Vec<(String, Value)>> {
        let infos = world.component_infos_of(e)?;
        let mut out: Vec<(String, Value)> = infos
            .filter_map(|info| self.by_type.get(&info.type_id()))
            .filter_map(|reg| Some((reg.name.clone(), reg.get(world, e)?)))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Some(out)
    }

    /// Rust type names of `e`'s components that are *not* registered (they cannot be
    /// shown, saved or recreated through reflection). Empty if dead.
    #[must_use]
    pub fn unreflected_of(&self, world: &World, e: Entity) -> Vec<&'static str> {
        world
            .component_infos_of(e)
            .map(|infos| {
                infos
                    .filter(|info| !self.by_type.contains_key(&info.type_id()))
                    .map(lg_ecs::ComponentInfo::name)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Reflection helpers on [`World`]. An extension trait (a trait we implement for a type
/// from another crate) lets us write `world.registry()` without lg_ecs knowing anything
/// about reflection: the ECS stays a pure storage layer.
pub trait ReflectWorldExt {
    /// The registry resource, if one was inserted.
    fn registry(&self) -> Option<&TypeRegistry>;
    /// The registry resource, inserting an empty one if missing.
    fn registry_mut(&mut self) -> &mut TypeRegistry;
    /// Shorthand for `world.registry_mut().register::<T>()`.
    fn register_component<T: Reflect + Component + Clone>(&mut self);
    /// Read a component by name.
    ///
    /// # Errors
    /// If the type is unknown, the entity dead, or the component absent.
    fn reflect_get(&self, e: Entity, component: &str) -> Result<Value, ReflectError>;
    /// Insert (or replace) a component by name.
    ///
    /// # Errors
    /// If the type is unknown, the entity dead, or the value does not fit.
    fn reflect_insert(
        &mut self,
        e: Entity,
        component: &str,
        value: &Value,
    ) -> Result<(), ReflectError>;
}

impl ReflectWorldExt for World {
    fn registry(&self) -> Option<&TypeRegistry> {
        self.resource::<TypeRegistry>()
    }

    fn registry_mut(&mut self) -> &mut TypeRegistry {
        if self.resource::<TypeRegistry>().is_none() {
            self.insert_resource(TypeRegistry::new());
        }
        self.resource_mut::<TypeRegistry>().expect("just inserted")
    }

    fn register_component<T: Reflect + Component + Clone>(&mut self) {
        self.registry_mut().register::<T>();
    }

    fn reflect_get(&self, e: Entity, component: &str) -> Result<Value, ReflectError> {
        let reg = self
            .registry()
            .ok_or_else(|| ReflectError::new("no TypeRegistry resource in the world"))?
            .get_or_err(component)?;
        reg.get(self, e).ok_or_else(|| {
            ReflectError::new(format!("entity has no `{component}` (or is not alive)"))
        })
    }

    fn reflect_insert(
        &mut self,
        e: Entity,
        component: &str,
        value: &Value,
    ) -> Result<(), ReflectError> {
        // Clone the `Arc` out first: we cannot keep borrowing the registry (part of the
        // World) while handing `&mut World` to the insert function.
        let reg = self
            .registry()
            .ok_or_else(|| ReflectError::new("no TypeRegistry resource in the world"))?
            .get_or_err(component)?
            .clone();
        reg.insert(self, e, value)
    }
}
