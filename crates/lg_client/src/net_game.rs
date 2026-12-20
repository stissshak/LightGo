//! Network mode: play on a dedicated server (`--connect ADDR`), and local play: the same
//! code with the server hosted in-process ([`NetGame::local`], `lg_game::LocalHost`).
//!
//! Why is offline play a "network" game? Because then offline play runs the *server's*
//! rules (damage, death, respawn, pickups, lag compensation) instead of a second,
//! simplified copy of them, and the HUD, kill feed, sounds and effects below work
//! unchanged. The "network" is an in-memory queue, so the only cost is packing a few
//! small packets per tick (~0.1 ms per tick for a player and 4 bots, release build).
//!
//! The simulation of our own player runs here too, but only as a *prediction*: the server
//! is the authority, and [`NetSession`] (in `lg_game`, shared with the headless test bot)
//! corrects us when we disagree. This file only adds what a human player needs on top:
//! keyboard/mouse input through [`InputMapper`], a camera, other players (dead ones lying
//! down), weapon effects to draw, and the HUD data (`lg_game::CombatHud` -> [`HudState`]).

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use lg_ecs::World;
use lg_engine::{Camera, FrameInput, InputMapper, reflect::register_world_types};
use lg_game::{LoadedLevel, LocalHost, NetSession, NetStatus};
use lg_math::{Quat, Transform, Vec3};
use lg_net::transport::SimConfig;

use crate::hud::HudState;
use crate::session::{EffectKind, EffectView, PlayerView, Session, SimControl, View};

pub struct NetGame {
    session: NetSession,
    mapper: InputMapper,
    server: SocketAddr,
    /// Last camera, kept while we have no player (connecting, disconnected).
    camera: Transform,
    fov_y: f32,
    max_pitch: f32,
    /// The level as entities, built from the same file as the collision below. Online
    /// it never changes (the server owns the level; there is no level replication yet), so
    /// it is only drawn and offered to remote tools *read-only*.
    level: World,
    /// Local play: the in-process server (and bots) this session talks to. `None` online.
    local: Option<LocalHost>,
}

impl NetGame {
    /// Start connecting to `server`. Collision comes from `level` exactly like on the
    /// server (same function, same file), so our prediction agrees with it.
    pub fn connect(server: SocketAddr, level: &LoadedLevel) -> Result<Self> {
        // Collision and gameplay volumes exactly like the server builds them (same
        // function, same file: glTF or scene file). The server must run with the same
        // LIGHTGO_LEVEL, or prediction disagrees at every edited box and every pad.
        let (world, volumes) = lg_game::level_simulation(level)?;
        let mut level_world = World::new();
        register_world_types(&mut level_world);
        // The same entities for drawing (and read-only tools). For a glTF level that is
        // one entity per node plus the default sun; a scene brings its own lights.
        lg_game::spawn_level(&mut level_world, level)?;
        let sim = SimConfig::from_env();
        if sim.is_some() {
            log::warn!("Network simulator ON (LIGHTGO_NETSIM)");
        }
        let mut session = NetSession::connect(server, sim, world)
            .with_context(|| format!("cannot open a UDP socket to reach {server}"))?;
        session.set_volumes(volumes);
        // Pickup items: numbered the same way on both sides (same file, entity order).
        session.set_pickups(lg_game::level_pickups(level)?);
        log::info!("Connecting to {server}...");
        let move_cfg = lg_game::move_config();
        Ok(Self {
            session,
            mapper: InputMapper::default(),
            server,
            // Until the server gives us a player: standing at the origin, looking down -Z.
            camera: Transform::from_translation(Vec3::Y * move_cfg.stand_eye_height),
            fov_y: Camera::default().fov_y,
            max_pitch: move_cfg.max_pitch,
            level: level_world,
            local: None,
        })
    }

