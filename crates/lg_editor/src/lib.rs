//! LightGo editor: edit levels visually, live, together with an LLM.
//!
//! A library: [`run`] opens the editor on a game (`lg_game::project::Game`): its scenes
//! folder, default level and its own registered components. `apps/editor` launches it
//! with the arena game; a game project through the `lightgo` facade (`mygame editor`,
//! `docs/learn/21-game-projects.md`).
//!
//! ```sh
//! cargo run -p editor                              # the default test level
//! cargo run -p editor -- scenes/my_level.json      # a scene file (or another .glb)
//! cargo run -p editor -- --port 27017              # remote endpoint on another port
//! cargo run -p editor -- --no-remote               # no remote endpoint
//! ```
//!
//! A separate binary from the game client (which stays lean), sharing every engine crate:
//! the same renderer draws the level from the same ECS entities, the same Command API
//! (`lg_command`) makes every change, and the same remote endpoint (`lg_remote`, on by
//! default here, port 27016) lets `lightgo-mcp` drive it. The editor and the LLM share one
//! undo history: whoever edits, Ctrl+Z (or the MCP `undo` tool) reverts the last change.
//! See `docs/learn/11-editor.md`.
//!
//! Files: `ui.rs` (layout and panels), `inspector.rs` (schema-driven widgets),
//! `hierarchy.rs`, `console.rs`, `camera.rs` (fly camera, rays, projection), `picking.rs`
//! (CPU raycast), `lights.rs` (light icons, wireframes, Create menu), `volumes.rs` (jump pads, teleporters, trigger boxes: icons, wireframes, Create menu), `gizmo.rs` (move/rotate/scale gizmo: math, drawing, drags), `doc.rs`
//! (world + history + files), `play.rs` (play mode), `remote.rs` (endpoint hooks),
//! `settings.rs` (snap steps, pivot, layout, recent files saved in the user's config
//! folder), `selection.rs` (the ordered multi-selection), `clipboard.rs` (copy/paste as
//! scene JSON), `assets.rs` (asset browser), `plugin.rs` (editor plugins, API v0). See
//! `docs/learn/25-editor-for-makers.md`.
//!
//! One frame (`Editor::frame`):
//!
//! ```text
//! camera / play     fly camera from raw input, or run the play session's ticks
//! egui              build the UI (reads the World, runs commands), tessellate
//! remote pump       MCP commands, through the same History
//! events            drop a deleted selection, mark the scene dirty
//! render            level instances from the World, ray trace into the viewport rect,
//!                   egui on top
//! ```
//!
//! Environment variables (for automated runs and screenshots):
//! - `LIGHTGO_SMOKE_TEST_SECS=6`: run that long (resizing the window halfway), then exit.
//! - `LIGHTGO_SCREENSHOT=out.png`: save one frame, after `LIGHTGO_SCREENSHOT_DELAY_SECS`
//!   (default 1.5 s; egui needs a few frames to lay out).
//! - `LIGHTGO_EDITOR_SELECT=crate_a`: select that entity at startup and focus the camera
//!   (`crate_a,crate_b`: several).
//! - `LIGHTGO_EDITOR_GIZMO=translate|rotate|scale`: start with that gizmo mode;
//!   `LIGHTGO_EDITOR_SPACE=local|world`: and that space.
//! - `LIGHTGO_EDITOR_SETTINGS=file.json`: where the editor settings live (see `settings.rs`).
//! - `LIGHTGO_EDITOR_PLAY=1`: enter play mode right after startup.
//! - `LIGHTGO_EDITOR_TAB=prefabs|assets|Spawn points`: open that bottom tab (or a plugin's) at startup.
//! - `LIGHTGO_EDITOR_IMPORT=assets/x/model.glb`: Assets > Import glTF that file on the
//!   first frame (scripted tests of the run-time import).
//! - `LIGHTGO_HOT_RELOAD=0`: do not watch files (hot reload is on by default in the
//!   editor: scene, prefab and glTF/texture edits on disk show up live, see
//!   `docs/learn/23-prefabs-and-hot-reload.md`).
//! - `LIGHTGO_REMOTE=0` disables the endpoint; `LIGHTGO_REMOTE_PORT` / `LIGHTGO_REMOTE_TOKEN`
//!   as for the client. `LIGHTGO_PROJECT_ROOT`: where `scenes/` and `assets/` are;
//!   `LIGHTGO_MCP_ALLOW`: which folders File > Open/Save may use (same as lightgo-mcp).

mod assets;
mod camera;
mod clipboard;
mod console;
mod doc;
mod gizmo;
mod hierarchy;
mod inspector;
mod lights;
mod package_dialog;
mod perf_panel;
mod picking;
mod play;
mod play_audio;
mod plugin;
mod remote;
mod selection;
mod settings;
mod ui;
mod volumes;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use lg_command::ChangeEvent;
use lg_ecs::Entity;
use lg_ecs::World;
use lg_engine::{
    Bindings, Environment, FrameInput, GatheredLight, LightKind, MaterialOverride, MoveConfig,
    RenderSettings, StaticMesh, gather_lights,
};
use lg_math::{Transform, Vec2, Vec3};
use lg_platform::{
    App, AppControl, EguiInput, InputState, KeyCode, MouseButton, RawWindowEvent, Window,
    WindowConfig,
};
use lg_remote::{RemoteConfig, RemoteEndpoint, RemoteError};
use lg_render::{FrameParams, LevelInstance, Renderer, RendererOptions, Viewport};

pub use crate::plugin::{EditorPlugin, GameEditorExt, PluginCx};
/// The egui version the editor uses: plugins draw with it (`lg_editor::egui`), so they
/// never pick a different, incompatible egui.
pub use egui;

use crate::camera::{FlyInput, ViewCamera};
use crate::doc::Doc;
use crate::remote::{EditorHooks, SimRequest};
use crate::ui::{EditorUi, FrameInfo, RemoteStatus};

/// Mouse-look sensitivity of the fly camera, radians per raw mouse count.
const LOOK_SENSITIVITY: f32 = 0.0025;

struct Args {
    /// Level (`.glb`) or scene (`.json`) to load; `None` = the default test level.
    level: Option<PathBuf>,
    remote: bool,
    port: Option<u16>,
}

struct SmokeTest {
    duration: Duration,
    resized: bool,
}

