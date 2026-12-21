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

/// The engine's default level, relative to an asset root: the box-only test level
/// (`apps/levelgen`). It is also the *mesh library* of every scene-file level (see
/// [`load_level`]), so scene files can name its meshes (`crate_cube/0`, ...).
pub const DEFAULT_LEVEL: &str = "assets/levels/test_level.glb";

/// `LIGHTGO_LEVEL`, else the installed game's default level ([`crate::project`]), else
/// [`DEFAULT_LEVEL`]. Relative paths are tried from the current directory first, then in
/// the asset roots: the game project, then the engine (`lg_core::paths`), so `cargo run`
/// works from anywhere in the repository or the game folder.
#[must_use]
pub fn level_path() -> PathBuf {
    let path = std::env::var_os("LIGHTGO_LEVEL")
        .filter(|v| !v.is_empty())
        .map_or_else(
            || PathBuf::from(crate::project::default_level()),
            PathBuf::from,
        );
    resolve_from_root(path)
}

/// `path` as is if it exists (or is absolute), else in the first asset root that has it
/// (see `lg_core::paths::resolve`); unchanged if none has it, so the load error names it.
fn resolve_from_root(path: PathBuf) -> PathBuf {
    lg_core::paths::resolve_or_keep(path)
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

/// The meshes a level may use, by name: the meshes of the loaded glTF file plus those of
/// the scene's extra *mesh libraries* (which the renderer uploads). [`StaticMesh`]
/// components name one of them.
///
/// Names are the asset loader's mesh names (`"<glTF mesh name>/<primitive>"`, e.g.
/// `"crate_cube/0"`); a library's are prefixed with its file stem
/// (`"DamagedHelmet/mesh_helmet_LP_13930damagedHelmet/0"`). If two meshes have the same
/// name, the later ones get a `#<index>` suffix so every name is unique.
#[derive(Debug, Clone, Default)]
pub struct MeshLibrary {
    /// Index = mesh index in the merged `SceneAsset` (= the renderer's scene mesh index).
    names: Vec<String>,
    by_name: HashMap<String, u32>,
    /// The extra glTF files, in load order (the level file itself is not listed).
    libraries: Vec<LibraryInfo>,
}

/// One mesh library (an extra glTF file) of a level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryInfo {
    /// Project-relative path as written in the scene (`mesh_libraries`).
    pub path: String,
    /// Prefix of its mesh names (the file stem, made unique).
    pub prefix: String,
    /// How many meshes it added (0 if it failed).
    pub meshes: usize,
    /// Why it could not be loaded (missing file, not allowed, invalid glTF). Its meshes
    /// are then *unavailable*: entities naming them are kept (and saved again) but not
    /// drawn, so a scene still loads on a machine without the optional asset.
    pub error: Option<String>,
}

impl MeshLibrary {
    /// Name every mesh of `scene`.
    #[must_use]
    pub fn from_scene(scene: &SceneAsset) -> Self {
        let mut lib = Self::default();
        lib.push_names(scene.meshes.iter().map(|m| m.name.clone()));
        lib
    }

    fn push_names(&mut self, names: impl IntoIterator<Item = String>) {
        for mut name in names {
            let i = self.names.len();
            if self.by_name.contains_key(&name) {
                name = format!("{name}#{i}");
            }
            let index = u32::try_from(i).unwrap_or(u32::MAX);
            self.by_name.insert(name.clone(), index);
            self.names.push(name);
        }
    }

    /// Record a library whose meshes were appended (in this order) to the scene, so its
    /// mesh names are the next indices. `names` are the already prefixed mesh names.
    pub fn add_library(&mut self, info: LibraryInfo, names: impl IntoIterator<Item = String>) {
        self.push_names(names);
        self.libraries.push(info);
    }

    /// The extra glTF files of the level.
    #[must_use]
    pub fn libraries(&self) -> &[LibraryInfo] {
        &self.libraries
    }

    /// A unique name prefix for a library file: its stem (`assets/x/Helmet.glb` ->
    /// `Helmet`), with `_2`, `_3`... if another library already uses it.
    #[must_use]
    pub fn prefix_for(&self, path: &str) -> String {
        let stem = Path::new(path).file_stem().map_or_else(
            || "library".to_owned(),
            |s| s.to_string_lossy().into_owned(),
        );
        let mut used: HashSet<String> = self.libraries.iter().map(|l| l.prefix.clone()).collect();
        unique_name(&stem, &mut used)
    }

