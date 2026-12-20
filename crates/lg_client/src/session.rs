//! The common interface of the two ways to play: offline ([`crate::game::Game`], a local
//! simulation) and online ([`crate::net_game::NetGame`], a server's simulation predicted
//! locally).
//!
//! `main.rs` only talks to a `Box<dyn Session>`: it turns window input into a
//! [`FrameInput`], calls [`Session::frame`] and draws the returned [`View`]. It doesn't
//! know or care where the positions came from. (`dyn Session` is a *trait object*: a
//! pointer plus a table of the type's methods, so one variable can hold either type.)

use std::time::Duration;

use lg_ecs::World;
use lg_engine::{FrameInput, MoveState};
use lg_game::GameSound;
use lg_math::Transform;

use crate::hud::HudState;

/// A player to draw (not the local one: you don't see your own body in first person).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayerView {
    /// Network player id; picks the color.
    pub id: u32,
    /// Feet position + facing (and crouch as a vertical squash).
    pub transform: Transform,
}

/// Everything the renderer needs from the game for one frame.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub camera: Transform,
    /// Vertical field of view, radians.
    pub fov_y: f32,
    pub players: Vec<PlayerView>,
    /// Weapon effects to draw this frame (tracers, rockets, explosions).
    pub effects: Vec<EffectView>,
}

/// What kind of effect (picks the color).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectKind {
    Tracer,
    Rocket,
    Explosion,
}

/// One weapon effect: the unit cube (`lg_assets::primitives::unit_cube`) placed, rotated
/// and stretched by `transform`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectView {
    pub kind: EffectKind,
    pub transform: Transform,
}

/// Pause / single-step requests from the remote-control endpoint (`remote.rs`). Only the
/// offline game obeys them: online, the server owns time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SimControl {
    pub paused: bool,
    /// Ticks still to run while paused (from `step`); the session counts them down.
    pub pending_steps: u32,
}

pub trait Session {
    /// Run one rendered frame with this frame's input and real frame time. `sim` says
    /// whether the simulation may advance (see [`SimControl`]).
    fn frame(&mut self, input: &FrameInput, frame_time: Duration, sim: &mut SimControl) -> View;

    /// The ECS world holding the level entities (`Name`, `Transform`, `StaticMesh`,
    /// `BoxCollider`, ...): drawn every frame, inspected and (offline) edited by tools.
    fn world(&self) -> &World;
    fn world_mut(&mut self) -> &mut World;

    /// Online play: the server is the authority, so the local world is read-only for
    /// tools and the simulation cannot be paused.
    fn is_online(&self) -> bool;

    /// The simulation tick, if this session has one of its own.
    fn current_tick(&self) -> Option<u32>;

    /// Forget buffered input (the mouse was released), so nothing stale leaks into ticks.
    fn clear_input(&mut self);

    /// Mouse sensitivity in radians per pixel.
    fn set_sensitivity(&mut self, radians_per_px: f32);

    /// Start of the once-per-second log line, e.g. `tick 1234`.
    fn status_line(&mut self) -> String;

    /// What the window title should say.
    fn title(&self) -> String;

    /// Put this frame's gameplay data (health, ammo, hit marker, kill feed, death screen)
    /// into the HUD. The default (offline play: no weapons yet) leaves it untouched.
    fn fill_hud(&self, _hud: &mut HudState) {}

    /// Sounds produced since the last call (shots, explosions, hits: see
    /// `lg_game::GameSound`), for `audio.rs`. The default (offline: no weapons) has none.
    fn drain_sounds(&mut self) -> Vec<GameSound> {
        Vec::new()
    }

    /// The weapon table in use (shot sounds by name). Online: the server's.
    fn weapons(&self) -> std::sync::Arc<lg_engine::combat::WeaponTable> {
        lg_game::weapons()
    }

    /// The local player's movement state for footsteps (`audio.rs`), `None` while there
    /// is no live player to move (connecting, dead).
    fn own_movement(&self) -> Option<MoveState> {
        None
    }

    /// The level's pickup items and whether each is on the floor right now. Online this
    /// is the server's availability bitset; the default (offline: no pickup rules run)
    /// shows every `Pickup` entity of the world as available, so level designers see
    /// where items are.
    /// Hot reload: the level file (or a prefab it uses) changed. Replace the level's
    /// entities (and collision, gameplay volumes, pickups) with `level`'s; players keep
    /// their state. Default: not supported.
    ///
    /// # Errors
    /// If the session cannot reload, or the new level does not load.
    fn reload_level(&mut self, _level: &lg_game::LoadedLevel) -> anyhow::Result<()> {
        anyhow::bail!("this session cannot reload its level")
    }

    fn pickups(&self) -> Vec<(lg_engine::PickupItem, bool)> {
        lg_engine::PickupItems::from_world(self.world(), lg_game::TICK_RATE_HZ)
            .items
            .into_iter()
            .map(|it| (it, true))
            .collect()
    }
}