struct Editor {
    args: Args,
    renderer: Option<Renderer>,
    egui_ctx: egui::Context,
    egui_input: Option<EguiInput>,
    doc: Option<Doc>,
    ui: EditorUi,
    endpoint: Option<RemoteEndpoint>,
    remote_error: Option<String>,
    hooks: EditorHooks,
    level_instances: Vec<LevelInstance>,
    warned_meshes: HashSet<String>,
    /// Light entities -> renderer lights, every frame.
    light_gather: LightGather,
    /// The play session's camera this frame (`None` while editing).
    play_camera: Option<lg_engine::CameraSnapshot>,
    /// Play-mode sound (`play_audio.rs`), opened on the first Play.
    play_audio: Option<play_audio::PlayAudio>,
    /// The play session holds the mouse.
    play_captured: bool,
    /// The player's key bindings, read again at every Play.
    bindings: Bindings,
    /// Play started or stopped since the last rendered frame: a camera cut for the
    /// denoiser (`FrameParams::reset_history`).
    camera_cut: bool,
    /// A cut requested last frame, applied to the frame about to be rendered (the first
    /// one that shows the new camera).
    camera_cut_due: bool,
    /// The fly camera holds (locks) the mouse.
    fly_captured: bool,
    title: String,
    start: Instant,
    last_frame: Instant,
    stats_since: Instant,
    frames_since: u32,
    fps: f32,
    smoke: Option<SmokeTest>,
    screenshot: Option<(PathBuf, Duration)>,
    preselect: Option<String>,
    /// `LIGHTGO_EDITOR_IMPORT`: glTF to import (Assets > Import glTF) on the first frame.
    pending_import: Option<String>,
    auto_play: bool,
    /// Frame statistics for View > Performance (`perf_panel.rs`, `lg_profile`).
    perf: lg_profile::PerfMonitor,
    /// CPU waits per frame (fence, acquire, present), refreshed once per second.
    perf_waits: Vec<lg_profile::Timing>,
    /// The level file loaded at startup (its base glTF is reloaded with the libraries).
    level_path: PathBuf,
    /// File watcher (`lg_game::hot_reload`), `None` if disabled or unavailable.
    hot: Option<lg_game::hot_reload::HotReload>,
    /// Scene/prefab changes seen during Play, applied when Play stops (the play world is
    /// a copy of the edit world; reloading under a running game would be surprising).
    hot_queue: Vec<lg_game::hot_reload::FileChange>,
}

impl Editor {
    fn new(args: Args) -> Self {
        let now = Instant::now();
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Self {
            args,
            renderer: None,
            egui_ctx: egui::Context::default(),
            egui_input: None,
            doc: None,
            ui: {
                let mut ui = EditorUi::default();
                ui.settings = settings::EditorSettings::load();
                ui.plugins = plugin::installed_plugins();
                ui.apply_layout();
                // `LIGHTGO_EDITOR_PERF=1`: start with View > Performance open.
                ui.show_performance = env("LIGHTGO_EDITOR_PERF").is_some_and(|v| v != "0");
                if let Some(v) = env("LIGHTGO_EDITOR_GIZMO") {
                    match gizmo::GizmoMode::from_name(&v) {
                        Some(mode) => ui.gizmo.mode = mode,
                        None => log::warn!("LIGHTGO_EDITOR_GIZMO: unknown mode {v:?}"),
                    }
                }
                if env("LIGHTGO_EDITOR_SPACE").is_some_and(|v| v.eq_ignore_ascii_case("local")) {
                    ui.gizmo.space = gizmo::Space::Local;
                }
                // `LIGHTGO_EDITOR_TAB=prefabs|assets|PLUGIN NAME`: start on that tab.
                match env("LIGHTGO_EDITOR_TAB").as_deref() {
                    Some("prefabs") => ui.tab = ui::BottomTab::Prefabs,
                    Some("assets") => ui.tab = ui::BottomTab::Assets,
                    Some(name) => {
                        if let Some(i) = ui.plugins.iter().position(|p| p.name() == name) {
                            ui.tab = ui::BottomTab::Plugin(i);
                        }
                    }
                    None => {}
                }
                ui
            },
            endpoint: None,
            remote_error: None,
            hooks: EditorHooks::default(),
            level_instances: Vec::new(),
            warned_meshes: HashSet::new(),
            light_gather: LightGather::default(),
            play_camera: None,
            play_audio: None,
            play_captured: false,
            bindings: Bindings::default(),
            camera_cut: false,
            camera_cut_due: false,
            fly_captured: false,
            title: String::new(),
            start: now,
            last_frame: now,
            stats_since: now,
            frames_since: 0,
            fps: 0.0,
            smoke: env("LIGHTGO_SMOKE_TEST_SECS")
                .and_then(|v| v.parse::<f32>().ok())
                .map(|s| SmokeTest {
                    duration: Duration::from_secs_f32(s),
                    resized: false,
                }),
            screenshot: env("LIGHTGO_SCREENSHOT").map(|p| {
                let delay = env("LIGHTGO_SCREENSHOT_DELAY_SECS")
                    .and_then(|v| v.parse::<f32>().ok())
                    .unwrap_or(1.5);
                (PathBuf::from(p), Duration::from_secs_f32(delay))
            }),
            preselect: env("LIGHTGO_EDITOR_SELECT"),
            pending_import: env("LIGHTGO_EDITOR_IMPORT"),
            auto_play: env("LIGHTGO_EDITOR_PLAY").is_some_and(|v| v != "0"),
            perf: lg_profile::PerfMonitor::default(),
            perf_waits: Vec::new(),
            level_path: PathBuf::new(),
            hot: None,
            hot_queue: Vec::new(),
        }
    }

    fn start_remote(&mut self) {
        let mut config = RemoteConfig::from_env("editor");
        if let Some(port) = self.args.port {
            config.port = port;
        }
        match RemoteEndpoint::start(config.clone()) {
            Ok(endpoint) => self.endpoint = Some(endpoint),
            Err(e) => {
                // Not fatal: the editor works without it (e.g. a client with --remote
                // already has the port).
                let msg = format!(
                    "remote endpoint not started on port {}: {e} (another LightGo app running? \
                     use --port or LIGHTGO_REMOTE_PORT)",
                    config.port
                );
                log::warn!("{msg}");
                self.remote_error = Some(msg);
            }
        }
    }

    /// Enter or leave play mode.
    fn toggle_play(&mut self, window: &Window) {
        let Some(doc) = &mut self.doc else { return };
        // The view switches between the fly camera and the player's: a cut.
        self.camera_cut = true;
        if doc.is_playing() {
            doc.stop_play();
            self.play_camera = None;
            if let Some(a) = &mut self.play_audio {
                a.stop();
            }
            if self.play_captured {
                window.set_cursor_captured(false);
                self.play_captured = false;
            }
            self.ui
                .message("Stopped: back to the scene as it was before Play", false);
        } else {
            self.bindings = saved_bindings();
            match doc.start_play() {
                Ok(()) => self
                    .ui
                    .message("Playing: click the view to control the player", false),
                Err(e) => self.ui.message(format!("Play failed: {e:#}"), true),
            }
        }
        // Selections refer to ids that exist in both worlds; keep it.
        self.ui.gizmo.drag = None;
    }

