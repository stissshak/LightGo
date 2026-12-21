//! The edited document: the World being edited, its one undo history, the play session,
//! and the scene file it came from.
//!
//! Everything that changes the World goes through [`Doc::execute`] /
//! [`Doc::execute_merge`]: inspector edits, hierarchy actions, gizmo drags, menu commands.
//! Remote (MCP) commands run through the *same* `History` (`main.rs` hands it to
//! `RemoteEndpoint::pump_with_history`), so there is exactly one undo stack, whoever made
//! the change. Every mutation is also checked against the mesh library (a `StaticMesh`
//! must name an uploaded mesh) and rolled back if it fails, exactly like remote commands.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use lg_command::{
    ChangeEvent, Command, CommandError, EntityFilter, EntityRef, History, Response, Scene,
    ScenePaths, save_scene,
};
use lg_ecs::World;
use lg_engine::Aabb;
use lg_game::MeshLibrary;

use crate::play::PlaySession;

pub struct Doc {
    /// The world being edited. Untouched while playing (see `play.rs`).
    edit_world: World,
    /// `Some` while in play mode: the world shown and edited is the play copy.
    play: Option<PlaySession>,
    /// The active undo history (the play session gets a fresh one).
    history: History,
    /// The edit world's history, set aside during play.
    stashed_history: Option<History>,
    /// Meshes the renderer uploaded, by name (`StaticMesh` must name one).
    pub library: MeshLibrary,
    /// Local bounds of every mesh, by name (picking meshes without a collider, spawning
    /// new entities with a fitting `BoxCollider`).
    pub mesh_bounds: HashMap<String, Aabb>,
    /// Where scene files may be read and written (the same rules as the MCP tools).
    pub paths: ScenePaths,
    /// The scene file this document was opened from / saved to (project-relative), if any.
    pub scene_path: Option<String>,
    /// What was loaded at startup (for status and the window title).
    pub source: String,
    /// Changed since the last open/save.
    pub dirty: bool,
    /// Hashes of scene files as we last wrote/read them: our own Ctrl+S comes back from
    /// the file watcher as a change event, and must not reload the scene (hot reload).
    memo: lg_game::hot_reload::ContentMemo,
    /// `Some` while a prefab is open in isolation ("prefab document"), see
    /// [`Doc::open_prefab`]. The scene waits inside it.
    prefab: Option<PrefabEdit>,
}

/// A prefab open in isolation: the prefab's own world is `Doc::edit_world` (so every
/// tool, the renderer and MCP simply work on it), and the scene is set aside here, whole:
/// its world, its undo history, its file and dirty flag. Back swaps them again.
///
/// Why swap whole worlds instead of hiding the rest of the scene: the prefab file stores
/// the prefab in *its own space* (root at its own transform, nothing else around), and
/// that is exactly what this world holds; saving is then "export this world", and
/// nothing in the scene can be touched by accident while the prefab is open.
struct PrefabEdit {
    /// The prefab file (normalized, e.g. `prefabs/pillar.prefab.json`).
    path: String,
    /// Id of the prefab's root entity in the prefab world (saved first: the root).
    root: u64,
    /// The scene, set aside.
    scene_world: World,
    scene_history: History,
    scene_path: Option<String>,
    scene_dirty: bool,
}

/// What [`Doc::close_prefab`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosedPrefab {
    /// Back in the scene, nothing written.
    Discarded,
    /// The prefab was saved; the scene's instances were rebuilt from it.
    Saved,
}

/// [`Doc::open`] error: the scene needs mesh libraries the renderer has not loaded yet.
/// The UI imports them (`main.rs`, `import_library`) and opens the scene again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingLibraries {
    pub scene: String,
    pub libraries: Vec<String>,
}

impl std::fmt::Display for MissingLibraries {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} needs mesh libraries that are not loaded: {}",
            self.scene,
            self.libraries.join(", ")
        )
    }
}

impl std::error::Error for MissingLibraries {}

impl Doc {
    #[must_use]
    pub fn new(
        edit_world: World,
        library: MeshLibrary,
        mesh_bounds: HashMap<String, Aabb>,
        paths: ScenePaths,
        source: String,
    ) -> Self {
        let mut edit_world = edit_world;
        ensure_prefab_folder(&mut edit_world, &paths);
        Self {
            edit_world,
            play: None,
            history: History::new(),
            stashed_history: None,
            library,
            mesh_bounds,
            paths,
            scene_path: None,
            source,
            dirty: false,
            memo: lg_game::hot_reload::ContentMemo::default(),
            prefab: None,
        }
    }

