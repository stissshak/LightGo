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
    ComponentRegistration, Map, ReflectWorldExt, TypeRegistry, Value, path, suggestion_suffix,
};

use crate::command::{
    Command, CompareOp, ComponentTypeInfo, EntityFilter, EntityInfo, EntityRef, Outcome,
    ResourceInfo, Response,
};
use crate::error::CommandError;
use crate::event::ChangeEvent;
use crate::identity::{
    EntityId, Name, all_names, ensure_ids, find_by_id, find_by_name, id_of, name_of, take_id,
};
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
    // Entities spawned by game code get their stable id on first contact.
    ensure_ids(world);
    // A cheap clone (`Arc`s inside): we need the registry *and* `&mut World` at once,
    // and the registry lives inside the world.
    let registry = world.registry().cloned().ok_or(CommandError::NoRegistry)?;
    apply_inner(world, &registry, cmd)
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
            batch(world, reg, &scene.to_spawn_commands(*keep_ids))
        }
        Command::SetResource {
            resource,
            path,
            value,
        } => set_resource(world, reg, resource, path, value),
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
            let entities = list(world, reg, filter, true)?
                .into_iter()
                .map(|info| SceneEntity {
                    id: info.id,
                    name: info.name,
                    components: info.values.unwrap_or_default(),
                })
                .collect();
            let mut scene = Scene::new(entities);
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
    let name = name_of(world, e);
    let components = component_values(world, reg, e);
    let lost_components = unreflected(world, reg, e);
    world.despawn(e);
    Ok(Applied {
        response: Response::Despawned {
            id,
            lost_components,
        },
        inverse: Some(Command::Spawn {
            name,
            id: Some(id),
            components,
        }),
        events: vec![ChangeEvent::EntityDespawned { id }],
    })
}

fn rename(world: &mut World, r: &EntityRef, name: Option<&str>) -> Result<Applied, CommandError> {
    let (e, id) = resolve(world, r)?;
    if let Some(name) = name {
        check_name_free(world, name, Some(e))?;
    }
    let old = name_of(world, e);
    match name {
        Some(n) => {
            world.insert(e, Name(n.to_owned()));
        }
        None => {
            world.remove::<Name>(e);
        }
    }
    Ok(Applied {
        response: Response::Done,
        inverse: Some(Command::Rename {
            entity: EntityRef::Id(id),
            name: old,
        }),
        events: vec![ChangeEvent::EntityRenamed {
            id,
            name: name.map(str::to_owned),
        }],
    })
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
    cr.patch(world, e, value)
        .map_err(|error| invalid(component, error))?;
    Ok(Applied {
        response: Response::Done,
        inverse: Some(Command::SetComponent {
            entity: EntityRef::Id(id),
            component: component.to_owned(),
            value: old,
        }),
        events: vec![ChangeEvent::ComponentChanged {
            id,
            component: component.to_owned(),
        }],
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
    let old = cr
        .set_path(world, e, path, value.clone())
        .map_err(|error| invalid(component, error))?;
    Ok(Applied {
        response: Response::Done,
        inverse: Some(Command::SetField {
            entity: EntityRef::Id(id),
            component: component.to_owned(),
            path: path.to_owned(),
            value: old,
        }),
        events: vec![ChangeEvent::ComponentChanged {
            id,
            component: component.to_owned(),
        }],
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
