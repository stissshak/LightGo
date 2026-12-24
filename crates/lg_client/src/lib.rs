//! LightGo game client, as a library: [`run`] opens the window and plays the given game
//! (`lg_game::project::Game`). `apps/client` launches it with the arena game; a game
//! project launches it through the `lightgo` facade (`docs/learn/21-game-projects.md`).
//!
//! Walk around the ray-traced test level in first person, offline (default) or on a
//! dedicated server:
//!
//! ```sh
//! cargo run -p client                                  # offline, local simulation
//! cargo run -p client -- --connect 127.0.0.1:27015     # online (or LIGHTGO_CONNECT=...)
//! cargo run -p client -- --remote                      # offline + MCP/remote control
//! ```
//!
//! The level is ECS entities (one per placed mesh, see `lg_game::level`), drawn and
//! collided with every frame, so tools can edit it while it runs. `--remote` (or
//! `LIGHTGO_REMOTE=1`) opens the loopback control port `lightgo-mcp` connects to; see
//! `remote.rs` and `docs/learn/10-mcp-and-remote-control.md`.
//!
//! Both modes sit behind the small `Session` interface (`session.rs`): this file turns
//! window input into a `FrameInput`, asks the session for a `View` and draws it.
//!
//! Controls: click to capture the mouse, WASD to move, Space to jump, Ctrl or C to crouch,
//! mouse to look, left mouse fires, R reloads, 1 to 7 select a weapon (the arena has two:
//! rifle, rocket launcher); all of these can be changed in the pause menu (Settings > Key
//! bindings, docs/learn/33). Fixed keys: Tab (held) shows the scoreboard (with a game mode),
//! F3 cycles the perf overlay (off, FPS line, detailed panel; saved). Graphics: F4 cycles the
//! quality presets (Competitive, Balanced, Performance), F5 the anti-aliasing (Off, FXAA, SMAA,
//! TAA), F6 the render scale (100, 83, 67, 50%); the choice is saved (`settings.rs`).
//! F7 switches between the real-time image and the reference path tracer at the same
//! camera ("REFERENCE n spp" in the top-right corner; it converges while the camera stays
//! still), F8 toggles the "diffuse indirect only" view (GI alone) in either mode; neither
//! is saved (docs/learn/27, `TESTING.md`).
//! Escape opens the pause menu (`menu.rs`): Resume, Settings (quality preset, AA, render
//! scale, sharpening, volumes, mouse sensitivity, FOV, perf overlay, key bindings) and Quit.
//! The mouse is released (cursor shown) and game input ignored while it is open: hover selects a row,
//! click activates, `<` / `>` step a value, slider tracks drag, the wheel steps the value
//! under the cursor; closing grabs the mouse again without a camera jump; offline the simulation pauses,
//! online it keeps running (the server does not wait for us).
//!
//! Environment variables:
//! - `LIGHTGO_SMOKE_TEST_SECS=4 cargo run -p client` resizes the window halfway through
//!   (exercising swapchain recreation) and then exits through the normal shutdown path, so
//!   validation output for the whole lifetime can be checked without a human.
//! - `LIGHTGO_SCREENSHOT=out.png` saves one frame as a PNG about one second after start
//!   (`LIGHTGO_SCREENSHOT_DELAY_SECS=3` waits longer, e.g. for the denoiser to converge).
//! - `LIGHTGO_DEBUG_VIEW=motion` starts with a renderer debug view: `final`, `noisy`,
//!   `lighting`, `motion`, `history`, `variance`, `normals`, `depth`, `gradient`,
//!   `reflections`, `gi` (the
//!   `RenderSettings` resource; tools can change it live with `set_resource`).
//!   `LIGHTGO_DENOISE=0` starts with the denoiser off, `LIGHTGO_TEMPORAL_GRADIENTS=0`
//!   without A-SVGF's temporal gradients; `LIGHTGO_SHADOW_SAMPLES=1`
//!   overrides the level's `Environment.shadow_samples` (see `docs/learn/14-denoising.md`).
//! - Exposure and sky light (docs/learn/30), for this run: `LIGHTGO_EXPOSURE=auto|manual`
//!   (eye adaptation or the level's fixed exposure), `LIGHTGO_EXPOSURE_EV=-1.5` (Auto
//!   locked at that EV), `LIGHTGO_SKY_LIGHT=0|1` (the sky lights the level or not). The
//!   detailed perf overlay (F3) shows the current and target EV.
//! - Graphics options (`docs/learn/15-anti-aliasing-and-upscaling.md`), for this run only
//!   (not saved): `LIGHTGO_QUALITY=competitive|balanced|performance` (a preset), then
//!   `LIGHTGO_AA=off|fxaa|smaa|taa`, `LIGHTGO_RENDER_SCALE=0.67` (0.5..1),
//!   `LIGHTGO_SHARPEN=0.5` (CAS, 0..1), `LIGHTGO_PRIMARY=raster|rt` (primary visibility:
//!   the hybrid raster path or a primary ray, docs/learn/18), `LIGHTGO_REFLECTIONS=on|off`
//!   or a roughness cutoff like `0.4` (ray traced reflections, docs/learn/19),
//!   `LIGHTGO_REFLECTION_REUSE=8` (neighbor reflection rays reused per pixel, 0..16;
//!   0 = off), `LIGHTGO_REFLECTION_BIAS=0.5` (reflection rays pulled toward the mirror
//!   direction, 0..0.95; 0 = the exact lobe), `LIGHTGO_REFLECTED_HIGHLIGHTS=on|off`
//!   (lamp highlights on surfaces seen in a reflection; off by default: they are noisy),
//!   `LIGHTGO_GI=ddgi|off` (global illumination probes, docs/learn/20),
//!   `LIGHTGO_GI_RAYS=64` (rays per probe, 16..256), `LIGHTGO_GI_PROBES=1` (draw the
//!   probes; the `gi` debug view shows the GI alone). The saved choice lives in `client_settings.json`
//!   in the user config folder (`LIGHTGO_CLIENT_SETTINGS=file.json` moves it).
//! - Reference path tracer (docs/learn/27): `LIGHTGO_RENDER_MODE=reference` starts in it
//!   (`realtime` is the default), `LIGHTGO_REFERENCE_DEPTH=8` sets the most bounces
//!   (1..64; 1 = direct light only), `LIGHTGO_REFERENCE_SPP=1024` stops after that many
//!   samples per pixel (0 = never). With `LIGHTGO_DEBUG_VIEW=gi` it shows the diffuse
//!   indirect light alone. Not saved.
//! - `LIGHTGO_WINDOW_SIZE=1920x1080` opens the window at that size (benchmarks).
//! - `LIGHTGO_BENCH=20` (or `--bench 20`) runs a benchmark: a 3 s warm-up, 20 s of
//!   recording with a slowly turning camera at the spawn, then a JSON + CSV report in
//!   `target/bench/` and exit. `LIGHTGO_BENCH_CAMERA=still|spin|spin:<secs>`,
//!   `LIGHTGO_BENCH_WARMUP`, `LIGHTGO_BENCH_OUT`, `LIGHTGO_BENCH_NAME`; presents uncapped
//!   (MAILBOX) unless `LIGHTGO_PRESENT_MODE` says otherwise (`perf.rs`, `lg_profile::bench`,
//!   `docs/learn/22-profiling.md`).
//! - `LIGHTGO_PERF_OVERLAY=off|fps|detailed` starts with that perf overlay (this run only).
//! - `--features profile` records Tracy zones (docs/learn/22-profiling.md).
//! - `LIGHTGO_AUTO_STRAFE=1.5` (offline) holds strafe right/left, switching direction
//!   every 1.5 s: a scripted moving camera for screenshots of the denoiser's ghosting.
//! - `LIGHTGO_HOT_RELOAD=1`: watch the project's files and reload the level when its
//!   scene file or a prefab changes (players keep their state) and every mesh/texture
//!   when a glTF or image changes (see `docs/learn/23-prefabs-and-hot-reload.md`).
//! - `LIGHTGO_CAMERA_PATH="strafe pos=-3.5,1.65,-1 yaw=50 speed=4 amp=0.6"` replaces the
//!   camera with a path that depends only on the rendered frame number (`still`, `strafe`,
//!   `walk`); `LIGHTGO_CAPTURE=dir` + `LIGHTGO_CAPTURE_FRAMES=120:30` saves those frames
//!   (no HUD) and exits, `LIGHTGO_CAPTURE_HOLD=48` holds each pose 48 frames first (a
//!   converged reference of the same poses). See `camera_path.rs`.
//! - `LIGHTGO_LEVEL=path/to/level.glb` loads another glTF/GLB file;
//!   `LIGHTGO_LEVEL=scenes/foo.json` loads a scene file (e.g. saved with the MCP
//!   `save_scene` tool) whose meshes come from the default test level. Online, the server
//!   must use the same `LIGHTGO_LEVEL` (collision and jump pads/teleporters come from it).
//! - `LIGHTGO_REMOTE=1` is the same as `--remote`. `LIGHTGO_REMOTE_PORT` /
//!   `LIGHTGO_REMOTE_TOKEN` choose the port and require a token (see `lg_remote`).
//! - `LIGHTGO_SENSITIVITY=0.05` mouse sensitivity in degrees per pixel (default ≈ 0.044,
//!   like CS:GO's `sensitivity 2` × `m_yaw 0.022`) for this run; the saved value (pause
//!   menu, `input` section of `client_settings.json`) is used otherwise.
//! - `LIGHTGO_PRESENT_MODE=mailbox` renders uncapped (MAILBOX) instead of vsync (FIFO, the
//!   default; `vsync` selects it explicitly). Handy for measuring raw render speed, which
//!   vsync hides.
//! - `LIGHTGO_DEMO_BOTS=4` adds 4 bot players to offline play: real players on the
//!   in-process server (`lg_game::LocalHost`, driven by `lg_game::AimBot`) that move,
//!   shoot, can be shot, die and respawn. With `LIGHTGO_SIMPLE_OFFLINE=1` they are the old
//!   render-only walkers of `bots.rs` instead.
//! - `LIGHTGO_SIMPLE_OFFLINE=1`: offline play without the server rules (movement only;
//!   collision follows level edits made by tools while playing).
//! - `LIGHTGO_CONNECT=host:port` is the same as `--connect host:port`.
//! - `LIGHTGO_HUD_DEMO=1` fills the HUD (`hud.rs`) with demo values (health, ammo, kill
//!   feed, hit marker) for screenshots; `LIGHTGO_HUD_DEMO=dead` shows the death screen.
//! - `LIGHTGO_SCOREBOARD=1` shows the scoreboard as if Tab were held (screenshots).
//!   F3 cycles the perf overlay.
//! - `LIGHTGO_MENU_OPEN=1` starts with the pause menu open (`=settings`: on the settings
//!   page, `=controls`: key bindings, `=capture`: key bindings waiting for a key), for
//!   screenshots of the menu. `LIGHTGO_MENU_HOVER=4` adds a pretend cursor
//!   over row 4 (its `>` arrow) while the real cursor is outside the window.
//! - `LIGHTGO_NETSIM="latency=40,jitter=5,loss=2"` (network mode) simulates a bad network
//!   on our socket (see `docs/learn/06-netcode.md`).
//! - Sound (`audio.rs`, `docs/learn/17-audio.md`): `LIGHTGO_MUTE=1` opens no audio device
//!   at all. Volumes are in the settings file's `audio` section
//!   (`{"audio": {"master": 0.8, "sfx": 1.0}}`, 0..1).
//!
//! The once-per-second FPS log line also says where the CPU waited (GPU fence, swapchain
//! acquire, present). On Wayland a window that nobody can see (hidden behind others,
//! minimized, or the screen is locked) is throttled by the compositor, about 20 FPS on
//! KWin: the line then flags it, because that number says nothing about engine speed.

