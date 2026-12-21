//! Executing commands against a [`World`].
//!
//! The key idea for undo: every mutation, while it runs, *computes its own inverse*: the
//! command that would put things back. `SetField(x = 5)` on a field that was 3 records
//! `SetField(x = 3)`; `Despawn` records a `Spawn` with the same id, name and component
//! values. Because the inverse is itself an ordinary [`Command`], undo is "execute the
//! inverse", and executing *that* yields the redo command for free. No snapshots of the
//! whole world, no special undo code per feature.
//!
//! Inverses always address entities by [`EntityId`](crate::EntityId), never by name or
//! `lg_ecs::Entity`: the id survives a despawn/respawn round trip, the others don't.

use std::any::TypeId;

use lg_ecs::{Entity, World};
use lg_reflect::{
    ComponentRegistration, Map, Reflect, ReflectWorldExt, TypeRegistry, Value, path,
    suggestion_suffix,
};

use crate::command::{
    Command, CompareOp, ComponentTypeInfo, EntityFilter, EntityInfo, EntityRef, MemberInfo,
    Outcome, PrefabInfo, ResourceInfo, Response,
};
use crate::error::CommandError;
use crate::event::ChangeEvent;
use crate::identity::{
    EntityId, Name, all_names, ensure_ids, find_by_id, find_by_name, id_of, name_of, take_id,
};
use crate::prefab::{self, InstanceRecord, PrefabInstance, PrefabMember, PrefabSource};
use crate::scene::{Scene, SceneEntity};

/// What running one command produced.
pub(crate) struct Applied {
    pub response: Response,
    /// The command that undoes this one; `None` for queries.
    pub inverse: Option<Command>,
    pub events: Vec<ChangeEvent>,
}

impl Applied {
    fn query(response: Response) -> Self {
        Self {
            response,
            inverse: None,
            events: Vec::new(),
        }
    }
}

/// Run one command without undo history (`undo`/`redo` are rejected). Returns the
/// response; use [`execute_with_events`] to also get the change events, or
/// [`History`](crate::History) for undo/redo.
///
/// # Errors
/// If the command is invalid; the world is then unchanged.
pub fn execute(world: &mut World, cmd: &Command) -> Result<Response, CommandError> {
    apply(world, cmd).map(|a| a.response)
}

/// Like [`execute`], also returning what changed.
///
/// # Errors
/// See [`execute`].
pub fn execute_with_events(world: &mut World, cmd: &Command) -> Result<Outcome, CommandError> {
    apply(world, cmd).map(|a| Outcome {
        response: a.response,
        events: a.events,
    })
}

pub(crate) fn apply(world: &mut World, cmd: &Command) -> Result<Applied, CommandError> {
    with_registry(world, |world, reg| apply_inner(world, reg, cmd))
}

/// Prepare `world` for commands and run `f` with a copy of its registry: entities
/// spawned by game code get their stable id on first contact, and the prefab
/// bookkeeping components are registered (so no app has to remember to).
pub(crate) fn with_registry<R>(
    world: &mut World,
    f: impl FnOnce(&mut World, &TypeRegistry) -> Result<R, CommandError>,
) -> Result<R, CommandError> {
    ensure_ids(world);
    if let Some(reg) = world.resource_mut::<TypeRegistry>() {
        prefab::register_types(reg);
    }
    // A cheap clone (`Arc`s inside): we need the registry *and* `&mut World` at once,
    // and the registry lives inside the world.
    let registry = world.registry().cloned().ok_or(CommandError::NoRegistry)?;
    f(world, &registry)
}

/// Run commands as one all-or-nothing batch; return the events.
pub(crate) fn run_batch(
    world: &mut World,
    reg: &TypeRegistry,
    commands: &[Command],
) -> Result<Vec<ChangeEvent>, CommandError> {
    batch(world, reg, commands).map(|a| a.events)
}

