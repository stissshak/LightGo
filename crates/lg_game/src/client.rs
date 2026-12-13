//! The networked client's frame: the glue between the UDP transport
//! ([`lg_net::transport::Client`]) and game replication ([`ClientReplication`]).
//!
//! Used by the windowed client (`apps/client`, keyboard + mouse input), the headless test
//! bot (`apps/server/examples/bot_client.rs`, scripted input) and the integration test.
//! They differ only in where each tick's [`PlayerInput`] comes from, so that is a callback.
//!
//! # One frame, in order
//!
//! 1. `transport.update(now)`: read datagrams, finish the handshake, notice timeouts.
//! 2. Snapshots -> `receive_snapshot`: remote players get new interpolation samples, and
//!    our own predicted state is checked against the server's (and corrected if needed).
//! 3. `set_rtt`: the clock needs the round-trip time to know how far ahead of the server
//!    we must run (our input for tick `t` must reach the server *before* it simulates `t`).
//! 4. `advance(frame_dt)`: how many ticks to predict this frame (usually 0, 1 or 2; the
//!    clock speeds up or slows down a few percent to stay on target).
//! 5. For each of those ticks: sample input, `predict` (move our player immediately, no
//!    waiting for the server), send the input message (unreliable: it carries the last 8
//!    inputs, so a lost packet is covered by the next one).
//! 6. `transport.flush(now)`.
//!
//! Note the simulation is driven by the *replication clock*, not by `lg_engine::App`'s
//! `FixedClock`: online, which tick to simulate is decided by where the server is, not by
//! how much local time has passed.

use std::io;
use std::net::SocketAddr;
use std::time::Instant;

use lg_core::Tick;
use lg_engine::{AabbWorld, PlayerInput};
use lg_math::Vec3;
use lg_net::replication::{self, ClientReplication, RemoteView};
use lg_net::transport::{
    self, Channel, Client, ClientEvent, ClientId, ClientState, ConnectionStats, DisconnectReason,
    SimConfig, Socket,
};

use crate::{TICK_RATE_HZ, move_config};

/// Where the connection is, for the window title and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetStatus {
    Connecting,
    /// Connected, but no snapshot with our player yet (nothing to predict from).
    Joining(ClientId),
    /// Connected and predicting our player.
    Playing(ClientId),
    Disconnected(DisconnectReason),
}

/// Where to put the camera for the local player.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OwnView {
    /// Eye position (world space).
    pub eye: Vec3,
    /// Radians; 0 looks down -Z, positive turns left.
    pub yaw: f32,
    /// Radians; positive looks up.
    pub pitch: f32,
}

/// Client transport + replication + collision for one connection to a server.
pub struct NetSession {
    transport: Client,
    replication: ClientReplication,
    /// Must be built exactly like the server's (`collision_from_scene` of the same level),
    /// otherwise prediction disagrees with the server at every wall.
    world: AabbWorld,
    /// Snapshots that failed to decode (corrupt, or delta against a baseline we lost).
    bad_snapshots: u64,
    /// Ticks predicted since the session started.
    predicted_ticks: u64,
    /// Last status we logged, so changes are logged once.
    logged_status: NetStatus,
}

impl NetSession {
    /// Open a UDP socket and start connecting to `server` (the handshake runs during the
    /// next frames). `sim` wraps the socket in the network simulator (`LIGHTGO_NETSIM`).
    ///
    /// # Errors
    /// If no local UDP socket can be opened.
    pub fn connect(
        server: SocketAddr,
        sim: Option<SimConfig>,
        world: AabbWorld,
    ) -> io::Result<Self> {
        let cfg = transport::ClientConfig {
            sim,
            ..transport::ClientConfig::default()
        };
        Ok(Self::with_transport(Client::connect(server, cfg)?, world))
    }