    /// The world shown and edited right now (the play copy while playing).
    #[must_use]
    pub fn world(&self) -> &World {
        match &self.play {
            Some(p) => p.world(),
            None => &self.edit_world,
        }
    }

    /// The active world and history together (for the remote endpoint), plus the mesh
    /// library for its validation hook.
    /// The edit world (not the play world), e.g. for document-level resources.
    pub fn edit_world_mut(&mut self) -> &mut World {
        &mut self.edit_world
    }

    pub fn split(&mut self) -> (&mut World, &mut History, &MeshLibrary) {
        let world = match &mut self.play {
            Some(p) => p.world_mut(),
            None => &mut self.edit_world,
        };
        (world, &mut self.history, &self.library)
    }

    /// Give every entity of the active world an id, if any lacks one. The hierarchy and
    /// all commands address entities by id; entities created outside commands (the play
    /// session's player, anything a running game spawns) get theirs here, once a frame.
    pub fn ensure_ids(&mut self) {
        let world = self.split().0;
        if world.query_ref::<&lg_command::EntityId>().count() != world.len() {
            lg_command::identity::ensure_ids(world);
        }
    }

    #[must_use]
    pub fn history(&self) -> &History {
        &self.history
    }

    /// Run a command (one undo step if it mutates), validated against the mesh library.
    ///
    /// # Errors
    /// The command's error (nothing changed).
    pub fn execute(&mut self, cmd: &Command) -> Result<Response, CommandError> {
        let (world, history, library) = self.split();
        history.execute_checked(world, cmd, &mut |w| library.validate_world(w))
    }

    /// A continuous edit (drag): merged into the open undo step of the same field. Call
    /// [`Doc::end_merge`] when the gesture ends.
    ///
    /// # Errors
    /// The command's error (nothing changed).
    pub fn execute_merge(&mut self, cmd: &Command) -> Result<Response, CommandError> {
        let (world, history, library) = self.split();
        history.execute_merge(world, cmd, &mut |w| library.validate_world(w))
    }

    pub fn end_merge(&mut self) {
        self.history.end_merge();
    }

    /// Abort the drag in progress (Escape): back to the value from before it, without an
    /// undo entry. See `History::cancel_merge`.
    ///
    /// # Errors
    /// If the revert fails (the entity is gone).
    pub fn cancel_merge(&mut self) -> Result<bool, CommandError> {
        let (world, history, _) = self.split();
        history.cancel_merge(world)
    }

    /// # Errors
    /// `nothing_to_undo`, or the revert failed.
    pub fn undo(&mut self) -> Result<Response, CommandError> {
        let (world, history, _) = self.split();
        history.undo(world)
    }

    /// # Errors
    /// `nothing_to_redo`, or the step failed.
    pub fn redo(&mut self) -> Result<Response, CommandError> {
        let (world, history, _) = self.split();
        history.redo(world)
    }

    /// Change events since the last call (local and remote edits alike). Marks the
    /// document dirty if anything changed outside play mode.
    pub fn drain_events(&mut self) -> Vec<ChangeEvent> {
        let events = self.history.drain_events();
        // (While a prefab is open, `dirty` is the prefab's.)
        if !events.is_empty() && self.play.is_none() {
            self.dirty = true;
        }
        events
    }

