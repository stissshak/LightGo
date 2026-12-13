//! The client side, glued together: snapshot baselines, prediction of the local player,
//! interpolation of everyone else, and the clock that decides which tick to simulate.
//!
//! One frame on the client, in order (see `tests.rs` for a runnable version):
//!
//! ```text
//! for payload in transport.received():  client.receive_snapshot(payload, &world)
//! client.set_rtt(transport.rtt())
//! for _ in 0..client.advance(frame_dt) {             // usually 0, 1 or 2 ticks
//!     let input = mapper.next_tick(..);              // sample keyboard/mouse
//!     client.predict(input, &world);
//!     transport.send_unreliable(client.input_message());
//! }
//! draw local player at client.own_render_position(), remotes from client.remote_players()
//! ```
//!
//! With uneven frame times, let the frame's time pass *before* applying its snapshots
//! (`advance(frame_dt)`, then `receive_snapshot`s, then `advance(0.0)` for the tick count),
//! otherwise the frame time is counted twice: see `lg_game::client` and
//! `docs/learn/06c-playing-online.md`.

use std::collections::{BTreeMap, VecDeque};

use lg_core::Tick;
use lg_engine::{CollisionWorld, GameplayVolumes, MoveConfig, MoveState, PlayerInput};
use lg_math::Vec3;

use super::DecodeError;
use super::clock::{ClockConfig, ClockSync};
use super::interpolation::{InterpConfig, InterpState, InterpolationBuffer};
use super::messages::{InputMessage, Snapshot};
use super::prediction::{Prediction, Reconcile};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClientConfig {
    pub tick_hz: u32,
    /// Inputs per [`InputMessage`] (redundancy against loss). 8 survives 7 consecutive
    /// lost packets.
    pub input_redundancy: usize,
    /// Decoded snapshots kept as possible delta baselines. Must cover the server's
    /// `snapshot_history` (64): 128 leaves room for reordering.
    pub baseline_history: usize,
    pub clock: ClockConfig,
    pub interp: InterpConfig,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            tick_hz: 64,
            input_redundancy: 8,
            baseline_history: 128,
            clock: ClockConfig::default(),
            interp: InterpConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClientStats {
    pub snapshots_received: u64,
    pub snapshot_bytes: u64,
    /// Malformed or undecodable (missing baseline) snapshots.
    pub snapshots_rejected: u64,
    pub snapshots_missing_baseline: u64,
    /// Snapshots older than the newest one (still used as baselines/interp samples).
    pub snapshots_out_of_order: u64,
    pub snapshots_duplicate: u64,
    pub corrections: u64,
    pub resets: u64,
    /// Snapshots in which the server reported repeating a missing input of ours.
    pub server_repeated_input: u64,
}

/// What [`ClientReplication::receive_snapshot`] did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SnapshotEvent {
    /// The newest snapshot so far. `reconcile` is `None` if it had no own state, or if it
    /// started prediction.
    Applied {
        tick: Tick,
        reconcile: Option<Reconcile>,
    },
    /// Older than the newest one (reordered): kept as a baseline and interpolation sample.
    OutOfOrder { tick: Tick },
    /// Already had it.
    Duplicate { tick: Tick },
}

/// A remote player to draw this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RemoteView {
    pub id: u32,
    pub state: InterpState,
}

struct Remote {
    buffer: InterpolationBuffer,
    /// First snapshot tick in which this player was absent.
    despawned_at: Option<Tick>,
}

/// Client half of replication.
pub struct ClientReplication {
    cfg: ClientConfig,
    move_cfg: MoveConfig,
    /// Decoded snapshots, ascending by tick.
    history: VecDeque<Snapshot>,
    newest: Option<Tick>,
    prediction: Option<Prediction>,
    remotes: BTreeMap<u32, Remote>,
    clock: ClockSync,
    stats: ClientStats,
    /// The level's jump pads / teleporters, handed to the prediction (see
    /// [`ClientReplication::set_volumes`]).
    volumes: GameplayVolumes,
}

/// At most this many ticks are simulated in one frame (except a start-up jump is spread
/// over frames by this cap too): bounds the work after a long stall.
const MAX_TICKS_PER_FRAME: u32 = 64;

impl ClientReplication {
    #[must_use]
    pub fn new(cfg: ClientConfig, move_cfg: MoveConfig) -> Self {
        let clock = ClockSync::new(ClockConfig {
            tick_hz: cfg.tick_hz,
            ..cfg.clock
        });
        Self {
            cfg,
            move_cfg,
            history: VecDeque::new(),
            newest: None,
            prediction: None,
            remotes: BTreeMap::new(),
            clock,
            stats: ClientStats::default(),
            volumes: GameplayVolumes::default(),
        }
    }

