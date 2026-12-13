//! Loading the level: collision for client and server (identically), and the level as
//! editable ECS entities for the offline client.
//!
//! Two ways to look at the same file:
//! - [`collision_from_scene`]: the node boxes, frozen. The dedicated server and online
//!   prediction use it: both sides must agree box for box, and nobody edits the level
//!   while playing online.
//! - [`spawn_level`]: one entity per node (`Name`, `Transform`, `StaticMesh`,
//!   `BoxCollider`), which the offline client renders and collides with *every frame*, so
//!   tools can edit the running level. A level can also be a scene file (`.json`) saved
//!   from such a world; see [`load_level`].
//!
//! Lighting: a level without any `DirectionalLight` gets a default "Sun" entity (the look
//! the renderer had before lights were entities), and every level world gets an
//! `Environment` resource; see [`ensure_default_lighting`]. Lights are visual only: the
//! server's frozen collision ignores them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use lg_assets::SceneAsset;
use lg_command::Name;
use lg_ecs::{Entity, World};
use lg_engine::lights::default_sun;
use lg_engine::{AabbWorld, BoxCollider, DirectionalLight, Environment, StaticMesh};
use lg_math::Transform;

/// The level loaded when `LIGHTGO_LEVEL` is not set, relative to the workspace root.
pub const DEFAULT_LEVEL: &str = "assets/levels/test_level.glb";

/// `LIGHTGO_LEVEL`, or the default test level. Relative paths are tried from the current
/// directory first, then from the workspace root (so `cargo run` works from anywhere in
/// the repository).
#[must_use]
pub fn level_path() -> PathBuf {
    let path = std::env::var_os("LIGHTGO_LEVEL")
        .map_or_else(|| PathBuf::from(DEFAULT_LEVEL), PathBuf::from);
    resolve_from_root(path)
}

/// `path` as is if it exists (or is absolute), else relative to the workspace root if
/// it exists there.
fn resolve_from_root(path: PathBuf) -> PathBuf {
    if path.is_relative() && !path.exists() {
        // CARGO_MANIFEST_DIR is crates/lg_game at compile time: two levels up is the root.
        let from_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(&path);
        if from_root.exists() {
            return from_root;
        }
    }
    path
}

/// The collision world for `level`: one solid box per scene node (its world-space AABB).
///
/// The test level is made only of axis-aligned boxes, so each node's AABB *is* its exact
/// shape (arbitrary meshes need a real physics engine: a later milestone).
///
/// Determinism: on an exact tie between two boxes the *first* one wins inside the sweep,
/// so the box order matters. We keep the file's node order, which is the same on every
/// machine that loads the same file. Client and server must load the same level file.
#[must_use]
pub fn collision_from_scene(level: &SceneAsset) -> AabbWorld {
    AabbWorld::from_aabbs(
        level
            .nodes
            .iter()
            .map(|node| (node.aabb.min, node.aabb.max)),
    )
}

// ---------------------------------------------------------------------------------------
// The level as entities
// ---------------------------------------------------------------------------------------

/// The meshes a level may use, by name: the meshes of the loaded glTF file (which the
/// renderer uploads once). [`StaticMesh`] components name one of them.
///
/// Names are the asset loader's mesh names (`"<glTF mesh name>/<primitive>"`, e.g.
/// `"crate_cube/0"`). If a file has two meshes with the same name, the later ones get a
/// `#<index>` suffix so every name is unique.
#[derive(Debug, Clone, Default)]
pub struct MeshLibrary {
    /// Index = mesh index in the `SceneAsset` (= the renderer's scene mesh index).
    names: Vec<String>,
    by_name: HashMap<String, u32>,
}

impl MeshLibrary {
    /// Name every mesh of `scene`.
    #[must_use]
    pub fn from_scene(scene: &SceneAsset) -> Self {
        let mut lib = Self::default();
        for (i, mesh) in scene.meshes.iter().enumerate() {
            let mut name = mesh.name.clone();
            if lib.by_name.contains_key(&name) {
                name = format!("{name}#{i}");
            }
            let index = u32::try_from(i).unwrap_or(u32::MAX);
            lib.by_name.insert(name.clone(), index);
            lib.names.push(name);
        }
        lib
    }