mod audio;
mod bots;
mod camera_path;
mod effects;
mod game;
mod hud;
mod menu;
mod net_game;
mod perf;
mod players;
mod remote;
mod session;
mod settings;

use std::collections::HashSet;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use lg_ecs::Entity;
use lg_ecs::World;
use lg_engine::{
    Bindings, Environment, FrameInput, GatheredLight, HeldInputs, LightKind, MaterialOverride,
    RenderSettings, StaticMesh, gather_lights,
};
use lg_game::MeshLibrary;
use lg_math::{Transform, Vec2, Vec3};
use lg_platform::{App, AppControl, InputState, KeyCode, MouseButton, Window, WindowConfig};
use lg_remote::RemoteError;
use lg_render::{
    DynamicInstance, FrameParams, LevelInstance, PresentModePreference, Renderer, RendererOptions,
    WaitStats,
};

use crate::bots::Bots;
use crate::effects::EffectMeshes;
use crate::game::Game;
use crate::hud::Hud;
use crate::menu::{Menu, MenuAction, MenuValues, MouseFrame};
use crate::net_game::NetGame;
use crate::players::{PlayerMeshes, player_tint};
use crate::remote::{ClientHooks, ClientRemote};
use crate::session::{Session, SimControl};

/// How long after start `LIGHTGO_SCREENSHOT` takes its picture (by default).
const SCREENSHOT_DELAY: Duration = Duration::from_secs(1);

struct Client {
    /// `Some` = network mode: the server to play on. `None` = offline.
    connect: Option<SocketAddr>,
    /// `--remote`: host the remote control endpoint.
    remote_requested: bool,
    /// The endpoint and its hooks, if requested and started.
    remote: Option<ClientRemote>,
    /// Pause state when there is no remote endpoint (never paused).
    no_remote_sim: SimControl,
    /// Names of the meshes the renderer uploaded, to resolve `StaticMesh` names.
    library: MeshLibrary,
    /// This frame's level instances (reused allocation).
    level_instances: Vec<LevelInstance>,
    /// Unknown mesh names already warned about (warn once, not every frame).
    warned_meshes: HashSet<String>,
    /// Light entities -> renderer lights, every frame.
    light_gather: LightGather,
    /// `None` until the platform layer gives us a window.
    renderer: Option<Renderer>,
    /// Local play / online [`NetGame`], or the simple offline [`Game`].
    session: Option<Box<dyn Session>>,
    /// The player model, if anything needs it (network mode or demo bots).
    player_meshes: Option<PlayerMeshes>,
    /// Weapon effect meshes (online and local play; not with `LIGHTGO_SIMPLE_OFFLINE`).
    effect_meshes: Option<EffectMeshes>,
    /// `LIGHTGO_DEMO_BOTS` render-only walkers (only with `LIGHTGO_SIMPLE_OFFLINE=1`;
    /// otherwise the bots are real players of the in-process server).
    bots: Option<Bots>,
    /// Dynamic instances for this frame (reused, so building it doesn't allocate).
    instances: Vec<DynamicInstance>,
    /// Current window title (set only when it changes).
    title: String,
    /// The 2D HUD drawn over the frame.
    hud: Hud,
    start: Instant,
    /// Decoration clock frozen while the reference path tracer is on: spinning pickups
    /// would change the scene every frame and restart its average (docs/learn/27).
    frozen_decoration_time: Option<f32>,
    last_frame: Instant,
    // FPS counter, reported once per second.
    stats_since: Instant,
    frames_since: u32,
    /// Whether the mouse was captured last frame (to notice when we lose it).
    was_captured: bool,
    /// Keys and buttons that went down while it was not gameplay (Space on "Resume", the
    /// click that captured the mouse): they do nothing until they are released.
    held: HeldInputs,
    /// Which key does what (docs/learn/33): the player's settings file, pause menu.
    bindings: Bindings,
    /// Set from `LIGHTGO_SMOKE_TEST_SECS`: run this long, then exit.
    smoke_test: Option<SmokeTest>,
    /// Set from `LIGHTGO_SCREENSHOT`: where to save one screenshot; taken (`None`) once
    /// requested.
    screenshot: Option<PathBuf>,
    /// `LIGHTGO_SCREENSHOT_DELAY_SECS` (default [`SCREENSHOT_DELAY`]).
    screenshot_delay: Duration,
    /// `LIGHTGO_SCOREBOARD=1`: scoreboard always shown.
    force_scoreboard: bool,
    /// `LIGHTGO_AUTO_STRAFE`: seconds between strafe direction changes (scripted input).
    auto_strafe: Option<f32>,
    /// `LIGHTGO_CAMERA_PATH` / `LIGHTGO_CAPTURE*`: a frame-indexed scripted camera and
    /// frame captures for measurements (`camera_path.rs`).
    script: camera_path::CameraScript,
    /// The graphics options as last loaded or saved: when the world's differ (F4-F6, a
    /// tool), they are saved.
    graphics_saved: settings::Graphics,
    /// Sound (`audio.rs`); `None` until `init`.
    audio: Option<audio::GameAudio>,
    /// The pause / settings menu (Escape).
    menu: Menu,
    /// Mouse sensitivity and FOV in effect (saved file, or `LIGHTGO_SENSITIVITY`).
    input_settings: settings::Input,
    /// Perf overlay (F3), frame statistics and the benchmark mode (`perf.rs`).
    perf: perf::ClientPerf,
    /// `vsync` or `mailbox`, as requested (benchmark reports).
    present_mode: &'static str,
    /// The level file (hot reload loads it again).
    level_path: PathBuf,
    /// `LIGHTGO_HOT_RELOAD=1`: the file watcher (`lg_game::hot_reload`).
    hot: Option<lg_game::hot_reload::HotReload>,
}