    /// Set the level's gameplay volumes. They must equal the server's (build both from the
    /// same level file), or every pad use is a misprediction.
    pub fn set_volumes(&mut self, volumes: GameplayVolumes) {
        if let Some(p) = self.prediction.take() {
            self.prediction = Some(p.with_volumes(volumes.clone()));
        }
        self.volumes = volumes;
    }

    #[must_use]
    pub fn stats(&self) -> ClientStats {
        self.stats
    }

    #[must_use]
    pub fn clock(&self) -> &ClockSync {
        &self.clock
    }

    #[must_use]
    pub fn prediction(&self) -> Option<&Prediction> {
        self.prediction.as_ref()
    }

    /// Newest snapshot tick received and decoded.
    #[must_use]
    pub fn newest_snapshot_tick(&self) -> Option<Tick> {
        self.newest
    }

    /// A decoded snapshot still in the history (the game layer reads the combat state,
    /// projectiles and events from it after [`ClientReplication::receive_snapshot`]).
    #[must_use]
    pub fn snapshot(&self, tick: Tick) -> Option<&Snapshot> {
        let i = self.history.partition_point(|s| s.tick < tick);
        self.history.get(i).filter(|s| s.tick == tick)
    }

    /// The newest decoded snapshot.
    #[must_use]
    pub fn newest_snapshot(&self) -> Option<&Snapshot> {
        self.snapshot(self.newest?)
    }

    /// Round-trip time from the transport.
    pub fn set_rtt(&mut self, rtt_secs: f32) {
        self.clock.set_rtt(rtt_secs);
    }

    /// Handle a snapshot payload.
    ///
    /// # Errors
    /// [`DecodeError`] if malformed or if its baseline is unknown (then it's dropped; the
    /// server keeps sending deltas against the last baseline we *acked*, which we have).
    pub fn receive_snapshot(
        &mut self,
        bytes: &[u8],
        world: &dyn CollisionWorld,
    ) -> Result<SnapshotEvent, DecodeError> {
        self.stats.snapshot_bytes += bytes.len() as u64;
        let decoded = Snapshot::peek_header(bytes).and_then(|(tick, base)| {
            if self.history.iter().any(|s| s.tick == tick) {
                return Ok(None);
            }
            let baseline = base.and_then(|b| self.history.iter().find(|s| s.tick == b));
            Snapshot::decode(bytes, baseline).map(Some)
        });
        let snap = match decoded {
            Ok(Some(s)) => s,
            Ok(None) => {
                self.stats.snapshots_duplicate += 1;
                let (tick, _) = Snapshot::peek_header(bytes)?;
                return Ok(SnapshotEvent::Duplicate { tick });
            }
            Err(e) => {
                self.stats.snapshots_rejected += 1;
                if matches!(e, DecodeError::MissingBaseline(_)) {
                    self.stats.snapshots_missing_baseline += 1;
                }
                return Err(e);
            }
        };
        self.stats.snapshots_received += 1;
        let tick = snap.tick;
        let is_newest = self.newest.is_none_or(|n| tick > n);

        // Remote players: every snapshot is an interpolation sample, even a late one.
        for p in &snap.players {
            if !is_newest && !self.remotes.contains_key(&p.id) {
                continue; // don't resurrect someone from an old packet
            }
            let remote = self.remotes.entry(p.id).or_insert_with(|| Remote {
                buffer: InterpolationBuffer::new(self.cfg.interp),
                despawned_at: None,
            });
            remote.buffer.push(tick, InterpState::from(p));
            if remote.despawned_at.is_some_and(|d| tick >= d) {
                remote.despawned_at = None; // came back
            }
        }

        let event = if is_newest {
            self.newest = Some(tick);
            for (id, remote) in &mut self.remotes {
                let present = snap.players.binary_search_by_key(id, |p| p.id).is_ok();
                if !present && remote.despawned_at.is_none() {
                    remote.despawned_at = Some(tick);
                }
            }
            self.clock.on_snapshot(tick, snap.input_slack);
            if snap.input_repeated {
                self.stats.server_repeated_input += 1;
            }
            let reconcile = match (&snap.own, &mut self.prediction) {
                (None, _) => {
                    self.prediction = None;
                    None
                }
                (Some(own), None) => {
                    let p = Prediction::new(
                        snap.last_processed_input,
                        *own,
                        self.move_cfg,
                        self.cfg.tick_hz,
                    )
                    .with_volumes(self.volumes.clone());
                    self.clock.sync_client_tick(snap.last_processed_input);
                    self.prediction = Some(p);
                    None
                }
                (Some(own), Some(p)) => {
                    let r = p.on_server_state(snap.last_processed_input, own, world);
                    match r {
                        Reconcile::Corrected { .. } => self.stats.corrections += 1,
                        Reconcile::Reset { tick } => {
                            self.stats.resets += 1;
                            self.clock.sync_client_tick(tick);
                        }
                        _ => {}
                    }
                    Some(r)
                }
            };
            SnapshotEvent::Applied { tick, reconcile }
        } else {
            self.stats.snapshots_out_of_order += 1;
            SnapshotEvent::OutOfOrder { tick }
        };

        let i = self.history.partition_point(|s| s.tick < tick);
        self.history.insert(i, snap);
        while self.history.len() > self.cfg.baseline_history.max(1) {
            self.history.pop_front();
        }
        Ok(event)
    }