    /// Does `name` belong to a library that failed to load (see [`LibraryInfo::error`])?
    #[must_use]
    pub fn is_unavailable(&self, name: &str) -> bool {
        self.libraries.iter().any(|l| {
            l.error.is_some()
                && name
                    .strip_prefix(l.prefix.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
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
            let libs = if self.libraries.is_empty() {
                String::new()
            } else {
                format!(
                    " (mesh libraries: {})",
                    self.libraries
                        .iter()
                        .map(|l| match &l.error {
                            None => format!("{} as \"{}/...\"", l.path, l.prefix),
                            Some(e) => format!("{} NOT LOADED: {e}", l.path),
                        })
                        .collect::<Vec<_>>()
                        .join("; ")
                )
            };
            format!(
                "StaticMesh mesh {name:?} is not a loaded mesh{close}; only meshes of the level \
                 file and its mesh libraries can be used{libs}: {}",
                self.names.join(", ")
            )
        })
    }

    /// Check that every [`StaticMesh`] in `world` names a loaded mesh (or one of a
    /// library that is unavailable on this machine, see [`LibraryInfo::error`]).
    ///
    /// # Errors
    /// The first bad entity, with its name and the valid mesh names.
    pub fn validate_world(&self, world: &World) -> Result<(), String> {
        for (e, mesh) in world.query_ref::<(Entity, &StaticMesh)>() {
            if self.is_unavailable(&mesh.mesh) {
                continue;
            }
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

/// The mesh libraries for a `status` reply (MCP / remote tools): path, name prefix, mesh
/// count, and the error of those that did not load.
#[must_use]
pub fn libraries_json(library: &MeshLibrary) -> serde_json::Value {
    library
        .libraries()
        .iter()
        .map(|l| {
            serde_json::json!({
                "path": l.path,
                "prefix": format!("{}/", l.prefix),
                "meshes": l.meshes,
                "loaded": l.error.is_none(),
                "error": l.error,
            })
        })
        .collect()
}

/// The project root: the game project's folder (`lg_core::paths::game_root`): where
/// its `scenes/` and `assets/` are and the root of the file allowlist given to tools.
/// Without an installed game: the current directory if it holds `assets/` or `scenes/`,
/// else the engine's source tree (so `cargo run` works from anywhere in the repository).
#[must_use]
pub fn project_root() -> PathBuf {
    lg_core::paths::game_root()
}

/// Load the mesh libraries `paths` (project-relative, checked by `paths_policy`) and
/// append their meshes to `meshes` / `library`. A library that cannot be loaded is
/// recorded with its error and a warning; the others still load.
pub fn load_mesh_libraries(
    meshes: &mut SceneAsset,
    library: &mut MeshLibrary,
    paths: &[String],
    paths_policy: &lg_command::ScenePaths,
) {
    for path in paths {
        let prefix = library.prefix_for(path);
        let loaded = paths_policy
            .resolve_gltf(path)
            .map_err(|e| e.to_string())
            .and_then(|file| lg_assets::load_gltf(&file).map_err(|e| format!("{e:#}")));
        match loaded {
            Ok(asset) => {
                let range = meshes.append_library(asset, &prefix);
                let names: Vec<String> = meshes.meshes[range.clone()]
                    .iter()
                    .map(|m| m.name.clone())
                    .collect();
                log::info!(
                    "mesh library {path}: {} mesh(es) as \"{prefix}/...\"",
                    range.len()
                );
                library.add_library(
                    LibraryInfo {
                        path: path.clone(),
                        prefix,
                        meshes: range.len(),
                        error: None,
                    },
                    names,
                );
            }
            Err(error) => {
                log::warn!(
                    "mesh library {path} not loaded: {error}. Entities using its meshes are \
                     kept but not drawn (run scripts/fetch_sample_assets for the sample models)"
                );
                library.add_library(
                    LibraryInfo {
                        path: path.clone(),
                        prefix,
                        meshes: 0,
                        error: Some(error),
                    },
                    [],
                );
            }
        }
    }
}

/// Load every mesh again from disk (hot reload of a glTF file, see `crate::hot_reload`):
/// the level's base glTF (`level` itself for a glTF level, [`DEFAULT_LEVEL`] for a scene
/// level) followed by `libraries` in order, exactly as at startup. Same file list = same
/// mesh names, so entities' `StaticMesh` names keep resolving (indices may move if a
/// file gained or lost meshes; apps look names up each frame).
///
/// The caller uploads the result with `Renderer::load_scene`, which waits for the GPU to
/// be idle before freeing the old buffers, textures and BLASes (see
/// `docs/learn/23-prefabs-and-hot-reload.md`).
///
/// # Errors
/// If the base glTF cannot be read (libraries that fail are recorded, as at startup).
pub fn reload_meshes(
    level: &Path,
    libraries: &[String],
    paths_policy: &lg_command::ScenePaths,
) -> anyhow::Result<(SceneAsset, MeshLibrary)> {
    use anyhow::Context;
    let base = if is_scene_path(level) {
        resolve_from_root(PathBuf::from(DEFAULT_LEVEL))
    } else {
        level.to_owned()
    };
    let mut meshes = lg_assets::load_gltf(&base)
        .with_context(|| format!("failed to load {}", base.display()))?;
    let mut library = MeshLibrary::from_scene(&meshes);
    load_mesh_libraries(&mut meshes, &mut library, libraries, paths_policy);
    Ok((meshes, library))
}

/// A level ready to be spawned: the mesh library (the glTF file the renderer uploads)
/// and, for scene-file levels, the entities to spawn.
#[derive(Debug, Clone)]
pub struct LoadedLevel {
    /// The file the level came from (`.glb`/`.gltf` or a `.json` scene).
    pub path: PathBuf,
    /// The meshes to upload. For a glTF level that is the level itself; for a scene file
    /// it is the default level ([`DEFAULT_LEVEL`]), used as a library, followed by the
    /// meshes of the scene's `mesh_libraries` (names prefixed, see [`MeshLibrary`]).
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

    /// Is this a scene-file level (entities from a `.json` scene) rather than a glTF one?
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
    // The game's file policy: project root + its scene folders (`project::scene_paths`).
    load_level_with(path, &crate::project::scene_paths())
}

/// [`load_level`] with an explicit file policy for the scene's `mesh_libraries` (project
/// root and allowed folders).
///
/// # Errors
/// If the level file or the default mesh library cannot be read or parsed. A missing
/// *extra* mesh library is not an error (see [`LibraryInfo::error`]).
pub fn load_level_with(
    path: &Path,
    paths_policy: &lg_command::ScenePaths,
) -> anyhow::Result<LoadedLevel> {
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
    let mut meshes = lg_assets::load_gltf(&library_path).with_context(|| {
        format!(
            "failed to load the mesh library {} for scene level {}",
            library_path.display(),
            path.display()
        )
    })?;
    let mut library = MeshLibrary::from_scene(&meshes);
    load_mesh_libraries(
        &mut meshes,
        &mut library,
        &scene.mesh_libraries,
        paths_policy,
    );
    Ok(LoadedLevel {
        path: path.to_owned(),
        library,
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
        // A glTF level has no instances, but tools may open or paste a scene with prefab
        // instances into this world later: give it the game's prefab folder now.
        if world.resource::<lg_command::PrefabLibrary>().is_none() {
            world.insert_resource(lg_command::PrefabLibrary::new(crate::project::scene_paths()));
        }
        let n = spawn_gltf_nodes(world, &level.meshes).len();
        let sun = ensure_default_lighting(world);
        return Ok(n + usize::from(sun.is_some()));
    };
    // Remember the scene's libraries (missing ones too), so saving writes them back.
    world.insert_resource(lg_command::MeshLibraries(scene.mesh_libraries.clone()));
    // Prefab instances are expanded on load: the server, local play and collision see
    // plain entities. Their files come from the game's folders (same allowlist as
    // scenes), unless the caller already gave the world a library.
    if world.resource::<lg_command::PrefabLibrary>().is_none() {
        world.insert_resource(lg_command::PrefabLibrary::new(crate::project::scene_paths()));
    }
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
        if level.library.is_unavailable(&mesh.mesh) {
            log::warn!(
                "{}: entity {} ({}) uses mesh {:?} of a mesh library that is not loaded: \
                 kept, not drawn",
                level.path.display(),
                e.id,
                e.name.as_deref().unwrap_or("unnamed"),
                mesh.mesh
            );
            continue;
        }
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

/// Replace the level entities of `world` with `scene` (hot reload of a scene file):
/// every entity with an id except players is despawned, then the scene is imported with
/// its ids (plus the default sun, like every level load), as **one** command batch. With
/// a `history` the reload is one undo step (the editor); without, it is not recorded.
/// All-or-nothing: if the new file does not load, the world is unchanged.
///
/// Ids are kept, so tools, the editor's selection and undo steps still address the same
/// entities when the file kept them.
///
/// # Errors
/// If the scene does not fit the registered types (nothing changes then).
pub fn reload_scene(
    world: &mut World,
    mut scene: lg_command::Scene,
    history: Option<&mut lg_command::History>,
) -> anyhow::Result<usize> {
    use lg_command::{Command, EntityRef};
    add_default_sun(&mut scene);
    scene
        .entities
        .retain(|e| !e.components.contains_key("Player"));
    lg_command::identity::ensure_ids(world);
    // Instance members go with their root (despawning the root despawns them).
    let mut ids: Vec<u64> = world
        .query_ref::<(
            &lg_command::EntityId,
            Option<&lg_engine::Player>,
            Option<&lg_command::PrefabMember>,
        )>()
        .filter(|(_, player, _)| player.is_none())
        .filter(|(id, _, member)| member.is_none_or(|m| m.instance == id.0))
        .map(|(id, _, _)| id.0)
        .collect();
    ids.sort_unstable();
    let count = scene.entities.len() + scene.instances.len();
    let mut commands: Vec<Command> = ids
        .into_iter()
        .map(|id| Command::Despawn {
            entity: EntityRef::Id(id),
        })
        .collect();
    commands.push(Command::ImportScene {
        scene,
        keep_ids: true,
    });
    let batch = Command::Batch { commands };
    match history {
        Some(h) => h.execute(world, &batch),
        None => lg_command::execute(world, &batch),
    }
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(count)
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
/// in the scene, prefab instances included). Returns whether it added one.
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
    // Above every id in the file: entities and prefab instances (whose members derive
    // their ids from the instance id; plain entity ids may be such derived ids too, after
    // an unpack, so map those back to their instance id).
    let id = scene
        .entities
        .iter()
        .map(|e| e.id)
        .chain(scene.instances.iter().map(|i| i.id))
        .map(|id| {
            if id >= lg_command::prefab::DERIVED_ID_START {
                id >> 32
            } else {
                id
            }
        })
        .max()
        .unwrap_or(0)
        + 1;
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

    // ---- the GI demo scene (scenes/gi_demo.json) --------------------------------------

    /// Path of the committed global illumination demo scene.
    const GI_DEMO: &str = "scenes/gi_demo.json";

    /// The GI test room (docs/learn/20): a closed 8 x 4 x 13 m room of plain light grey
    /// boxes with one saturated red wall (west, x = -4), lit only by a steep sun through
    /// a 2 x 2 m hole in the ceiling. Everything outside the sun patch is lit *only*
    /// indirectly, so with GI off the room is the flat ambient, with GI on it is the
    /// bounce: the floor near the red wall turns pink, the shadowed walls brighten.
    /// The player spawns at (0, 0, 3) looking down -Z, into the room.
    fn gi_demo_world() -> World {
        use lg_engine::GiVolume;
        use lg_engine::lights::rotation_looking_along;
        use lg_math::{Vec3, Vec4};
        let mut w = world();
        // A daytime sky, little flat ambient: the point of the room is that the shadowed
        // parts are lit by the bounce, not by the ambient constant. A closed room: no sky
        // light at all (docs/learn/30), only the sun through the hole and its bounces.
        // Auto exposure, so the dark room is shown adapted (within the default range).
        w.insert_resource(Environment {
            ambient_intensity: 0.35,
            sky_light: false,
            exposure_mode: lg_engine::ExposureMode::Auto,
            ..Environment::default()
        });
        let grey = MaterialOverride {
            base_color: Vec4::new(0.7, 0.7, 0.7, 1.0),
            roughness: Some(0.9),
            ..MaterialOverride::default()
        };
        let red = MaterialOverride {
            base_color: Vec4::new(0.8, 0.04, 0.03, 1.0),
            roughness: Some(0.9),
            ..MaterialOverride::default()
        };
        // (name, min, max, material): interior x -4..4, y 0..4, z -8..5; 0.3 m shell.
        let (t, lo, hi) = (0.3, Vec3::new(-4.0, 0.0, -8.0), Vec3::new(4.0, 4.0, 5.0));
        // The ceiling hole: x -1..1, z -4..-2.
        let (hole_lo, hole_hi) = ((-1.0, -4.0), (1.0, -2.0));
        let boxes: [(&str, Vec3, Vec3, MaterialOverride); 10] = [
            (
                "floor",
                Vec3::new(lo.x - t, -t, lo.z - t),
                Vec3::new(hi.x + t, 0.0, hi.z + t),
                grey,
            ),
            (
                "wall_red",
                Vec3::new(lo.x - t, 0.0, lo.z),
                Vec3::new(lo.x, hi.y, hi.z),
                red,
            ),
            (
                "wall_east",
                Vec3::new(hi.x, 0.0, lo.z),
                Vec3::new(hi.x + t, hi.y, hi.z),
                grey,
            ),
            (
                "wall_north",
                Vec3::new(lo.x - t, 0.0, lo.z - t),
                Vec3::new(hi.x + t, hi.y, lo.z),
                grey,
            ),
            (
                "wall_south",
                Vec3::new(lo.x - t, 0.0, hi.z),
                Vec3::new(hi.x + t, hi.y, hi.z + t),
                grey,
            ),
            // The ceiling: four slabs around the hole.
            (
                "ceiling_west",
                Vec3::new(lo.x - t, hi.y, lo.z - t),
                Vec3::new(hole_lo.0, hi.y + t, hi.z + t),
                grey,
            ),
            (
                "ceiling_east",
                Vec3::new(hole_hi.0, hi.y, lo.z - t),
                Vec3::new(hi.x + t, hi.y + t, hi.z + t),
                grey,
            ),
            (
                "ceiling_north",
                Vec3::new(hole_lo.0, hi.y, lo.z - t),
                Vec3::new(hole_hi.0, hi.y + t, hole_lo.1),
                grey,
            ),
            (
                "ceiling_south",
                Vec3::new(hole_lo.0, hi.y, hole_hi.1),
                Vec3::new(hole_hi.0, hi.y + t, hi.z + t),
                grey,
            ),
            // A block in the middle: it casts a shadow into the sun patch and shows
            // contact bounce on its sides.
            (
                "block",
                Vec3::new(1.2, 0.0, -6.0),
                Vec3::new(2.4, 1.2, -4.8),
                grey,
            ),
        ];
        for (name, min, max, material) in boxes {
            let center = (min + max) * 0.5;
            w.spawn((
                Name(name.into()),
                Transform {
                    translation: center,
                    rotation: lg_math::Quat::IDENTITY,
                    scale: max - min,
                },
                StaticMesh {
                    mesh: "stairs_cube/0".into(),
                },
                BoxCollider::default(),
                material,
            ));
        }
        // Steep noon sun, a little from the east and the south: the patch lands on the
        // floor between the spawn and the block, left of center (toward the red wall).
        w.spawn((
            Name("Sun".into()),
            Transform {
                translation: Vec3::new(0.0, 8.0, 0.0),
                rotation: rotation_looking_along(Vec3::new(-0.3, -0.9, -0.2)),
                scale: Vec3::ONE,
            },
            DirectionalLight {
                illuminance: 6.0,
                ..DirectionalLight::default()
            },
        ));
        // The probe volume: the room's interior, one probe per meter (9 x 5 x 14 = 630
        // probes; denser than the automatic 2 m because the room is small).
        w.spawn((
            Name("GI Volume".into()),
            Transform::from_translation((lo + hi) * 0.5),
            GiVolume {
                half_extents: (hi - lo) * 0.5,
                probe_spacing: 1.0,
                ..GiVolume::default()
            },
        ));
        w
    }

    /// Rewrite `scenes/gi_demo.json` from [`gi_demo_world`]:
    /// `cargo test -p lg_game -- --ignored write_gi_demo_scene`.
    #[test]
    #[ignore = "writes scenes/gi_demo.json"]
    fn write_gi_demo_scene() {
        let mut w = gi_demo_world();
        let scene = save_scene(&mut w, &EntityFilter::default()).unwrap();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(GI_DEMO);
        std::fs::write(&path, scene.to_json() + "\n").unwrap();
    }

    /// The committed GI demo loads with its probe volume (the one GI uses, not an
    /// automatic one), the spawn spot is free, and it saves back unchanged.
    #[test]
    fn gi_demo_scene_round_trips() {
        use lg_engine::{GiSource, GiVolume};
        let path = resolve_from_root(PathBuf::from(GI_DEMO));
        let level = load_level(&path).expect("scenes/gi_demo.json");
        let mut w = world();
        spawn_level(&mut w, &level).unwrap();
        assert_eq!(w.query_ref::<&GiVolume>().count(), 1);
        assert_eq!(w.query_ref::<&DirectionalLight>().count(), 1);
        // A closed room: no sky light, auto exposure (docs/learn/30).
        let env = w.resource::<Environment>().unwrap();
        assert!(!env.sky_light);
        assert_eq!(env.exposure_mode, lg_engine::ExposureMode::Auto);
        let source = lg_engine::gi_source(&w, None);
        assert!(matches!(source, GiSource::Volume(..)), "{source:?}");
        let (grid, _) = source.grid().unwrap();
        assert_eq!(grid.counts, [9, 5, 14]);
        // The player spawns inside the room.
        let boxes = AabbWorld::from_aabbs(collision_boxes(&w));
        let (spawn, _) = crate::spawn::spawn_point(0, &boxes, &MoveConfig::default());
        assert!(
            spawn.z > 2.0 && spawn.z < 5.0 && spawn.x.abs() < 4.0,
            "{spawn}"
        );
        let again = save_scene(&mut w, &EntityFilter::default()).unwrap();
        assert_eq!(again, level.scene.unwrap());
        // And it matches the generator (regenerate with write_gi_demo_scene).
        let mut generated = gi_demo_world();
        let fresh = save_scene(&mut generated, &EntityFilter::default()).unwrap();
        assert_eq!(fresh, again);
    }

    // ---- the PBR demo scene (scenes/pbr_demo.json) ------------------------------------

    /// Path of the committed PBR demo scene, relative to the workspace root.
    const PBR_DEMO: &str = "scenes/pbr_demo.json";

    /// The sample models it uses (downloaded by scripts/fetch_sample_assets.*).
    const PBR_DEMO_LIBRARIES: [&str; 4] = [
        "assets/external/DamagedHelmet/glTF-Binary/DamagedHelmet.glb",
        "assets/external/MetalRoughSpheres/glTF-Binary/MetalRoughSpheres.glb",
        "assets/external/AlphaBlendModeTest/glTF-Binary/AlphaBlendModeTest.glb",
        "assets/external/FlightHelmet/glTF/FlightHelmet.gltf",
    ];

    /// The demo: the textured test level in daylight, and in front of the spawn point
    /// four Khronos sample models placed by entities (library meshes are in their own
    /// local space, so each entity applies what the file's node transform did).
    fn pbr_demo_scene() -> lg_command::Scene {
        use lg_math::{Quat, Vec3};
        let mut w = world();
        spawn_gltf_nodes(&mut w, &test_level());
        ensure_default_lighting(&mut w);
        // glTF files are Y-up already, but these two models were exported with a node
        // rotating them upright (+90° and -90° about X).
        let x_up = Quat::from_xyzw(
            core::f32::consts::FRAC_1_SQRT_2,
            0.0,
            0.0,
            core::f32::consts::FRAC_1_SQRT_2,
        );
        let x_down = x_up.conjugate();
        let mut place = |name: &str, mesh: &str, translation: Vec3, rotation: Quat, scale: f32| {
            w.spawn((
                Name(name.into()),
                Transform {
                    translation,
                    rotation,
                    scale: Vec3::splat(scale),
                },
                StaticMesh { mesh: mesh.into() },
            ));
        };
        place(
            "damaged_helmet",
            "DamagedHelmet/mesh_helmet_LP_13930damagedHelmet/0",
            Vec3::new(0.0, 1.55, -3.0),
            x_up,
            0.45,
        );
        for (i, mesh) in [
            "Spheres",
            "Spheres.001",
            "Spheres.002",
            "Spheres.003",
            "Spheres.004",
        ]
        .into_iter()
        .enumerate()
        {
            place(
                &format!("metal_rough_spheres_{i}"),
                &format!("MetalRoughSpheres/{mesh}/0"),
                Vec3::new(0.0, 2.9, -10.0),
                x_down,
                0.45,
            );
        }
        for (name, x) in [
            ("TestOpaque", -3.0),
            ("TestBlend", -1.5),
            ("TestCutoff25", 0.0),
            ("TestCutoffDefault", 1.5),
            ("TestCutoff75", 3.0),
        ] {
            place(
                &format!("alpha_{name}"),
                &format!("AlphaBlendModeTest/{name}Mesh/0"),
                Vec3::new(-5.5 + 0.6 * x, 0.0, -6.0),
                Quat::IDENTITY,
                0.6,
            );
        }
        for mesh in [
            "Hose_low",
            "RubberWood_low",
            "GlassPlastic_low",
            "MetalParts_low",
            "LeatherParts_low",
            "Lenses_low",
        ] {
            place(
                &format!("flight_helmet_{mesh}"),
                &format!("FlightHelmet/{mesh}/0"),
                Vec3::new(3.2, 0.0, -4.5),
                Quat::IDENTITY,
                3.0,
            );
        }
        // A chrome and a gold override on two crates: MaterialOverride's PBR fields.
        for (name, color, roughness) in [
            ("crate_a", lg_math::Vec4::new(0.95, 0.95, 0.95, 1.0), 0.15),
            ("crate_b", lg_math::Vec4::new(1.0, 0.78, 0.34, 1.0), 0.3),
        ] {
            let e = lg_command::identity::find_by_name(&w, name)[0];
            w.insert(
                e,
                MaterialOverride {
                    base_color: color,
                    roughness: Some(roughness),
                    metallic: Some(1.0),
                    emissive: None,
                },
            );
        }
        let mut scene = save_scene(&mut w, &EntityFilter::default()).unwrap();
        scene.mesh_libraries = PBR_DEMO_LIBRARIES.map(str::to_owned).to_vec();
        scene
    }

    /// Rewrite `scenes/pbr_demo.json`:
    /// `cargo test -p lg_game -- --ignored write_pbr_demo_scene`.
    #[test]
    #[ignore = "writes scenes/pbr_demo.json"]
    fn write_pbr_demo_scene() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(PBR_DEMO);
        std::fs::write(&path, pbr_demo_scene().to_json() + "\n").unwrap();
    }

    /// The committed demo is what the generator writes.
    #[test]
    fn pbr_demo_scene_is_up_to_date() {
        let text = std::fs::read_to_string(resolve_from_root(PathBuf::from(PBR_DEMO))).unwrap();
        assert_eq!(
            lg_command::Scene::from_json(&text).unwrap(),
            pbr_demo_scene(),
            "scenes/pbr_demo.json is stale: cargo test -p lg_game -- --ignored write_pbr_demo_scene"
        );
    }

    /// Without the downloaded sample models (here: a project root that has none), the
    /// demo still loads: the libraries are listed as not loaded, their entities are kept
    /// (and saved again, with the library list) but not drawable.
    #[test]
    fn pbr_demo_loads_without_external_assets() {
        let empty_root = std::env::temp_dir().join(format!("lg_no_assets_{}", std::process::id()));
        std::fs::create_dir_all(empty_root.join("assets")).unwrap();
        let policy = lg_command::ScenePaths::new(&empty_root);
        let path = resolve_from_root(PathBuf::from(PBR_DEMO));
        let level = load_level_with(&path, &policy).unwrap();
        std::fs::remove_dir_all(&empty_root).ok();
        assert_eq!(level.library.libraries().len(), 4);
        assert!(level.library.libraries().iter().all(|l| l.error.is_some()));
        assert_eq!(level.meshes.meshes.len(), test_level().meshes.len());
        assert!(
            level
                .library
                .is_unavailable("DamagedHelmet/mesh_helmet_LP_13930damagedHelmet/0")
        );
        assert!(!level.library.is_unavailable("DamagedHelmetX/a/0"));
        let mut w = world();
        let n = spawn_level(&mut w, &level).unwrap();
        assert_eq!(n, level.scene.as_ref().unwrap().entities.len());
        // Edits keep validating (unavailable meshes are tolerated, unknown ones are not).
        assert_eq!(level.library.validate_world(&w), Ok(()));
        let err = level.library.resolve("teapot").unwrap_err();
        assert!(err.contains("NOT LOADED"), "{err}");
        // Saving keeps the library list and the entities.
        let again = save_scene(&mut w, &EntityFilter::default()).unwrap();
        assert_eq!(
            again.mesh_libraries,
            PBR_DEMO_LIBRARIES.map(str::to_owned).to_vec()
        );
        assert_eq!(again, level.scene.unwrap());
    }

    /// Mesh libraries: names prefixed by the file stem, indices after the level's,
    /// round trip through a scene file, and a clear error that lists library meshes.
    #[test]
    fn scene_with_mesh_libraries_round_trips() {
        // Use the test level itself as an extra library (it is always there).
        let mut w = world();
        spawn_gltf_nodes(&mut w, &test_level());
        run(
            &mut w,
            r#"{"op": "spawn", "name": "Copy", "components": {"Transform": {}, "StaticMesh": {"mesh": "test_level/crate_cube/0"}}}"#,
        );
        let mut scene = save_scene(&mut w, &EntityFilter::default()).unwrap();
        scene.mesh_libraries = vec![DEFAULT_LEVEL.to_owned()];
        let json = scene.to_json();
        assert!(json.contains(r#""mesh_libraries": ["#), "{json}");
        let path = std::env::temp_dir().join(format!("lg_game_libs_{}.json", std::process::id()));
        std::fs::write(&path, &json).unwrap();
        let level = load_level(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let base = test_level().meshes.len();
        assert_eq!(level.meshes.meshes.len(), 2 * base);
        assert_eq!(
            level.library.index_of("test_level/crate_cube/0"),
            Some(base as u32 + 6)
        );
        assert_eq!(level.library.libraries()[0].prefix, "test_level");
        assert_eq!(level.library.libraries()[0].meshes, base);
        let mut loaded = world();
        spawn_level(&mut loaded, &level).unwrap();
        let again = save_scene(&mut loaded, &EntityFilter::default()).unwrap();
        assert_eq!(again.mesh_libraries, vec![DEFAULT_LEVEL.to_owned()]);
        // Errors list library meshes too.
        let err = level.library.resolve("test_level/crate").unwrap_err();
        assert!(err.contains("test_level/crate_cube/0"), "{err}");
        assert!(err.contains("as \"test_level/...\""), "{err}");
        // A second library with the same stem gets a unique prefix.
        assert_eq!(level.library.prefix_for("x/test_level.glb"), "test_level_2");
        // Paths outside the allowed folders are refused, not loaded.
        let mut meshes = test_level();
        let mut lib = MeshLibrary::from_scene(&meshes);
        load_mesh_libraries(
            &mut meshes,
            &mut lib,
            &[
                "../secret.glb".to_owned(),
                "scenes/lights_demo.json".to_owned(),
            ],
            &lg_command::ScenePaths::new(project_root()),
        );
        let errors: Vec<&str> = lib
            .libraries()
            .iter()
            .filter_map(|l| l.error.as_deref())
            .collect();
        assert_eq!(errors.len(), 2);
        assert!(errors[0].contains("`..` is not allowed"), "{errors:?}");
        assert!(errors[1].contains("only .glb/.gltf files"), "{errors:?}");
    }

    /// A scene with a prefab instance loads expanded (collision included), and a hot
    /// reload of the scene file replaces the level in a headless world, keeping ids.
    #[test]
    fn prefab_scenes_load_expanded_and_reload_in_place() {
        let root = std::env::temp_dir().join(format!("lg_game_reload_{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("scenes")).unwrap();
        std::fs::create_dir_all(root.join("prefabs")).unwrap();
        std::fs::write(
            root.join("prefabs/block.prefab.json"),
            serde_json::json!({"format": "lightgo.prefab", "format_version": 1, "entities": [
                {"id": 1, "name": "body", "components": {"Transform": {},
                    "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {}}},
                {"id": 2, "name": "top", "components": {"Transform": {"translation": [0, 1, 0]},
                    "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {}}}]})
            .to_string(),
        )
        .unwrap();
        let scene = |x: f32| {
            serde_json::json!({"format": "lightgo.scene", "format_version": 2,
                "entities": [{"id": 1, "name": "floor", "components": {
                    "Transform": {"scale": [20, 1, 20]}, "StaticMesh": {"mesh": "floor_cube/0"},
                    "BoxCollider": {}}}],
                "instances": [{"id": 2, "name": "block_1", "prefab": "prefabs/block.prefab.json",
                    "transform": {"translation": [x, 1, 0]}}]})
            .to_string()
        };
        let file = root.join("scenes/r.json");
        std::fs::write(&file, scene(3.0)).unwrap();
        let policy = lg_command::ScenePaths::new(&root);
        let level = load_level_with(&file, &policy).unwrap();
        let mut world = World::new();
        register_world_types(&mut world);
        world.insert_resource(lg_command::PrefabLibrary::new(policy.clone()));
        spawn_level(&mut world, &level).unwrap();
        // floor + 2 block entities + the default sun.
        assert_eq!(world.len(), 4);
        assert_eq!(
            collision_boxes(&world).len(),
            3,
            "instances collide like any entity"
        );
        let top = lg_command::identity::find_by_name(&world, "block_1/top")[0];
        let top_id = lg_command::identity::id_of(&world, top).unwrap();
        assert_eq!(world.get::<Transform>(top).unwrap().translation.x, 3.0);

        // The file changes on disk: reload it into the same world.
        std::fs::write(&file, scene(-5.0)).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        let mut history = History::new();
        let n = reload_scene(
            &mut world,
            lg_command::Scene::from_json(&text).unwrap(),
            Some(&mut history),
        )
        .unwrap();
        assert_eq!(n, 3, "floor + instance + sun");
        let top = lg_command::identity::find_by_id(&world, top_id).expect("same id");
        assert_eq!(world.get::<Transform>(top).unwrap().translation.x, -5.0);
        assert_eq!(world.len(), 4);
        // One undo step back to the old file's state.
        history.undo(&mut world).unwrap();
        let top = lg_command::identity::find_by_id(&world, top_id).unwrap();
        assert_eq!(world.get::<Transform>(top).unwrap().translation.x, 3.0);
        // A broken file changes nothing.
        let mut bad = lg_command::Scene::from_json(&scene(1.0)).unwrap();
        bad.entities[0].components.insert(
            "BoxCollider",
            lg_reflect::Value::from_json(&serde_json::json!({"bogus": 1})),
        );
        assert!(reload_scene(&mut world, bad, None).is_err());
        assert_eq!(world.len(), 4);
        std::fs::remove_dir_all(&root).ok();
    }
}