struct SmokeTest {
    duration: Duration,
    resized: bool,
}

impl Client {
    /// Hot reload (`LIGHTGO_HOT_RELOAD=1`), once a frame before the simulation:
    /// - the level's scene file or any prefab changed: load the level again and swap its
    ///   entities, collision, volumes and pickups into the session (`reload_level`);
    /// - a glTF or image changed: load every mesh and texture again and re-upload them
    ///   (`Renderer::load_scene` waits for the GPU to be idle first, so no frame in flight
    ///   still reads the old buffers), then re-add the player and effect meshes, which
    ///   live in the same renderer scene.
    fn hot_reload(&mut self, now: Instant) {
        use lg_game::hot_reload::ChangeKind;
        let Some(hot) = &mut self.hot else { return };
        let changes = hot.poll(now);
        let level_file = self.level_path.canonicalize().ok();
        let level_changed = changes.iter().any(|c| {
            c.kind == ChangeKind::Prefab
                || (c.kind == ChangeKind::Scene && c.file.canonicalize().ok() == level_file)
        });
        let assets_changed = changes.iter().any(|c| c.kind == ChangeKind::Asset);
        if assets_changed && let Err(e) = self.reload_meshes() {
            log::warn!("Hot reload: meshes not reloaded: {e:#}");
        }
        if level_changed && let Some(session) = &mut self.session {
            let result = lg_game::load_level(&self.level_path)
                .and_then(|level| session.reload_level(&level));
            match result {
                Ok(()) => log::info!("Hot reload: {} reloaded", self.level_path.display()),
                Err(e) => log::warn!("Hot reload of {} failed: {e:#}", self.level_path.display()),
            }
        }
    }

    fn reload_meshes(&mut self) -> Result<()> {
        let Some(renderer) = &mut self.renderer else {
            return Ok(());
        };
        let libraries: Vec<String> = self
            .library
            .libraries()
            .iter()
            .map(|l| l.path.clone())
            .collect();
        let (meshes, library) = lg_game::reload_meshes(
            &self.level_path,
            &libraries,
            &lg_game::project::scene_paths(),
        )?;
        renderer.load_scene(&meshes)?;
        // `load_scene` dropped every mesh, the ones added after the level too.
        let players = PlayerMeshes::new(renderer)?;
        if self.player_meshes.is_some() {
            self.player_meshes = Some(players);
        }
        if let Some(bots) = &mut self.bots {
            bots.set_meshes(players);
        }
        if self.effect_meshes.is_some() {
            self.effect_meshes = Some(EffectMeshes::new(renderer)?);
        }
        self.library = library;
        self.warned_meshes.clear();
        log::info!("Hot reload: {} mesh(es) re-uploaded", meshes.meshes.len());
        Ok(())
    }
}

impl Client {
    fn new(args: Args) -> Self {
        let now = Instant::now();
        Self {
            connect: args.connect,
            remote_requested: args.remote,
            remote: None,
            no_remote_sim: SimControl::default(),
            library: MeshLibrary::default(),
            level_instances: Vec::new(),
            warned_meshes: HashSet::new(),
            light_gather: LightGather::default(),
            renderer: None,
            session: None,
            player_meshes: None,
            effect_meshes: None,
            bots: None,
            instances: Vec::new(),
            title: String::new(),
            hud: Hud::from_env(),
            start: now,
            frozen_decoration_time: None,
            last_frame: now,
            stats_since: now,
            frames_since: 0,
            was_captured: false,
            held: HeldInputs::default(),
            bindings: Bindings::default(),
            smoke_test: std::env::var("LIGHTGO_SMOKE_TEST_SECS")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .map(|secs| SmokeTest {
                    duration: Duration::from_secs_f32(secs),
                    resized: false,
                }),
            screenshot: std::env::var_os("LIGHTGO_SCREENSHOT").map(PathBuf::from),
            force_scoreboard: std::env::var("LIGHTGO_SCOREBOARD").is_ok_and(|v| v == "1"),
            screenshot_delay: std::env::var("LIGHTGO_SCREENSHOT_DELAY_SECS")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|s| s.is_finite() && *s >= 0.0)
                .map_or(SCREENSHOT_DELAY, Duration::from_secs_f32),
            auto_strafe: std::env::var("LIGHTGO_AUTO_STRAFE")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|s| *s > 0.0),
            script: camera_path::CameraScript::from_env(),
            graphics_saved: settings::Graphics::default(),
            audio: None,
            menu: Menu::from_env(),
            input_settings: settings::Input::default(),
            perf: perf::ClientPerf::new(args.bench),
            present_mode: "vsync",
            level_path: PathBuf::new(),
            hot: None,
        }
    }
}

impl App for Client {
    fn init(&mut self, window: &Window) -> Result<()> {
        let options = RendererOptions {
            present_mode: present_mode_from_env(self.perf.benchmarking()),
        };
        self.present_mode = match options.present_mode {
            PresentModePreference::Mailbox => "mailbox",
            PresentModePreference::Vsync => "vsync",
        };
        let mut renderer = Renderer::with_options(window, options)?;
        log::info!("Rendering on {}", renderer.gpu_name());
        let level_path = lg_game::level_path();
        let level = lg_game::load_level(&level_path)?;
        log::info!(
            "Loaded {}: {} mesh(es){}",
            level_path.display(),
            level.meshes.meshes.len(),
            if level.is_scene_file() {
                " from the default level (scene file level)"
            } else {
                ""
            }
        );
        // Uploads every mesh once (BLASes). What is *placed* where comes from the level
        // entities every frame (`set_level_instances` below).
        renderer.load_scene(&level.meshes)?;
        self.library = level.library.clone();
        self.level_path = level_path.clone();
        // Opt-in in the game client (a player's game does not watch files).
        if lg_game::hot_reload::enabled(false) {
            match lg_game::hot_reload::HotReload::for_project() {
                Ok(h) => self.hot = Some(h),
                Err(e) => log::warn!("LIGHTGO_HOT_RELOAD: cannot watch files: {e:#}"),
            }
        }
        let bot_count = bots::count_from_env();
        // Offline play hosts the server's rules in-process (`NetGame::local`), so it has
        // weapons, other players (the demo bots) and effects just like online play.
        // `LIGHTGO_SIMPLE_OFFLINE=1` keeps the old movement-only local simulation (its
        // collision follows level edits made by tools while playing).
        let simple_offline = self.connect.is_none()
            && std::env::var("LIGHTGO_SIMPLE_OFFLINE").is_ok_and(|v| v == "1");
        self.player_meshes = Some(PlayerMeshes::new(&mut renderer)?);
        if !simple_offline {
            self.effect_meshes = Some(EffectMeshes::new(&mut renderer)?);
        }
        if let (true, Some(count), Some(meshes)) = (simple_offline, bot_count, self.player_meshes) {
            // Render-only walkers: the simple simulation has no other players.
            self.bots = Some(Bots::new(meshes, count));
        }
        let mut session: Box<dyn Session> = match self.connect {
            Some(server) => Box::new(NetGame::connect(server, &level)?),
            None if simple_offline => Box::new(Game::new(&level)?),
            // Demo bots become real in-process players (lg_game::AimBot) that fight.
            None => Box::new(NetGame::local(&level, bot_count.unwrap_or(0))?),
        };
        if self.remote_requested {
            let hooks = ClientHooks::new(
                session.is_online(),
                level_path.display().to_string(),
                level.library.clone(),
            );
            self.remote = Some(ClientRemote::start(hooks)?);
            if session.is_online() {
                log::info!("Remote control is read-only in online mode");
            }
        }
        // Saved sensitivity/FOV; the environment variable wins for this run only.
        self.input_settings = settings::Input::load();
        self.bindings = settings::bindings();
        if let Some(sensitivity) = std::env::var("LIGHTGO_SENSITIVITY")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
        {
            self.input_settings.sensitivity_deg = sensitivity;
        }
        session.set_sensitivity(self.input_settings.sensitivity_deg.to_radians());
        self.graphics_saved = init_render_settings(session.world_mut());
        // Until the first once-per-second update, the HUD's status line shows the title.
        self.hud.set_stats(0.0, session.title());
        // The FPS / status line is the perf overlay's now (`perf.rs`, F3).
        self.hud.set_status_shown(false);
        self.session = Some(session);
        self.renderer = Some(renderer);
        self.audio = Some(audio::GameAudio::new(settings::audio_volumes()));
        log::info!("Click the window to capture the mouse; Escape opens the menu");
        let now = Instant::now();
        self.last_frame = now;
        self.stats_since = now;
        Ok(())
    }