    /// Fly camera (editing) or player input (playing), before the UI is built.
    fn update_camera_and_play(&mut self, window: &Window, input: &InputState, dt: Duration) {
        let Some(doc) = &mut self.doc else { return };
        let wants_keyboard = self.egui_ctx.egui_wants_keyboard_input();
        if let Some(play) = doc.play_mut() {
            // Like the game client: a click into the view captures the mouse (that click
            // must not shoot), Escape releases it.
            let mut just_captured = false;
            if self.play_captured && input.was_key_pressed(KeyCode::Escape) {
                window.set_cursor_captured(false);
                self.play_captured = false;
                play.clear_input();
            } else if !self.play_captured && self.ui.viewport.clicked {
                just_captured = window.set_cursor_captured(true);
                self.play_captured = just_captured;
            }
            if self.play_captured && !window.is_cursor_captured() {
                // Lost focus: the platform layer released the mouse.
                self.play_captured = false;
                play.clear_input();
            }
            let frame_input = if self.play_captured && !just_captured {
                frame_input(input, &self.bindings)
            } else {
                FrameInput::default()
            };
            let camera = play.frame(&frame_input, dt);
            let audio = self
                .play_audio
                .get_or_insert_with(play_audio::PlayAudio::new);
            audio.frame(play.world(), &camera, dt);
            audio.game_sounds(play.drain_sounds());
            self.play_camera = Some(camera);
            return;
        }

        // Editing: fly while the right button is held (started in the viewport, see ui.rs).
        if self.ui.flying != self.fly_captured {
            // Lock the cursor while flying: raw mouse motion keeps coming, and the pointer
            // does not wander off the window (or onto a panel) mid-turn.
            self.fly_captured = self.ui.flying && window.set_cursor_captured(true);
            if !self.ui.flying {
                window.set_cursor_captured(false);
            }
        }
        if self.ui.flying {
            let (dx, dy) = input.mouse_delta();
            self.ui
                .camera
                .look(Vec2::new(dx as f32, dy as f32), LOOK_SENSITIVITY);
        }
        if self.ui.flying && !wants_keyboard {
            let axis = |pos: KeyCode, neg: KeyCode| {
                f32::from(u8::from(input.is_key_down(pos)))
                    - f32::from(u8::from(input.is_key_down(neg)))
            };
            let fly = FlyInput {
                forward: axis(KeyCode::KeyW, KeyCode::KeyS),
                right: axis(KeyCode::KeyD, KeyCode::KeyA),
                up: axis(KeyCode::KeyE, KeyCode::KeyQ),
                fast: input.is_key_down(KeyCode::ShiftLeft)
                    || input.is_key_down(KeyCode::ShiftRight),
            };
            // Tool camera: wall-clock time is fine (this is not simulation).
            self.ui.camera.fly(fly, dt.as_secs_f32().min(0.1));
        }
    }

    /// Startup conveniences driven by environment variables.
    fn startup_actions(&mut self, window: &Window) {
        let running = self.start.elapsed();
        if let (Some(names), Some(doc)) = (self.preselect.take(), &self.doc) {
            // A comma-separated list selects several (the last one active).
            let mut ids = Vec::new();
            for name in names.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                match lg_command::identity::find_by_name(doc.world(), name).first() {
                    Some(&e) => ids.extend(lg_command::identity::id_of(doc.world(), e)),
                    None => log::warn!("LIGHTGO_EDITOR_SELECT: no entity named {name:?}"),
                }
            }
            if !ids.is_empty() {
                self.ui.select_many(ids.clone());
                self.ui.focus_many(doc, &ids);
            }
        }
        if self.auto_play && running > Duration::from_millis(300) {
            self.auto_play = false;
            self.toggle_play(window);
        }
    }

    /// Run queued remote requests against the active world (same history as the UI).
    fn pump_remote(&mut self) {
        let (Some(endpoint), Some(doc)) = (&mut self.endpoint, &mut self.doc) else {
            return;
        };
        let hooks = &mut self.hooks;
        hooks.fps = self.fps;
        hooks.playing = doc.is_playing();
        hooks.paused = doc.play().is_some_and(|p| p.paused);
        hooks.tick = doc.play().map(play::PlaySession::tick);
        hooks.scene = doc.scene_path.clone();
        hooks.source = doc.source.clone();
        hooks.dirty = doc.dirty;
        hooks.selection = self.ui.selection.ids().to_vec();
        hooks.prefab = doc.prefab_path().map(str::to_owned);
        hooks.selected = self.ui.active().and_then(|id| {
            lg_command::identity::find_by_id(doc.world(), id)
                .and_then(|e| lg_command::identity::name_of(doc.world(), e))
                .or_else(|| Some(id.to_string()))
        });
        let (world, history, _) = doc.split();
        endpoint.pump_with_history(world, history, hooks);
    }

    /// Selection / prefab-document requests from remote tools (after the pump).
    fn apply_ui_requests(&mut self) {
        let Some(doc) = self.doc.as_mut() else { return };
        for req in std::mem::take(&mut self.hooks.ui_requests) {
            match req {
                remote::UiRequest::Select(ids) => self.ui.select_many(ids),
                remote::UiRequest::OpenPrefab(path) => self.ui.open_prefab(doc, &path),
                remote::UiRequest::ClosePrefab { save } => {
                    if save && doc.dirty && !self.ui.save_prefab(doc) {
                        continue; // the error is in the status bar; the prefab stays open
                    }
                    self.ui.close_prefab(doc, true);
                }
            }
        }
    }

    fn apply_sim_requests(&mut self, window: &Window) {
        for req in std::mem::take(&mut self.hooks.sim_requests) {
            let playing = self.doc.as_ref().is_some_and(Doc::is_playing);
            match req {
                SimRequest::StartPlay if !playing => self.toggle_play(window),
                SimRequest::StartPlay => {}
                // Same as pressing Stop (also releases a captured mouse).
                SimRequest::Stop if playing => self.toggle_play(window),
                SimRequest::Stop => {}
                SimRequest::Resume | SimRequest::Pause | SimRequest::Step(_) => {
                    if let Some(p) = self.doc.as_mut().and_then(Doc::play_mut) {
                        match req {
                            SimRequest::Resume => {
                                p.paused = false;
                                p.pending_steps = 0;
                            }
                            SimRequest::Pause => p.paused = true,
                            SimRequest::Step(n) => {
                                p.pending_steps = p.pending_steps.saturating_add(n)
                            }
                            SimRequest::StartPlay | SimRequest::Stop => {}
                        }
                    }
                }
            }
        }
    }

    /// React to what changed (from the UI, undo, or a remote tool).
    fn handle_events(&mut self, events: &[ChangeEvent]) {
        for event in events {
            if let ChangeEvent::EntityDespawned { id } = event
                && self.ui.selection.contains(*id)
            {
                // Undo may bring it back: then the user can click it again.
                let mut s = self.ui.selection.clone();
                s.remove(*id);
                self.ui.set_selection(s);
            }
        }
    }
}

