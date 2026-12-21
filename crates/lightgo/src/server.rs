//! The dedicated server loop: [`run_server`] (headless).
//!
//! ```sh
//! cargo run -p server                 # the arena game, UDP 0.0.0.0:27015
//! cargo run -p server -- --port 27016 # or LIGHTGO_PORT=27016
//! cargo run -- server                 # in a game project (`lightgo::run`)
//! LIGHTGO_NETSIM="latency=40,jitter=5,loss=2" cargo run -p server   # bad network
//! ```
//!
//! Headless: loads the level only for collision (no GPU, no window), then runs the 64 Hz
//! authoritative simulation until Ctrl+C. The tick itself (network in, simulate, snapshots
//! out) is [`lg_game::GameServer::tick`]; this file only decides *when* ticks happen.
//!
//! Environment variables:
//! - `LIGHTGO_PORT`: UDP port (default 27015). `--port` wins over it.
//! - `LIGHTGO_LEVEL`: level file (same resolution as the client: it must be the same
//!   file, or client prediction disagrees with the server's collision). Default: the
//!   game's `default_level`.
//! - `LIGHTGO_NETSIM`: network simulator on the server socket (see `docs/learn/06`).
//! - `LIGHTGO_HOT_RELOAD=1`: watch the level file (and the prefabs and meshes it uses)
//!   and rebuild collision, volumes and pickups when it changes (off by default: a
//!   production server must not change its level under connected players;
//!   `docs/learn/23-prefabs-and-hot-reload.md`).
//! - `RUST_LOG`: log verbosity.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use lg_game::{DEFAULT_PORT, Game, GameServer, MAX_PLAYERS, TICK_RATE_HZ};
use lg_net::transport::{self, Server, SimConfig};

/// How long before a tick's deadline we stop sleeping and spin instead. `thread::sleep`
/// may oversleep by tens of microseconds up to ~1 ms (the OS scheduler decides when we run
/// again); spinning only the last millisecond keeps ticks precise without burning a whole
/// CPU core.
const SPIN_WINDOW: Duration = Duration::from_millis(1);

/// If the loop falls this far behind (machine suspended, debugger pause), skip the missed
/// ticks instead of running hundreds at once to catch up. Clients resync their clocks.
const MAX_LAG: Duration = Duration::from_millis(250);

/// After Ctrl+C, keep the socket serviced this long, so packets still held by the network
/// simulator (the Disconnects) actually go out.
const SHUTDOWN_LINGER: Duration = Duration::from_millis(200);