    fn resized(&mut self, width: u32, height: u32) {
        if let Some(renderer) = &mut self.renderer {
            renderer.resize(width, height);
        }
    }

    fn frame(&mut self, window: &Window, input: &InputState) -> Result<AppControl> {
        // Frame time, Tracy frame mark, CPU phase "input" (`perf.rs`).
        self.perf.begin_frame(Instant::now());
        let mut just_captured = false;
        // The menu waits for a key to bind: that key must do nothing else in this frame.
        let capturing_key = self.menu.is_capturing();
        let action = self.menu_frame(window, input);
        // The menu is open, or this frame closed it: whatever is down now belongs to the
        // menu, not to the game, until it is released.
        if self.menu.is_open() || action == MenuAction::Resume {
            self.held.ignore_held(|name| input_held(input, name));
        } else {
            self.held.update(
                |name| input_held(input, name),
                |name| input_pressed(input, name),
            );
        }
        match action {
            MenuAction::Quit => return Ok(AppControl::Exit),
            // Closing the menu grabs and hides the cursor again. `just_captured` makes this
            // frame not gameplay: the raw mouse delta that piled up while the cursor was
            // free (moving it around the menu) is dropped, so the camera does not jump.
            MenuAction::Resume => just_captured = window.set_cursor_captured(true),
            MenuAction::None | MenuAction::Changed => {}
        }
        if self.menu.is_open() {
            // The menu owns keyboard and mouse: release the cursor (ungrab + show) so it
            // can point at rows.
            if window.is_cursor_captured() {
                window.set_cursor_captured(false);
            }
        } else if input.was_button_pressed(MouseButton::Left)
            && !window.is_cursor_captured()
            && !just_captured
        {
            // This click only captures the mouse; it must not also fire a weapon.
            just_captured = window.set_cursor_captured(true);
            self.held.ignore("MouseLeft");
        }
        // The capturing click's frame is not gameplay yet (no shot, no mouse jump).
        let captured = window.is_cursor_captured() && !just_captured;
        if input.was_key_pressed(KeyCode::F3) && !capturing_key {
            self.perf.cycle_mode();
        }
        // Graphics hotkeys: change the RenderSettings resource (saved below).
        // F7 / F8 (reference path tracer, GI-only view) change the resource too, but
        // `Graphics` does not include them: they are never saved.
        let graphics_keys: [(KeyCode, GraphicsChange); 5] = [
            (KeyCode::F4, settings::cycle_preset),
            (KeyCode::F5, settings::cycle_aa),
            (KeyCode::F6, settings::cycle_scale),
            (KeyCode::F7, settings::toggle_render_mode),
            (KeyCode::F8, settings::toggle_gi_view),
        ];
        for (key, change) in graphics_keys {
            if input.was_key_pressed(key)
                && !capturing_key
                && let Some(session) = &mut self.session
            {
                let mut s = session
                    .world()
                    .resource::<RenderSettings>()
                    .copied()
                    .unwrap_or_default();
                change(&mut s);
                session.world_mut().insert_resource(s);
            }
        }

        if let Some(smoke) = &mut self.smoke_test {
            let running = self.start.elapsed();
            if running >= smoke.duration {
                log::info!("Smoke test finished, exiting");
                return Ok(AppControl::Exit);
            }
            if !smoke.resized && running >= smoke.duration / 2 {
                smoke.resized = true;
                log::info!("Smoke test: requesting a window resize to 960x540");
                window.request_inner_size(960, 540);
            }
        }

        let now = Instant::now();
        let frame_time = now - self.last_frame;
        self.last_frame = now;
        self.hot_reload(now);

        let (Some(session), Some(renderer)) = (&mut self.session, &mut self.renderer) else {
            return Ok(AppControl::Continue);
        };

        // Losing the mouse (Escape, focus loss) drops anything buffered, so the view
        // doesn't jump and keys don't stay "held" while the player isn't playing.
        if self.was_captured && !captured {
            session.clear_input();
        }
        self.was_captured = captured;

        // Only a captured mouse controls the player: while the cursor is free the user is
        // clicking around the desktop, not aiming.
        let mut frame_input = if captured {
            frame_input(input, &self.bindings, &self.held)
        } else {
            FrameInput::default()
        };
        if let Some(period) = self.auto_strafe {
            // Scripted test input (wall clock is fine: it only replaces the keyboard).
            let leg = (self.start.elapsed().as_secs_f32() / period) as u32;
            frame_input.right = leg.is_multiple_of(2);
            frame_input.left = !frame_input.right;
        }
        let sim = match &mut self.remote {
            Some(remote) => &mut remote.hooks.sim,
            None => &mut self.no_remote_sim,
        };
        // Offline, the open menu pauses the game (nobody else is playing). Online the
        // server owns time: we keep simulating, with empty input, so we don't fall behind.
        let mut menu_pause = SimControl {
            paused: true,
            pending_steps: 0,
        };
        let sim = if self.menu.is_open() && !session.is_online() {
            &mut menu_pause
        } else {
            sim
        };
        self.perf.phase("simulate");
        let mut view = session.frame(&frame_input, frame_time, sim);
        // The game's per-frame presentation code (`GamePlugin::update`), after simulating;
        // frozen while the offline game is paused (menu, remote `pause`).
        let plugin_dt = if sim.paused && !session.is_online() {
            0.0
        } else {
            frame_time.as_secs_f32()
        };
        lg_game::project::update_plugins(session.world_mut(), plugin_dt);
        // The player's FOV choice (the sessions use the engine's default camera FOV).
        view.fov_y = self.input_settings.fov_deg.to_radians();
        // Scripted camera / captures (debug hook): replaces only what is drawn.
        let scripted = self.script.active();
        let script_time = self.script.render_time();
        let (script_camera, capture_file, capture_done) = self.script.next();
        if let Some(camera) = script_camera {
            view.camera = camera;
        }
        // Benchmark camera path: a turn on the spot, on top of the (idle) player's view.
        if let Some(turn) = self.perf.bench_rotation(now) {
            view.camera.rotation = turn * view.camera.rotation;
        }
        self.perf.phase("audio");
        if let Some(audio) = &mut self.audio {
            audio.frame(session.as_mut(), &view, frame_time);
        }

        // Tool requests: after simulating, before drawing (see remote.rs for why).
        self.perf.phase("tools");
        if let Some(remote) = &mut self.remote {
            remote.hooks.tick = session.current_tick();
            remote.pump(session.world_mut());
            for reply in remote.take_screenshot_requests() {
                // The reply handle moves into the callback; the renderer calls it at the
                // end of the next rendered frame with the PNG.
                renderer.request_screenshot_png(move |shot| match shot {
                    Ok(shot) => reply.png(&shot.png, shot.width, shot.height),
                    Err(e) => reply.err(RemoteError::new("screenshot_failed", e)),
                });
            }
        }
        // The level as it is *now* in the World (moved, recolored, added, deleted).
        self.perf.phase("scene");
        gather_level_instances(
            session.world(),
            &self.library,
            &mut self.level_instances,
            &mut self.warned_meshes,
        );
        // Pickup items: cosmetic level instances on top (see `push_pickup_instances`).
        let live_time = if scripted {
            script_time
        } else {
            self.start.elapsed().as_secs_f32()
        };
        // The reference averages many frames of a *still* scene: hold the decorations at
        // the pose they had when it was switched on, release them when it is switched off.
        let reference_on = reference_settings(session.world()).enabled;
        let decoration_time = if reference_on {
            *self.frozen_decoration_time.get_or_insert(live_time)
        } else {
            self.frozen_decoration_time = None;
            live_time
        };
        push_pickup_instances(
            &session.pickups(),
            &self.library,
            decoration_time,
            &mut self.level_instances,
        );
        renderer.set_level_instances(&self.level_instances)?;
        renderer.set_denoise_settings(&denoise_settings(session.world()));
        renderer.set_post_settings(&post_settings(session.world()));
        renderer.set_gi(&gi_settings(session.world(), renderer.level_bounds()));
        renderer.set_reference_settings(&reference_settings(session.world()));
        // The player (F4-F6) or a tool changed the graphics options: remember the choice.
        let graphics = settings::Graphics::of(
            &session
                .world()
                .resource::<RenderSettings>()
                .copied()
                .unwrap_or_default(),
        );
        if graphics != self.graphics_saved && !self.perf.benchmarking() {
            log::info!("Graphics: {}", graphics.describe());
            graphics.save();
            self.graphics_saved = graphics;
        }
        // The lights as they are now (tools may add, move or recolor them).
        self.light_gather
            .update(session.world(), view.camera.translation, renderer);

        let title = session.title();
        if title != self.title {
            window.set_title(&title);
            self.title = title;
        }

        self.frames_since += 1;
        let elapsed = now - self.stats_since;
        if elapsed >= Duration::from_secs(1) {
            let eye = view.camera.translation;
            let fps = f64::from(self.frames_since) / elapsed.as_secs_f64();
            let waits = renderer.take_wait_stats();
            let mut status = session.status_line();
            if let Some(remote) = &mut self.remote {
                remote.hooks.fps = fps as f32;
                if remote.hooks.sim.paused {
                    status.push_str(" | PAUSED (remote)");
                }
            }
            self.perf.per_second(&waits, &status);
            let passes = renderer.take_gpu_pass_times();
            status.push_str(" | ");
            status.push_str(&graphics.describe());
            status.push_str(" | ");
            status.push_str(&renderer.exposure_description());
            if let Some(r) = renderer.exposure_readout() {
                // The meter before the clamp: what a level maker needs to pick min/max EV.
                status.push_str(&format!(" meter {:.2}", r.metered_ev));
            }
            if let Some((r, o)) = renderer.resolution().filter(|(r, o)| r != o) {
                status.push_str(&format!(" {}x{}->{}x{}", r.0, r.1, o.0, o.1));
            }
            log::info!(
                "{status} | {fps:.1} FPS | {} | eye ({:.2}, {:.2}, {:.2}){}",
                format_waits(&waits, &passes),
                eye.x,
                eye.y,
                eye.z,
                throttle_note(fps, &waits, elapsed)
            );
            self.hud.set_stats(fps as f32, status);
            self.frames_since = 0;
            self.stats_since = now;
        }

        let running = now - self.start;
        let delay = self.screenshot_delay;
        if let Some(path) = self.screenshot.take_if(|_| running >= delay) {
            renderer.request_screenshot(path);
        }
        if let Some(path) = capture_file {
            // Scripts check this line to know the reference had converged to its sample
            // cap when the capture was taken (`scripts/gi_check.sh`).
            if let Some(spp) = renderer.reference_samples() {
                log::info!("Capture {}: reference {spp} spp", path.display());
            }
            renderer.request_screenshot(path);
        }
        // Rendering (not gameplay) may use wall-clock time: it only animates visuals.
        // Scripted runs use the frame clock so every run animates alike.
        let time = if scripted {
            script_time
        } else {
            running.as_secs_f32()
        };
        self.instances.clear();
        if let Some(bots) = &self.bots {
            bots.push_instances(time, &mut self.instances);
        }
        if let Some(meshes) = &self.player_meshes {
            for player in &view.players {
                meshes.push(
                    &mut self.instances,
                    player.transform,
                    player_tint(player.id),
                    u64::from(player.id),
                );
            }
        }
        if let Some(effects) = &self.effect_meshes {
            for e in &view.effects {
                effects.push(&mut self.instances, e);
            }
        }
        self.perf.phase("hud");
        // Tab (held) shows the scoreboard; `LIGHTGO_SCOREBOARD=1` always (screenshots).
        let tab = (input.is_key_down(KeyCode::Tab) && !capturing_key) || self.force_scoreboard;
        let mut overlay = self.hud.overlay(time, renderer.surface_size(), |h| {
            session.fill_hud(h);
            h.show_scoreboard |= tab;
        });
        self.perf.draw(&mut overlay);
        // Which renderer is on screen (reference: how many samples it has averaged).
        if let Some(label) = lg_render::reference::render_mode_label(
            renderer.reference_samples(),
            renderer.reference_settings().max_samples,
            session
                .world()
                .resource::<RenderSettings>()
                .is_some_and(|s| s.debug_view == lg_engine::DebugView::GiIrradiance),
        ) {
            hud::render_mode_label(&mut overlay, renderer.surface_size(), &label);
        }
        // The menu goes on top of the HUD, in the same overlay (drawn in order).
        self.menu.set_screen(renderer.surface_size());
        if self.menu.is_open() {
            let values = menu_values(
                session.as_ref(),
                self.audio.as_ref(),
                self.input_settings,
                self.perf.mode(),
                &self.bindings,
            );
            self.menu.draw(&mut overlay, &values);
        }
        self.perf.phase("render");
        renderer.render_frame(&FrameParams {
            camera_transform: view.camera,
            fov_y: view.fov_y,
            time,
            instances: &self.instances,
            // Captures measure the 3D image: no HUD on top.
            overlay: if self.script.capture.is_some() {
                None
            } else {
                Some(&overlay)
            },
            ..FrameParams::new(view.camera, view.fov_y)
        })?;
        let facts = perf::FrameFacts {
            level_instances: self.level_instances.len(),
            dynamic_instances: self.instances.len(),
            preset: graphics.describe(),
            preset_name: session
                .world()
                .resource::<RenderSettings>()
                .and_then(RenderSettings::preset)
                .map_or("Custom", lg_engine::QualityPreset::label)
                .to_owned(),
            scene: if self.perf.benchmarking() {
                lg_game::level_path().display().to_string()
            } else {
                String::new()
            },
            present_mode: self.present_mode,
        };
        if self.perf.after_render(renderer, session.world(), facts) {
            log::info!("Benchmark finished, exiting");
            return Ok(AppControl::Exit);
        }
        if capture_done {
            log::info!("Capture finished, exiting");
            return Ok(AppControl::Exit);
        }
        Ok(AppControl::Continue)
    }
}