    // ---- play mode -------------------------------------------------------------------

    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.play.is_some()
    }

    #[must_use]
    pub fn play(&self) -> Option<&PlaySession> {
        self.play.as_ref()
    }

    pub fn play_mut(&mut self) -> Option<&mut PlaySession> {
        self.play.as_mut()
    }

    /// Enter play mode (see `play.rs`). The edit history is set aside.
    ///
    /// # Errors
    /// If the play world cannot be built.
    pub fn start_play(&mut self) -> Result<()> {
        if self.play.is_some() {
            return Ok(());
        }
        anyhow::ensure!(
            self.prefab.is_none(),
            "go back to the scene to play (a prefab is open)"
        );
        self.history.end_merge();
        let session = PlaySession::start(&mut self.edit_world)?;
        self.stashed_history = Some(std::mem::take(&mut self.history));
        self.play = Some(session);
        Ok(())
    }

    /// Leave play mode: drop the play world (and everything done to it), restore the
    /// edit history.
    pub fn stop_play(&mut self) {
        if self.play.take().is_some() {
            // Events of play-time edits describe the discarded world: drop them.
            self.history.drain_events();
            self.history = self.stashed_history.take().unwrap_or_default();
            log::info!("Play mode stopped; the edit world is as it was before Play");
        }
    }

    // ---- prefab documents ---------------------------------------------------------------

    /// The prefab open in isolation, if any (its path).
    #[must_use]
    pub fn prefab_path(&self) -> Option<&str> {
        self.prefab.as_ref().map(|p| p.path.as_str())
    }

    /// The scene's file name while a prefab is open (the breadcrumb's first part).
    #[must_use]
    pub fn prefab_scene_name(&self) -> Option<String> {
        let p = self.prefab.as_ref()?;
        Some(match &p.scene_path {
            Some(path) => path.rsplit('/').next().unwrap_or(path).to_owned(),
            None => "Scene".to_owned(),
        })
    }

    /// Unsaved changes in the prefab being edited, or (no prefab open) in the scene.
    #[must_use]
    pub fn has_unsaved_changes(&self) -> bool {
        match &self.prefab {
            Some(p) => self.dirty || p.scene_dirty,
            None => self.dirty && !self.is_playing(),
        }
    }

    /// Open prefab file `path` in isolation: the document's world becomes a fresh world
    /// holding only the prefab's entities (in prefab space) and its nested instances,
    /// with a neutral environment and its own empty undo history. The scene is set aside
    /// until [`Doc::close_prefab`].
    ///
    /// # Errors
    /// Playing, a prefab already open, a bad path or an invalid prefab file.
    pub fn open_prefab(&mut self, path: &str) -> Result<()> {
        anyhow::ensure!(!self.is_playing(), "stop play mode first");
        anyhow::ensure!(
            self.prefab.is_none(),
            "a prefab is already open: go back to the scene first"
        );
        let path = lg_command::prefab::normalize_prefab_path(path)?;
        self.history.end_merge();
        // The scene's library knows every prefab already loaded (and their file hashes);
        // the prefab world shares a copy so nested prefabs expand the same way.
        let mut library = self
            .edit_world
            .resource::<lg_command::PrefabLibrary>()
            .cloned()
            .unwrap_or_else(|| lg_command::PrefabLibrary::new(self.paths.clone()));
        let prefab = library.get(&path)?.clone();
        let root = prefab
            .entities
            .first()
            .map(|e| e.id)
            .ok_or_else(|| anyhow::anyhow!("{path} has no entities"))?;

        let mut world = World::new();
        lg_engine::reflect::register_world_types(&mut world);
        world.insert_resource(library);
        // Same render settings as the scene (the same look), default environment (a
        // neutral sky; the editor adds a preview sun if the prefab has no light).
        if let Some(rs) = self
            .edit_world
            .resource::<lg_engine::RenderSettings>()
            .copied()
        {
            world.insert_resource(rs);
        }
        let mut scene = Scene::new(prefab.entities);
        scene.instances = prefab.instances;
        let mut history = History::new();
        history.execute(
            &mut world,
            &Command::ImportScene {
                scene,
                keep_ids: true,
            },
        )?;
        // Opening is not an undo step of the prefab document.
        let mut history = History::new();
        std::mem::swap(&mut history, &mut self.history);
        let scene_world = std::mem::replace(&mut self.edit_world, world);
        self.prefab = Some(PrefabEdit {
            path,
            root,
            scene_world,
            scene_history: history,
            scene_path: self.scene_path.take(),
            scene_dirty: self.dirty,
        });
        self.dirty = false;
        Ok(())
    }

    /// The prefab world as a prefab document: plain entities (the root first) and
    /// nested instances with their overrides.
    ///
    /// # Errors
    /// No prefab open, export failed, or the root was deleted.
    pub fn prefab_document(&mut self) -> Result<lg_command::prefab::Prefab> {
        let root = self
            .prefab
            .as_ref()
            .map(|p| p.root)
            .ok_or_else(|| anyhow::anyhow!("no prefab is open"))?;
        let mut scene = save_scene(&mut self.edit_world, &EntityFilter::default())?;
        let Some(pos) = scene.entities.iter().position(|e| e.id == root) else {
            anyhow::bail!(
                "the prefab's root entity (id {root}) was deleted: undo that, or make a new \
                 prefab from the entities"
            );
        };
        // The root first (a prefab's first entity is its root).
        let root_entity = scene.entities.remove(pos);
        scene.entities.insert(0, root_entity);
        let mut prefab = lg_command::prefab::Prefab::new(scene.entities);
        prefab.instances = scene.instances;
        Ok(prefab)
    }

    /// Save the open prefab to its file. The scene's instances are rebuilt from it right
    /// away (in the set-aside scene world, as one undo step of the *scene's* history:
    /// the `save_prefab` command, so Ctrl+Z in the scene brings the old version back).
    ///
    /// # Errors
    /// No prefab open, or the save failed (nothing written).
    pub fn save_prefab(&mut self) -> Result<()> {
        let prefab = self.prefab_document()?;
        let edit = self.prefab.as_mut().expect("checked by prefab_document");
        let cmd = Command::SavePrefab {
            path: edit.path.clone(),
            prefab: prefab.clone(),
        };
        edit.scene_history.execute(&mut edit.scene_world, &cmd)?;
        // The scene's instances changed: its file is out of date now.
        edit.scene_history.drain_events();
        edit.scene_dirty = true;
        // Keep the prefab world's own library in step (nested copies of this prefab).
        if let Some(mut lib) = self
            .edit_world
            .remove_resource::<lg_command::PrefabLibrary>()
        {
            let result = lib.insert(&edit.path, prefab);
            self.edit_world.insert_resource(lib);
            result?;
        }
        self.dirty = false;
        log::info!("Saved prefab {}", edit.path);
        Ok(())
    }

    /// Back to the scene. With `save`, the prefab is saved first (an error keeps the
    /// prefab open); without, its unsaved edits are dropped.
    ///
    /// # Errors
    /// Saving failed.
    pub fn close_prefab(&mut self, save: bool) -> Result<ClosedPrefab> {
        anyhow::ensure!(self.prefab.is_some(), "no prefab is open");
        let saved = if save && self.dirty {
            self.save_prefab()?;
            ClosedPrefab::Saved
        } else {
            ClosedPrefab::Discarded
        };
        let edit = self.prefab.take().expect("checked above");
        self.history.end_merge();
        self.edit_world = edit.scene_world;
        self.history = edit.scene_history;
        self.scene_path = edit.scene_path;
        self.dirty = edit.scene_dirty;
        Ok(saved)
    }

    // ---- files -----------------------------------------------------------------------

    /// The edit world as a scene document (everything except play-mode players).
    ///
    /// # Errors
    /// If export fails (no registry).
    pub fn export(&mut self) -> Result<Scene, CommandError> {
        let mut scene = save_scene(&mut self.edit_world, &EntityFilter::default())?;
        scene
            .entities
            .retain(|e| !e.components.contains_key("Player"));
        Ok(scene)
    }

    /// Save the edit world to `path` (project-relative, checked by [`ScenePaths`]).
    ///
    /// # Errors
    /// Path not allowed, I/O, or export errors; refused in play mode (Unity does the same:
    /// what would be saved, the play world or the edit world, is ambiguous).
    pub fn save_as(&mut self, path: &str) -> Result<PathBuf> {
        anyhow::ensure!(!self.is_playing(), "stop play mode before saving");
        anyhow::ensure!(
            self.prefab.is_none(),
            "a prefab is open: File > Save saves the prefab; go back to save the scene"
        );
        let file = self.paths.resolve(path, true)?;
        let scene = self.export()?;
        let text = scene.to_json() + "\n";
        std::fs::write(&file, &text).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
        self.memo.remember(path.trim(), &text);
        self.scene_path = Some(path.trim().to_owned());
        self.dirty = false;
        log::info!(
            "Saved {} entit(y/ies) to {}",
            scene.entities.len(),
            file.display()
        );
        Ok(file)
    }

    /// Replace the edit world's entities with the scene at `path`, as **one undo step**
    /// (a batch: despawn everything, import the scene with its ids).
    ///
    /// # Errors
    /// Path not allowed, unreadable or invalid scene, unknown meshes (nothing changes).
    pub fn open(&mut self, path: &str) -> Result<usize> {
        anyhow::ensure!(!self.is_playing(), "stop play mode before opening a scene");
        anyhow::ensure!(
            self.prefab.is_none(),
            "go back to the scene first (a prefab is open)"
        );
        let file = self.paths.resolve(path, false)?;
        let text = std::fs::read_to_string(&file)
            .map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
        let mut scene = Scene::from_json(&text)?;
        let missing: Vec<String> = scene
            .mesh_libraries
            .iter()
            .filter(|p| !self.library.libraries().iter().any(|l| &l.path == *p))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(MissingLibraries {
                scene: path.trim().to_owned(),
                libraries: missing,
            }
            .into());
        }
        // Like every level load: a scene without a directional light gets the default
        // sun, inside the same undo step.
        lg_game::add_default_sun(&mut scene);
        // The scene's prefab instances are read from the game's prefab folder: make sure
        // the world's library has one (it may be missing or in-memory only, e.g. when the
        // editor started on a glTF level, which carries no library).
        ensure_prefab_folder(&mut self.edit_world, &self.paths);
        let count = scene.entities.len() + scene.instances.len();
        self.memo.remember(path.trim(), &text);
        let mut commands = self.despawn_all_commands();
        commands.push(Command::ImportScene {
            scene,
            keep_ids: true,
        });
        self.execute(&Command::Batch { commands })?;
        self.scene_path = Some(path.trim().to_owned());
        self.drain_events();
        self.dirty = false;
        log::info!("Opened {} ({count} entit(y/ies))", file.display());
        Ok(count)
    }

    /// Hot reload: the scene file `path` changed on disk. If it is this document's file
    /// and its content differs from what we last saved or opened, replace the edit
    /// world's level with it as **one undo step** (`lg_game::reload_scene`: ids kept, so
    /// the selection survives; the camera is not part of the world). Returns how many
    /// entities/instances were loaded, `None` if the change is not ours to reload.
    ///
    /// Unsaved edits are replaced too, but they are one Ctrl+Z away.
    ///
    /// # Errors
    /// Unreadable or invalid file, or refused while playing (the caller queues it).
    pub fn reload_scene_file(&mut self, path: &str) -> Result<Option<usize>> {
        if self.scene_path.as_deref() != Some(path) || self.prefab.is_some() {
            return Ok(None);
        }
        anyhow::ensure!(!self.is_playing(), "not while playing");
        let file = self.paths.resolve(path, false)?;
        let text = std::fs::read_to_string(&file)
            .map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
        if self.memo.is_echo(path, &text) {
            return Ok(None);
        }
        let scene = Scene::from_json(&text)?;
        let n = lg_game::reload_scene(&mut self.edit_world, scene, Some(&mut self.history))?;
        self.memo.remember(path, &text);
        self.drain_events();
        self.dirty = false;
        Ok(Some(n))
    }

    /// Hot reload: the prefab file `path` changed on disk. Instances in the edit world are
    /// rebuilt from the new file, keeping their overrides (`refresh_prefab`). Not an undo
    /// step (the file changed, not the scene); our own writes are recognized by the
    /// prefab library's hashes and ignored. Returns whether anything changed.
    ///
    /// # Errors
    /// Invalid prefab (instances keep the old one), or refused while playing.
    pub fn reload_prefab_file(&mut self, path: &str) -> Result<bool> {
        anyhow::ensure!(!self.is_playing(), "not while playing");
        anyhow::ensure!(self.prefab.is_none(), "not while a prefab is open");
        let events = lg_command::prefab::refresh_prefab(
            &mut self.edit_world,
            path,
            lg_command::prefab::PrefabSource::Disk,
        )?;
        Ok(events.is_some_and(|e| !e.is_empty()))
    }

    /// Empty the scene (undoable).
    ///
    /// # Errors
    /// Refused in play mode.
    pub fn new_scene(&mut self) -> Result<()> {
        anyhow::ensure!(!self.is_playing(), "stop play mode first");
        anyhow::ensure!(self.prefab.is_none(), "go back to the scene first");
        let commands = self.despawn_all_commands();
        if !commands.is_empty() {
            self.execute(&Command::Batch { commands })?;
        }
        self.scene_path = None;
        Ok(())
    }

    fn despawn_all_commands(&mut self) -> Vec<Command> {
        lg_command::identity::ensure_ids(&mut self.edit_world);
        let mut ids: Vec<u64> = self
            .edit_world
            .query_ref::<&lg_command::EntityId>()
            .map(|id| id.0)
            .collect();
        ids.sort_unstable();
        ids.into_iter()
            .map(|id| Command::Despawn {
                entity: EntityRef::Id(id),
            })
            .collect()
    }

    /// Scene files the Open dialog offers: every `.json` under the allowed folders,
    /// project-relative, sorted.
    #[must_use]
    pub fn list_scene_files(&self) -> Vec<String> {
        let mut out = Vec::new();
        for folder in self.paths.allowed() {
            collect_json(
                self.paths.root(),
                &self.paths.root().join(folder),
                &mut out,
                0,
            );
        }
        out.sort();
        out
    }
}

