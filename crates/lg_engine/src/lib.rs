//! LightGo engine core: the game loop and the simulation building blocks.
//!
//! - [`App`]: owns the ECS [`World`](lg_ecs::World), a [`FixedClock`](lg_core::FixedClock)
//!   and one [`Schedule`](lg_ecs::Schedule) per [`Stage`]. `app.update(frame_dt)` runs one
//!   frame: 0..N fixed simulation ticks, then per-frame work, then render extraction.
//! - [`interp`]: `PreviousTransform` + [`RenderSnapshot`]: how a 64 Hz simulation is drawn
//!   smoothly at 144 fps.
//! - [`input`]: [`PlayerInput`], the per-tick command a client sends to the server.
//! - [`movement`]: a deterministic, pure Quake/Source-style character controller.
//! - [`player`]: ECS glue that runs `movement::step` for every player each tick.
//!
//! This crate must never depend on `lg_render` or `lg_platform`: the dedicated server is
//! headless and links it too. See `docs/learn/04-game-loop-and-movement.md`.

pub mod app;
pub mod demo;
pub mod input;
pub mod interp;
pub mod movement;
pub mod player;
pub mod sim_math;

pub use app::{App, AppExit, CurrentTick, FixedDt, FrameAlpha, FrameDt, Plugin, Stage};
pub use input::{Buttons, InputDecodeError, PlayerInput};
pub use interp::{Camera, CameraSnapshot, PreviousTransform, RenderObject, RenderSnapshot};
pub use movement::{
    Aabb, AabbWorld, CollisionWorld, HalfSpace, MoveConfig, MoveState, SweepHit, step,
};
pub use player::{
    CurrentInput, MovementPlugin, Player, SharedCollision, player_bundle, player_movement_system,
    spawn_player,
};