impl Client {
    /// Escape and the menu's keys, once per frame. Escape with the menu closed opens it
    /// (it used to quit when the mouse was already free: one Escape too many closed the
    /// game). Applies and saves any setting the player changed.
    fn menu_frame(&mut self, window: &Window, input: &InputState) -> MenuAction {
        if !self.menu.is_open() {
            if input.was_key_pressed(KeyCode::Escape) {
                window.set_cursor_captured(false);
                self.menu.open();
            }
            return MenuAction::None;
        }
        let Some(session) = &mut self.session else {
            return MenuAction::None;
        };
        let mut values = menu_values(
            session.as_ref(),
            self.audio.as_ref(),
            self.input_settings,
            self.perf.mode(),
            &self.bindings,
        );
        let before = values.clone();
        // Hit-testing happens in the overlay's pixels: the renderer's surface size, the
        // same physical pixels as `InputState::cursor_position`.
        if let Some(renderer) = &self.renderer {
            self.menu.set_screen(renderer.surface_size());
        }
        let mouse = MouseFrame {
            cursor: input
                .cursor_position()
                .map(|(x, y)| Vec2::new(x as f32, y as f32))
                .or_else(|| self.menu.demo_cursor()),
            left_pressed: input.was_button_pressed(MouseButton::Left),
            left_released: input.was_button_released(MouseButton::Left),
            scroll: input.scroll().1,
        };
        let result = self
            .menu
            .frame(|name| input_pressed(input, name), mouse, &mut values);
        if values != before {
            // Apply live. Graphics go into the world's `RenderSettings` (saved by the
            // "did the graphics change?" check in `frame`, like F4-F6 and tools).
            session.world_mut().insert_resource(values.render);
            if values.volumes != before.volumes
                && let Some(audio) = &mut self.audio
            {
                audio.set_volumes(values.volumes);
                settings::save_audio_volumes(audio.volumes());
            }
            if values.input != before.input {
                self.input_settings = values.input;
                session.set_sensitivity(values.input.sensitivity_deg.to_radians());
                values.input.save();
            }
            self.perf.set_mode(values.perf_overlay);
            if values.bindings != before.bindings {
                settings::save_bindings(&values.bindings);
                self.bindings = values.bindings;
            }
        }
        result
    }
}