    /// Advance the clocks by one rendered frame. Returns how many ticks to predict now
    /// (call [`ClientReplication::predict`] that many times). Also decays the visual
    /// error offset and drops interpolation samples that are no longer needed.
    pub fn advance(&mut self, frame_dt: f32) -> u32 {
        if let Some(p) = &mut self.prediction {
            p.decay_error(frame_dt);
        }
        let target = self.clock.advance(frame_dt);
        if let Some(render) = self.clock.render_tick() {
            self.remotes.retain(|_, r| {
                r.buffer.prune(render);
                // Forget despawned players once the render time has passed their exit.
                !r.despawned_at
                    .is_some_and(|d| render > f64::from(d.0) + 1.0)
            });
        }
        match (target, &self.prediction) {
            (Some(target), Some(p)) => target
                .0
                .saturating_sub(p.current_tick().0)
                .min(MAX_TICKS_PER_FRAME),
            _ => 0,
        }
    }

    /// Predict the next tick with `input` (sampled for that tick). Returns the stored,
    /// quantized input, or `None` before the first snapshot (nothing to predict from).
    pub fn predict(
        &mut self,
        input: PlayerInput,
        world: &dyn CollisionWorld,
    ) -> Option<PlayerInput> {
        self.prediction.as_mut().map(|p| p.predict(input, world))
    }

    /// Rewrite the not-yet-confirmed predicted inputs (see [`Prediction::map_inputs`]).
    pub fn map_predicted_inputs(&mut self, f: impl FnMut(Tick, &mut PlayerInput)) {
        if let Some(p) = &mut self.prediction {
            p.map_inputs(f);
        }
    }

    /// The [`InputMessage`] payload to send now: the newest inputs + the newest snapshot
    /// we decoded (the server's delta baseline ack).
    #[must_use]
    pub fn input_message(&self) -> Vec<u8> {
        let inputs = self
            .prediction
            .as_ref()
            .map(|p| p.recent_inputs(self.cfg.input_redundancy))
            .unwrap_or_default();
        InputMessage::new(&inputs, self.newest).encode()
    }

    /// Newest predicted tick of the local player.
    #[must_use]
    pub fn current_tick(&self) -> Option<Tick> {
        self.prediction.as_ref().map(Prediction::current_tick)
    }

    /// Newest predicted state of the local player.
    #[must_use]
    pub fn own_state(&self) -> Option<MoveState> {
        self.prediction.as_ref().map(Prediction::current_state)
    }

    /// Where to *draw* the local player: predicted position + decaying correction offset.
    #[must_use]
    pub fn own_render_position(&self) -> Option<Vec3> {
        self.prediction
            .as_ref()
            .map(|p| p.current_state().position + p.error_offset())
    }

    /// Remote players to draw this frame, interpolated at the clock's render tick.
    #[must_use]
    pub fn remote_players(&self) -> Vec<RemoteView> {
        let Some(render) = self.clock.render_tick() else {
            return Vec::new();
        };
        self.remote_players_at(render)
    }

    /// Remote players interpolated at an explicit (fractional) server tick.
    #[must_use]
    pub fn remote_players_at(&self, render_tick: f64) -> Vec<RemoteView> {
        self.remotes
            .iter()
            .filter(|(_, r)| {
                !r.despawned_at
                    .is_some_and(|d| render_tick >= f64::from(d.0))
            })
            .filter_map(|(&id, r)| {
                r.buffer
                    .sample(render_tick)
                    .map(|state| RemoteView { id, state })
            })
            .collect()
    }
}
