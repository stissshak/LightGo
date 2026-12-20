//! Headless test client ("bot"): connects to a server, plays a scripted input sequence
//! with full client-side prediction, then reports how well prediction matched the server.
//!
//! ```sh
//! cargo run -p server --example bot_client -- --connect 127.0.0.1:27015 --secs 10
//! LIGHTGO_NETSIM="latency=40,jitter=5,loss=2" cargo run -p server --example bot_client
//! cargo run -p server --example bot_client -- --script circle --secs 30   # walk in circles
//! cargo run -p server --example bot_client -- --script shoot --secs 20    # fight
//! ```
//!
//! It runs the same [`NetSession`] as the windowed client; only the input source differs
//! (a script instead of keyboard and mouse), so a bot run checks the real client netcode
//! without a GPU or a window.
//!
//! Exit code: 0 = fine; 2 = never got into the game (or lost the connection);
//! 3 = too many prediction corrections (more than [`max_corrections`]).
//!
//! Options (env in parentheses): `--connect ADDR` (`LIGHTGO_CONNECT`, default
//! 127.0.0.1:27015), `--secs N` play time (default 10), `--script demo|circle|idle|shoot`
//! (default demo), `--fps N` frames per second (default 120: deliberately not 64, like a real
//! client), `LIGHTGO_NETSIM`, `LIGHTGO_LEVEL` (must match the server's).

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use lg_core::Tick;
use lg_engine::PlayerInput;
use lg_engine::demo::scripted_input;
use lg_game::{AimBot, BotConfig, NetSession, NetStatus};
use lg_math::Vec2;
use lg_net::transport::SimConfig;

/// Give up if not in the game after this long.
const JOIN_TIMEOUT: Duration = Duration::from_secs(6);
/// After playing: keep the connection serviced this long so the last snapshots arrive.
const DRAIN: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Script {
    /// `lg_engine::demo::scripted_input`: walk, air-strafe jumps, slide along a wall;
    /// repeats every 5 s. Exercises jumping, air control and wall collision.
    Demo,
    /// Walk forward while turning left: a ~1.5 m circle, hopping now and then. Stays near
    /// the spawn point, so it is in view of the other players (good for screenshots).
    Circle,
    /// Stand still at the spawn point (a static target for checking how players look).
    Idle,
    /// Fight: turn toward the nearest visible enemy (as drawn, with some aim error), fire
    /// the rifle when on target, strafe left/right. See `lg_game::AimBot`.
    Shoot,
}

struct Options {
    server: SocketAddr,
    secs: f32,
    script: Script,
    fps: f32,
}

/// What counts as "too many corrections".
///
/// A correction means the server simulated a tick with different input than we predicted
/// with: our input for that tick was lost (all 8 redundant copies!) or arrived after its
/// tick. Expected:
///
/// - start-up: the first snapshot arrives before the transport has measured the RTT, so
///   the clock starts too close to the server and the inputs of about one round trip
///   arrive late (RTT x 64 ticks: ~6 at 100 ms). Then the clock jumps to the right place.
/// - afterwards almost none, even at 2% loss, thanks to the redundancy and the 2-tick
///   jitter buffer.
///
/// So we allow one round trip of ticks + 4, plus 2% of the predicted ticks for long runs on
/// bad links. A determinism bug or broken clock sync corrects on nearly *every* snapshot
/// (~64 per second), far above this.
///
/// Combat adds a few that are expected: each death (the server freezes us one tick
/// before we know), each respawn (teleport) and each rocket knockback is one correction.
fn max_corrections(predicted_ticks: u64, rtt_secs: f64, deaths: u64) -> u64 {
    let startup = (rtt_secs * f64::from(lg_game::TICK_RATE_HZ)).ceil() as u64 + 4;
    startup + predicted_ticks / 50 + 3 * deaths
}