/// The menu's view of the current settings (it edits a copy; see `Client::menu_frame`).
fn menu_values(
    session: &dyn Session,
    audio: Option<&audio::GameAudio>,
    input: settings::Input,
    perf_overlay: lg_profile::OverlayMode,
    bindings: &Bindings,
) -> MenuValues {
    MenuValues {
        render: session
            .world()
            .resource::<RenderSettings>()
            .copied()
            .unwrap_or_default(),
        volumes: audio.map_or_else(settings::audio_volumes, audio::GameAudio::volumes),
        input,
        perf_overlay,
        bindings: bindings.clone(),
    }
}

/// A graphics hotkey's action on the `RenderSettings` resource (`settings::cycle_*`).
type GraphicsChange = fn(&mut RenderSettings);

// `input_held` and `input_pressed`: is the key or button with this name down?
lg_engine::named_input_functions!(InputState, KeyCode, MouseButton);

/// Keyboard + mouse state of this frame as plain engine data, through the player's key
/// `bindings` and without the inputs that are still `held` from a menu.
///
/// An input counts if it is down now *or* was pressed at any moment this frame, so a tap
/// shorter than one frame still reaches the simulation.
fn frame_input(input: &InputState, bindings: &Bindings, held: &HeldInputs) -> FrameInput {
    let (dx, dy) = input.mouse_delta();
    // Raw mouse counts (f64) -> f32: a single frame's delta is small, so no precision is
    // lost here; the mapper accumulates in f64 internally.
    bindings.frame_input(Vec2::new(dx as f32, dy as f32), |name| {
        !held.is_ignored(name) && (input_held(input, name) || input_pressed(input, name))
    })
}

/// Average blocking time per frame and GPU time per pass, e.g.
/// `wait/frame: gpu 0.2 acquire 50.4 present 0.0 ms | GPU ms: trace 1.10 temporal 0.05 ...`.
fn format_waits(waits: &WaitStats, passes: &[lg_render::GpuPassTime]) -> String {
    let per_frame_ms = |d: Duration| d.as_secs_f64() * 1e3 / f64::from(waits.frames.max(1));
    let mut gpu = String::new();
    for p in passes {
        gpu.push_str(&format!(
            " {} {:.2}",
            p.label,
            p.average.as_secs_f64() * 1e3
        ));
    }
    format!(
        "wait/frame: gpu {:.1} acquire {:.1} present {:.1} ms | GPU ms:{gpu}",
        per_frame_ms(waits.fence),
        per_frame_ms(waits.acquire),
        per_frame_ms(waits.present),
    )
}

/// Put a [`RenderSettings`] resource into the session's world (tools read and change it
/// with `get_resource` / `set_resource`): the saved graphics options (`settings.rs`),
/// then the environment variables `LIGHTGO_QUALITY`, `LIGHTGO_AA`,
/// `LIGHTGO_RENDER_SCALE`, `LIGHTGO_SHARPEN`, `LIGHTGO_DEBUG_VIEW`, `LIGHTGO_DENOISE` and
/// `LIGHTGO_TEMPORAL_GRADIENTS`;
/// apply `LIGHTGO_SHADOW_SAMPLES`. Returns the graphics options in effect (the baseline
/// for "did the player change them?").
fn init_render_settings(world: &mut World) -> settings::Graphics {
    let mut settings = world
        .resource::<RenderSettings>()
        .copied()
        .unwrap_or_default();
    settings::Graphics::load().apply(&mut settings);
    let env = |k: &str| std::env::var(k).ok();
    if let Some(name) = env("LIGHTGO_QUALITY") {
        match lg_engine::QualityPreset::from_name(&name) {
            Some(p) => settings.apply_preset(p),
            None => log::warn!(
                "LIGHTGO_QUALITY={name:?} unknown; one of: {}",
                lg_engine::QualityPreset::ALL
                    .map(lg_engine::QualityPreset::name)
                    .join(", ")
            ),
        }
    }
    if let Some(name) = env("LIGHTGO_PRIMARY") {
        match lg_engine::PrimaryVisibility::from_name(&name) {
            Some(p) => settings.primary = p,
            None => log::warn!("LIGHTGO_PRIMARY={name:?} unknown; one of: rt, raster"),
        }
    }
    // LIGHTGO_REFLECTIONS: on/off (1/0), or a number = on with that roughness cutoff.
    if let Some(v) = env("LIGHTGO_REFLECTIONS") {
        match v.trim().to_ascii_lowercase().as_str() {
            "on" | "1" | "true" => settings.reflections = true,
            "off" | "0" | "false" => settings.reflections = false,
            other => match other.parse::<f32>() {
                Ok(c) if c.is_finite() => {
                    settings.reflections = true;
                    settings.reflection_cutoff = c.clamp(0.05, 1.0);
                }
                _ => log::warn!(
                    "LIGHTGO_REFLECTIONS={v:?} unknown; on, off, or a roughness cutoff (0.6)"
                ),
            },
        }
    }
    if let Some(name) = env("LIGHTGO_GI") {
        match lg_engine::GiMode::from_name(&name) {
            Some(mode) => settings.gi = mode,
            None => log::warn!("LIGHTGO_GI={name:?} unknown; one of: off, ddgi (on)"),
        }
    }
    if let Some(n) = env("LIGHTGO_GI_RAYS").and_then(|v| v.trim().parse::<u32>().ok()) {
        settings.gi_rays_per_probe = n.clamp(16, 256);
    }
    if let Ok(v) = std::env::var("LIGHTGO_GI_PROBES") {
        settings.gi_probes = matches!(v.trim(), "1" | "true" | "on" | "yes");
    }
    if let Some(name) = env("LIGHTGO_AA") {
        match lg_engine::AntiAliasing::from_name(&name) {
            Some(aa) => settings.aa = aa,
            None => log::warn!("LIGHTGO_AA={name:?} unknown; one of: off, fxaa, smaa, taa"),
        }
    }
    let number = |k: &str, lo: f32, hi: f32| {
        env(k)
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(lo, hi))
    };
    if let Some(scale) = number("LIGHTGO_RENDER_SCALE", 0.5, 1.0) {
        settings.render_scale = scale;
    }
    if let Some(sharpen) = number("LIGHTGO_SHARPEN", 0.0, 1.0) {
        settings.sharpen = sharpen;
    }
    if let Ok(name) = std::env::var("LIGHTGO_DEBUG_VIEW") {
        match lg_engine::DebugView::from_name(&name) {
            Some(view) => settings.debug_view = view,
            None => log::warn!(
                "LIGHTGO_DEBUG_VIEW={name:?} unknown; one of: {}",
                lg_engine::DebugView::ALL
                    .map(lg_engine::DebugView::name)
                    .join(", ")
            ),
        }
    }
    if let Ok(v) = std::env::var("LIGHTGO_DENOISE") {
        settings.denoiser = !matches!(v.trim(), "0" | "false" | "off" | "no");
    }
    if let Some(n) = env("LIGHTGO_REFLECTION_REUSE").and_then(|v| v.trim().parse::<u32>().ok()) {
        settings.reflection_reuse = n.min(16);
    }
    if let Some(b) = env("LIGHTGO_REFLECTION_BIAS").and_then(|v| v.trim().parse::<f32>().ok()) {
        settings.reflection_bias = b.clamp(0.0, 0.95);
    }
    if let Some(v) = env("LIGHTGO_REFLECTED_HIGHLIGHTS") {
        match v.trim() {
            "on" | "1" | "true" => settings.reflected_highlights = true,
            "off" | "0" | "false" => settings.reflected_highlights = false,
            _ => log::warn!("LIGHTGO_REFLECTED_HIGHLIGHTS={v:?} unknown; one of: on, off"),
        }
    }
    if let Some(name) = env("LIGHTGO_RENDER_MODE") {
        match lg_engine::RenderMode::from_name(&name) {
            Some(mode) => settings.render_mode = mode,
            None => log::warn!("LIGHTGO_RENDER_MODE={name:?} unknown; one of: realtime, reference"),
        }
    }
    if let Some(n) = env("LIGHTGO_REFERENCE_DEPTH").and_then(|v| v.trim().parse::<u32>().ok()) {
        settings.reference_max_depth = n.clamp(1, 64);
    }
    if let Some(n) = env("LIGHTGO_REFERENCE_SPP").and_then(|v| v.trim().parse::<u32>().ok()) {
        settings.reference_max_samples = n;
    }
    if let Ok(v) = std::env::var("LIGHTGO_TEMPORAL_GRADIENTS") {
        settings.temporal_gradients = !matches!(v.trim(), "0" | "false" | "off" | "no");
    }
    world.insert_resource(settings);
    if let Some(n) = std::env::var("LIGHTGO_SHADOW_SAMPLES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
    {
        let mut env = world.resource::<Environment>().copied().unwrap_or_default();
        env.shadow_samples = n.clamp(1, 8);
        world.insert_resource(env);
    }
    apply_exposure_env(world);
    let graphics = settings::Graphics::of(&settings);
    log::info!(
        "Render settings: {}, denoiser {}, {} a-trous iteration(s), debug view {}, render mode {}",
        graphics.describe(),
        if settings.denoiser { "on" } else { "off" },
        settings.atrous_iterations,
        settings.debug_view.name(),
        settings.render_mode.name()
    );
    graphics
}