impl App for Editor {
    fn init(&mut self, window: &Window) -> Result<()> {
        let mut renderer = Renderer::with_options(window, RendererOptions::default())?;
        log::info!("Rendering on {}", renderer.gpu_name());
        let level_path = match &self.args.level {
            Some(p) => p.clone(),
            None => lg_game::level_path(),
        };
        let level = lg_game::load_level(&level_path)?;
        renderer.load_scene(&level.meshes)?;
        let mesh_bounds = mesh_bounds_of(&level.meshes, &level.library);
        self.level_path = level_path.clone();
        if lg_game::hot_reload::enabled(true) {
            match lg_game::hot_reload::HotReload::for_project() {
                Ok(h) => self.hot = Some(h),
                Err(e) => log::warn!("Hot reload off: {e:#}"),
            }
        }

        let mut world = World::new();
        lg_engine::reflect::register_world_types(&mut world);
        // Movement tuning is editable in the editor too (as a resource; play mode copies
        // it into the game).
        world.insert_resource(MoveConfig::default());
        // Denoiser + debug views (View menu, `set_resource "RenderSettings"`).
        // `LIGHTGO_RENDER_MODE=reference` starts in the reference path tracer (docs/learn/27).
        let mut render_settings = RenderSettings::default();
        if let Ok(name) = std::env::var("LIGHTGO_RENDER_MODE") {
            match lg_engine::RenderMode::from_name(&name) {
                Some(mode) => render_settings.render_mode = mode,
                None => {
                    log::warn!("LIGHTGO_RENDER_MODE={name:?} unknown; one of: realtime, reference")
                }
            }
        }
        world.insert_resource(render_settings);
        let spawned = lg_game::spawn_level(&mut world, &level)?;
        lg_command::identity::ensure_ids(&mut world);
        log::info!("Loaded {}: {spawned} entit(y/ies)", level_path.display());

        // The game's folder and the folders File > Open/Save may use (its
        // `scene_folders`, or `LIGHTGO_MCP_ALLOW`), see `lg_game::project::scene_paths`.
        let paths = lg_game::project::scene_paths();
        let root = paths.root().to_path_buf();
        let mut doc = Doc::new(
            world,
            level.library.clone(),
            mesh_bounds,
            paths,
            level_path.display().to_string(),
        );
        // A scene file inside the project becomes the "current file" (Ctrl+S saves it).
        if level.is_scene_file() {
            let rel = level_path.canonicalize().ok().and_then(|abs| {
                let root = root.canonicalize().ok()?;
                abs.strip_prefix(root)
                    .ok()
                    .map(|r| r.to_string_lossy().into_owned())
            });
            if let Some(rel) = rel.filter(|r| doc.paths.resolve(r, false).is_ok()) {
                doc.scene_path = Some(rel);
            }
        }
        self.hooks.library = level.library.clone();
        self.doc = Some(doc);

        self.egui_input = Some(EguiInput::new(
            self.egui_ctx.clone(),
            window,
            Some(renderer.max_texture_side()),
        ));
        self.renderer = Some(renderer);
        if self.args.remote {
            self.start_remote();
        }
        let now = Instant::now();
        self.last_frame = now;
        self.stats_since = now;
        Ok(())
    }

    fn resized(&mut self, width: u32, height: u32) {
        if let Some(r) = &mut self.renderer {
            r.resize(width, height);
        }
    }

    fn raw_window_event(&mut self, window: &Window, event: &RawWindowEvent<'_>) {
        if let Some(egui_input) = &mut self.egui_input {
            egui_input.on_event(window, event);
        }
    }

    /// The window's close button: with unsaved changes, keep running and let the UI ask
    /// (Save / Don't save / Cancel); it exits itself afterwards.
    fn close_requested(&mut self) -> bool {
        let dirty = self.doc.as_ref().is_some_and(Doc::has_unsaved_changes);
        if dirty {
            self.ui.quit_requested = true;
        }
        !dirty
    }