fn main() -> Result<()> {
    lg_core::log_init::init();
    let opts = parse_args()?;

    // Same level file and same function as the server: same collision and volumes.
    let level_path = lg_game::level_path();
    let level = lg_game::load_level(&level_path)
        .with_context(|| format!("failed to load level {}", level_path.display()))?;
    let (world, volumes) = lg_game::level_simulation(&level)?;
    let sim = SimConfig::from_env();
    if sim.is_some() {
        log::warn!("Network simulator ON (LIGHTGO_NETSIM)");
    }
    log::info!(
        "Bot: connecting to {} ({:?} script, {} s at {} fps)",
        opts.server,
        opts.script,
        opts.secs,
        opts.fps
    );
    let mut session = NetSession::connect(opts.server, sim, world)?;
    session.set_volumes(volumes);
    // Pickup items: numbered the same way on both sides (same file, entity order).
    session.set_pickups(lg_game::level_pickups(&level)?);

    let frame_len = Duration::from_secs_f32(1.0 / opts.fps.max(1.0));
    let start = Instant::now();
    let mut last = start;
    let mut playing_since: Option<Instant> = None;
    let mut first_tick: Option<Tick> = None;
    let mut seen_remote = 0usize;
    let mut stats_at = start + Duration::from_secs(1);
    // Seeded by the process id so two bots don't share their aim noise.
    let mut aim = AimBot::new(
        BotConfig {
            aim_error: 0.03,
            ..BotConfig::default()
        },
        u64::from(std::process::id()),
    );

    // --- Play ---
    loop {
        let now = Instant::now();
        let dt = (now - last).as_secs_f32();
        last = now;
        let script = opts.script;
        if script == Script::Shoot {
            aim.plan(&session);
        }
        session.frame(now, dt, &mut |tick, _| {
            let first = *first_tick.get_or_insert(tick);
            if script == Script::Shoot {
                aim.input(tick)
            } else {
                bot_input(script, Tick(tick.0 - first.0), tick)
            }
        });

        match session.status() {
            NetStatus::Playing(_) => {
                let since = *playing_since.get_or_insert(now);
                seen_remote = seen_remote.max(session.remote_players().len());
                if now - since >= Duration::from_secs_f32(opts.secs) {
                    break;
                }
            }
            NetStatus::Disconnected(why) => {
                log::error!("Bot: disconnected: {why:?}");
                std::process::exit(2);
            }
            NetStatus::Rejected => {
                log::error!(
                    "Bot: refused the server's rules: {}",
                    session.rejected().unwrap_or("?")
                );
                std::process::exit(2);
            }
            NetStatus::Connecting | NetStatus::Joining(_) => {
                if now - start > JOIN_TIMEOUT {
                    log::error!("Bot: never got into the game within {JOIN_TIMEOUT:?}");
                    std::process::exit(2);
                }
            }
        }
        if now >= stats_at {
            stats_at += Duration::from_secs(1);
            log_stats(&session);
        }
        // Sleep the rest of the frame (a real client would be rendering here).
        let spent = now.elapsed();
        if spent < frame_len {
            std::thread::sleep(frame_len - spent);
        }
    }

    // Once we stop predicting, every snapshot is ahead of our prediction and "resets" it:
    // count resets only while playing.
    let resets_playing = session.replication().stats().resets;

    // --- Drain ---
    // Stop predicting, repeat the last input message a few times (insurance against the
    // newest one being lost) and let the remaining snapshots arrive.
    let drain_start = Instant::now();
    let mut resends = 0;
    while drain_start.elapsed() < DRAIN {
        if resends < 4 {
            session.send_inputs();
            resends += 1;
        }
        session.pump(Instant::now());
        std::thread::sleep(frame_len);
    }

    // --- Report ---
    let rep = session.replication().stats();
    let net = session.transport_stats().unwrap_or_default();
    let predicted = session.predicted_ticks();
    let cs = session.combat_stats();
    let hud = session.hud();
    let limit = max_corrections(predicted, net.rtt.as_secs_f64(), cs.deaths_seen);
    let max_snapshot = avg_snapshot(&session);
    log::info!(
        "Bot combat: shots {} | hits confirmed {} ({:.0}%) | kills {} | deaths {} | weapon corrections {} | \
         kill feed msgs {} | explosions {} | avg snapshot {max_snapshot} B",
        cs.shots_predicted,
        cs.hits_confirmed,
        100.0 * cs.hits_confirmed as f64 / cs.shots_predicted.max(1) as f64,
        hud.kills,
        hud.deaths,
        cs.weapon_corrections,
        cs.kill_messages,
        cs.explosions_seen,
    );
    log::info!(
        "Bot result: predicted {predicted} ticks | corrections {} (limit {}) | resets while playing {} | \
         snapshots {} (rejected {}, bad {}) | rtt {:.1} ms | loss {:.1}% | most remote \
         players seen at once: {seen_remote}",
        rep.corrections,
        limit,
        resets_playing,
        rep.snapshots_received,
        rep.snapshots_rejected,
        session.bad_snapshots(),
        net.rtt.as_secs_f64() * 1e3,
        net.packet_loss * 100.0,
    );
    // The match as the server replicated it (`lg_game::rules`).
    let board = session.scoreboard();
    for line in board.lines(
        session.replication().current_tick().unwrap_or_default(),
        lg_game::TICK_RATE_HZ,
        session.player_id(),
    ) {
        log::info!("Scoreboard: {line}");
    }
    session.disconnect(Instant::now());
    if rep.corrections > limit {
        log::error!("Bot: too many prediction corrections");
        std::process::exit(3);
    }
    Ok(())
}