/// `LIGHTGO_EXPOSURE=auto|manual` (the level's exposure mode), `LIGHTGO_EXPOSURE_EV=-1.5`
/// (Auto, locked at that EV: min = max; handy to compare screenshots at one exposure) and
/// `LIGHTGO_SKY_LIGHT=0|1`, applied to the level's `Environment` for this run
/// (docs/learn/30).
fn apply_exposure_env(world: &mut World) {
    let var = |k: &str| std::env::var(k).ok();
    let mut env = world.resource::<Environment>().copied().unwrap_or_default();
    let before = env;
    if let Some(name) = var("LIGHTGO_EXPOSURE") {
        match lg_engine::ExposureMode::from_name(&name) {
            Some(mode) => env.exposure_mode = mode,
            None => log::warn!("LIGHTGO_EXPOSURE={name:?} unknown; one of: manual, auto"),
        }
    }
    if let Some(v) = var("LIGHTGO_EXPOSURE_EV") {
        match v.trim().parse::<f32>() {
            Ok(ev) if ev.is_finite() => {
                env.exposure_mode = lg_engine::ExposureMode::Auto;
                env.exposure_min_ev = ev.clamp(-16.0, 16.0);
                env.exposure_max_ev = env.exposure_min_ev;
            }
            _ => log::warn!("LIGHTGO_EXPOSURE_EV={v:?} is not a number (EV, e.g. -1.5)"),
        }
    }
    if let Some(v) = var("LIGHTGO_SKY_LIGHT") {
        env.sky_light = !matches!(v.trim(), "0" | "false" | "off" | "no");
    }
    if env != before {
        log::info!(
            "Exposure: {} (EV {:.2}..{:.2}, compensation {:+.2}), sky light {}",
            env.exposure_mode.name(),
            env.exposure_min_ev,
            env.exposure_max_ev,
            env.exposure_compensation,
            if env.sky_light { "on" } else { "off" }
        );
        world.insert_resource(env);
    }
}

/// The world's [`RenderSettings`] as the renderer's denoiser settings (field by field:
/// the engine does not depend on the renderer).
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

/// The world's [`RenderSettings`] as the reference path tracer's settings (docs/learn/27).
/// The `GiIrradiance` debug view selects its "diffuse indirect only" variant, so F8 shows
/// GI alone in both modes. Same mapping in the editor.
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

/// The world's [`RenderSettings`] as the renderer's post-processing settings
/// (anti-aliasing, render scale, sharpening).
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

/// A warning suffix for the FPS line when the frame rate is low *because the compositor is
/// holding our swapchain images*, not because rendering is slow.
///
/// With vsync (FIFO) on Wayland, `vkAcquireNextImageKHR` blocks until the compositor lets
/// the previous frame through. For a window that is not visible (behind other windows,
/// minimized, or under the lock screen) KWin only does that at a slow fallback rate
/// (measured: every ~50 ms, i.e. 19.7 FPS). That is the compositor saving power, not a
/// bug: a visible window runs at the display refresh rate.
fn throttle_note(fps: f64, waits: &WaitStats, period: Duration) -> &'static str {
    let blocked = (waits.acquire + waits.present).as_secs_f64();
    // Below 30 FPS and more than 3/4 of the time spent waiting on presentation.
    if fps < 30.0 && blocked > 0.75 * period.as_secs_f64() {
        " | throttled by the compositor (window hidden or screen locked?), not render speed"
    } else {
        ""
    }
}

/// `LIGHTGO_PRESENT_MODE`: `mailbox` for uncapped rendering, otherwise vsync. Benchmarks
/// (`bench`) default to mailbox: with vsync every frame takes one refresh interval and the
/// benchmark would measure the monitor.
fn present_mode_from_env(bench: bool) -> PresentModePreference {
    let value = std::env::var("LIGHTGO_PRESENT_MODE")
        .unwrap_or_default()
        .to_ascii_lowercase();
    match value.as_str() {
        "mailbox" => PresentModePreference::Mailbox,
        "" if bench => PresentModePreference::Mailbox,
        "" | "vsync" | "fifo" => PresentModePreference::Vsync,
        other => {
            log::warn!("Unknown LIGHTGO_PRESENT_MODE '{other}', using vsync");
            PresentModePreference::Vsync
        }
    }
}

/// Command line options.
struct Args {
    /// `--connect host:port` (or `LIGHTGO_CONNECT`): the server to play on, `None` =
    /// offline.
    connect: Option<SocketAddr>,
    /// `--remote` (or `LIGHTGO_REMOTE=1`): host the remote control endpoint.
    remote: bool,
    /// `--bench <secs>` (or `LIGHTGO_BENCH`): benchmark mode.
    bench: Option<f32>,
}

fn parse_args(args: Vec<String>) -> Result<Args> {
    let mut target = std::env::var("LIGHTGO_CONNECT")
        .ok()
        .filter(|v| !v.is_empty());
    let mut remote = remote::enabled_by_env();
    let mut bench = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--connect" | "-c" => target = Some(args.next().context("--connect needs host:port")?),
            "--remote" => remote = true,
            "--bench" => {
                let secs = args.next().context("--bench needs a duration in seconds")?;
                bench = Some(
                    secs.parse::<f32>()
                        .ok()
                        .filter(|s| s.is_finite() && *s > 0.0)
                        .with_context(|| format!("--bench {secs}: not a duration in seconds"))?,
                );
            }
            "--help" | "-h" => {
                println!(
                    "usage: client [--connect host:port] [--remote] [--bench <secs>]   (see the docs at the top of main.rs)"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument '{other}' (try --help)"),
        }
    }
    if remote && !remote_allowed(lg_core::package::current()) {
        // Ship mode (docs/learn/26-packaging.md): a packaged game opens the control port
        // only if its maker allowed it (`lightgo package --remote`).
        log::warn!(
            "--remote ignored: this packaged game was built without remote control \
             (package it with `lightgo package --remote` to allow it)"
        );
        remote = false;
    }
    Ok(Args {
        connect: target.map(|t| resolve_server(&t)).transpose()?,
        remote,
        bench,
    })
}