    /// Like [`NetSession::connect`] over any [`Socket`] (tests use an in-memory network).
    #[must_use]
    pub fn with_socket(socket: Box<dyn Socket>, server: SocketAddr, world: AabbWorld) -> Self {
        let transport = Client::with_socket(socket, server, transport::ClientConfig::default());
        Self::with_transport(transport, world)
    }

    fn with_transport(transport: Client, world: AabbWorld) -> Self {
        let replication = ClientReplication::new(
            replication::ClientConfig {
                tick_hz: TICK_RATE_HZ,
                ..replication::ClientConfig::default()
            },
            move_config(),
        );
        Self {
            transport,
            replication,
            world,
            bad_snapshots: 0,
            predicted_ticks: 0,
            logged_status: NetStatus::Connecting,
        }
    }

    /// Run one rendered frame (see the module docs). `input(tick, ticks_left)` must return
    /// the input for `tick`; `ticks_left` counts the ticks this frame still predicts,
    /// including this one (what [`lg_engine::InputMapper::next_tick`] wants, to split mouse
    /// movement evenly). Returns how many ticks were predicted.
    pub fn frame(
        &mut self,
        now: Instant,
        frame_dt: f32,
        input: &mut dyn FnMut(Tick, u32) -> PlayerInput,
    ) -> u32 {
        self.network_in(now);

        let mut predicted = 0;
        let connected = self.transport.is_connected();
        if connected && self.replication.prediction().is_none() {
            // Joining: nothing to predict yet, but send an (empty) input message every
            // frame. Its ack gives the transport its first RTT sample quickly (the clock
            // needs the RTT to know how far ahead of the server to run: see
            // `ClockSync::set_rtt`), and it tells the server which snapshot we have (the
            // delta baseline).
            self.send_inputs();
        }
        if connected {
            // 3. RTT for the clock (reads 0 until the transport's first sample).
            self.set_rtt_from_transport();
            // 4 + 5. Predict and send.
            let ticks = self.replication.advance(frame_dt);
            for i in 0..ticks {
                // `advance > 0` implies prediction is running, so `current_tick` is Some.
                let Some(tick) = self.replication.current_tick().map(Tick::next) else {
                    break;
                };
                let tick_input = input(tick, ticks - i);
                if self.replication.predict(tick_input, &self.world).is_none() {
                    break;
                }
                self.send_inputs();
                predicted += 1;
            }
        }
        self.predicted_ticks += u64::from(predicted);

        // 6. Network out.
        self.transport.flush(now);
        predicted
    }

    /// Steps 1 + 2: read the network, apply snapshots.
    fn network_in(&mut self, now: Instant) {
        self.transport.update(now);
        while let Some(event) = self.transport.receive() {
            match event {
                ClientEvent::Connected(_) | ClientEvent::Disconnected(_) => {}
                ClientEvent::Message(Channel::Unreliable, bytes) => self.apply_snapshot(&bytes),
                ClientEvent::Message(Channel::Reliable, bytes) => {
                    log::debug!("Ignoring {} reliable bytes", bytes.len());
                }
            }
        }
        self.log_status_change();
    }

    fn apply_snapshot(&mut self, bytes: &[u8]) {
        if let Err(e) = self.replication.receive_snapshot(bytes, &self.world) {
            // A delta against a snapshot we never got, or garbage: drop it. The server
            // keeps encoding against the last snapshot we *acked*, so the next one decodes
            // again.
            self.bad_snapshots += 1;
            log::debug!("Dropped snapshot: {e}");
        }
    }

    fn set_rtt_from_transport(&mut self) {
        if let Some(stats) = self.transport.stats() {
            self.replication.set_rtt(stats.rtt.as_secs_f32());
        }
    }

    /// Send the newest inputs again without predicting a new tick. Only the headless bot
    /// and the tests use this (to make sure the last inputs arrive before they stop); the
    /// server keeps the first copy of each tick's input and ignores repeats.
    pub fn send_inputs(&mut self) {
        let msg = self.replication.input_message();
        if let Err(e) = self.transport.send(Channel::Unreliable, &msg) {
            log::debug!("Input not sent: {e}");
        }
    }