    /// Local play: host the server's rules in-process (`lg_game::LocalHost`) with `bots`
    /// bot players, and play on it like on a real server.
    pub fn local(level: &LoadedLevel, bots: u32) -> Result<Self> {
        let (world, volumes) = lg_game::level_simulation(level)?;
        let items = lg_game::level_pickups(level)?;
        let mut level_world = World::new();
        register_world_types(&mut level_world);
        lg_game::spawn_level(&mut level_world, level)?;
        let (host, session) = LocalHost::new(world, volumes, items, bots);
        log::info!(
            "Local play: server rules in-process, {} bot(s)",
            host.num_bots()
        );
        let move_cfg = lg_game::move_config();
        Ok(Self {
            session,
            mapper: InputMapper::default(),
            // Only shown in the title online; local play has its own title.
            server: SocketAddr::from(([127, 0, 0, 1], 0)),
            camera: Transform::from_translation(Vec3::Y * move_cfg.stand_eye_height),
            fov_y: Camera::default().fov_y,
            max_pitch: move_cfg.max_pitch,
            level: level_world,
            local: Some(host),
        })
    }

    /// Camera for our player: eye position from the prediction, view angles from the
    /// prediction *plus* the mouse movement not yet consumed by a tick.
    ///
    /// Why add the pending mouse movement? Mouse input reaches the simulation once per tick
    /// (64 Hz). Turning the camera only on ticks would make aiming lag by up to 15.6 ms
    /// and turn in steps at high frame rates. The pending part is exactly what the next tick
    /// will apply, so showing it early is not a guess.
    fn update_camera(&mut self) {
        let Some(own) = self.session.own_view() else {
            return;
        };
        let pending = self.mapper.pending_look();
        let yaw = own.yaw + pending.x;
        let pitch = (own.pitch + pending.y).clamp(-self.max_pitch, self.max_pitch);
        // Rendering only, so std trig is fine (simulation code must use sim_math).
        self.camera = Transform {
            translation: own.eye,
            rotation: Quat::from_rotation_y(yaw) * Quat::from_rotation_x(pitch),
            scale: Vec3::ONE,
        };
    }
}