/// Host `game` as a dedicated server: install it (`lg_game::project::install`), parse
/// `args` (without the program name: `--port N`), load its level and run 64 ticks per
/// second until Ctrl+C / SIGTERM, then disconnect everyone cleanly.
///
/// # Errors
/// Bad arguments, a level that cannot be loaded, or a port that cannot be bound.
pub fn run_server(game: Game, args: Vec<String>) -> Result<()> {
    // Logging; in a packaged game also a log file and crash reports (docs/learn/26).
    lg_core::ship::init("server");
    // Tracy (only with `--features profile`; a no-op otherwise).
    lg_profile::init("server");
    let game = lg_game::project::install(game);
    let port = port_from_args(args)?;
    log::info!("{} dedicated server", game.name);

    // Collision + gameplay volumes (jump pads, teleporters) from the level file: a glTF
    // level or a scene file (`.json`). Same function as the client (`level_simulation`):
    // identical box list and volumes, so client prediction agrees with us.
    let level_path = lg_game::level_path();
    let level = lg_game::load_level(&level_path)
        .with_context(|| format!("failed to load level {}", level_path.display()))?;
    let (world, volumes) = lg_game::level_simulation(&level)?;
    log::info!(
        "Loaded {}: {} collision box(es), {} gameplay volume(s)",
        level_path.display(),
        world.boxes.len(),
        volumes.volumes.len()
    );

    let sim = SimConfig::from_env();
    if let Some(sim) = &sim {
        log::warn!("Network simulator ON (LIGHTGO_NETSIM): {:?}", sim.outgoing);
    }
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let transport = Server::bind(
        addr,
        transport::ServerConfig {
            max_clients: MAX_PLAYERS,
            sim,
            ..transport::ServerConfig::default()
        },
    )
    .with_context(|| format!("failed to bind UDP {addr}"))?;
    log::info!(
        "Listening on UDP {addr}, {TICK_RATE_HZ} Hz, up to {MAX_PLAYERS} players. Ctrl+C stops."
    );

    // Ctrl+C (SIGINT) and SIGTERM only set a flag: the handler runs on another thread, and
    // the game loop checks the flag between ticks, so shutdown happens at a clean point.
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = Arc::clone(&stop);
        ctrlc::set_handler(move || stop.store(true, Ordering::SeqCst))
            .context("failed to install the Ctrl+C handler")?;
    }

    let mut server = GameServer::new(transport, world);
    server.set_volumes(volumes);
    // Volume names for the game's `on_trigger` hooks ("jump pad A", "goal red", ...).
    server.set_volume_names(lg_game::level_volume_names(&level)?);
    let welcome = server.welcome();
    log::info!(
        "Rules: {} weapon(s) ({}), {} replicated component type(s), {} plugin(s); content hash {:#018x}",
        welcome.weapons.len(),
        welcome
            .weapons
            .weapons
            .iter()
            .map(|w| w.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        welcome.components.len(),
        game.plugins.len(),
        welcome.content_hash()
    );
    // Pickup items: numbered the same way on both sides (same file, entity order).
    server.set_pickups(lg_game::level_pickups(&level)?);
    // Opt-in only on the server (see the module docs).
    let hot = lg_game::hot_reload::enabled(false)
        .then(|| match lg_game::hot_reload::HotReload::for_project() {
            Ok(h) => Some(h),
            Err(e) => {
                log::warn!("LIGHTGO_HOT_RELOAD: cannot watch files: {e:#}");
                None
            }
        })
        .flatten();
    run(&mut server, &stop, hot.map(|h| (h, level_path)));

    log::info!(
        "Shutting down: disconnecting {} player(s)",
        server.num_players()
    );
    let start = Instant::now();
    server.shutdown(start);
    while start.elapsed() < SHUTDOWN_LINGER {
        std::thread::sleep(Duration::from_millis(5));
        server.pump(Instant::now());
    }
    log::info!("Bye");
    Ok(())
}

/// The fixed-rate loop: one `tick` every 1/64 s on the wall clock, until `stop`.
fn run(
    server: &mut GameServer,
    stop: &AtomicBool,
    mut hot: Option<(lg_game::hot_reload::HotReload, std::path::PathBuf)>,
) {
    let tick_len = Duration::from_secs(1) / TICK_RATE_HZ;
    // Ticks are scheduled on absolute deadlines (`next += tick_len`), not "sleep 15.6 ms
    // after each tick": then the time a tick takes doesn't add up into drift.
    let mut next = Instant::now();
    let mut report_at = next + Duration::from_secs(1);
    let mut ticks_since_report = 0u32;
    while !stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        if now < next {
            let left = next - now;
            if left > SPIN_WINDOW {
                std::thread::sleep(left - SPIN_WINDOW);
            } else {
                std::hint::spin_loop();
            }
            continue;
        }
        if now - next > MAX_LAG {
            log::warn!(
                "Server fell {:.0} ms behind; skipping ticks",
                (now - next).as_secs_f64() * 1e3
            );
            next = now;
        }
        server.tick(now);
        // One Tracy "frame" per tick: the frame graph then shows tick durations, and a
        // tick that overran its 15.6 ms budget stands out.
        lg_profile::frame_mark();
        ticks_since_report += 1;
        next += tick_len;

        if now >= report_at {
            if let Some((watcher, level_path)) = &mut hot {
                reload_level_if_changed(server, watcher, level_path, now);
            }
            report(server, ticks_since_report);
            ticks_since_report = 0;
            report_at += Duration::from_secs(1);
            if report_at < now {
                report_at = now + Duration::from_secs(1);
            }
        }
    }
}