fn apply_inner(
    world: &mut World,
    reg: &TypeRegistry,
    cmd: &Command,
) -> Result<Applied, CommandError> {
    match cmd {
        Command::Spawn {
            name,
            id,
            components,
        } => spawn(world, reg, name.as_deref(), *id, components),
        Command::Despawn { entity } => despawn(world, reg, entity),
        Command::Rename { entity, name } => rename(world, entity, name.as_deref()),
        Command::AddComponent {
            entity,
            component,
            value,
        } => add_component(world, reg, entity, component, value),
        Command::SetComponent {
            entity,
            component,
            value,
        } => set_component(world, reg, entity, component, value),
        Command::SetField {
            entity,
            component,
            path,
            value,
        } => set_field(world, reg, entity, component, path, value),
        Command::RemoveComponent { entity, component } => {
            remove_component(world, reg, entity, component)
        }
        Command::Batch { commands } => batch(world, reg, commands),
        Command::ImportScene { scene, keep_ids } => {
            scene.validate()?;
            // A scene resource the world does not have yet is inserted with its default
            // first, so the `set_resource` below can apply (and undo) the saved value.
            // Not undone itself: a default resource present is the same as an absent one
            // to everything that reads it with a fallback (the renderer does).
            for name in scene.resources.keys() {
                let r = resource_reg(reg, name)?;
                if r.get(world).is_none() {
                    r.insert(world, &Value::Map(Map::new()))
                        .map_err(|error| invalid(name, error))?;
                }
            }
            // Remember the scene's mesh libraries (merged with any already listed), so a
            // later save writes them back. Not undone either: the list only says which
            // files provide meshes; the app decides what to upload.
            if !scene.mesh_libraries.is_empty() {
                let mut list = world
                    .resource::<crate::scene::MeshLibraries>()
                    .cloned()
                    .unwrap_or_default();
                for path in &scene.mesh_libraries {
                    if !list.0.contains(path) {
                        list.0.push(path.clone());
                    }
                }
                world.insert_resource(list);
            }
            let mut commands = scene.to_spawn_commands(*keep_ids);
            // Prefab instances: expanded into spawns (ids derived from the instance id).
            let mut records = scene.instances.clone();
            if !*keep_ids {
                for r in &mut records {
                    r.id = take_id(world, None).0;
                }
            }
            let spawns = prefab::with_library(world, |_, lib| {
                records
                    .iter()
                    .map(|r| prefab::spawn_commands(reg, lib, r))
                    .collect::<Result<Vec<_>, _>>()
            })?;
            commands.extend(spawns.into_iter().flatten());
            batch(world, reg, &commands)
        }
        Command::SetResource {
            resource,
            path,
            value,
        } => set_resource(world, reg, resource, path, value),
        Command::Duplicate { entities, offset } => duplicate(world, reg, entities, offset.as_ref()),
        Command::TransformEntities {
            entities,
            translate,
            rotate,
            scale,
            pivot,
        } => transform_entities(
            world,
            reg,
            entities,
            [translate.as_ref(), rotate.as_ref(), scale.as_ref()],
            *pivot,
        ),
        Command::Undo | Command::Redo => Err(CommandError::NeedsHistory),
        Command::ListEntities {
            filter,
            include_values,
        } => {
            let entities = list(world, reg, filter, *include_values)?;
            Ok(Applied::query(Response::Entities {
                count: entities.len(),
                entities,
            }))
        }
        Command::GetEntity { entity } => {
            let (e, id) = resolve(world, entity)?;
            Ok(Applied::query(Response::Entity {
                entity: entity_info(world, reg, e, id, true),
            }))
        }
        Command::GetField {
            entity,
            component,
            path,
        } => {
            let (e, _) = resolve(world, entity)?;
            let r = component_reg(reg, component)?;
            require_component(world, reg, &r, e)?;
            let value = r
                .get_path(world, e, path)
                .map_err(|error| invalid(component, error))?;
            Ok(Applied::query(Response::Value { value }))
        }
        Command::ListComponentTypes => Ok(Applied::query(Response::ComponentTypes {
            types: reg
                .iter()
                .map(|r| ComponentTypeInfo {
                    name: r.name().to_owned(),
                    docs: r.schema().docs.clone(),
                    schema: r.schema().to_json_schema(),
                })
                .collect(),
        })),
        Command::DescribeType { component, path } => {
            let r = component_reg(reg, component)?;
            let (schema, field) =
                path::schema_at(r.schema(), path).map_err(|error| invalid(component, error))?;
            let schema = match field {
                Some(f) => f.to_json_schema(),
                None => schema.to_json_schema(),
            };
            Ok(Applied::query(Response::Type {
                component: component.clone(),
                path: path.clone(),
                schema,
            }))
        }
        Command::ExportScene { filter } => {
            let (entities, instances) = export_entities(world, reg, filter)?;
            let mut scene = Scene::new(entities);
            scene.instances = instances;
            // A filtered export is a selection of entities (copy/paste, prefabs): it
            // must not carry, and on import overwrite, the level's sky.
            if *filter == EntityFilter::default() {
                for r in reg.resources().filter(|r| r.saved_in_scenes()) {
                    if let Some(value) = r.get(world) {
                        scene.resources.insert(r.name(), value);
                    }
                }
                if let Some(libraries) = world.resource::<crate::scene::MeshLibraries>() {
                    scene.mesh_libraries.clone_from(&libraries.0);
                }
            }
            Ok(Applied::query(Response::Scene { scene }))
        }
        Command::ListResources => Ok(Applied::query(Response::Resources {
            resources: reg
                .resources()
                .map(|r| ResourceInfo {
                    name: r.name().to_owned(),
                    docs: r.schema().docs.clone(),
                    present: r.get(world).is_some(),
                    schema: r.schema().to_json_schema(),
                })
                .collect(),
        })),
        Command::InstantiatePrefab {
            prefab,
            name,
            id,
            transform,
        } => instantiate(world, reg, prefab, name.clone(), *id, transform.as_ref()),
        Command::CreatePrefabFromEntities {
            entities,
            path,
            name,
        } => create_prefab(world, reg, entities, path, name.clone()),
        Command::ApplyOverridesToPrefab { entity } => apply_to_prefab(world, reg, entity),
        Command::RevertOverride {
            entity,
            component,
            path,
        } => revert_override(world, reg, entity, component.as_deref(), path),
        Command::UnpackPrefab { entity } => unpack(world, reg, entity),
        Command::SavePrefab { path, prefab } => save_prefab(world, path, prefab),
        Command::GetPrefab { path } => {
            let path = prefab::normalize_prefab_path(path)?;
            let doc = prefab::with_library(world, |_, lib| lib.get(&path).cloned())?;
            Ok(Applied::query(Response::Prefab { path, prefab: doc }))
        }
        Command::GetInstance { entity } => {
            let (e, _) = resolve(world, entity)?;
            let (root, id) = require_instance(world, e)?;
            let record = prefab::with_library(world, |w, lib| prefab::collapse(w, reg, lib, root))?;
            let members = prefab::members_of(world, id)
                .into_iter()
                .map(|(key, e)| MemberInfo {
                    id: id_of(world, e).unwrap_or_default(),
                    name: name_of(world, e),
                    key,
                })
                .collect();
            Ok(Applied::query(Response::Instance {
                instance: record,
                members,
            }))
        }
        Command::ListPrefabs => {
            let roots = prefab::instance_roots(world);
            let paths = prefab::with_library(world, |_, lib| lib.list());
            let prefabs = paths
                .into_iter()
                .map(|path| PrefabInfo {
                    instances: roots.iter().filter(|(_, _, p)| *p == path).count(),
                    path,
                })
                .collect();
            Ok(Applied::query(Response::Prefabs { prefabs }))
        }
        Command::GetResource { resource, path } => {
            let r = resource_reg(reg, resource)?;
            if r.get(world).is_none() {
                return Err(CommandError::ResourceMissing {
                    resource: resource.clone(),
                });
            }
            let value = r
                .get_path(world, path)
                .map_err(|error| invalid(resource, error))?;
            Ok(Applied::query(Response::Value { value }))
        }
    }
}

fn resource_reg(
    reg: &TypeRegistry,
    name: &str,
) -> Result<std::sync::Arc<lg_reflect::ResourceRegistration>, CommandError> {
    reg.resource_or_err(name)
        .cloned()
        .map_err(CommandError::UnknownResource)
}

/// Like `set_component` / `set_field`, for a resource. The inverse is the same command
/// with the old value (the whole old resource when no path was given: applied as a
/// patch, it restores every reflected field).
fn set_resource(
    world: &mut World,
    reg: &TypeRegistry,
    resource: &str,
    path: &str,
    value: &Value,
) -> Result<Applied, CommandError> {
    let r = resource_reg(reg, resource)?;
    let Some(full_old) = r.get(world) else {
        return Err(CommandError::ResourceMissing {
            resource: resource.to_owned(),
        });
    };
    let old = if path.trim().is_empty() {
        r.patch(world, value)
            .map_err(|error| invalid(resource, error))?;
        full_old
    } else {
        r.set_path(world, path, value.clone())
            .map_err(|error| invalid(resource, error))?
    };
    Ok(Applied {
        response: Response::Done,
        inverse: Some(Command::SetResource {
            resource: resource.to_owned(),
            path: path.to_owned(),
            value: old,
        }),
        events: vec![ChangeEvent::ResourceChanged {
            resource: resource.to_owned(),
        }],
    })
}