impl Session for NetGame {
    /// Online, `sim` is ignored: the server owns time (the remote hooks refuse pause/step
    /// online). In local play we own the server, so pausing works: the in-process server's
    /// virtual clock simply doesn't advance (see `lg_game::local`).
    fn frame(&mut self, input: &FrameInput, frame_time: Duration, sim: &mut SimControl) -> View {
        let playing = matches!(self.session.status(), NetStatus::Playing(_));
        let (now, dt) = match &mut self.local {
            None => (Instant::now(), frame_time),
            Some(host) if sim.paused => {
                // Paused: only the requested single steps pass (at most 8 per frame, like
                // the old offline game), and input is dropped rather than buffered.
                let steps = sim.pending_steps.min(8);
                sim.pending_steps -= steps;
                let dt = host.tick_duration() * steps;
                (host.advance(dt), dt)
            }
            Some(host) => (host.advance(frame_time), frame_time),
        };
        if self.local.is_some() && sim.paused {
            self.mapper.clear();
        } else {
            self.mapper.push_frame(input);
        }
        if !playing {
            // Not controlling anyone yet (or anymore): don't let input pile up for later.
            self.mapper.clear();
        }
        let mapper = &mut self.mapper;
        self.session
            .frame(now, dt.as_secs_f32(), &mut |tick, left| {
                mapper.next_tick(tick, left)
            });
        self.update_camera();

        let stand_height = lg_game::move_config().stand_height;
        let crouch_height = lg_game::move_config().crouch_height;
        let players = self
            .session
            .remote_players()
            .into_iter()
            .map(|r| PlayerView {
                id: r.id,
                transform: if r.state.alive {
                    Transform {
                        translation: r.state.position,
                        rotation: Quat::from_rotation_y(r.state.yaw),
                        // The model is built standing; squash it to show a crouch.
                        scale: if r.state.crouched {
                            Vec3::new(1.0, crouch_height / stand_height, 1.0)
                        } else {
                            Vec3::ONE
                        },
                    }
                } else {
                    // Dead: tip the model forward onto its face around the feet, lifted
                    // by half its depth so it lies on the floor instead of in it.
                    Transform {
                        translation: r.state.position + Vec3::Y * 0.18,
                        rotation: Quat::from_rotation_y(r.state.yaw)
                            * Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2),
                        scale: Vec3::ONE,
                    }
                },
            })
            .collect();
        View {
            camera: self.camera,
            fov_y: self.fov_y,
            players,
            effects: self.effects(),
        }
    }

    fn fill_hud(&self, hud: &mut HudState) {
        if !matches!(self.session.status(), NetStatus::Playing(_)) {
            return;
        }
        // The match (replicated `MatchState` + scores; nothing without a game mode).
        let board = self.session.scoreboard();
        if board.state.is_some() {
            let now = self
                .session
                .replication()
                .current_tick()
                .unwrap_or_default();
            let lines = board.lines(now, lg_game::TICK_RATE_HZ, self.session.player_id());
            hud.match_line = lines.first().cloned().unwrap_or_default();
            hud.show_scoreboard = board
                .state
                .as_ref()
                .is_some_and(|m| m.phase == lg_game::MatchPhase::Ended);
            hud.scoreboard = lines;
        }
        let c = self.session.hud();
        let me = c.player_id;
        let name = |id: u32| {
            if Some(id) == me {
                "You".to_owned()
            } else {
                format!("Player {id}")
            }
        };
        hud.health = f32::from(c.health);
        hud.max_health = f32::from(c.max_health);
        hud.ammo_in_mag = u32::from(c.ammo);
        // Reserve ammo is finite since pickups: "23 / 90" = magazine / reserve.
        hud.ammo_reserve = u32::from(c.reserve);
        hud.armor = f32::from(c.armor);
        hud.reloading = c.reloading;
        hud.weapon_name = capitalize(&c.weapon_name);
        hud.alive = c.alive;
        hud.respawn_in_secs = c.respawn_in_secs.unwrap_or(0.0);
        hud.hit_marker_age = c.hit_markers.last().map(|h| h.age_secs);
        hud.kill_feed = c
            .kill_feed
            .iter()
            .map(|k| {
                let verb = if k.killer == k.victim {
                    format!("{} [{}] themselves", name(k.killer), k.weapon)
                } else {
                    format!("{} [{}] {}", name(k.killer), k.weapon, name(k.victim))
                };
                if k.headshot {
                    format!("{verb} (headshot)")
                } else {
                    verb
                }
            })
            .collect();
    }

    fn clear_input(&mut self) {
        self.mapper.clear();
    }

    fn drain_sounds(&mut self) -> Vec<lg_game::GameSound> {
        self.session.drain_sounds()
    }

    fn weapons(&self) -> std::sync::Arc<lg_engine::combat::WeaponTable> {
        std::sync::Arc::clone(self.session.weapons())
    }

    fn own_movement(&self) -> Option<lg_engine::MoveState> {
        // Dead (waiting to respawn): no footsteps from the frozen body.
        let dead = self
            .session
            .combat()
            .own()
            .is_some_and(|o| o.respawn_tick.is_some());
        if dead {
            return None;
        }
        self.session.replication().own_state()
    }

    fn set_sensitivity(&mut self, radians_per_px: f32) {
        self.mapper.set_sensitivity(radians_per_px);
    }

    fn status_line(&mut self) -> String {
        let rep = self.session.replication();
        let net = self.session.transport_stats().unwrap_or_default();
        let clock = rep.clock();
        format!(
            "{:?} | tick {} | server ~{:.0} | rtt {:.1} ms | loss {:.1}% | corrections {} | time scale {:.3} | players {} | K/D {}/{}",
            self.session.status(),
            rep.current_tick().map_or(0, |t| t.0),
            clock.server_tick_estimate().unwrap_or(0.0),
            net.rtt.as_secs_f64() * 1e3,
            net.packet_loss * 100.0,
            rep.stats().corrections,
            clock.time_scale(),
            self.session.remote_players().len() + 1,
            self.session.hud().kills,
            self.session.hud().deaths,
        )
    }

    fn world(&self) -> &World {
        &self.level
    }

    fn world_mut(&mut self) -> &mut World {
        &mut self.level
    }

    /// Local play counts as offline: tools may pause/step it and edit the level
    /// entities. (Edits change what is drawn; the in-process server keeps the collision it
    /// was started with, like a real server does. `LIGHTGO_SIMPLE_OFFLINE=1` gives the
    /// old local simulation whose collision follows edits.)
    fn reload_level(&mut self, level: &LoadedLevel) -> Result<()> {
        let Some(scene) = level.scene.clone() else {
            anyhow::bail!("glTF levels reload their meshes only (node placement is fixed)");
        };
        let (world, volumes) = lg_game::level_simulation(level)?;
        let items = lg_game::level_pickups(level)?;
        // Everything first, then swap: a failing file leaves the old level running.
        lg_game::reload_scene(&mut self.level, scene, None)?;
        if let Some(host) = &mut self.local {
            // Local play: the in-process server gets the same level, so server and
            // prediction agree. Online, the real server must reload the same file
            // (`LIGHTGO_HOT_RELOAD=1` on the server).
            let server = host.server_mut();
            server.set_level(world.clone());
            server.set_volumes(volumes.clone());
            server.set_pickups(items.clone());
        } else {
            log::warn!(
                "Online: reloaded the level locally; the server must reload the same file or \
                 prediction will disagree"
            );
        }
        self.session.set_level(world);
        self.session.set_volumes(volumes);
        self.session.set_pickups(items);
        Ok(())
    }

    fn is_online(&self) -> bool {
        self.local.is_none()
    }

    fn pickups(&self) -> Vec<(lg_engine::PickupItem, bool)> {
        self.session.pickups()
    }

    fn current_tick(&self) -> Option<u32> {
        self.session.replication().current_tick().map(|t| t.0)
    }

    fn title(&self) -> String {
        if self.local.is_some() {
            return lg_game::project::name().to_owned();
        }
        match self.session.status() {
            NetStatus::Connecting => format!(
                "{} - connecting to {}...",
                lg_game::project::name(),
                self.server
            ),
            NetStatus::Joining(id) | NetStatus::Playing(id) => {
                format!(
                    "{} - connected to {} as player {}",
                    lg_game::project::name(),
                    self.server,
                    id.0
                )
            }
            NetStatus::Rejected => format!(
                "{} - {} refused: {}",
                lg_game::project::name(),
                self.server,
                self.session.rejected().unwrap_or("?")
            ),
            NetStatus::Disconnected(why) => {
                format!(
                    "{} - disconnected from {} ({why:?})",
                    lg_game::project::name(),
                    self.server
                )
            }
        }
    }
}