    fn frame(&mut self, window: &Window, input: &InputState) -> Result<AppControl> {
        let now = Instant::now();
        // Frame time + Tracy frame mark, then CPU phases (View > Performance).
        self.perf.begin_frame(now);
        self.perf.phase("camera");
        let dt = now - self.last_frame;
        self.last_frame = now;
        let running = now - self.start;
        if let Some(smoke) = &mut self.smoke {
            if running >= smoke.duration {
                log::info!("Smoke test finished, exiting");
                return Ok(AppControl::Exit);
            }
            if !smoke.resized && running >= smoke.duration / 2 {
                smoke.resized = true;
                log::info!("Smoke test: requesting a window resize to 1280x760");
                window.request_inner_size(1280, 760);
            }
        }
        self.startup_actions(window);
        self.hot_reload(now);
        self.update_camera_and_play(window, input, dt);
        if let Some(doc) = &mut self.doc {
            doc.ensure_ids();
        }

        // ---- UI ----------------------------------------------------------------------
        self.perf.phase("ui");
        let (Some(egui_input), Some(doc)) = (&mut self.egui_input, &mut self.doc) else {
            return Ok(AppControl::Continue);
        };
        let ppp = self.egui_ctx.pixels_per_point();
        let viewport_px = viewport_pixels(self.ui.viewport.rect, ppp);
        let aspect = viewport_px.map_or(16.0 / 9.0, |v| v.width as f32 / v.height.max(1) as f32);
        let view = match self.play_camera {
            Some(cam) if doc.is_playing() => ViewCamera {
                transform: cam.transform,
                fov_y: cam.fov_y,
                aspect,
            },
            _ => self.ui.camera.view(aspect),
        };
        let info = FrameInfo {
            fps: self.fps,
            remote: remote_status_of(self.endpoint.as_ref(), self.remote_error.as_ref()),
            view,
            play_captured: self.play_captured,
        };
        let raw = egui_input.take_input(window);
        let ui_state = &mut self.ui;
        let mut requests = ui::UiRequests::default();
        // Play mode: the game's HUD data (health, ammo, death timer, kill feed) as text in
        // the viewport's top-left corner, from the in-process server session.
        let hud = doc.play().map(play::PlaySession::hud_lines);
        let perf_snapshot = ui_state.show_performance.then(|| self.perf.snapshot());
        // "REFERENCE n spp" (docs/learn/27) in the viewport's top-right corner.
        let render_label = self.renderer.as_ref().and_then(|r| {
            lg_render::reference::render_mode_label(
                r.reference_samples(),
                r.reference_settings().max_samples,
                doc.world()
                    .resource::<RenderSettings>()
                    .is_some_and(|s| s.debug_view == lg_engine::DebugView::GiIrradiance),
            )
        });
        let output = self.egui_ctx.run_ui(raw, |ui| {
            requests = ui_state.show(ui, doc, &info);
            if let Some(snap) = &perf_snapshot {
                perf_panel::performance_window(ui.ctx(), &mut ui_state.show_performance, snap);
            }
            if let Some(label) = &render_label {
                egui::Area::new(egui::Id::new("render_mode_label"))
                    .fixed_pos(ui_state.viewport.rect.right_top() + egui::vec2(-8.0, 8.0))
                    .pivot(egui::Align2::RIGHT_TOP)
                    .interactable(false)
                    .show(ui.ctx(), |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(label)
                                    .monospace()
                                    .color(egui::Color32::from_rgb(255, 217, 77))
                                    .background_color(egui::Color32::from_black_alpha(160)),
                            )
                            .extend(),
                        );
                    });
            }
            if let Some(lines) = &hud {
                let at = ui_state.viewport.rect.left_top() + egui::vec2(8.0, 8.0);
                egui::Area::new(egui::Id::new("play_hud"))
                    .fixed_pos(at)
                    .interactable(false)
                    .show(ui.ctx(), |ui| {
                        for line in lines {
                            // No wrapping: an Area has no width of its own.
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(line)
                                        .monospace()
                                        .color(egui::Color32::WHITE)
                                        .background_color(egui::Color32::from_black_alpha(160)),
                                )
                                .extend(),
                            );
                        }
                    });
            }
        });
        egui_input.handle_output(window, output.platform_output);
        let primitives = self
            .egui_ctx
            .tessellate(output.shapes, output.pixels_per_point);
        if let Some(renderer) = &mut self.renderer {
            renderer.set_egui(output.textures_delta, primitives, output.pixels_per_point);
        }
        // A drag gesture (inspector value, gizmo, color picker) ends when the mouse is up.
        if !self.egui_ctx.input(|i| i.pointer.any_down()) {
            doc.end_merge();
        }
        if requests.toggle_play {
            self.toggle_play(window);
        }
        if requests.toggle_pause
            && let Some(p) = self.doc.as_mut().and_then(Doc::play_mut)
        {
            p.paused = !p.paused;
        }
        if requests.exit {
            return Ok(AppControl::Exit);
        }
        if let Some((libraries, scene)) = requests.open_after_import {
            for path in &libraries {
                if let Err(e) = self.import_library(path) {
                    // Missing on this machine (e.g. sample assets not fetched): open the
                    // scene anyway; its entities using these meshes are kept, not drawn.
                    log::warn!("mesh library {path} not loaded: {e:#}");
                    if let Some(doc) = self.doc.as_mut() {
                        let prefix = doc.library.prefix_for(path);
                        doc.library.add_library(
                            lg_game::LibraryInfo {
                                path: path.clone(),
                                prefix,
                                meshes: 0,
                                error: Some(format!("{e:#}")),
                            },
                            [],
                        );
                        self.hooks.library = doc.library.clone();
                    }
                }
            }
            if let Some(doc) = self.doc.as_mut() {
                match doc.open(&scene) {
                    Ok(n) => {
                        self.ui
                            .message(format!("Opened {scene} ({n} entities)"), false);
                        self.ui.select(None);
                    }
                    Err(e) => self.ui.message(format!("Open failed: {e:#}"), true),
                }
            }
        }
        if let Some(path) = requests.import_gltf.or_else(|| self.pending_import.take()) {
            match self.import_library(&path) {
                Ok(n) => self
                    .ui
                    .message(format!("Imported {path}: {n} mesh(es)"), false),
                Err(e) => {
                    log::error!("Import {path}: {e:#}");
                    self.ui
                        .message(format!("Import {path} failed: {e:#}"), true);
                }
            }
        }

        // The viewport rect may have changed during the UI (window resize, a panel edge
        // dragged): render with *this* frame's aspect ratio, not the one `view` was built
        // with from last frame's rect, else the image is stretched for one frame (the
        // "UI lags one frame after resize" effect). Same fix inside `viewport_ui`.
        let mut view = view;
        if let Some(v) = viewport_pixels(self.ui.viewport.rect, self.egui_ctx.pixels_per_point()) {
            view.aspect = v.width as f32 / v.height.max(1) as f32;
        }

        // ---- remote tools, then events -------------------------------------------------
        self.perf.phase("tools");
        self.pump_remote();
        self.apply_sim_requests(window);
        self.apply_ui_requests();
        let screenshot_requests = std::mem::take(&mut self.hooks.screenshots);
        let events = self.doc.as_mut().map(Doc::drain_events).unwrap_or_default();
        self.handle_events(&events);

        // ---- render ------------------------------------------------------------------
        let (Some(renderer), Some(doc)) = (&mut self.renderer, &self.doc) else {
            return Ok(AppControl::Continue);
        };
        self.perf.phase("scene");
        for reply in screenshot_requests {
            renderer.request_screenshot_png(move |shot| match shot {
                Ok(shot) => reply.png(&shot.png, shot.width, shot.height),
                Err(e) => reply.err(RemoteError::new("screenshot_failed", e)),
            });
        }
        gather_level_instances(
            doc.world(),
            &doc.library,
            &mut self.level_instances,
            &mut self.warned_meshes,
        );
        if let Some(play) = doc.play() {
            push_play_pickups(&play.pickups(), &doc.library, &mut self.level_instances);
        }
        renderer.set_level_instances(&self.level_instances)?;
        self.light_gather.update(
            doc.world(),
            view.transform.translation,
            doc.prefab_path().is_some(),
            renderer,
        );

        self.frames_since += 1;
        let elapsed = now - self.stats_since;
        if elapsed >= Duration::from_secs(1) {
            self.fps = (f64::from(self.frames_since) / elapsed.as_secs_f64()) as f32;
            self.frames_since = 0;
            self.stats_since = now;
            // Where the CPU waited, per frame, for the Performance panel.
            let waits = renderer.take_wait_stats();
            let per_frame =
                |d: Duration| (d.as_secs_f64() * 1e3 / f64::from(waits.frames.max(1))) as f32;
            self.perf_waits = vec![
                ("fence", per_frame(waits.fence)),
                ("acquire", per_frame(waits.acquire)),
                ("present", per_frame(waits.present)),
            ];
        }
        if let Some((path, _)) = self.screenshot.take_if(|(_, delay)| running >= *delay) {
            renderer.request_screenshot(path);
        }
        let title = format!(
            "{} Editor - {}{}{}",
            lg_game::project::name(),
            doc.scene_path.as_deref().unwrap_or(&doc.source),
            if doc.dirty { " *" } else { "" },
            if doc.is_playing() { " [PLAYING]" } else { "" }
        );
        if title != self.title {
            window.set_title(&title);
            self.title = title;
        }
        renderer.set_denoise_settings(&denoise_settings(doc.world()));
        renderer.set_post_settings(&post_settings(doc.world()));
        renderer.set_gi(&gi_settings(doc.world(), renderer.level_bounds()));
        renderer.set_reference_settings(&reference_settings(doc.world()));
        let ppp = self.egui_ctx.pixels_per_point();
        // Camera cuts requested *during* this frame (Play/Stop, Focus, Reset camera: UI
        // and remote requests run after `view` was computed above) change what the
        // *next* frame shows, so they reset the history on the next rendered frame.
        // Resetting now would throw away history for a frame that still shows the old
        // camera, and the next frame would blend the old view into the new one (only the
        // renderer's own 2.5 m jump detector caught that before).
        let cut = std::mem::replace(
            &mut self.camera_cut_due,
            std::mem::take(&mut self.camera_cut) | self.ui.take_camera_cut(),
        );
        self.perf.phase("render");
        renderer.render_frame(&FrameParams {
            time: running.as_secs_f32(),
            viewport: viewport_pixels(self.ui.viewport.rect, ppp),
            reset_history: cut,
            ..FrameParams::new(view.transform, view.fov_y)
        })?;
        self.perf.end_phases();
        if let Some(gpu) = renderer.last_gpu_frame() {
            self.perf.gpu_frame(gpu);
        }
        let (tlas_instances, raster_draws) = renderer.frame_counts();
        let resolution = renderer.resolution();
        let settings = doc
            .world()
            .resource::<RenderSettings>()
            .copied()
            .unwrap_or_default();
        self.perf.set_counts(lg_profile::PerfCounts {
            entities: doc.world().len(),
            level_instances: self.level_instances.len(),
            dynamic_instances: 0,
            tlas_instances,
            raster_draws,
            render_res: resolution.map(|(r, _)| r),
            output_res: resolution.map(|(_, o)| o),
            preset: settings
                .preset()
                .map_or_else(|| "custom settings".to_owned(), |p| p.label().to_owned()),
            net: if doc.is_playing() {
                "playing"
            } else {
                "editing"
            }
            .to_owned(),
            waits: self.perf_waits.clone(),
            exposure: renderer.exposure_description(),
        });
        Ok(AppControl::Continue)
    }
}