// ---- helpers ---------------------------------------------------------------------------

/// Find the entity a command refers to.
fn resolve(world: &World, r: &EntityRef) -> Result<(Entity, u64), CommandError> {
    match r {
        EntityRef::Id(id) => {
            find_by_id(world, *id)
                .map(|e| (e, *id))
                .ok_or_else(|| CommandError::EntityNotFound {
                    entity: format!("with id {id}"),
                    hint: String::new(),
                })
        }
        EntityRef::Name(name) => {
            let found = find_by_name(world, name);
            match found.as_slice() {
                [e] => Ok((*e, id_of(world, *e).expect("ensure_ids ran"))),
                [] => {
                    let names = all_names(world);
                    let hint = suggestion_suffix(name, names.iter().map(String::as_str));
                    let hint = if hint.is_empty() && !names.is_empty() && names.len() <= 20 {
                        format!(" (named entities: {})", names.join(", "))
                    } else {
                        hint
                    };
                    Err(CommandError::EntityNotFound {
                        entity: format!("named {name:?}"),
                        hint,
                    })
                }
                many => Err(CommandError::AmbiguousName {
                    name: name.clone(),
                    ids: many.iter().filter_map(|e| id_of(world, *e)).collect(),
                }),
            }
        }
    }
}

/// "3" or `3 ("Crate")`, for messages.
fn describe(world: &World, e: Entity) -> String {
    let id = id_of(world, e).unwrap_or_default();
    match name_of(world, e) {
        Some(n) => format!("{id} ({n:?})"),
        None => id.to_string(),
    }
}

fn component_reg(
    reg: &TypeRegistry,
    name: &str,
) -> Result<std::sync::Arc<ComponentRegistration>, CommandError> {
    reg.get_or_err(name)
        .cloned()
        .map_err(CommandError::UnknownComponent)
}

fn invalid(component: &str, error: lg_reflect::ReflectError) -> CommandError {
    CommandError::InvalidValue {
        component: component.to_owned(),
        error,
    }
}

fn component_names(world: &World, reg: &TypeRegistry, e: Entity) -> Vec<String> {
    reg.components_of(world, e)
        .unwrap_or_default()
        .into_iter()
        .map(|(n, _)| n)
        .collect()
}

fn require_component(
    world: &World,
    reg: &TypeRegistry,
    r: &ComponentRegistration,
    e: Entity,
) -> Result<(), CommandError> {
    if r.contains(world, e) {
        Ok(())
    } else {
        Err(CommandError::MissingComponent {
            entity: describe(world, e),
            component: r.name().to_owned(),
            has: component_names(world, reg, e),
        })
    }
}

