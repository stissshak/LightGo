//! LightGo engine core: the game loop and the simulation building blocks.
//!
//! - [`App`]: owns the ECS [`World`](lg_ecs::World), a [`FixedClock`](lg_core::FixedClock)
//!   and one [`Schedule`](lg_ecs::Schedule) per [`Stage`]. `app.update(frame_dt)` runs one
//!   frame: 0..N fixed simulation ticks, then per-frame work, then render extraction.
//! - [`interp`]: `PreviousTransform` + [`RenderSnapshot`]: how a 64 Hz simulation is drawn
//!   smoothly at 144 fps.
//! - [`input`]: [`PlayerInput`], the per-tick command a client sends to the server.
//! - [`bindings`]: which key does what: the action table, the player's choice, and the one
//!   function that turns keys into a [`FrameInput`] (docs/learn/33).
//! - [`input_mapping`]: [`InputMapper`], turns per-frame keyboard/mouse data
//!   ([`FrameInput`]) into exactly one `PlayerInput` per tick.
//! - [`sim_math`]: deterministic (libm-based) float helpers; the only trig allowed in
//!   simulation code.
//! - [`movement`]: a deterministic, pure Quake/Source-style character controller.
//! - [`combat`]: weapons as data, the predicted weapon state machine, hitboxes, ray casts
//!   and projectiles (deterministic like movement; damage itself is decided by the server).
//! - [`player`]: ECS glue that runs `movement::step` for every player each tick.
//! - [`level`]: level pieces as entities (`StaticMesh`, `BoxCollider`, `MaterialOverride`)
//!   and collision rebuilt from them when they change.
//! - [`lights`]: lights as entities (`DirectionalLight`, `PointLight`, `SpotLight`), the
//!   `Environment` resource (sky, ambient, exposure) and [`gather_lights`] for renderers.
//! - [`reflect`]: registers the engine's components for reflection (editor / LLM API).
//! - [`demo`]: the scripted scene shared by the `sim_demo` example and the golden test.
//! - [`gi`]: the [`GiVolume`] component (dynamic diffuse global illumination probes,
//!   docs/learn/20), its probe grid, and the volume fitted around levels that have none.
//! - [`exposure`]: manual / automatic exposure settings and [`ExposureZone`]s (docs/learn/30).
//! - [`gameplay`]: arena volumes (trigger boxes, jump pads, teleporters) applied after
//!   each movement step on client and server alike.
//!
//! This crate must never depend on `lg_render` or `lg_platform`: the dedicated server is
//! headless and links it too. See `docs/learn/04-game-loop-and-movement.md`.
//!
//! A headless app with one player standing on a floor, run for one second of game time:
//!
//! ```
//! use std::time::Duration;
//! use lg_engine::{AabbWorld, App, MoveConfig, MovementPlugin, SharedCollision, spawn_player};
//! use lg_math::Vec3;
//!
//! let mut app = App::new(64);
//! app.add_plugin(MovementPlugin) // player movement in FixedUpdate, default MoveConfig
//!     .insert_resource(SharedCollision::new(AabbWorld::with_ground(0.0)));
//! let player = spawn_player(app.world_mut(), 1, Vec3::new(0.0, 2.0, 0.0), &MoveConfig::default());
//! for _ in 0..64 {
//!     app.update(Duration::from_secs(1) / 64); // one frame = one tick here
//! }
//! // It fell 2 m and now stands on the ground (feet hover 1 cm above it).
//! let state = app.world().get::<lg_engine::MoveState>(player).unwrap();
//! assert!(state.on_ground && (state.position.y - 0.01).abs() < 1e-4);
//! ```

pub mod app;
pub mod bindings;
pub mod combat;
pub mod demo;
pub mod exposure;
pub mod gameplay;
pub mod gi;
pub mod input;
pub mod input_mapping;
pub mod interp;
pub mod level;
pub mod lights;
pub mod movement;
pub mod pickup;
pub mod player;
pub mod reflect;
pub mod render_settings;
pub mod sim_math;

pub use app::{App, AppExit, CurrentTick, FixedDt, FrameAlpha, FrameDt, FrameTicks, Plugin, Stage};
pub use bindings::{Bindings, HeldInputs};
pub use exposure::{
    ExposureMode, ExposureParams, ExposureZone, Metering, resolve_exposure, world_exposure,
};
pub use gameplay::{
    GameplayVolumes, JumpPad, Teleporter, TriggerVolume, VolumeEffect, VolumeHit, apply_volumes,
    step_with_volumes,
};
pub use gi::{GiSource, GiVolume, ProbeGrid, gi_source};
pub use input::{Buttons, InputDecodeError, PlayerInput};
pub use input_mapping::{FrameInput, InputMapper};
pub use interp::{Camera, CameraSnapshot, PreviousTransform, RenderObject, RenderSnapshot};
pub use level::{
    BoxCollider, LevelCollision, MaterialOverride, StaticMesh, collision_boxes,
    level_collision_system, sync_level_collision,
};
pub use lights::{
    DirectionalLight, Environment, GatherReport, GatheredLight, LightKind, MAX_LIGHTS, PointLight,
    SpotLight, gather_lights,
};
pub use movement::{
    Aabb, AabbWorld, CollisionWorld, HalfSpace, MoveConfig, MoveState, SweepHit, step,
};
pub use pickup::{Pickup, PickupItem, PickupItems, PickupKind};
pub use player::{
    CurrentInput, MovementPlugin, Player, SharedCollision, player_bundle, player_movement_system,
    spawn_player,
};
pub use render_settings::{
    AntiAliasing, DEFAULT_REFERENCE_MAX_DEPTH, DebugView, GiMode, PrimaryVisibility, QualityPreset,
    RenderMode, RenderSettings,
};