    /// All names, in mesh index order.
    #[must_use]
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// The mesh index for `name`, if loaded.
    #[must_use]
    pub fn index_of(&self, name: &str) -> Option<u32> {
        self.by_name.get(name).copied()
    }

    /// The name of mesh `index`.
    #[must_use]
    pub fn name_of(&self, index: usize) -> Option<&str> {
        self.names.get(index).map(String::as_str)
    }

    /// The mesh index for `name`, or an error that says what *is* valid (written for an
    /// LLM or a person to fix the call in one go).
    ///
    /// # Errors
    /// If no loaded mesh has that name.
    pub fn resolve(&self, name: &str) -> Result<u32, String> {
        self.index_of(name).ok_or_else(|| {
            let close = lg_reflect::suggestion_suffix(name, self.names.iter().map(String::as_str));
            format!(
                "StaticMesh mesh {name:?} is not a loaded mesh{close}; only meshes uploaded \
                 at startup can be used: {}",
                self.names.join(", ")
            )
        })
    }

    /// Check that every [`StaticMesh`] in `world` names a loaded mesh.
    ///
    /// # Errors
    /// The first bad entity, with its name and the valid mesh names.
    pub fn validate_world(&self, world: &World) -> Result<(), String> {
        for (e, mesh) in world.query_ref::<(Entity, &StaticMesh)>() {
            if let Err(why) = self.resolve(&mesh.mesh) {
                let who = world
                    .get::<Name>(e)
                    .map_or_else(|| format!("{e:?}"), |n| format!("{:?}", n.0));
                return Err(format!("entity {who}: {why}"));
            }
        }
        Ok(())
    }
}

/// A level ready to be spawned: the mesh library (the glTF file the renderer uploads)
/// and, for scene-file levels, the entities to spawn.
#[derive(Debug, Clone)]
pub struct LoadedLevel {
    /// The file the level came from (`.glb`/`.gltf` or a `.json` scene).
    pub path: PathBuf,
    /// The glTF file whose meshes are uploaded. For a glTF level that is the level itself;
    /// for a scene file it is the default level ([`DEFAULT_LEVEL`]), used as a library.
    pub meshes: SceneAsset,
    pub library: MeshLibrary,
    /// `Some` for a scene-file level: spawn these instead of the glTF nodes.
    pub scene: Option<lg_command::Scene>,
}

impl LoadedLevel {
    /// A glTF level already in memory (tests, tools).
    #[must_use]
    pub fn from_gltf(path: PathBuf, meshes: SceneAsset) -> Self {
        Self {
            path,
            library: MeshLibrary::from_scene(&meshes),
            meshes,
            scene: None,
        }
    }

    /// Is this a scene-file level (offline only: the server loads glTF levels)?
    #[must_use]
    pub fn is_scene_file(&self) -> bool {
        self.scene.is_some()
    }
}

/// Is `path` a scene file (`.json`) rather than a glTF level?
#[must_use]
pub fn is_scene_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
}