    /// Network-only frame: keep the connection alive and receive snapshots, but predict
    /// nothing (used to let the server catch up at the end of a test).
    pub fn pump(&mut self, now: Instant) {
        self.network_in(now);
        self.transport.flush(now);
    }

    fn log_status_change(&mut self) {
        let status = self.status();
        if status == self.logged_status {
            return;
        }
        match status {
            NetStatus::Connecting => {}
            NetStatus::Joining(id) => log::info!(
                "Connected to {} as player {}",
                self.transport.server_addr(),
                id.0
            ),
            NetStatus::Playing(_) => log::info!(
                "In game: predicting from tick {}",
                self.replication.current_tick().map_or(0, |t| t.0)
            ),
            NetStatus::Disconnected(why) => {
                log::warn!(
                    "Disconnected from {}: {why:?}",
                    self.transport.server_addr()
                );
            }
        }
        self.logged_status = status;
    }

    /// Tell the server we leave (best effort: Disconnect packets are not acked).
    pub fn disconnect(&mut self, now: Instant) {
        if self.transport.is_connected() {
            self.transport.disconnect(now);
            self.transport.flush(now);
        }
    }

    #[must_use]
    pub fn status(&self) -> NetStatus {
        match self.transport.state() {
            ClientState::Connecting => NetStatus::Connecting,
            ClientState::Connected(id) if self.replication.prediction().is_some() => {
                NetStatus::Playing(id)
            }
            ClientState::Connected(id) => NetStatus::Joining(id),
            ClientState::Disconnected(why) => NetStatus::Disconnected(why),
        }
    }

    /// The camera for our own player, smoothed between the last two predicted ticks.
    ///
    /// Why interpolate? Ticks are 64 Hz but frames may be 144 Hz: drawing only the newest
    /// tick would move the camera in visible 15.6 ms steps. Like the offline game, we draw
    /// a blend between the previous and the newest tick (up to one tick of visual delay).
    /// The clock's fractional client time says how far we are between them. On top comes
    /// the decaying correction offset, so a reconciliation glides instead of snapping.
    #[must_use]
    pub fn own_view(&self) -> Option<OwnView> {
        let prediction = self.replication.prediction()?;
        let now_tick = prediction.current_tick();
        let current = prediction.current_state();
        let previous = Tick(now_tick.0.saturating_sub(1));
        let prev = prediction.state_at(previous).unwrap_or(current);
        let alpha = self
            .replication
            .clock()
            .client_time()
            .map_or(1.0, |t| (t - f64::from(now_tick.0)).clamp(0.0, 1.0) as f32);
        let feet = prev.position.lerp(current.position, alpha) + prediction.error_offset();
        let eye_height = prev.eye_height + (current.eye_height - prev.eye_height) * alpha;
        Some(OwnView {
            eye: feet + Vec3::Y * eye_height,
            // Angles are not blended: the newest aim is what the player expects to see.
            yaw: current.yaw,
            pitch: current.pitch,
        })
    }

    /// Other players to draw this frame (interpolated in the past, see `lg_net` docs).
    #[must_use]
    pub fn remote_players(&self) -> Vec<RemoteView> {
        self.replication.remote_players()
    }

    #[must_use]
    pub fn replication(&self) -> &ClientReplication {
        &self.replication
    }

    #[must_use]
    pub fn transport_stats(&self) -> Option<ConnectionStats> {
        self.transport.stats()
    }

    #[must_use]
    pub fn world(&self) -> &AabbWorld {
        &self.world
    }

    #[must_use]
    pub fn bad_snapshots(&self) -> u64 {
        self.bad_snapshots
    }

    #[must_use]
    pub fn predicted_ticks(&self) -> u64 {
        self.predicted_ticks
    }
}