fn remote_status_of(endpoint: Option<&RemoteEndpoint>, error: Option<&String>) -> RemoteStatus {
    match (endpoint, error) {
        (Some(ep), _) => {
            let n = ep.client_count();
            RemoteStatus {
                text: format!(
                    "MCP endpoint {} · {n} client{}",
                    ep.local_addr(),
                    if n == 1 { "" } else { "s" }
                ),
                ok: true,
            }
        }
        (None, Some(_)) => RemoteStatus {
            text: "MCP endpoint: failed to start (see console)".into(),
            ok: false,
        },
        (None, None) => RemoteStatus {
            text: "MCP endpoint off".into(),
            ok: false,
        },
    }
}

/// The viewport rectangle (egui points) in physical pixels, `None` before the first UI
/// frame (then the renderer uses the whole window).
fn viewport_pixels(rect: egui::Rect, pixels_per_point: f32) -> Option<Viewport> {
    if !rect.is_positive() {
        return None;
    }
    let px = |v: f32| (v * pixels_per_point).round().max(0.0) as u32;
    let (x0, y0, x1, y1) = (
        px(rect.min.x),
        px(rect.min.y),
        px(rect.max.x),
        px(rect.max.y),
    );
    Some(Viewport {
        x: x0,
        y: y0,
        width: (x1 - x0).max(1),
        height: (y1 - y0).max(1),
    })
}

// `input_held` and `input_pressed`: is the key or button with this name down?
lg_engine::named_input_functions!(InputState, KeyCode, MouseButton);

/// Keyboard + mouse as the game's per-frame input, with the player's key bindings: the same
/// `Bindings::frame_input` as the game client, so Play feels like the game.
fn frame_input(input: &InputState, bindings: &Bindings) -> FrameInput {
    let (dx, dy) = input.mouse_delta();
    bindings.frame_input(Vec2::new(dx as f32, dy as f32), |name| {
        input_held(input, name) || input_pressed(input, name)
    })
}

/// The key bindings in the game client's settings file (`lg_core::settings_file`), the
/// default keys without one. They are changed in the client's pause menu.
fn saved_bindings() -> Bindings {
    lg_core::settings_file::settings_text()
        .map_or_else(Bindings::default, |t| Bindings::from_settings_text(&t))
}

/// Local bounds of every mesh, by name.
fn mesh_bounds_of(
    meshes: &lg_assets::SceneAsset,
    library: &lg_game::MeshLibrary,
) -> HashMap<String, lg_engine::Aabb> {
    meshes
        .meshes
        .iter()
        .enumerate()
        .filter(|(_, m)| !m.local_aabb.is_empty())
        .filter_map(|(i, m)| {
            let name = library.name_of(i)?.to_owned();
            Some((
                name,
                lg_engine::Aabb::new(m.local_aabb.min, m.local_aabb.max),
            ))
        })
        .collect()
}

impl Editor {
    /// Hot reload, once a frame: apply the file changes the watcher reports.
    ///
    /// - scene file of this document: reloaded as one undo step, selection and camera
    ///   kept (`Doc::reload_scene_file`); our own saves are ignored.
    /// - prefab: its instances are rebuilt, overrides kept (`Doc::reload_prefab_file`).
    /// - glTF / texture: every mesh and texture is loaded again and re-uploaded
    ///   (`Renderer::load_scene` waits for the GPU first, so nothing in flight still
    ///   uses the old buffers).
    /// - sounds: not reloaded (play mode opens its sound bank on the first Play; restart
    ///   it).
    ///
    /// During Play, scene and prefab changes wait until Play stops.
    fn hot_reload(&mut self, now: Instant) {
        use lg_game::hot_reload::ChangeKind;
        let Some(hot) = &mut self.hot else { return };
        let mut changes = hot.poll(now);
        // While playing, or while a prefab is open in isolation, scene/prefab files are
        // not reloaded under the user's feet: they wait until Stop / Back.
        let playing = self
            .doc
            .as_ref()
            .is_some_and(|d| d.is_playing() || d.prefab_path().is_some());
        if !playing && !self.hot_queue.is_empty() {
            changes.splice(0..0, self.hot_queue.drain(..));
        }
        let mut reload_assets = false;
        if !changes.is_empty() {
            // Something changed on disk: the asset browser scans again when shown.
            self.ui.assets.invalidate();
        }
        for change in changes {
            match change.kind {
                ChangeKind::Scene | ChangeKind::Prefab if playing => {
                    if !self.hot_queue.contains(&change) {
                        log::info!(
                            "Hot reload: {} changed, applied after Play / prefab editing",
                            change.path
                        );
                        self.hot_queue.push(change);
                    }
                }
                ChangeKind::Scene => {
                    let Some(doc) = &mut self.doc else { continue };
                    match doc.reload_scene_file(&change.path) {
                        Ok(Some(n)) => {
                            // Ids are kept: the selection still points at the same entity
                            // if the file kept it (else it is cleared).
                            let mut s = self.ui.selection.clone();
                            s.retain(|id| {
                                lg_command::identity::find_by_id(doc.world(), id).is_some()
                            });
                            self.ui.set_selection(s);
                            self.ui.message(
                                format!("Reloaded {} ({n} entities, Ctrl+Z undoes)", change.path),
                                false,
                            );
                        }
                        Ok(None) => {}
                        Err(e) => self
                            .ui
                            .message(format!("Reload of {} failed: {e:#}", change.path), true),
                    }
                }
                ChangeKind::Prefab => {
                    let Some(doc) = &mut self.doc else { continue };
                    match doc.reload_prefab_file(&change.path) {
                        Ok(true) => self
                            .ui
                            .message(format!("Prefab {} reloaded", change.path), false),
                        Ok(false) => {}
                        Err(e) => self
                            .ui
                            .message(format!("Prefab {}: {e}", change.path), true),
                    }
                }
                ChangeKind::Asset => reload_assets = true,
                ChangeKind::Sound => {
                    log::info!(
                        "{} changed: sounds reload when Play starts again",
                        change.path
                    );
                }
            }
        }
        if reload_assets {
            match self.reload_meshes() {
                Ok(n) => self
                    .ui
                    .message(format!("Reloaded meshes and textures ({n} meshes)"), false),
                Err(e) => self.ui.message(format!("Mesh reload failed: {e:#}"), true),
            }
        }
    }

    /// Load every glTF of the document again (the level's base file + its mesh
    /// libraries, runtime imports included) and replace the renderer's meshes, BLASes and
    /// textures. Entities keep working: they name meshes, and the names are the same.
    fn reload_meshes(&mut self) -> Result<usize> {
        let (Some(doc), Some(renderer)) = (self.doc.as_mut(), self.renderer.as_mut()) else {
            anyhow::bail!("not initialized");
        };
        let libraries: Vec<String> = doc
            .library
            .libraries()
            .iter()
            .map(|l| l.path.clone())
            .collect();
        let (meshes, library) = lg_game::reload_meshes(&self.level_path, &libraries, &doc.paths)?;
        // Waits for the GPU to finish every frame in flight, then frees the old scene
        // (vertex/index buffers, BLASes, TLAS, textures) and uploads the new one.
        renderer.load_scene(&meshes)?;
        doc.mesh_bounds = mesh_bounds_of(&meshes, &library);
        doc.library = library.clone();
        self.hooks.library = library;
        // Every mesh index may have moved: drop the per-mesh warnings and force a
        // history reset (the denoiser's history refers to the old geometry).
        self.warned_meshes.clear();
        self.camera_cut = true;
        Ok(meshes.meshes.len())
    }