/// Average snapshot size received (bytes / snapshots). The server's status log prints the
/// exact maximum per player.
fn avg_snapshot(session: &NetSession) -> u64 {
    let st = session.replication().stats();
    st.snapshot_bytes / st.snapshots_received.max(1)
}

fn log_stats(session: &NetSession) {
    let rep = session.replication();
    let net = session.transport_stats().unwrap_or_default();
    let board = session.scoreboard();
    if let Some(state) = &board.state {
        log::info!(
            "Bot: match {} {:?}, scores {:?}",
            state.mode,
            state.phase,
            board
                .rows
                .iter()
                .map(|r| (r.player, r.score))
                .collect::<Vec<_>>()
        );
    }
    log::info!(
        "Bot: {:?} | tick {} | rtt {:.1} ms | loss {:.1}% | corrections {} | remote players {}",
        session.status(),
        rep.current_tick().map_or(0, |t| t.0),
        net.rtt.as_secs_f64() * 1e3,
        net.packet_loss * 100.0,
        rep.stats().corrections,
        session.remote_players().len()
    );
}

/// The input for `tick`; `rel` counts ticks since the bot started playing.
fn bot_input(script: Script, rel: Tick, tick: Tick) -> PlayerInput {
    let input = match script {
        // The demo is 5 s (320 ticks) long: loop it.
        Script::Demo => scripted_input(Tick(rel.0 % lg_engine::demo::TICKS)),
        Script::Circle => PlayerInput {
            move_axis: Vec2::new(0.0, 1.0),
            // 0.07 rad per tick = 4.5 rad/s; at ~7 m/s that's a circle of r = v/w = 1.5 m.
            look_delta: Vec2::new(0.07, 0.0),
            jump: rel.0 % 96 < 2,
            ..PlayerInput::default()
        },
        Script::Idle | Script::Shoot => PlayerInput::default(),
    };
    // The script's own tick numbers are relative; the network needs the real tick.
    PlayerInput { tick, ..input }.quantized()
}

fn parse_args() -> Result<Options> {
    let mut opts = Options {
        server: std::env::var("LIGHTGO_CONNECT")
            .unwrap_or_else(|_| format!("127.0.0.1:{}", lg_game::DEFAULT_PORT))
            .parse()
            .context("LIGHTGO_CONNECT is not an address like 127.0.0.1:27015")?,
        secs: 10.0,
        script: Script::Demo,
        fps: 120.0,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--connect" => opts.server = value()?.parse().context("bad --connect address")?,
            "--secs" => opts.secs = value()?.parse().context("bad --secs")?,
            "--fps" => opts.fps = value()?.parse().context("bad --fps")?,
            "--script" => {
                opts.script = match value()?.as_str() {
                    "demo" => Script::Demo,
                    "circle" => Script::Circle,
                    "idle" => Script::Idle,
                    "shoot" => Script::Shoot,
                    other => bail!("unknown script '{other}' (demo, circle, idle, shoot)"),
                }
            }
            other => bail!("unknown argument '{other}'"),
        }
    }
    Ok(opts)
}