/// Hot reload (polled once a second, between ticks): if a scene, prefab or mesh file
/// changed, load the level again and swap its collision, volumes and pickups in. A level
/// that fails to load keeps the old one running.
fn reload_level_if_changed(
    server: &mut GameServer,
    watcher: &mut lg_game::hot_reload::HotReload,
    level_path: &std::path::Path,
    now: Instant,
) {
    use lg_game::hot_reload::ChangeKind;
    let changes = watcher.poll(now);
    let relevant = changes.iter().any(|c| {
        matches!(c.kind, ChangeKind::Prefab | ChangeKind::Asset)
            || (c.kind == ChangeKind::Scene
                && c.file.canonicalize().ok() == level_path.canonicalize().ok())
    });
    if !relevant {
        return;
    }
    let loaded = lg_game::load_level(level_path).and_then(|level| {
        let (world, volumes) = lg_game::level_simulation(&level)?;
        let names = lg_game::level_volume_names(&level)?;
        Ok((world, volumes, lg_game::level_pickups(&level)?, names))
    });
    match loaded {
        Ok((world, volumes, pickups, names)) => {
            log::info!(
                "Hot reload: {} reloaded ({} collision box(es)); clients must reload it too",
                level_path.display(),
                world.boxes.len()
            );
            server.set_level(world);
            server.set_volumes(volumes);
            server.set_pickups(pickups);
            server.set_volume_names(names);
        }
        Err(e) => log::warn!(
            "Hot reload of {} failed, keeping the old level: {e:#}",
            level_path.display()
        ),
    }
}

/// The once-per-second status line(s).
fn report(server: &mut GameServer, ticks: u32) {
    let reports = server.reports();
    let c = server.combat_stats();
    log::info!(
        "tick {} | {ticks} ticks/s | {} player(s) | bad input msgs {} | combat: shots {} hits {} ({:.0}%) headshots {} rockets {} kills {} max rewind {:.1} ticks",
        server.current_tick().0,
        reports.len(),
        server.bad_inputs(),
        c.hitscan_shots,
        c.hitscan_hits,
        100.0 * c.hitscan_hits as f64 / c.hitscan_shots.max(1) as f64,
        c.headshots,
        c.rockets_fired,
        c.kills,
        c.max_rewind_ticks
    );
    for r in reports {
        log::info!(
            "  player {}: rtt {:.1} ms | loss {:.1}% | missed inputs {} (total {}) | snapshots {:.1} kB/s, max {} B | health {} | K/D {}/{}",
            r.id.0,
            r.rtt_ms,
            r.loss_percent,
            r.missed_inputs,
            r.missed_total,
            r.snapshot_bytes as f64 / 1000.0,
            r.max_snapshot_bytes,
            r.health,
            r.kills,
            r.deaths
        );
    }
    // The match (only with a game mode installed).
    let board = lg_game::Scoreboard::from_world(server.game_world());
    if board.state.is_some() {
        for line in board.lines(server.current_tick(), TICK_RATE_HZ, None) {
            log::info!("  {line}");
        }
    }
}

/// `--port N` (or `LIGHTGO_PORT`), default 27015.
fn port_from_args(args: Vec<String>) -> Result<u16> {
    let mut args = args.into_iter();
    let mut port = match std::env::var("LIGHTGO_PORT") {
        Ok(v) => v
            .parse()
            .with_context(|| format!("LIGHTGO_PORT='{v}' is not a port number"))?,
        Err(_) => DEFAULT_PORT,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" | "-p" => {
                let v = args.next().context("--port needs a value")?;
                port = v
                    .parse()
                    .with_context(|| format!("--port '{v}' is not a port number"))?;
            }
            "--help" | "-h" => {
                println!(
                    "usage: server [--port N]   (env: LIGHTGO_PORT, LIGHTGO_LEVEL, LIGHTGO_NETSIM)"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument '{other}' (try --help)"),
        }
    }
    Ok(port)
}