    /// Assets > "Import glTF": load `path` (project-relative, allowed folders only) as a
    /// mesh library *while running*: decode its textures, upload meshes, BLASes and
    /// textures (`Renderer::append_library`), and make its meshes spawnable. The scene
    /// records the file in its `mesh_libraries`, so saving and reopening brings it back.
    /// Returns the number of meshes added.
    fn import_library(&mut self, path: &str) -> Result<usize> {
        let (Some(doc), Some(renderer)) = (self.doc.as_mut(), self.renderer.as_mut()) else {
            anyhow::bail!("not initialized");
        };
        if doc.library.libraries().iter().any(|l| l.path == path) {
            anyhow::bail!("{path} is already loaded");
        }
        let file = doc.paths.resolve_gltf(path)?;
        let asset = lg_assets::load_gltf(&file)?;
        let prefix = doc.library.prefix_for(path);
        // Prefix the names exactly like scene loading does (an empty scene + the library).
        let mut prefixed = lg_assets::SceneAsset::default();
        prefixed.append_library(asset, &prefix);
        let range = renderer.append_library(&prefixed)?;
        anyhow::ensure!(
            range.start as usize == doc.library.names().len(),
            "renderer and mesh library disagree on mesh indices"
        );
        let names: Vec<String> = prefixed.meshes.iter().map(|m| m.name.clone()).collect();
        for m in &prefixed.meshes {
            if !m.local_aabb.is_empty() {
                doc.mesh_bounds.insert(
                    m.name.clone(),
                    lg_engine::Aabb::new(m.local_aabb.min, m.local_aabb.max),
                );
            }
        }
        doc.library.add_library(
            lg_game::LibraryInfo {
                path: path.to_owned(),
                prefix,
                meshes: names.len(),
                error: None,
            },
            names.clone(),
        );
        self.hooks.library = doc.library.clone();
        // Saved with the scene (the edit world: play mode copies it, see play.rs).
        let world = doc.edit_world_mut();
        let mut list = world
            .resource::<lg_command::MeshLibraries>()
            .cloned()
            .unwrap_or_default();
        list.0.push(path.to_owned());
        world.insert_resource(list);
        doc.dirty = true;
        Ok(names.len())
    }
}

/// One `LevelInstance` per entity with `Transform` + `StaticMesh` (see the client).
/// Play mode: one small tinted cube per pickup item that is on the floor right now (the
/// in-process server's availability), so taken items vanish and come back on respawn.
/// A static version of the game client's `push_pickup_instances` (no spin/bob here).
fn push_play_pickups(
    items: &[(lg_engine::PickupItem, bool)],
    library: &lg_game::MeshLibrary,
    out: &mut Vec<LevelInstance>,
) {
    let Some(index) = library.index_of("crate_cube/0") else {
        return;
    };
    for (item, _) in items.iter().filter(|(_, available)| *available) {
        let [r, g, b] = item.kind.color();
        out.push(LevelInstance {
            color_override: Some(lg_math::Vec4::new(r, g, b, 1.0)),
            // High bit: never equal to a level piece's key (see gather_level_instances).
            key: item.entity.to_bits().wrapping_add(1) | (1 << 63),
            ..LevelInstance::new(
                index,
                Transform {
                    translation: item.position,
                    scale: lg_math::Vec3::splat(0.4),
                    ..Transform::IDENTITY
                },
            )
        });
    }
}

fn gather_level_instances(
    world: &World,
    library: &lg_game::MeshLibrary,
    out: &mut Vec<LevelInstance>,
    warned: &mut HashSet<String>,
) {
    out.clear();
    for (entity, transform, mesh, color) in
        world.query_ref::<(Entity, &Transform, &StaticMesh, Option<&MaterialOverride>)>()
    {
        match library.index_of(&mesh.mesh) {
            Some(index) => out.push(LevelInstance {
                color_override: color.map(|c| c.base_color),
                roughness: color.and_then(|c| c.roughness),
                metallic: color.and_then(|c| c.metallic),
                emissive: color.and_then(|c| c.emissive),
                // Stable across frames: a piece dragged with the gizmo gets motion
                // vectors, so its lighting is not smeared (0 = no key, hence + 1).
                key: entity.to_bits().wrapping_add(1),
                ..LevelInstance::new(index, *transform)
            }),
            // A mesh of a library missing on this machine: known, silently not drawn.
            None if library.is_unavailable(&mesh.mesh) => {}
            None => {
                if warned.insert(mesh.mesh.clone()) {
                    log::warn!("unknown mesh {:?} (entity not drawn)", mesh.mesh);
                }
            }
        }
    }
}

/// The World's light entities and `Environment`, converted for the renderer every frame
/// (`lg_engine::gather_lights` does the work; this is only the field-by-field copy into
/// the renderer's types, which cannot depend on `lg_engine`).
#[derive(Default)]
struct LightGather {
    gathered: Vec<GatheredLight>,
    lights: Vec<lg_render::Light>,
    warned_cap: bool,
    /// The default sun as a gathered light, for prefab previews (made once, from a tiny
    /// world holding only `lg_game::ensure_default_lighting`'s sun).
    preview_sun: Option<GatheredLight>,
}

impl LightGather {
    /// Hand `world`'s current lighting to `renderer`. `camera` decides which local lights
    /// to keep when there are more than the renderer's cap.
    /// `preview_sun`: a prefab is open in isolation; if it has no directional light of
    /// its own, light it with a default sun (renderer-side only: the prefab's world and
    /// file never get it).
    fn update(&mut self, world: &World, camera: Vec3, preview_sun: bool, renderer: &mut Renderer) {
        let report = gather_lights(world, camera, lg_render::MAX_LIGHTS, &mut self.gathered);
        if preview_sun
            && !self
                .gathered
                .iter()
                .any(|l| matches!(l.kind, LightKind::Directional))
        {
            let sun = self.preview_sun.get_or_insert_with(|| {
                let mut w = World::new();
                lg_game::ensure_default_lighting(&mut w);
                let mut out = Vec::new();
                gather_lights(&w, Vec3::ZERO, 1, &mut out);
                out.remove(0)
            });
            self.gathered.push(*sun);
        }
        if report.dropped > 0 && !self.warned_cap {
            self.warned_cap = true;
            log::warn!(
                "{} light(s) in the world, the renderer draws at most {}: the {} farthest \
                 from the camera are skipped (warned once)",
                report.total,
                lg_render::MAX_LIGHTS,
                report.dropped
            );
        }
        self.lights.clear();
        self.lights
            .extend(self.gathered.iter().map(|l| lg_render::Light {
                kind: match l.kind {
                    LightKind::Directional => lg_render::LightType::Directional,
                    LightKind::Point => lg_render::LightType::Point,
                    LightKind::Spot => lg_render::LightType::Spot,
                },
                position: l.position,
                direction: l.direction,
                radiance: l.radiance,
                range: l.range,
                radius: l.radius,
                cos_inner: l.cos_inner,
                cos_outer: l.cos_outer,
                cast_shadows: l.cast_shadows,
            }));
        let env = world.resource::<Environment>().copied().unwrap_or_default();
        renderer.set_lighting(
            &self.lights,
            &lg_render::Environment {
                zenith_color: env.zenith_color,
                horizon_color: env.horizon_color,
                ground_color: env.ground_color,
                ambient_sky_color: env.ambient_sky_color,
                ambient_ground_color: env.ambient_ground_color,
                ambient_intensity: env.ambient_intensity,
                exposure: env.exposure,
                shadow_samples: env.shadow_samples,
                sky_light: env.sky_light,
            },
        );
        // Exposure (docs/learn/30): Manual, or Auto with the camera's ExposureZones
        // blended in.
        renderer
            .set_auto_exposure(auto_exposure(&lg_engine::world_exposure(world, camera)).as_ref());
    }
}