/// Load the level at `path`: a glTF file, or a scene file (`.json`, e.g. written by the
/// MCP `save_scene` tool) whose `StaticMesh`es come from the default glTF level.
///
/// Why the default level as the mesh library? A scene file stores entities, not
/// triangles; the meshes have to come from somewhere the renderer can upload. The
/// simplest correct source is the glTF file every scene was edited from. (A real asset
/// pipeline with per-scene mesh lists is a later milestone.)
///
/// # Errors
/// If a file cannot be read or parsed.
pub fn load_level(path: &Path) -> anyhow::Result<LoadedLevel> {
    use anyhow::Context;
    if !is_scene_path(path) {
        let meshes = lg_assets::load_gltf(path)
            .with_context(|| format!("failed to load level {}", path.display()))?;
        return Ok(LoadedLevel::from_gltf(path.to_owned(), meshes));
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read scene level {}", path.display()))?;
    let scene = lg_command::Scene::from_json(&text)
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    let library_path = resolve_from_root(PathBuf::from(DEFAULT_LEVEL));
    let meshes = lg_assets::load_gltf(&library_path).with_context(|| {
        format!(
            "failed to load the mesh library {} for scene level {}",
            library_path.display(),
            path.display()
        )
    })?;
    Ok(LoadedLevel {
        path: path.to_owned(),
        library: MeshLibrary::from_scene(&meshes),
        meshes,
        scene: Some(scene),
    })
}

/// Spawn `level`'s entities into `world`. Returns how many were spawned.
///
/// - glTF level: one entity per node ([`spawn_gltf_nodes`]).
/// - Scene level: the scene's entities with their saved ids, *except* entities with a
///   `Player` component: players are created by the game when it starts, a saved one
///   would be a frozen duplicate (a live `save_scene` includes the local player).
///
/// The world needs a type registry with the engine types
/// (`lg_engine::reflect::register_world_types`) for scene levels.
///
/// # Errors
/// If the scene does not fit the registered types, or a `StaticMesh` names a mesh the
/// library does not have (nothing is spawned then).
pub fn spawn_level(world: &mut World, level: &LoadedLevel) -> anyhow::Result<usize> {
    let Some(scene) = &level.scene else {
        let n = spawn_gltf_nodes(world, &level.meshes).len();
        let sun = ensure_default_lighting(world);
        return Ok(n + usize::from(sun.is_some()));
    };
    let mut scene = scene.clone();
    // Part of the scene being loaded (not spawned afterwards), so it gets an id like
    // every other scene entity and a later save writes it out.
    add_default_sun(&mut scene);
    if world.resource::<Environment>().is_none() {
        world.insert_resource(Environment::default());
    }
    let before = scene.entities.len();
    scene
        .entities
        .retain(|e| !e.components.contains_key("Player"));
    if scene.entities.len() != before {
        log::info!(
            "{}: skipped {} saved player entit(y/ies); the game spawns its own",
            level.path.display(),
            before - scene.entities.len()
        );
    }
    // Check the mesh names *before* spawning, so a bad file spawns nothing.
    for e in &scene.entities {
        let Some(mesh) = e.components.get("StaticMesh") else {
            continue;
        };
        // A malformed value is reported by `load_scene` below, with the field path.
        let Ok(mesh) = <StaticMesh as lg_reflect::Reflect>::from_value(mesh) else {
            continue;
        };
        level.library.resolve(&mesh.mesh).map_err(|why| {
            anyhow::anyhow!(
                "{}: entity {} ({}): {why}",
                level.path.display(),
                e.id,
                e.name.as_deref().unwrap_or("unnamed")
            )
        })?;
    }
    let ids = lg_command::load_scene(world, &scene)
        .map_err(|e| anyhow::anyhow!("{}: {e}", level.path.display()))?;
    Ok(ids.len())
}

/// One entity per glTF node: `Name` (the node name, made unique with `_2`, `_3`...),
/// `Transform` (the node's world matrix decomposed into translation / rotation /
/// non-uniform scale), [`StaticMesh`] (the node's mesh by name) and [`BoxCollider`] (the
/// mesh's local bounds, so the collider follows the entity's Transform).
///
/// For the box-only test level this gives exactly the collision of
/// [`collision_from_scene`] (same boxes, same order). Limitation: a node matrix with
/// shear (a non-uniformly scaled parent of a rotated child) cannot be written as
/// translation/rotation/scale; the decomposition then approximates it. The test level has
/// no hierarchy, so this does not happen there.
pub fn spawn_gltf_nodes(world: &mut World, scene: &SceneAsset) -> Vec<Entity> {
    let library = MeshLibrary::from_scene(scene);
    let mut used: HashSet<String> = lg_command::identity::all_names(world).into_iter().collect();
    let mut spawned = Vec::with_capacity(scene.nodes.len());
    for node in &scene.nodes {
        let name = unique_name(&node.name, &mut used);
        let (scale, rotation, translation) = node.transform.to_scale_rotation_translation();
        let transform = Transform {
            translation,
            rotation,
            scale,
        };
        let Some(mesh) = scene.meshes.get(node.mesh) else {
            log::warn!(
                "node {:?} points at missing mesh {}, skipped",
                node.name,
                node.mesh
            );
            continue;
        };
        let e = world.spawn((
            Name(name),
            transform,
            StaticMesh {
                mesh: library
                    .name_of(node.mesh)
                    .unwrap_or(mesh.name.as_str())
                    .to_owned(),
            },
        ));
        if !mesh.local_aabb.is_empty() {
            world.insert(
                e,
                BoxCollider {
                    center: mesh.local_aabb.center(),
                    half_extents: mesh.local_aabb.size() * 0.5,
                },
            );
        }
        spawned.push(e);
    }
    spawned
}

/// Name of the directional light added to levels that have none.
pub const DEFAULT_SUN_NAME: &str = "Sun";

/// Make sure `world` is lit like a level should be: insert a default
/// [`Environment`] resource if missing, and spawn a "Sun" ([`DEFAULT_SUN_NAME`], made
/// unique if taken) with the default [`DirectionalLight`] if the world has no directional
/// light at all. Returns the spawned sun.
///
/// Why a *default* light rather than "no light = black"? Every level made before lights
/// were entities (glTF files, saved scenes) relied on the renderer's built-in sun. Adding
/// it as an ordinary entity keeps them looking the same, and makes the sun editable and
/// deletable like anything else (delete it and save: the scene then has no sun... until
/// it is loaded again; to keep a level sunless, set the sun's `illuminance` to 0).
pub fn ensure_default_lighting(world: &mut World) -> Option<Entity> {
    if world.resource::<Environment>().is_none() {
        world.insert_resource(Environment::default());
    }
    if world.query_ref::<&DirectionalLight>().next().is_some() {
        return None;
    }
    let mut used: HashSet<String> = lg_command::identity::all_names(world).into_iter().collect();
    let name = unique_name(DEFAULT_SUN_NAME, &mut used);
    let (transform, light) = default_sun();
    Some(world.spawn((Name(name), transform, light)))
}

/// Scene-file version of [`ensure_default_lighting`]'s sun: if no entity of `scene` has a
/// `DirectionalLight`, append a default "Sun" entity (with an id one above the largest
/// in the scene). Returns whether it added one.
pub fn add_default_sun(scene: &mut lg_command::Scene) -> bool {
    use lg_reflect::Reflect;
    if scene
        .entities
        .iter()
        .any(|e| e.components.contains_key("DirectionalLight"))
    {
        return false;
    }
    let mut used: HashSet<String> = scene
        .entities
        .iter()
        .filter_map(|e| e.name.clone())
        .collect();
    let (transform, light) = default_sun();
    let mut components = lg_reflect::Map::new();
    components.insert("Transform", transform.to_value());
    components.insert("DirectionalLight", light.to_value());
    let id = scene.entities.iter().map(|e| e.id).max().unwrap_or(0) + 1;
    scene.entities.push(lg_command::SceneEntity {
        id,
        name: Some(unique_name(DEFAULT_SUN_NAME, &mut used)),
        components,
    });
    true
}

/// `base`, or `base_2`, `base_3`... whichever is not in `used` yet (then marked used).
/// Command names must be unique; glTF node names need not be (and a node with several
/// primitives becomes several entities).
fn unique_name(base: &str, used: &mut HashSet<String>) -> String {
    let base = if base.is_empty() { "node" } else { base };
    let mut name = base.to_owned();
    let mut n = 2;
    while used.contains(&name) {
        name = format!("{base}_{n}");
        n += 1;
    }
    used.insert(name.clone());
    name
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_command::{Command, EntityFilter, History, execute, save_scene};
    use lg_engine::reflect::register_world_types;
    use lg_engine::{MaterialOverride, MoveConfig, collision_boxes, spawn_player};
    use lg_math::Vec3;

    fn test_level() -> SceneAsset {
        lg_assets::load_gltf(resolve_from_root(PathBuf::from(DEFAULT_LEVEL)))
            .expect("assets/levels/test_level.glb (regenerate with `cargo run -p levelgen`)")
    }

    fn world() -> World {
        let mut w = World::new();
        register_world_types(&mut w);
        w
    }

    fn close(a: Vec3, b: Vec3) -> bool {
        (a - b).abs().max_element() < 1e-4
    }

    fn run(world: &mut World, json: &str) {
        execute(world, &Command::from_json(json).unwrap()).unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn gltf_nodes_become_entities_with_the_same_collision() {
        let scene = test_level();
        let mut w = world();
        let spawned = spawn_gltf_nodes(&mut w, &scene);
        assert_eq!(spawned.len(), scene.nodes.len());
        // Unique names, one per node, in node order.
        let names: Vec<String> = spawned
            .iter()
            .map(|&e| w.get::<Name>(e).unwrap().0.clone())
            .collect();
        let unique: HashSet<&String> = names.iter().collect();
        assert_eq!(unique.len(), names.len());
        let crate_a = lg_command::identity::find_by_name(&w, "crate_a")[0];
        assert_eq!(w.get::<StaticMesh>(crate_a).unwrap().mesh, "crate_cube/0");
        // crate_a spans x -2..-1, y 0..1, z 8..9 (see apps/levelgen).
        let t = *w.get::<Transform>(crate_a).unwrap();
        assert!(close(t.translation, Vec3::new(-1.5, 0.5, 8.5)), "{t:?}");
        assert!(close(t.scale, Vec3::ONE), "{t:?}");
        // The entity colliders give the same boxes, in the same order, as the frozen
        // node list the server uses.
        let from_entities = collision_boxes(&w);
        let from_nodes = collision_from_scene(&scene).boxes;
        assert_eq!(from_entities.len(), from_nodes.len());
        for (a, b) in from_entities.iter().zip(&from_nodes) {
            assert!(close(a.min, b.min) && close(a.max, b.max), "{a:?} vs {b:?}");
        }
    }

    #[test]
    fn duplicate_names_get_suffixes() {
        let mut used = HashSet::new();
        used.insert("crate".to_owned());
        assert_eq!(unique_name("crate", &mut used), "crate_2");
        assert_eq!(unique_name("crate", &mut used), "crate_3");
        assert_eq!(unique_name("", &mut used), "node");
    }

    #[test]
    fn mesh_library_resolves_and_explains() {
        let lib = MeshLibrary::from_scene(&test_level());
        assert_eq!(lib.index_of("floor_cube/0"), Some(0));
        let err = lib.resolve("crate_cube").unwrap_err();
        assert!(err.contains("did you mean `crate_cube/0`"), "{err}");
        assert!(err.contains("floor_cube/0, wall_cube/0"), "{err}");

        let mut w = world();
        spawn_gltf_nodes(&mut w, &test_level());
        assert_eq!(lib.validate_world(&w), Ok(()));
        run(
            &mut w,
            r#"{"op": "set_field", "entity": "crate_b", "component": "StaticMesh", "path": "mesh", "value": "teapot"}"#,
        );
        let err = lib.validate_world(&w).unwrap_err();
        assert!(
            err.starts_with(r#"entity "crate_b": StaticMesh mesh "teapot" is not a loaded mesh"#),
            "{err}"
        );
    }

    /// Edit the level, save it as a scene file, load that file as a level: the edit is
    /// there, players are not duplicated, and collision follows.
    #[test]
    fn scene_file_round_trip_into_level_entities() {
        let mut w = world();
        spawn_gltf_nodes(&mut w, &test_level());
        spawn_player(&mut w, 0, Vec3::ZERO, &MoveConfig::default());
        let mut h = History::new();
        for json in [
            r#"{"op": "set_field", "entity": "crate_d", "component": "Transform", "path": "translation.y", "value": 2.6}"#,
            r#"{"op": "add_component", "entity": "crate_d", "component": "MaterialOverride", "value": {"base_color": [1, 0, 0, 1]}}"#,
            r#"{"op": "despawn", "entity": "crate_e"}"#,
        ] {
            h.execute(&mut w, &Command::from_json(json).unwrap())
                .unwrap();
        }
        let scene = save_scene(&mut w, &EntityFilter::default()).unwrap();
        let path = std::env::temp_dir().join(format!("lg_game_level_{}.json", std::process::id()));
        std::fs::write(&path, scene.to_json()).unwrap();

        let level = load_level(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert!(level.is_scene_file());
        let mut loaded = world();
        let n = spawn_level(&mut loaded, &level).unwrap();
        assert_eq!(
            n,
            test_level().nodes.len() - 1 + 1,
            "all nodes but crate_e, no player, plus the default sun"
        );
        assert!(loaded.query_ref::<&lg_engine::Player>().next().is_none());
        let d = lg_command::identity::find_by_name(&loaded, "crate_d")[0];
        assert!((loaded.get::<Transform>(d).unwrap().translation.y - 2.6).abs() < 1e-6);
        assert_eq!(
            loaded.get::<MaterialOverride>(d).unwrap().base_color,
            lg_math::Vec4::new(1.0, 0.0, 0.0, 1.0)
        );
        assert!(lg_command::identity::find_by_name(&loaded, "crate_e").is_empty());
        // crate_d (1.2 m cube at x 3..4.2, z 5..6.2) now floats from y 2.0 to 3.2.
        assert!(
            collision_boxes(&loaded)
                .iter()
                .any(|b| close(b.min, Vec3::new(3.0, 2.0, 5.0))
                    && close(b.max, Vec3::new(4.2, 3.2, 6.2)))
        );
    }

    #[test]
    fn levels_without_a_sun_get_one_and_keep_their_own() {
        use lg_engine::lights::{DEFAULT_SUN_TOWARD, rotation_looking_along};
        // glTF level: nodes + Sun + Environment.
        let level = LoadedLevel::from_gltf(PathBuf::from(DEFAULT_LEVEL), test_level());
        let mut w = world();
        let n = spawn_level(&mut w, &level).unwrap();
        assert_eq!(n, test_level().nodes.len() + 1);
        let sun = lg_command::identity::find_by_name(&w, DEFAULT_SUN_NAME)[0];
        assert_eq!(
            w.get::<DirectionalLight>(sun),
            Some(&DirectionalLight::default())
        );
        let forward = w.get::<Transform>(sun).unwrap().rotation * lg_math::Vec3::NEG_Z;
        assert!((forward + DEFAULT_SUN_TOWARD.normalize()).length() < 1e-5);
        assert_eq!(w.resource::<Environment>(), Some(&Environment::default()));
        // Idempotent: a second call adds nothing.
        assert!(ensure_default_lighting(&mut w).is_none());

        // A scene with its own (dimmer, renamed) directional light keeps it, alone; a
        // custom Environment in the file wins over the default.
        let mut custom = world();
        run(
            &mut custom,
            r#"{"op": "spawn", "name": "Moon", "components": {"Transform": {}, "DirectionalLight": {"illuminance": 0.5}}}"#,
        );
        custom.insert_resource(Environment {
            exposure: 2.0,
            ..Environment::default()
        });
        let mut scene = save_scene(&mut custom, &EntityFilter::default()).unwrap();
        assert!(!add_default_sun(&mut scene));
        let level = LoadedLevel {
            scene: Some(scene.clone()),
            ..LoadedLevel::from_gltf(PathBuf::from("scenes/moon.json"), test_level())
        };
        let mut loaded = world();
        assert_eq!(spawn_level(&mut loaded, &level).unwrap(), 1);
        assert_eq!(loaded.query_ref::<&DirectionalLight>().count(), 1);
        assert_eq!(loaded.resource::<Environment>().unwrap().exposure, 2.0);

        // A scene without one gets a "Sun" with a fresh id, even if the name is taken.
        scene.entities.clear();
        scene.entities.push(lg_command::SceneEntity {
            id: 7,
            name: Some("Sun".into()),
            components: lg_reflect::Map::new(),
        });
        assert!(add_default_sun(&mut scene));
        let added = scene.entities.last().unwrap();
        assert_eq!((added.id, added.name.as_deref()), (8, Some("Sun_2")));
        let t = <Transform as lg_reflect::Reflect>::from_value(
            added.components.get("Transform").unwrap(),
        )
        .unwrap();
        assert!(
            t.rotation
                .abs_diff_eq(rotation_looking_along(-DEFAULT_SUN_TOWARD), 1e-6)
        );
    }

    #[test]
    fn scene_level_with_unknown_mesh_spawns_nothing() {
        let mut w = world();
        run(
            &mut w,
            r#"{"op": "spawn", "name": "Teapot", "components": {"Transform": {}, "StaticMesh": {"mesh": "teapot"}}}"#,
        );
        let scene = save_scene(&mut w, &EntityFilter::default()).unwrap();
        let level = LoadedLevel {
            scene: Some(scene),
            ..LoadedLevel::from_gltf(PathBuf::from("scenes/bad.json"), test_level())
        };
        let mut loaded = world();
        let err = spawn_level(&mut loaded, &level).unwrap_err().to_string();
        assert!(
            err.contains(r#"(Teapot): StaticMesh mesh "teapot" is not a loaded mesh"#),
            "{err}"
        );
        assert!(loaded.is_empty());
    }

    // ---- the lights demo scene (scenes/lights_demo.json) ------------------------------

    /// Path of the committed demo scene, relative to the workspace root.
    const LIGHTS_DEMO: &str = "scenes/lights_demo.json";

    /// The demo: the test level at dusk (low warm sun, dark sky, little ambient light),
    /// lit by 16 point lights and 4 spot lights. Also the scene of the light performance
    /// measurement in docs/learn/12-lights.md.
    fn lights_demo_world() -> World {
        use lg_engine::lights::rotation_looking_along;
        use lg_engine::{PointLight, SpotLight};
        use lg_math::Vec3;
        let mut w = world();
        spawn_gltf_nodes(&mut w, &test_level());
        w.insert_resource(Environment {
            zenith_color: Vec3::new(0.015, 0.025, 0.07),
            horizon_color: Vec3::new(0.22, 0.11, 0.07),
            ground_color: Vec3::new(0.04, 0.035, 0.03),
            ambient_sky_color: Vec3::new(0.035, 0.045, 0.08),
            ambient_ground_color: Vec3::new(0.02, 0.016, 0.012),
            ambient_intensity: 1.0,
            exposure: 1.0,
            ..Environment::default()
        });
        // Evening sun: about 8 degrees above the horizon, from the west-south-west,
        // orange, dim, with a larger disk for visibly soft shadows.
        w.spawn((
            Name("Sun".into()),
            Transform {
                translation: Vec3::new(0.0, 8.0, 0.0),
                rotation: rotation_looking_along(Vec3::new(0.9, -0.14, -0.35)),
                scale: Vec3::ONE,
            },
            DirectionalLight {
                color: Vec3::new(1.0, 0.55, 0.28),
                illuminance: 2.5,
                angular_radius_deg: 0.5,
                cast_shadows: true,
            },
        ));
        let warm = Vec3::new(1.0, 0.78, 0.5);
        let points: [(&str, Vec3, Vec3, f32, f32); 16] = [
            // Inside the half-roofed corridor (x 12.3..14.3).
            (
                "corridor_light_0",
                Vec3::new(13.3, 2.4, 0.0),
                warm,
                12.0,
                6.0,
            ),
            (
                "corridor_light_1",
                Vec3::new(13.3, 2.6, 4.5),
                warm,
                12.0,
                6.0,
            ),
            (
                "corridor_light_2",
                Vec3::new(13.3, 2.6, 7.5),
                warm,
                12.0,
                6.0,
            ),
            (
                "corridor_light_3",
                Vec3::new(13.3, 2.4, 12.0),
                warm,
                12.0,
                6.0,
            ),
            // One colored light next to each pillar.
            (
                "pillar_light_red",
                Vec3::new(-11.0, 2.8, -4.0),
                Vec3::new(1.0, 0.15, 0.1),
                30.0,
                9.0,
            ),
            (
                "pillar_light_green",
                Vec3::new(-11.0, 2.8, 4.0),
                Vec3::new(0.2, 1.0, 0.25),
                30.0,
                9.0,
            ),
            (
                "pillar_light_blue",
                Vec3::new(-5.0, 2.8, -4.0),
                Vec3::new(0.2, 0.4, 1.0),
                30.0,
                9.0,
            ),
            (
                "pillar_light_magenta",
                Vec3::new(-5.0, 2.8, 4.0),
                Vec3::new(1.0, 0.2, 0.9),
                30.0,
                9.0,
            ),
            // Crates, platform, ledge.
            (
                "crate_light",
                Vec3::new(-1.0, 2.2, 6.8),
                Vec3::new(1.0, 0.55, 0.2),
                15.0,
                7.0,
            ),
            (
                "crate_d_light",
                Vec3::new(3.6, 2.0, 3.8),
                Vec3::new(0.3, 0.9, 1.0),
                12.0,
                6.0,
            ),
            (
                "platform_light",
                Vec3::new(8.75, 3.0, -13.5),
                warm,
                20.0,
                8.0,
            ),
            (
                "ledge_light",
                Vec3::new(-9.0, 1.6, -13.5),
                Vec3::new(0.6, 0.3, 1.0),
                12.0,
                6.0,
            ),
            // Wall lamps on the outer walls.
            (
                "wall_lamp_north",
                Vec3::new(0.0, 3.0, -18.3),
                warm,
                10.0,
                10.0,
            ),
            (
                "wall_lamp_west",
                Vec3::new(-18.3, 3.0, 0.0),
                warm,
                10.0,
                10.0,
            ),
            (
                "wall_lamp_east",
                Vec3::new(18.3, 3.0, -10.0),
                warm,
                10.0,
                10.0,
            ),
            (
                "wall_lamp_south",
                Vec3::new(0.0, 3.0, 18.3),
                warm,
                10.0,
                10.0,
            ),
        ];
        for (name, position, color, intensity, range) in points {
            w.spawn((
                Name(name.into()),
                Transform::from_translation(position),
                PointLight {
                    color,
                    intensity,
                    range,
                    radius: 0.1,
                    cast_shadows: true,
                },
            ));
        }
        let spots: [(&str, Vec3, Vec3, Vec3); 4] = [
            // Straight down onto the spawn point.
            (
                "spawn_spot",
                Vec3::new(0.0, 6.0, 0.0),
                Vec3::NEG_Y,
                Vec3::new(1.0, 0.95, 0.85),
            ),
            // Onto the platform and its stairs.
            (
                "platform_spot",
                Vec3::new(6.0, 5.5, -7.0),
                Vec3::new(0.3, -0.7, -0.65),
                Vec3::ONE,
            ),
            // Onto the crate stack.
            (
                "crates_spot",
                Vec3::new(-1.0, 5.0, 3.5),
                Vec3::new(0.0, -0.75, 0.66),
                Vec3::new(1.0, 0.85, 0.6),
            ),
            // Onto crate_e in the far corner.
            (
                "corner_spot",
                Vec3::new(-10.0, 5.0, 9.0),
                Vec3::new(-0.6, -0.7, 0.6),
                Vec3::new(0.5, 0.7, 1.0),
            ),
        ];
        for (name, position, direction, color) in spots {
            w.spawn((
                Name(name.into()),
                Transform {
                    translation: position,
                    rotation: rotation_looking_along(direction),
                    scale: Vec3::ONE,
                },
                SpotLight {
                    color,
                    intensity: 90.0,
                    range: 16.0,
                    radius: 0.08,
                    inner_angle_deg: 18.0,
                    outer_angle_deg: 28.0,
                    cast_shadows: true,
                },
            ));
        }
        w
    }

    /// Rewrite `scenes/lights_demo.json` from [`lights_demo_world`]:
    /// `cargo test -p lg_game -- --ignored write_lights_demo_scene`.
    #[test]
    #[ignore = "writes scenes/lights_demo.json"]
    fn write_lights_demo_scene() {
        let mut w = lights_demo_world();
        let scene = save_scene(&mut w, &EntityFilter::default()).unwrap();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(LIGHTS_DEMO);
        std::fs::write(&path, scene.to_json() + "\n").unwrap();
    }

    /// The committed demo scene loads as a level and keeps its lights (no default sun
    /// added: it has its own), with its own evening Environment.
    #[test]
    fn lights_demo_scene_loads_with_its_lights() {
        use lg_engine::{PointLight, SpotLight};
        let path = resolve_from_root(PathBuf::from(LIGHTS_DEMO));
        let level = load_level(&path).expect("scenes/lights_demo.json");
        let mut w = world();
        spawn_level(&mut w, &level).unwrap();
        assert_eq!(w.query_ref::<&DirectionalLight>().count(), 1);
        assert_eq!(w.query_ref::<&PointLight>().count(), 16);
        assert_eq!(w.query_ref::<&SpotLight>().count(), 4);
        let env = w.resource::<Environment>().unwrap();
        assert!(env.zenith_color.y < 0.1, "a dusk sky: {env:?}");
        // Saving it again gives the same scene (lights and resources round-trip).
        let again = save_scene(&mut w, &EntityFilter::default()).unwrap();
        assert_eq!(again, level.scene.unwrap());
    }
}