/// Non-reflected components except our own identity components (which the command
/// layer handles itself).
fn unreflected(world: &World, reg: &TypeRegistry, e: Entity) -> Vec<String> {
    let identity = [TypeId::of::<EntityId>(), TypeId::of::<Name>()];
    world
        .component_infos_of(e)
        .map(|infos| {
            infos
                .filter(|i| !identity.contains(&i.type_id()))
                .filter(|i| reg.get_by_type_id(i.type_id()).is_none())
                .map(|i| i.name().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn component_values(world: &World, reg: &TypeRegistry, e: Entity) -> Map {
    reg.components_of(world, e)
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn entity_info(
    world: &World,
    reg: &TypeRegistry,
    e: Entity,
    id: u64,
    include_values: bool,
) -> EntityInfo {
    EntityInfo {
        id,
        name: name_of(world, e),
        components: component_names(world, reg, e),
        values: include_values.then(|| component_values(world, reg, e)),
        unreflected: unreflected(world, reg, e),
    }
}

// ---- mutations ---------------------------------------------------------------------------

fn spawn(
    world: &mut World,
    reg: &TypeRegistry,
    name: Option<&str>,
    id: Option<u64>,
    components: &Map,
) -> Result<Applied, CommandError> {
    // (No `if let .. && ..` chains: they need Rust 1.88, our MSRV is 1.87.)
    if let Some(id) = id.filter(|id| find_by_id(world, *id).is_some()) {
        return Err(CommandError::IdTaken { id });
    }
    if let Some(name) = name {
        check_name_free(world, name, None)?;
    }
    // Look every type up before touching the world.
    let regs = components
        .iter()
        .map(|(cname, value)| Ok((component_reg(reg, cname)?, value)))
        .collect::<Result<Vec<_>, CommandError>>()?;

    let e = world.spawn(());
    for (r, value) in regs {
        if let Err(error) = r.insert(world, e, value) {
            // All-or-nothing: drop the half-built entity.
            world.despawn(e);
            return Err(invalid(r.name(), error));
        }
    }
    let eid = take_id(world, id);
    world.insert(e, eid);
    if let Some(name) = name {
        world.insert(e, Name(name.to_owned()));
    }
    Ok(Applied {
        response: Response::Spawned {
            id: eid.0,
            name: name.map(str::to_owned),
        },
        inverse: Some(Command::Despawn {
            entity: EntityRef::Id(eid.0),
        }),
        events: vec![ChangeEvent::EntitySpawned { id: eid.0 }],
    })
}

fn check_name_free(world: &World, name: &str, except: Option<Entity>) -> Result<(), CommandError> {
    if name.trim().is_empty() {
        return Err(CommandError::InvalidCommand(
            "a name must not be empty (use null to remove a name)".to_owned(),
        ));
    }
    match find_by_name(world, name)
        .into_iter()
        .find(|e| Some(*e) != except)
    {
        Some(other) => Err(CommandError::NameTaken {
            name: name.to_owned(),
            id: id_of(world, other).unwrap_or_default(),
        }),
        None => Ok(()),
    }
}

fn despawn(world: &mut World, reg: &TypeRegistry, r: &EntityRef) -> Result<Applied, CommandError> {
    let (e, id) = resolve(world, r)?;
    // Deleting a prefab instance's root deletes the whole instance: its other entities
    // first (they are meaningless without the root, which holds the placement).
    let mut extra: Vec<Entity> = Vec::new();
    if world.contains::<PrefabInstance>(e) {
        extra = prefab::members_of(world, id)
            .into_values()
            .filter(|m| *m != e)
            .collect();
    }
    let name = name_of(world, e);
    let components = component_values(world, reg, e);
    let lost_components = unreflected(world, reg, e);
    let mut restore = vec![Command::Spawn {
        name,
        id: Some(id),
        components,
    }];
    let mut events = Vec::new();
    for m in extra {
        let mid = id_of(world, m).unwrap_or_default();
        restore.push(Command::Spawn {
            name: name_of(world, m),
            id: Some(mid),
            components: component_values(world, reg, m),
        });
        world.despawn(m);
        events.push(ChangeEvent::EntityDespawned { id: mid });
    }
    world.despawn(e);
    events.push(ChangeEvent::EntityDespawned { id });
    let inverse = if restore.len() == 1 {
        restore.pop().expect("one")
    } else {
        Command::Batch { commands: restore }
    };
    Ok(Applied {
        response: Response::Despawned {
            id,
            lost_components,
        },
        inverse: Some(inverse),
        events,
    })
}

fn rename(world: &mut World, r: &EntityRef, name: Option<&str>) -> Result<Applied, CommandError> {
    let (e, id) = resolve(world, r)?;
    if let Some(name) = name {
        check_name_free(world, name, Some(e))?;
    }
    let old = name_of(world, e);
    // An instance root's members are named `<root>/<entity>`: rename them along.
    let mut members = Vec::new();
    if let (Some(o), Some(n), true) = (&old, name, world.contains::<PrefabInstance>(e)) {
        let prefix = format!("{o}/");
        for m in prefix_members(world, id, &prefix) {
            let mname = name_of(world, m).unwrap_or_default();
            let new_name = format!("{n}/{}", &mname[prefix.len()..]);
            check_name_free(world, &new_name, Some(m))?;
            members.push((m, new_name));
        }
    }
    match name {
        Some(n) => {
            world.insert(e, Name(n.to_owned()));
        }
        None => {
            world.remove::<Name>(e);
        }
    }
    let mut events = vec![ChangeEvent::EntityRenamed {
        id,
        name: name.map(str::to_owned),
    }];
    for (m, new_name) in members {
        events.push(ChangeEvent::EntityRenamed {
            id: id_of(world, m).unwrap_or_default(),
            name: Some(new_name.clone()),
        });
        world.insert(m, Name(new_name));
    }
    Ok(Applied {
        response: Response::Done,
        inverse: Some(Command::Rename {
            entity: EntityRef::Id(id),
            name: old,
        }),
        events,
    })
}

/// Members (not the root) of instance `id` whose name starts with `prefix`.
fn prefix_members(world: &World, id: u64, prefix: &str) -> Vec<Entity> {
    prefab::members_of(world, id)
        .into_values()
        .filter(|m| id_of(world, *m) != Some(id))
        .filter(|m| name_of(world, *m).is_some_and(|n| n.starts_with(prefix)))
        .collect()
}

/// If `e` is a prefab instance root, move its other entities rigidly along with its
/// Transform change `before` -> now (a one-level transform hierarchy limited to
/// instances; see `prefab`). Returns the change events.
fn carry_members(
    world: &mut World,
    e: Entity,
    id: u64,
    before: Option<lg_math::Transform>,
) -> Vec<ChangeEvent> {
    let (Some(before), Some(after)) = (before, world.get::<lg_math::Transform>(e).copied()) else {
        return Vec::new();
    };
    if before == after || !world.contains::<PrefabInstance>(e) {
        return Vec::new();
    }
    let mut events = Vec::new();
    for m in prefab::members_of(world, id)
        .into_values()
        .filter(|m| *m != e)
    {
        if let Some(t) = world.get_mut::<lg_math::Transform>(m) {
            *t = prefab::compose(&after, &prefab::relative(&before, t));
            events.push(ChangeEvent::ComponentChanged {
                id: id_of(world, m).unwrap_or_default(),
                component: "Transform".into(),
            });
        }
    }
    events
}

fn add_component(
    world: &mut World,
    reg: &TypeRegistry,
    r: &EntityRef,
    component: &str,
    value: &Value,
) -> Result<Applied, CommandError> {
    let (e, id) = resolve(world, r)?;
    let cr = component_reg(reg, component)?;
    if cr.contains(world, e) {
        return Err(CommandError::ComponentExists {
            entity: describe(world, e),
            component: component.to_owned(),
        });
    }
    cr.insert(world, e, value)
        .map_err(|error| invalid(component, error))?;
    Ok(Applied {
        response: Response::Done,
        inverse: Some(Command::RemoveComponent {
            entity: EntityRef::Id(id),
            component: component.to_owned(),
        }),
        events: vec![ChangeEvent::ComponentAdded {
            id,
            component: component.to_owned(),
        }],
    })
}

fn set_component(
    world: &mut World,
    reg: &TypeRegistry,
    r: &EntityRef,
    component: &str,
    value: &Value,
) -> Result<Applied, CommandError> {
    let (e, id) = resolve(world, r)?;
    let cr = component_reg(reg, component)?;
    require_component(world, reg, &cr, e)?;
    // The *full* old value: applied as a patch, it restores every reflected field.
    let old = cr.get(world, e).expect("checked above");
    let before = world.get::<lg_math::Transform>(e).copied();
    cr.patch(world, e, value)
        .map_err(|error| invalid(component, error))?;
    let mut events = vec![ChangeEvent::ComponentChanged {
        id,
        component: component.to_owned(),
    }];
    events.extend(carry_members(world, e, id, before));
    Ok(Applied {
        response: Response::Done,
        inverse: Some(Command::SetComponent {
            entity: EntityRef::Id(id),
            component: component.to_owned(),
            value: old,
        }),
        events,
    })
}

fn set_field(
    world: &mut World,
    reg: &TypeRegistry,
    r: &EntityRef,
    component: &str,
    path: &str,
    value: &Value,
) -> Result<Applied, CommandError> {
    let (e, id) = resolve(world, r)?;
    let cr = component_reg(reg, component)?;
    require_component(world, reg, &cr, e)?;
    let before = world.get::<lg_math::Transform>(e).copied();
    let old = cr
        .set_path(world, e, path, value.clone())
        .map_err(|error| invalid(component, error))?;
    let mut events = vec![ChangeEvent::ComponentChanged {
        id,
        component: component.to_owned(),
    }];
    events.extend(carry_members(world, e, id, before));
    Ok(Applied {
        response: Response::Done,
        inverse: Some(Command::SetField {
            entity: EntityRef::Id(id),
            component: component.to_owned(),
            path: path.to_owned(),
            value: old,
        }),
        events,
    })
}

fn remove_component(
    world: &mut World,
    reg: &TypeRegistry,
    r: &EntityRef,
    component: &str,
) -> Result<Applied, CommandError> {
    let (e, id) = resolve(world, r)?;
    let cr = component_reg(reg, component)?;
    require_component(world, reg, &cr, e)?;
    let old = cr.get(world, e).expect("checked above");
    cr.remove(world, e);
    Ok(Applied {
        response: Response::Done,
        inverse: Some(Command::AddComponent {
            entity: EntityRef::Id(id),
            component: component.to_owned(),
            value: old,
        }),
        events: vec![ChangeEvent::ComponentRemoved {
            id,
            component: component.to_owned(),
        }],
    })
}

/// Run `commands` in order; on the first failure, undo the ones already done (in reverse)
/// and report which one failed. The inverse of a batch is the batch of inverses, reversed.
fn batch(
    world: &mut World,
    reg: &TypeRegistry,
    commands: &[Command],
) -> Result<Applied, CommandError> {
    let mut inverses = Vec::new();
    let mut results = Vec::new();
    let mut events = Vec::new();
    for (index, cmd) in commands.iter().enumerate() {
        match apply_inner(world, reg, cmd) {
            Ok(applied) => {
                inverses.extend(applied.inverse);
                results.push(applied.response);
                events.extend(applied.events);
            }
            Err(error) => {
                for inverse in inverses.iter().rev() {
                    // An inverse undoes a step we *just* did, so it cannot fail unless
                    // this crate has a bug; then continuing would corrupt the world.
                    apply_inner(world, reg, inverse)
                        .expect("rolling back a batch step failed (lg_command bug)");
                }
                return Err(CommandError::InBatch {
                    index,
                    op: cmd.op(),
                    error: Box::new(error),
                });
            }
        }
    }
    inverses.reverse();
    Ok(Applied {
        response: Response::Batch { results },
        // A batch of only queries changes nothing: no undo step.
        inverse: (!inverses.is_empty()).then_some(Command::Batch { commands: inverses }),
        events,
    })
}

// ---- several entities (see `crate::multi`) ---------------------------------------------------

/// Resolve every reference (each must exist), refusing an empty list.
fn resolve_all(world: &World, refs: &[EntityRef], op: &str) -> Result<Vec<u64>, CommandError> {
    if refs.is_empty() {
        return Err(CommandError::InvalidCommand(format!(
            "{op}: entities is empty; give at least one entity id or name"
        )));
    }
    refs.iter()
        .map(|r| resolve(world, r).map(|(_, id)| id))
        .collect()
}

/// A `Vec3` argument (`[x, y, z]` or `{"x": .., "y": .., "z": ..}`).
fn vec3_arg(name: &str, v: &Value) -> Result<lg_math::Vec3, CommandError> {
    lg_math::Vec3::from_value(v).map_err(|error| CommandError::InvalidValue {
        component: name.to_owned(),
        error,
    })
}

/// Copy one top-level entity `id` (a plain entity, or an instance with its overrides)
/// next to the original: export it as a scene, give it a free name, move it, import it
/// with fresh ids.
fn duplicate_one(
    world: &mut World,
    reg: &TypeRegistry,
    id: u64,
    offset: lg_math::Vec3,
) -> Result<Applied, CommandError> {
    let mut scene = crate::multi::export_ids(world, reg, &[id])?;
    crate::multi::prepare_copies(world, &mut scene, offset);
    let mut commands = scene.to_spawn_commands(false);
    for r in &mut scene.instances {
        r.id = take_id(world, None).0;
    }
    let spawns = prefab::with_library(world, |_, lib| {
        scene
            .instances
            .iter()
            .map(|r| prefab::spawn_commands(reg, lib, r))
            .collect::<Result<Vec<_>, _>>()
    })?;
    commands.extend(spawns.into_iter().flatten());
    batch(world, reg, &commands)
}

fn duplicate(
    world: &mut World,
    reg: &TypeRegistry,
    refs: &[EntityRef],
    offset: Option<&Value>,
) -> Result<Applied, CommandError> {
    let ids = resolve_all(world, refs, "duplicate")?;
    let offset = match offset {
        Some(v) => vec3_arg("offset", v)?,
        None => lg_math::Vec3::ZERO,
    };
    let mut inverses: Vec<Command> = Vec::new();
    let mut events = Vec::new();
    let mut copies = Vec::new();
    for id in crate::multi::top_level(world, &ids) {
        match duplicate_one(world, reg, id, offset) {
            Ok(applied) => {
                if let Response::Batch { results } = &applied.response {
                    copies.extend(crate::multi::top_level_spawned(results));
                }
                inverses.extend(applied.inverse);
                events.extend(applied.events);
            }
            Err(error) => {
                // All or nothing, like a batch: remove the copies made so far.
                for inverse in inverses.iter().rev() {
                    apply_inner(world, reg, inverse)
                        .expect("rolling back a duplicate failed (lg_command bug)");
                }
                return Err(error);
            }
        }
    }
    inverses.reverse();
    Ok(Applied {
        response: Response::Duplicated { ids: copies },
        inverse: Some(Command::Batch { commands: inverses }),
        events,
    })
}

fn transform_entities(
    world: &mut World,
    reg: &TypeRegistry,
    refs: &[EntityRef],
    [translate, rotate, scale]: [Option<&Value>; 3],
    pivot: crate::multi::Pivot,
) -> Result<Applied, CommandError> {
    let ids = resolve_all(world, refs, "transform_entities")?;
    let top = crate::multi::top_level(world, &ids);
    let starts = crate::multi::transforms_of(world, &top);
    if let Some(missing) = top.iter().find(|id| !starts.iter().any(|(s, _)| s == *id)) {
        let e = find_by_id(world, *missing).expect("resolved above");
        return Err(CommandError::MissingComponent {
            entity: describe(world, e),
            component: "Transform".into(),
            has: component_names(world, reg, e),
        });
    }
    let mut delta = crate::multi::GroupDelta::default();
    if let Some(v) = translate {
        delta.translate = vec3_arg("translate", v)?;
    }
    if let Some(v) = rotate {
        // Through a Transform value: that is where `yaw_pitch_roll_deg` is understood.
        let mut m = Map::new();
        m.insert("rotation", v.clone());
        delta.rotate = prefab::transform_of(&Value::Map(m))?.rotation;
    }
    if let Some(v) = scale {
        delta.scale = vec3_arg("scale", v)?;
    }
    let transforms: Vec<lg_math::Transform> = starts.iter().map(|(_, t)| *t).collect();
    let moved = crate::multi::transform_group(&transforms, pivot, &delta);
    let commands: Vec<Command> = starts
        .iter()
        .zip(moved)
        .map(|((id, _), t)| Command::SetComponent {
            entity: EntityRef::Id(*id),
            component: "Transform".into(),
            value: t.to_value(),
        })
        .collect();
    batch(world, reg, &commands)
}

// ---- prefabs -------------------------------------------------------------------------------

/// The scene form of the entities matching `filter`: plain entities, and prefab
/// instances collapsed into records (an instance is exported if its root matches; its
/// other entities then go with it). An instance entity exported without its root (a
/// filtered copy) loses its prefab link and is written as a plain entity.
fn export_entities(
    world: &mut World,
    reg: &TypeRegistry,
    filter: &EntityFilter,
) -> Result<(Vec<SceneEntity>, Vec<InstanceRecord>), CommandError> {
    let infos = list(world, reg, filter, true)?;
    let roots: Vec<u64> = infos
        .iter()
        .filter(|i| i.components.iter().any(|c| c == "PrefabInstance"))
        .map(|i| i.id)
        .collect();
    let mut entities = Vec::new();
    for info in infos {
        let mut components = info.values.unwrap_or_default();
        if roots.contains(&info.id) {
            continue;
        }
        let member_of = components
            .get("PrefabMember")
            .and_then(|v| PrefabMember::from_value(v).ok())
            .map(|m| m.instance);
        if member_of.is_some_and(|i| roots.contains(&i)) {
            continue; // part of an exported instance
        }
        for b in prefab::BOOKKEEPING {
            components.remove(b);
        }
        entities.push(SceneEntity {
            id: info.id,
            name: info.name,
            components,
        });
    }
    let instances = prefab::with_library(world, |w, lib| {
        roots
            .iter()
            .filter_map(|id| find_by_id(w, *id))
            .map(|root| prefab::collapse(w, reg, lib, root))
            .collect::<Result<Vec<_>, _>>()
    })?;
    Ok((entities, instances))
}

/// The instance root and id of the instance `e` belongs to, or an error saying so.
fn require_instance(world: &World, e: Entity) -> Result<(Entity, u64), CommandError> {
    prefab::instance_of(world, e).ok_or_else(|| {
        CommandError::InvalidCommand(format!(
            "entity {} is not part of a prefab instance (get_entity shows a PrefabMember \
             component on instance entities)",
            describe(world, e)
        ))
    })
}

fn instantiate(
    world: &mut World,
    reg: &TypeRegistry,
    prefab_path: &str,
    name: Option<String>,
    id: Option<u64>,
    transform: Option<&Value>,
) -> Result<Applied, CommandError> {
    let p = prefab::normalize_prefab_path(prefab_path)?;
    let placement = match transform {
        Some(v) => prefab::transform_of(v)?,
        None => lg_math::Transform::IDENTITY,
    };
    if let Some(id) = id.filter(|id| find_by_id(world, *id).is_some()) {
        return Err(CommandError::IdTaken { id });
    }
    // Load (and validate) before allocating anything.
    prefab::with_library(world, |_, lib| lib.flatten(reg, &p))?;
    let name =
        name.unwrap_or_else(|| prefab::unique_instance_name(world, &prefab::prefab_stem(&p)));
    let id = take_id(world, id).0;
    let record = InstanceRecord::new(id, Some(name.clone()), &p, &placement);
    let commands = prefab::with_library(world, |_, lib| prefab::spawn_commands(reg, lib, &record))?;
    let applied = batch(world, reg, &commands)?;
    let members = commands
        .iter()
        .filter_map(|c| match c {
            Command::Spawn { id: Some(m), .. } if *m != id => Some(*m),
            _ => None,
        })
        .collect();
    Ok(Applied {
        response: Response::Instantiated {
            id,
            name: Some(name),
            prefab: p,
            members,
        },
        inverse: applied.inverse,
        events: applied.events,
    })
}

fn create_prefab(
    world: &mut World,
    reg: &TypeRegistry,
    refs: &[EntityRef],
    path: &str,
    name: Option<String>,
) -> Result<Applied, CommandError> {
    let p = prefab::normalize_prefab_path(path)?;
    if prefab::with_library(world, |_, lib| lib.exists(&p)) {
        return Err(CommandError::InvalidCommand(format!(
            "prefab {p} already exists; pick another path, or use save_prefab to replace it"
        )));
    }
    let mut picked: Vec<(Entity, u64)> = Vec::new();
    for r in refs {
        let found = resolve(world, r)?;
        if !picked.contains(&found) {
            picked.push(found);
        }
    }
    let Some(&(root, root_id)) = picked.first() else {
        return Err(CommandError::InvalidCommand(
            "entities is empty: give at least one entity (the first becomes the root)".into(),
        ));
    };
    for &(e, _) in &picked {
        if world.contains::<PrefabMember>(e) && !world.contains::<PrefabInstance>(e) {
            return Err(CommandError::InvalidCommand(format!(
                "entity {} is part of a prefab instance; select the instance root (to nest \
                 the whole instance) or unpack_prefab it first",
                describe(world, e)
            )));
        }
    }
    if world.contains::<PrefabInstance>(root) {
        return Err(CommandError::InvalidCommand(
            "the first entity becomes the prefab's root and must be a plain entity, not a \
             prefab instance (put the instance later in the list to nest it)"
                .into(),
        ));
    }
    let Some(root_xf) = world.get::<lg_math::Transform>(root).copied() else {
        return Err(CommandError::InvalidCommand(format!(
            "the first entity ({}) becomes the root and needs a Transform",
            describe(world, root)
        )));
    };
    // Prefab space: the root's position and rotation (not its scale, which stays the
    // root's own, so other entities are not stored in a squashed space).
    let space = lg_math::Transform {
        translation: root_xf.translation,
        rotation: root_xf.rotation,
        scale: lg_math::Vec3::ONE,
    };
    let mut doc = prefab::Prefab::new(Vec::new());
    let mut local = 0u64;
    for &(e, _) in &picked {
        local += 1;
        if world.contains::<PrefabInstance>(e) {
            let mut rec = prefab::with_library(world, |w, lib| prefab::collapse(w, reg, lib, e))?;
            let placed = prefab::transform_of(&rec.transform)?;
            rec.id = local;
            rec.transform = prefab::relative(&space, &placed).to_value();
            doc.instances.push(rec);
        } else {
            let mut components = component_values(world, reg, e);
            for b in prefab::BOOKKEEPING {
                components.remove(b);
            }
            if let Some(t) = components.get_mut("Transform") {
                *t = prefab::relative(&space, &prefab::transform_of(t)?).to_value();
            }
            doc.entities.push(SceneEntity {
                id: local,
                name: name_of(world, e),
                components,
            });
        }
    }
    // Validate (cycles, ids) with the document cached but not yet written.
    prefab::with_library(world, |_, lib| {
        lib.insert(&p, doc.clone())?;
        lib.flatten(reg, &p)
            .map(|_| ())
            .inspect_err(|_| lib.forget(&p))
    })?;
    let mut commands: Vec<Command> = picked
        .iter()
        .map(|(_, id)| Command::Despawn {
            entity: EntityRef::Id(*id),
        })
        .collect();
    commands.push(Command::InstantiatePrefab {
        prefab: p.clone(),
        name: name.or_else(|| name_of(world, root)),
        id: Some(root_id),
        transform: Some(space.to_value()),
    });
    let applied = match batch(world, reg, &commands) {
        Ok(a) => a,
        Err(e) => {
            prefab::with_library(world, |_, lib| lib.forget(&p));
            return Err(e);
        }
    };
    if let Err(e) = prefab::with_library(world, |_, lib| lib.write(&p, &doc)) {
        // Roll the world back too: no instance of a file that does not exist.
        if let Some(inv) = &applied.inverse {
            apply_inner(world, reg, inv).expect("rolling back create_prefab (lg_command bug)");
        }
        prefab::with_library(world, |_, lib| lib.forget(&p));
        return Err(e);
    }
    let response = match applied.response {
        Response::Batch { mut results } => results.pop().unwrap_or(Response::Done),
        other => other,
    };
    Ok(Applied {
        response,
        inverse: applied.inverse,
        events: applied.events,
    })
}

/// Spawn commands that recreate the entities `ids` exactly as they are now.
fn snapshot_spawns(world: &World, reg: &TypeRegistry, entities: &[Entity]) -> Vec<Command> {
    entities
        .iter()
        .map(|&e| Command::Spawn {
            name: name_of(world, e),
            id: id_of(world, e),
            components: component_values(world, reg, e),
        })
        .collect()
}

fn apply_to_prefab(
    world: &mut World,
    reg: &TypeRegistry,
    r: &EntityRef,
) -> Result<Applied, CommandError> {
    let (e, _) = resolve(world, r)?;
    let (root, id) = require_instance(world, e)?;
    let (record, old_doc, new_doc) = prefab::with_library(world, |w, lib| {
        let record = prefab::collapse(w, reg, lib, root)?;
        let old_doc = lib.get(&record.prefab)?.clone();
        let flat = lib.flatten(reg, &record.prefab)?;
        let new_doc = prefab::apply_record_to_doc(reg, lib, &old_doc, &flat, &record)?;
        Ok::<_, CommandError>((record, old_doc, new_doc))
    })?;
    if record.is_pristine() {
        return Ok(Applied::query(Response::Done));
    }
    // Undo = the old prefab back (every instance refreshed with it), then this
    // instance's entities exactly as they were (the old prefab alone would lose them).
    let mut root_first: Vec<Entity> = vec![root];
    root_first.extend(
        prefab::members_of(world, id)
            .into_values()
            .filter(|m| *m != root),
    );
    let mut inverse = vec![
        Command::SavePrefab {
            path: record.prefab.clone(),
            prefab: old_doc,
        },
        Command::Despawn {
            entity: EntityRef::Id(id),
        },
    ];
    inverse.extend(snapshot_spawns(world, reg, &root_first));
    let events = prefab::refresh_prefab(world, &record.prefab, PrefabSource::Write(new_doc))?
        .unwrap_or_default();
    Ok(Applied {
        response: Response::Done,
        inverse: Some(Command::Batch { commands: inverse }),
        events,
    })
}

fn save_prefab(
    world: &mut World,
    path: &str,
    doc: &prefab::Prefab,
) -> Result<Applied, CommandError> {
    let p = prefab::normalize_prefab_path(path)?;
    let old = prefab::with_library(world, |_, lib| {
        if lib.exists(&p) {
            lib.get(&p).cloned().map(Some)
        } else {
            Ok(None)
        }
    })?;
    let events =
        prefab::refresh_prefab(world, &p, PrefabSource::Write(doc.clone()))?.unwrap_or_default();
    Ok(Applied {
        response: Response::Done,
        // A new file is not deleted by undo (only its content is versioned).
        inverse: Some(match old {
            Some(old) => Command::SavePrefab {
                path: p,
                prefab: old,
            },
            None => Command::Batch {
                commands: Vec::new(),
            },
        }),
        events,
    })
}

fn revert_override(
    world: &mut World,
    reg: &TypeRegistry,
    r: &EntityRef,
    component: Option<&str>,
    field: &str,
) -> Result<Applied, CommandError> {
    let (e, eid) = resolve(world, r)?;
    let (root, id) = require_instance(world, e)?;
    let is_root = e == root;
    let commands = match component {
        Some(c) => {
            if is_root && c == "Transform" {
                return Err(CommandError::InvalidCommand(
                    "the root's Transform is the instance's placement, not an override; move \
                     the instance with set_field instead"
                        .into(),
                ));
            }
            revert_component(world, reg, e, eid, c, field)?
        }
        None if is_root => {
            // The whole instance: rebuild it from the prefab at the same placement.
            let mut record =
                prefab::with_library(world, |w, lib| prefab::collapse(w, reg, lib, root))?;
            record.overrides.clear();
            record.added.clear();
            record.removed.clear();
            record.removed_entities.clear();
            let mut commands = vec![Command::Despawn {
                entity: EntityRef::Id(id),
            }];
            commands.extend(prefab::with_library(world, |_, lib| {
                prefab::spawn_commands(reg, lib, &record)
            })?);
            commands
        }
        None => {
            let record = prefab::with_library(world, |w, lib| prefab::collapse(w, reg, lib, root))?;
            let key = world
                .get::<PrefabMember>(e)
                .map(|m| m.local)
                .unwrap_or_default();
            let mut changed: Vec<String> = Vec::new();
            for c in record
                .overrides
                .iter()
                .filter(|o| o.entity == key)
                .map(|o| &o.component)
                .chain(
                    record
                        .added
                        .iter()
                        .filter(|a| a.entity == key)
                        .map(|a| &a.component),
                )
                .chain(
                    record
                        .removed
                        .iter()
                        .filter(|a| a.entity == key)
                        .map(|a| &a.component),
                )
            {
                if !changed.contains(c) {
                    changed.push(c.clone());
                }
            }
            let mut commands = Vec::new();
            for c in changed {
                commands.extend(revert_component(world, reg, e, eid, &c, "")?);
            }
            commands
        }
    };
    if commands.is_empty() {
        return Ok(Applied::query(Response::Done));
    }
    let applied = batch(world, reg, &commands)?;
    Ok(Applied {
        response: Response::Done,
        inverse: applied.inverse,
        events: applied.events,
    })
}

/// The command putting component `c` (or its field `field`) of instance entity `e` back
/// to the prefab's value.
fn revert_component(
    world: &mut World,
    reg: &TypeRegistry,
    e: Entity,
    eid: u64,
    c: &str,
    field: &str,
) -> Result<Vec<Command>, CommandError> {
    let cr = component_reg(reg, c)?;
    let expected = prefab::with_library(world, |w, lib| prefab::prefab_value(w, reg, lib, e, c))?;
    let has = cr.contains(world, e);
    let entity = EntityRef::Id(eid);
    let component = c.to_owned();
    Ok(match (expected, has) {
        (None, true) => vec![Command::RemoveComponent { entity, component }],
        (None, false) => Vec::new(),
        (Some(value), false) => vec![Command::AddComponent {
            entity,
            component,
            value,
        }],
        (Some(value), true) if field.trim().is_empty() => vec![Command::SetComponent {
            entity,
            component,
            value,
        }],
        (Some(value), true) => {
            let v = prefab::value_path(&value, field).ok_or_else(|| {
                CommandError::InvalidCommand(format!("the prefab's `{c}` has no field `{field}`"))
            })?;
            vec![Command::SetField {
                entity,
                component,
                path: field.to_owned(),
                value: v,
            }]
        }
    })
}

fn unpack(world: &mut World, reg: &TypeRegistry, r: &EntityRef) -> Result<Applied, CommandError> {
    let (e, _) = resolve(world, r)?;
    let (root, id) = require_instance(world, e)?;
    let root_id = id_of(world, root).unwrap_or(id);
    // The root's PrefabInstance first: without it, removing the rest cascades nothing.
    let mut commands = vec![Command::RemoveComponent {
        entity: EntityRef::Id(root_id),
        component: "PrefabInstance".into(),
    }];
    for m in prefab::members_of(world, id).into_values() {
        commands.push(Command::RemoveComponent {
            entity: EntityRef::Id(id_of(world, m).unwrap_or_default()),
            component: "PrefabMember".into(),
        });
    }
    let applied = batch(world, reg, &commands)?;
    Ok(Applied {
        response: Response::Done,
        inverse: applied.inverse,
        events: applied.events,
    })
}

// ---- queries -----------------------------------------------------------------------------

fn list(
    world: &World,
    reg: &TypeRegistry,
    filter: &EntityFilter,
    include_values: bool,
) -> Result<Vec<EntityInfo>, CommandError> {
    // Validate names and paths up front: a typo should be an error, not "0 results".
    let with = filter
        .with
        .iter()
        .map(|n| component_reg(reg, n))
        .collect::<Result<Vec<_>, _>>()?;
    let without = filter
        .without
        .iter()
        .map(|n| component_reg(reg, n))
        .collect::<Result<Vec<_>, _>>()?;
    let mut conditions = Vec::new();
    for c in &filter.conditions {
        let r = component_reg(reg, &c.component)?;
        path::schema_at(r.schema(), &c.path)
            .map_err(|e| CommandError::InvalidFilter(format!("{}: {e}", c.component)))?;
        if !matches!(c.op, CompareOp::Eq | CompareOp::Ne) && c.value.as_f64().is_none() {
            return Err(CommandError::InvalidFilter(format!(
                "`{:?}` compares numbers, but the value is {}",
                c.op,
                c.value.describe()
            )));
        }
        conditions.push((r, c));
    }
    let needle = filter.name_contains.as_ref().map(|s| s.to_lowercase());

    let mut ids: Vec<(u64, Entity)> = world
        .query_ref::<(Entity, &EntityId)>()
        .map(|(e, id)| (id.0, e))
        .collect();
    ids.sort_unstable_by_key(|(id, _)| *id);

    let mut out = Vec::new();
    for (id, e) in ids {
        if filter.limit.is_some_and(|l| out.len() >= l) {
            break;
        }
        let name = name_of(world, e);
        if filter
            .name
            .as_ref()
            .is_some_and(|n| name.as_ref() != Some(n))
        {
            continue;
        }
        let name_matches = |needle: &String| {
            name.as_ref()
                .is_some_and(|n| n.to_lowercase().contains(needle.as_str()))
        };
        if needle.as_ref().is_some_and(|n| !name_matches(n)) {
            continue;
        }
        if !with.iter().all(|r| r.contains(world, e))
            || without.iter().any(|r| r.contains(world, e))
        {
            continue;
        }
        if !conditions.iter().all(|(r, c)| {
            r.get_path(world, e, &c.path)
                .is_ok_and(|v| compare(&v, c.op, &c.value))
        }) {
            continue;
        }
        out.push(entity_info(world, reg, e, id, include_values));
    }
    Ok(out)
}

fn compare(field: &Value, op: CompareOp, value: &Value) -> bool {
    // Numbers compare by value whatever their kind (`1` == `1.0`).
    let eq = match (field.as_f64(), value.as_f64()) {
        (Some(a), Some(b)) => a == b,
        _ => field == value,
    };
    match op {
        CompareOp::Eq => eq,
        CompareOp::Ne => !eq,
        _ => match (field.as_f64(), value.as_f64()) {
            (Some(a), Some(b)) => match op {
                CompareOp::Lt => a < b,
                CompareOp::Le => a <= b,
                CompareOp::Gt => a > b,
                CompareOp::Ge => a >= b,
                CompareOp::Eq | CompareOp::Ne => unreachable!(),
            },
            _ => false,
        },
    }
}