fn collect_json(root: &Path, dir: &Path, out: &mut Vec<String>, depth: u32) {
    // A shallow walk is plenty for scenes/ and assets/; the cap guards against loops.
    if depth > 6 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_json(root, &path, out, depth + 1);
        } else if path.extension().and_then(|e| e.to_str()) == Some("json")
            // Prefab files are not scenes (the Prefabs browser lists them).
            && !path.to_string_lossy().ends_with(lg_command::prefab::PREFAB_SUFFIX)
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// Give `world` a [`lg_command::PrefabLibrary`] that reads the game's prefab files (the
/// same folders as scenes), keeping any prefabs it already has in memory.
fn ensure_prefab_folder(world: &mut World, paths: &ScenePaths) {
    let mut lib = world
        .remove_resource::<lg_command::PrefabLibrary>()
        .unwrap_or_else(lg_command::PrefabLibrary::in_memory);
    lib.ensure_paths(paths.clone());
    world.insert_resource(lib);
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_engine::reflect::register_world_types;

    fn doc(root: &Path) -> Doc {
        let mut w = World::new();
        register_world_types(&mut w);
        let mut scene = lg_assets::SceneAsset::default();
        scene.meshes.push(lg_assets::MeshAsset {
            name: "cube".into(),
            ..lg_assets::MeshAsset::default()
        });
        Doc::new(
            w,
            MeshLibrary::from_scene(&scene),
            HashMap::new(),
            ScenePaths::new(root),
            "test".into(),
        )
    }

    fn spawn(d: &mut Doc, name: &str) {
        let cmd = Command::from_json(&format!(
            r#"{{"op": "spawn", "name": "{name}", "components": {{"Transform": {{}}, "StaticMesh": {{"mesh": "cube"}}}}}}"#
        ))
        .unwrap();
        d.execute(&cmd).unwrap();
    }

    #[test]
    fn save_open_new_with_undo() {
        let root = std::env::temp_dir().join(format!("lg_editor_doc_{}", std::process::id()));
        std::fs::create_dir_all(root.join("scenes")).unwrap();
        let mut d = doc(&root);
        spawn(&mut d, "a");
        spawn(&mut d, "b");
        d.drain_events();
        assert!(d.dirty);
        d.save_as("scenes/t.json").unwrap();
        assert!(!d.dirty);
        assert_eq!(d.list_scene_files(), ["scenes/t.json"]);
        // Outside the allowlist: refused.
        assert!(d.save_as("../evil.json").is_err());

        d.new_scene().unwrap();
        assert_eq!(d.world().len(), 0);
        d.open("scenes/t.json").unwrap();
        // a, b, and the default "Sun" every level without a directional light gets.
        assert_eq!(d.world().len(), 3);
        assert_eq!(
            lg_command::identity::find_by_name(d.world(), lg_game::DEFAULT_SUN_NAME).len(),
            1
        );
        // Opening was one undo step: back to the empty scene, then to a and b.
        d.undo().unwrap();
        assert_eq!(d.world().len(), 0);
        d.undo().unwrap();
        assert_eq!(d.world().len(), 2);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn unknown_meshes_are_rolled_back() {
        let mut d = doc(Path::new("."));
        let bad = Command::from_json(
            r#"{"op": "spawn", "components": {"StaticMesh": {"mesh": "teapot"}}}"#,
        )
        .unwrap();
        assert_eq!(d.execute(&bad).unwrap_err().kind(), "rejected");
        assert_eq!(d.world().len(), 0);
    }

    /// Regression: the editor started on a glTF level (no prefab library in the world, or
    /// an in-memory one), then File > Open of a scene with prefab instances failed with
    /// "prefab ... not found (this world has no prefab folder ...)".
    #[test]
    fn open_scene_with_prefabs_without_a_library() {
        let root = std::env::temp_dir().join(format!("lg_editor_popen_{}", std::process::id()));
        std::fs::create_dir_all(root.join("prefabs")).unwrap();
        std::fs::create_dir_all(root.join("scenes")).unwrap();
        // Author a prefab and a scene that uses it.
        let mut a = doc(&root);
        spawn(&mut a, "pillar");
        let id = lg_command::identity::id_of(
            a.world(),
            lg_command::identity::find_by_name(a.world(), "pillar")[0],
        )
        .unwrap();
        a.execute(&Command::CreatePrefabFromEntities {
            entities: vec![EntityRef::Id(id)],
            path: "prefabs/pillar.prefab.json".into(),
            name: None,
        })
        .unwrap();
        a.save_as("scenes/with_prefab.json").unwrap();

        // A fresh editor whose world only has an in-memory library (the bug's state).
        let mut b = doc(&root);
        b.edit_world_mut()
            .insert_resource(lg_command::PrefabLibrary::in_memory());
        b.open("scenes/with_prefab.json")
            .expect("prefab instances load from the game's prefab folder");
        assert!(!lg_command::identity::find_by_name(b.world(), "pillar").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Prefab isolation: only the prefab's entities, an own history; Save writes the file
    /// and rebuilds the scene's instances (one scene undo step); Back restores the scene.
    #[test]
    fn prefab_document_save_and_back() {
        let root = std::env::temp_dir().join(format!("lg_editor_pdoc_{}", std::process::id()));
        std::fs::create_dir_all(root.join("prefabs")).unwrap();
        let mut d = doc(&root);
        d.edit_world_mut()
            .insert_resource(lg_command::PrefabLibrary::new(ScenePaths::new(&root)));
        spawn(&mut d, "pillar");
        spawn(&mut d, "other");
        // Make "pillar" a prefab (the scene now has one instance of it).
        let id = lg_command::identity::id_of(
            d.world(),
            lg_command::identity::find_by_name(d.world(), "pillar")[0],
        )
        .unwrap();
        d.execute(&Command::CreatePrefabFromEntities {
            entities: vec![EntityRef::Id(id)],
            path: "prefabs/pillar.prefab.json".into(),
            name: None,
        })
        .unwrap();
        d.drain_events();
        let scene_steps = d.history().undo_labels().count();
        let scene_len = d.world().len();

        d.open_prefab("prefabs/pillar.prefab.json").unwrap();
        assert_eq!(d.prefab_path(), Some("prefabs/pillar.prefab.json"));
        assert_eq!(d.world().len(), 1, "only the prefab's entity");
        assert!(!d.history().can_undo(), "own, empty history");
        assert!(
            d.open("scenes/x.json").is_err(),
            "no scene ops inside a prefab"
        );
        // Edit: add a second entity to the prefab.
        spawn(&mut d, "cap");
        d.drain_events();
        assert!(d.has_unsaved_changes());
        d.save_prefab().unwrap();
        let text = std::fs::read_to_string(root.join("prefabs/pillar.prefab.json")).unwrap();
        let saved = lg_command::prefab::Prefab::from_json(&text).unwrap();
        assert_eq!(saved.entities.len(), 2);
        assert_eq!(saved.entities[0].id, 1, "the root stays first");

        assert_eq!(d.close_prefab(false).unwrap(), ClosedPrefab::Discarded);
        assert_eq!(d.prefab_path(), None);
        // The scene's instance got the new member; the save is one scene undo step.
        assert_eq!(d.world().len(), scene_len + 1);
        assert!(d.dirty, "the scene's instances changed");
        assert_eq!(d.history().undo_labels().count(), scene_steps + 1);
        d.undo().unwrap();
        assert_eq!(d.world().len(), scene_len);
        std::fs::remove_dir_all(&root).ok();
    }

    /// Play gets its own history; Stop brings the edit history back.
    #[test]
    fn play_mode_swaps_the_history() {
        let mut d = doc(Path::new("."));
        spawn(&mut d, "a");
        d.start_play().unwrap();
        assert!(!d.history().can_undo(), "fresh history in play mode");
        d.ensure_ids();
        let rows = crate::hierarchy::rows(d.world(), "");
        assert!(
            rows.iter().any(|r| r.name.as_deref() == Some("Player")),
            "player listed"
        );
        spawn(&mut d, "b");
        assert!(lg_command::identity::find_by_name(d.world(), "b").len() == 1);
        d.stop_play();
        assert!(d.history().can_undo());
        assert!(lg_command::identity::find_by_name(d.world(), "b").is_empty());
        d.undo().unwrap();
        assert!(lg_command::identity::find_by_name(d.world(), "a").is_empty());
    }
}
