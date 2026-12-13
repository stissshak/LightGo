//! Network mode: play on a dedicated server (`--connect ADDR`).
//!
//! The simulation of our own player runs here too, but only as a *prediction*: the server
//! is the authority, and [`NetSession`] (in `lg_game`, shared with the headless test bot)
//! corrects us when we disagree. This file only adds what a human player needs on top:
//! keyboard/mouse input through [`InputMapper`], a camera, and other players to draw.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use lg_assets::SceneAsset;
use lg_engine::{Camera, FrameInput, InputMapper};
use lg_game::{NetSession, NetStatus};
use lg_math::{Quat, Transform, Vec3};
use lg_net::transport::SimConfig;

use crate::session::{PlayerView, Session, View};

pub struct NetGame {
    session: NetSession,
    mapper: InputMapper,
    server: SocketAddr,
    /// Last camera, kept while we have no player (connecting, disconnected).
    camera: Transform,
    fov_y: f32,
    max_pitch: f32,
}

impl NetGame {
    /// Start connecting to `server`. Collision comes from `level` exactly like on the
    /// server (same function, same file), so our prediction agrees with it.
    pub fn connect(server: SocketAddr, level: &SceneAsset) -> Result<Self> {
        let world = lg_game::collision_from_scene(level);
        let sim = SimConfig::from_env();
        if sim.is_some() {
            log::warn!("Network simulator ON (LIGHTGO_NETSIM)");
        }
        let session = NetSession::connect(server, sim, world)
            .with_context(|| format!("cannot open a UDP socket to reach {server}"))?;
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
    fn frame(&mut self, input: &FrameInput, frame_time: Duration) -> View {
        let playing = matches!(self.session.status(), NetStatus::Playing(_));
        self.mapper.push_frame(input);
        if !playing {
            // Not controlling anyone yet (or anymore): don't let input pile up for later.
            self.mapper.clear();
        }
        let mapper = &mut self.mapper;
        self.session.frame(
            Instant::now(),
            frame_time.as_secs_f32(),
            &mut |tick, left| mapper.next_tick(tick, left),
        );
        self.update_camera();

        let stand_height = lg_game::move_config().stand_height;
        let crouch_height = lg_game::move_config().crouch_height;
        let players = self
            .session
            .remote_players()
            .into_iter()
            .map(|r| PlayerView {
                id: r.id,
                transform: Transform {
                    translation: r.state.position,
                    rotation: Quat::from_rotation_y(r.state.yaw),
                    // The model is built standing; squash it to show a crouch.
                    scale: if r.state.crouched {
                        Vec3::new(1.0, crouch_height / stand_height, 1.0)
                    } else {
                        Vec3::ONE
                    },
                },
            })
            .collect();
        View {
            camera: self.camera,
            fov_y: self.fov_y,
            players,
        }
    }

    fn clear_input(&mut self) {
        self.mapper.clear();
    }

    fn set_sensitivity(&mut self, radians_per_px: f32) {
        self.mapper.set_sensitivity(radians_per_px);
    }

    fn status_line(&mut self) -> String {
        let rep = self.session.replication();
        let net = self.session.transport_stats().unwrap_or_default();
        let clock = rep.clock();
        format!(
            "{:?} | tick {} | server ~{:.0} | rtt {:.1} ms | loss {:.1}% | corrections {} | time scale {:.3} | players {}",
            self.session.status(),
            rep.current_tick().map_or(0, |t| t.0),
            clock.server_tick_estimate().unwrap_or(0.0),
            net.rtt.as_secs_f64() * 1e3,
            net.packet_loss * 100.0,
            rep.stats().corrections,
            clock.time_scale(),
            self.session.remote_players().len() + 1,
        )
    }

    fn title(&self) -> String {
        match self.session.status() {
            NetStatus::Connecting => format!("LightGo - connecting to {}...", self.server),
            NetStatus::Joining(id) | NetStatus::Playing(id) => {
                format!("LightGo - connected to {} as player {}", self.server, id.0)
            }
            NetStatus::Disconnected(why) => {
                format!("LightGo - disconnected from {} ({why:?})", self.server)
            }
        }
    }
}

impl Drop for NetGame {
    /// Closing the window: tell the server right away, instead of letting it wait for the
    /// 5 s timeout with our player standing around.
    fn drop(&mut self) {
        self.session.disconnect(Instant::now());
    }
}