/// May the remote-control endpoint open? Always in a developer build; in a packaged game
/// only if its manifest allows it.
fn remote_allowed(package: Option<&lg_core::package::Package>) -> bool {
    package.is_none_or(|p| p.manifest.allow_remote)
}

/// `host:port` (or just `host`, with the default port) to a socket address.
fn resolve_server(target: &str) -> Result<SocketAddr> {
    // `to_socket_addrs` also resolves names like `localhost:27015`. Without a port, use
    // the default one.
    let with_port = if target.contains(':') {
        target.to_owned()
    } else {
        format!("{target}:{}", lg_game::DEFAULT_PORT)
    };
    let addr = with_port
        .to_socket_addrs()
        .with_context(|| format!("cannot resolve server address '{target}'"))?
        .next()
        .with_context(|| format!("'{target}' resolved to no address"))?;
    Ok(addr)
}

/// One [`LevelInstance`] per entity with `Transform` + `StaticMesh` (tinted by its
/// `MaterialOverride`), into `out`.
///
/// Entities naming an unknown mesh are skipped with a one-time warning. Remote edits can't
/// produce them (the endpoint rejects such commands), but game code could, and one bad
/// entity must not stop the whole level from drawing.
fn gather_level_instances(
    world: &World,
    library: &MeshLibrary,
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
                // The entity identifies the piece across frames (motion vectors when a
                // tool moves it). `+ 1`: key 0 means "no identity".
                key: entity.to_bits().wrapping_add(1),
                ..LevelInstance::new(index, *transform)
            }),
            // A mesh of a library missing on this machine: known, silently not drawn.
            None if library.is_unavailable(&mesh.mesh) => {}
            None => {
                if warned.insert(mesh.mesh.clone()) {
                    log::warn!(
                        "{} (entity not drawn)",
                        library.resolve(&mesh.mesh).unwrap_err()
                    );
                }
            }
        }
    }
}

/// Mesh used for every pickup item: an existing level mesh, scaled down and tinted by
/// kind (`PickupKind::color`). No new art needed; swap it for real models later.
const PICKUP_MESH: &str = "crate_cube/0";
/// Item size (m) and its cosmetic motion: a full turn every 3 s, bobbing 8 cm.
const PICKUP_SIZE: f32 = 0.4;
const PICKUP_TURN_SECS: f32 = 3.0;
const PICKUP_BOB_M: f32 = 0.08;

/// Add one instance per *available* pickup item to `out`: the item mesh slowly rotating
/// and bobbing around the item's position.
///
/// Why is the animation here and not in the simulation? It is pure decoration: nobody's
/// gameplay depends on the angle of a spinning health pack, so it uses the render clock
/// (`time`, wall clock) and std trig freely, and is never sent over the network. Only
/// *whether* an item is there is game state (the server's bitset).
fn push_pickup_instances(
    items: &[(lg_engine::PickupItem, bool)],
    library: &MeshLibrary,
    time: f32,
    out: &mut Vec<LevelInstance>,
) {
    let Some(index) = library.index_of(PICKUP_MESH) else {
        return;
    };
    for (i, (item, available)) in items.iter().enumerate() {
        if !available {
            continue;
        }
        // Each item starts at a different phase so a row of them doesn't move in lockstep.
        let phase = i as f32 * 0.7;
        let angle = (time / PICKUP_TURN_SECS + phase) * std::f32::consts::TAU;
        let bob = PICKUP_BOB_M * (time * 2.0 + phase).sin();
        let [r, g, b] = item.kind.color();
        out.push(LevelInstance {
            color_override: Some(lg_math::Vec4::new(r, g, b, 1.0)),
            // Key: the spawner entity (+ 1, 0 = none) with a high bit so it never equals a
            // level piece's key.
            key: item.entity.to_bits().wrapping_add(1) | (1 << 63),
            ..LevelInstance::new(
                index,
                Transform {
                    translation: item.position + Vec3::Y * bob,
                    rotation: lg_math::Quat::from_rotation_y(angle),
                    scale: Vec3::splat(PICKUP_SIZE),
                },
            )
        });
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
}

impl LightGather {
    /// Hand `world`'s current lighting to `renderer`. `camera` decides which local lights
    /// to keep when there are more than the renderer's cap.
    fn update(&mut self, world: &World, camera: Vec3, renderer: &mut Renderer) {
        let report = gather_lights(world, camera, lg_render::MAX_LIGHTS, &mut self.gathered);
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

/// Play `game`: install it (`lg_game::project::install`: its folder, level, types,
/// loadout), parse the client's command line `args` (without the program name:
/// `--connect host:port`, `--remote`), open the window and run until it closes.
///
/// # Errors
/// Bad arguments, or a failure to start (no Vulkan device, level file missing, ...).
pub fn run(game: lg_game::Game, args: Vec<String>) -> Result<()> {
    // Logging; in a packaged game also a log file and crash reports (docs/learn/26).
    lg_core::ship::init("client");
    let result = run_inner(game, args);
    if let Err(e) = &result {
        // A packaged game has no terminal to print this to: show it (no-op otherwise).
        lg_core::ship::report_fatal_error("client", &format!("{e:#}"));
    }
    result
}

fn run_inner(game: lg_game::Game, args: Vec<String>) -> Result<()> {
    // Tracy (only with `--features profile`; a no-op otherwise).
    lg_profile::init("client");
    let game = lg_game::project::install(game);
    let args = parse_args(args)?;
    let mut config = WindowConfig {
        title: game.name.clone(),
        ..WindowConfig::default()
    };
    // `LIGHTGO_WINDOW_SIZE=1920x1080`: open at that size (benchmarks at a fixed output).
    if let Some((w, h)) = std::env::var("LIGHTGO_WINDOW_SIZE").ok().and_then(|v| {
        let (w, h) = v.trim().split_once(['x', 'X'])?;
        Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
    }) {
        config.width = w.clamp(64, 8192);
        config.height = h.clamp(64, 8192);
    }
    lg_platform::run(config, Client::new(args))
}

#[cfg(test)]
mod ship_tests {
    use super::*;
    use lg_core::package::{Package, PackageManifest};

    #[test]
    fn remote_control_needs_the_packages_permission() {
        assert!(remote_allowed(None), "developer builds: --remote works");
        let mut pkg = Package {
            root: PathBuf::from("/games/x"),
            manifest: PackageManifest::default(),
        };
        assert!(!remote_allowed(Some(&pkg)), "shipped: off by default");
        pkg.manifest.allow_remote = true;
        assert!(remote_allowed(Some(&pkg)));
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;

    /// `lg_engine` lists the input names, the macro translates them to winit's codes: every
    /// name must arrive at the key it says. (Comparing with winit's debug text is fine in a
    /// test; only saving it would not be.)
    #[test]
    fn every_input_name_has_a_key_or_button() {
        for i in lg_engine::bindings::INPUTS {
            let (key, button) = (key_by_name(i.name), mouse_button_by_name(i.name));
            assert!(key.is_some() != button.is_some(), "{}", i.name);
            if let Some(key) = key {
                assert_eq!(format!("{key:?}"), i.name);
            }
        }
        assert_eq!(key_by_name("PadSouth"), None);
        let nothing = InputState::default();
        assert_eq!(
            frame_input(&nothing, &Bindings::default(), &HeldInputs::default()),
            FrameInput::default()
        );
    }
}

#[cfg(test)]
mod exposure_tests {
    use super::*;

    #[test]
    fn engine_and_renderer_agree_on_exposure() {
        // lg_render cannot depend on lg_engine: the constants are copies.
        assert_eq!(
            lg_engine::exposure::CALIBRATION_LUMINANCE,
            lg_render::exposure::math::CALIBRATION_LUMINANCE
        );
        // The engine's defaults, mapped, are the renderer's defaults.
        let mut env = Environment {
            exposure_mode: lg_engine::ExposureMode::Auto,
            ..Environment::default()
        };
        let auto = auto_exposure(&lg_engine::ExposureParams::of(&env)).unwrap();
        assert_eq!(auto, lg_render::AutoExposure::default());
        env.exposure_mode = lg_engine::ExposureMode::Manual;
        assert_eq!(auto_exposure(&lg_engine::ExposureParams::of(&env)), None);
    }
}
