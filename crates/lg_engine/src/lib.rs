//! LightGo engine core: the game loop and the simulation building blocks.
//!
//! - [`App`]: owns the ECS [`World`](lg_ecs::World), a [`FixedClock`](lg_core::FixedClock)
//!   and one [`Schedule`](lg_ecs::Schedule) per [`Stage`]. `app.update(frame_dt)` runs one
//!   frame: 0..N fixed simulation ticks, then per-frame work, then render extraction.
//! - [`interp`]: `PreviousTransform` + [`RenderSnapshot`]: how a 64 Hz simulation is drawn
//!   smoothly at 144 fps.
//! - [`input`]: [`PlayerInput`], the per-tick command a client sends to the server.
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
//! - [`reflect`]: registers the engine's components for reflection (editor / LLM API).
//! - [`demo`]: the scripted scene shared by the `sim_demo` example and the golden test.
//!
//! This crate must never depend on `lg_render` or `lg_platform`: the dedicated server is
//! headless and links it too. See `docs/learn/04-game-loop-and-movement.md`.

pub mod app;
pub mod combat;
pub mod demo;
pub mod input;
pub mod input_mapping;
pub mod interp;
pub mod level;
pub mod movement;
pub mod player;
pub mod reflect;
pub mod sim_math;

pub use app::{App, AppExit, CurrentTick, FixedDt, FrameAlpha, FrameDt, FrameTicks, Plugin, Stage};
pub use input::{Buttons, InputDecodeError, PlayerInput};
pub use input_mapping::{FrameInput, InputMapper};
pub use interp::{Camera, CameraSnapshot, PreviousTransform, RenderObject, RenderSnapshot};
pub use level::{
    BoxCollider, LevelCollision, MaterialOverride, StaticMesh, collision_boxes,
    level_collision_system, sync_level_collision,
};
pub use movement::{
    Aabb, AabbWorld, CollisionWorld, HalfSpace, MoveConfig, MoveState, SweepHit, step,
};
pub use player::{
    CurrentInput, MovementPlugin, Player, SharedCollision, player_bundle, player_movement_system,
    spawn_player,
};