impl NetGame {
    /// Tracers, rockets and explosions as stretched unit cubes. Rendering only, so std
    /// trig (inside `Quat::from_rotation_arc`) is fine here.
    fn effects(&self) -> Vec<EffectView> {
        let mut out = Vec::new();
        for t in self.session.tracers() {
            let d = t.to - t.from;
            let len = d.length();
            if len < 0.05 {
                continue;
            }
            out.push(EffectView {
                kind: EffectKind::Tracer,
                transform: Transform {
                    translation: (t.from + t.to) * 0.5,
                    rotation: Quat::from_rotation_arc(Vec3::Z, d / len),
                    scale: Vec3::new(0.015, 0.015, len),
                },
            });
        }
        for p in self.session.projectiles() {
            let v = p.velocity.normalize_or(Vec3::Z);
            out.push(EffectView {
                kind: EffectKind::Rocket,
                transform: Transform {
                    translation: p.position,
                    rotation: Quat::from_rotation_arc(Vec3::Z, v),
                    scale: Vec3::new(0.12, 0.12, 0.45),
                },
            });
        }
        for e in self.session.explosions() {
            let t = (e.age_secs / lg_game::client_combat::EXPLOSION_SECS).clamp(0.0, 1.0);
            // Grows fast, then shrinks away.
            let size = 2.5 * (1.0 - (1.0 - t) * (1.0 - t)) * (1.0 - t * t) + 0.05;
            out.push(EffectView {
                kind: EffectKind::Explosion,
                transform: Transform {
                    translation: e.position,
                    rotation: Quat::IDENTITY,
                    scale: Vec3::splat(size),
                },
            });
        }
        out
    }
}

/// "rifle" -> "Rifle".
fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

impl Drop for NetGame {
    /// Closing the window: tell the server right away, instead of letting it wait for the
    /// 5 s timeout with our player standing around.
    fn drop(&mut self) {
        match &mut self.local {
            Some(host) => host.shutdown(&mut self.session),
            None => self.session.disconnect(Instant::now()),
        }
    }
}