/// The renderer's auto exposure settings for `p` (`None`: Manual). Field by field: the
/// renderer cannot depend on `lg_engine`.
fn auto_exposure(p: &lg_engine::ExposureParams) -> Option<lg_render::AutoExposure> {
    (p.mode == lg_engine::ExposureMode::Auto).then_some(lg_render::AutoExposure {
        compensation: p.compensation,
        min_ev: p.min_ev,
        max_ev: p.max_ev,
        speed_up: p.speed_up,
        speed_down: p.speed_down,
        metering: match p.metering {
            lg_engine::Metering::Average => lg_render::exposure::Metering::Average,
            lg_engine::Metering::CenterWeighted => lg_render::exposure::Metering::CenterWeighted,
        },
        low_percent: p.low_percent,
        high_percent: p.high_percent,
    })
}

/// The world's [`RenderSettings`] as the renderer's denoiser settings (same mapping as
/// the client's).
fn denoise_settings(world: &World) -> lg_render::DenoiseSettings {
    let s = world
        .resource::<RenderSettings>()
        .copied()
        .unwrap_or_default();
    lg_render::DenoiseSettings {
        enabled: s.denoiser,
        atrous_iterations: s.atrous_iterations,
        temporal_alpha: s.temporal_alpha,
        debug_view: lg_render::DebugView::from_name(s.debug_view.name()).unwrap_or_default(),
        temporal_gradients: s.temporal_gradients,
        reflection_reuse: s.reflection_reuse,
    }
}

/// The world's [`RenderSettings`] as the reference path tracer's settings (same mapping as
/// the client's: the GI irradiance debug view selects "diffuse indirect only").
fn reference_settings(world: &World) -> lg_render::ReferenceSettings {
    let s = world
        .resource::<RenderSettings>()
        .copied()
        .unwrap_or_default();
    lg_render::ReferenceSettings {
        enabled: s.render_mode == lg_engine::RenderMode::Reference,
        max_depth: s.reference_max_depth,
        max_samples: s.reference_max_samples,
        diffuse_indirect_only: s.debug_view == lg_engine::DebugView::GiIrradiance,
    }
}

/// The world's [`RenderSettings`] as the renderer's anti-aliasing / upscaling settings
/// (same mapping as the client's).
fn post_settings(world: &World) -> lg_render::PostSettings {
    let s = world
        .resource::<RenderSettings>()
        .copied()
        .unwrap_or_default();
    lg_render::PostSettings {
        aa: lg_render::AntiAliasing::from_name(s.aa.name()).unwrap_or_default(),
        render_scale: s.render_scale,
        sharpen: s.sharpen,
        primary: match s.primary {
            lg_engine::PrimaryVisibility::RayTraced => lg_render::PrimaryVisibility::RayTraced,
            lg_engine::PrimaryVisibility::Raster => lg_render::PrimaryVisibility::Raster,
        },
        reflections: s.reflections,
        reflection_cutoff: s.reflection_cutoff,
        reflection_bias: s.reflection_bias,
        reflected_highlights: s.reflected_highlights,
    }
}

/// The world's GI for the renderer (docs/learn/20): off with `RenderSettings.gi = Off`;
/// else the level's first enabled `GiVolume`, or a volume fitted around the renderer's
/// level bounds (`lg_engine::gi_source`), as a probe grid plus its tuning. Same mapping
/// in the client and the editor.
fn gi_settings(world: &World, level_bounds: Option<(Vec3, Vec3)>) -> lg_render::GiSettings {
    let s = world
        .resource::<RenderSettings>()
        .copied()
        .unwrap_or_default();
    let off = lg_render::GiSettings::default();
    if s.gi == lg_engine::GiMode::Off {
        return off;
    }
    let Some((grid, v)) = lg_engine::gi_source(world, level_bounds).grid() else {
        return off;
    };
    lg_render::GiSettings {
        enabled: true,
        volume: lg_render::GiVolumeDesc {
            origin: grid.origin,
            spacing: grid.spacing,
            counts: grid.counts,
            rays_per_probe: v.rays_per_probe,
            hysteresis: v.hysteresis,
            normal_bias: v.normal_bias,
            view_bias: v.view_bias,
            intensity: v.intensity,
        },
        rays_per_probe: s.gi_rays_per_probe,
        show_probes: s.gi_probes,
    }
}

fn parse_args(cli: Vec<String>) -> Result<Args> {
    let remote_env = std::env::var("LIGHTGO_REMOTE")
        .map(|v| {
            !matches!(
                v.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(true);
    let mut args = Args {
        level: None,
        remote: remote_env,
        port: None,
    };
    let mut it = cli.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--no-remote" => args.remote = false,
            "--port" => {
                let p = it.next().context("--port needs a number")?;
                args.port = Some(p.parse().with_context(|| format!("bad port {p:?}"))?);
            }
            "--help" | "-h" => {
                println!(
                    "usage: editor [LEVEL.glb | SCENE.json] [--port N] [--no-remote]   (see the docs at the top of main.rs)"
                );
                std::process::exit(0);
            }
            other if other.starts_with('-') => bail!("unknown option '{other}' (try --help)"),
            path => args.level = Some(PathBuf::from(path)),
        }
    }
    Ok(args)
}

/// Edit `game`'s scenes: install it (`lg_game::project::install`: its folder, default
/// level, components), parse the editor's command line `args` (without the program name:
/// `[LEVEL] [--port N] [--no-remote]`), open the window and run until it closes.
///
/// # Errors
/// Bad arguments, or a failure to start (no Vulkan device, level file missing, ...).
pub fn run(game: lg_game::Game, args: Vec<String>) -> Result<()> {
    lg_core::log_init::init();
    // Tracy (only with `--features profile`; a no-op otherwise).
    lg_profile::init("editor");
    let game = lg_game::project::install(game);
    let args = parse_args(args)?;
    let config = WindowConfig {
        title: format!("{} Editor", game.name),
        width: 1600,
        height: 900,
    };
    lg_platform::run(config, Editor::new(args))
}

#[cfg(test)]
mod input_tests {
    use super::*;

    /// The editor's translation of input names to window keys knows every name, and with no
    /// key down nothing happens. The bindings themselves are `lg_engine`'s, shared with the
    /// game client (tests there).
    #[test]
    fn every_input_name_has_a_key_or_button() {
        for i in lg_engine::bindings::INPUTS {
            let known = key_by_name(i.name).is_some() || mouse_button_by_name(i.name).is_some();
            assert!(known, "{}", i.name);
        }
        assert_eq!(
            frame_input(&InputState::default(), &Bindings::default()),
            FrameInput::default()
        );
    }
}
