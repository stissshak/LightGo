//! ECS glue: run [`movement::step`](crate::movement::step) for every player each tick.
//!
//! A player entity is `(Player, MoveState, CurrentInput, Transform, PreviousTransform)`,
//! plus a [`Camera`] on the locally controlled one. Each FixedUpdate tick:
//!
//! 1. something writes the player's [`CurrentInput`] for this tick (local keyboard sampler
//!    on the client, the received packet on the server, a script in the demo);
//! 2. [`player_movement_system`] runs `step` and writes the result into `MoveState` and
//!    `Transform` (and the camera's eye height / pitch).
//!
//! Order matters and lg_ecs has no system ordering yet, so add the input system *before*
//! [`MovementPlugin`].

use std::sync::Arc;

use lg_ecs::{Entity, World};
use lg_math::{Transform, Vec3};

use crate::app::{App, FixedDt, Plugin, Stage};
use crate::gameplay::{GameplayVolumes, step_with_volumes};
use crate::input::PlayerInput;
use crate::interp::{Camera, PreviousTransform};
use crate::movement::{AabbWorld, CollisionWorld, MoveConfig, MoveState};

/// Marks a player-controlled character. `id` identifies the controlling client (will be
/// the network connection id).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, lg_reflect::Reflect)]
pub struct Player {
    /// Controlling client's connection id. Assigned by the server; not editable.
    #[reflect(readonly)]
    pub id: u32,
}

/// The input to apply to this player on the current tick. If no new input arrives (packet
/// loss), the last one simply stays and is repeated, which is the usual server behavior.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CurrentInput(pub PlayerInput);

/// The collision world as a resource. Behind an `Arc` so a system can clone the handle
/// out of the World and then iterate players mutably (see the system for why).
#[derive(Clone)]
pub struct SharedCollision(pub Arc<dyn CollisionWorld + Send + Sync>);

impl SharedCollision {
    pub fn new(world: impl CollisionWorld + Send + Sync + 'static) -> Self {
        Self(Arc::new(world))
    }
}

impl Default for SharedCollision {
    /// Just a ground plane at y = 0.
    fn default() -> Self {
        Self::new(AabbWorld::with_ground(0.0))
    }
}

/// Components for a new player standing at `feet`. Add a [`Camera`] to the local one.
#[must_use]
pub fn player_bundle(
    id: u32,
    feet: Vec3,
    cfg: &MoveConfig,
) -> (
    Player,
    MoveState,
    CurrentInput,
    Transform,
    PreviousTransform,
) {
    let state = MoveState::new(feet, cfg);
    let transform = Transform {
        translation: feet,
        rotation: state.body_rotation(),
        scale: Vec3::ONE,
    };
    (
        Player { id },
        state,
        CurrentInput::default(),
        transform,
        // Same as current: no interpolation from the origin on the first frame.
        PreviousTransform(transform),
    )
}

/// Spawn a player (see [`player_bundle`]).
pub fn spawn_player(world: &mut World, id: u32, feet: Vec3, cfg: &MoveConfig) -> Entity {
    world.spawn(player_bundle(id, feet, cfg))
}

/// FixedUpdate system: advance every player's movement by one tick.
///
/// # Panics
/// Panics if [`FixedDt`] is missing (the [`App`] always inserts it).
pub fn player_movement_system(world: &mut World) {
    // Copy/clone the resources out *before* querying: `world.query` borrows the whole
    // World mutably, so we can't hold `&MoveConfig` from the same World at the same time
    // (lg_ecs has no split borrows / `resource_scope` yet). Copying is cheap here.
    let dt = world.resource::<FixedDt>().expect("FixedDt resource").0;
    let cfg = world.resource::<MoveConfig>().copied().unwrap_or_default();
    let collision = world
        .resource::<SharedCollision>()
        .cloned()
        .unwrap_or_default();
    let collision: &dyn CollisionWorld = &*collision.0;
    // Jump pads / teleporters, if the level has any (cloned for the same borrow reason).
    // Applied in the same call as `step`, exactly like client prediction and the server
    // do (`step_with_volumes`), so offline play behaves like online play.
    let volumes = world
        .resource::<GameplayVolumes>()
        .cloned()
        .unwrap_or_default();

    // `&Player` is in the query only as a filter (lg_ecs has no `With<T>` yet).
    for (_player, state, input, transform, camera) in world.query::<(
        &Player,
        &mut MoveState,
        &CurrentInput,
        &mut Transform,
        Option<&mut Camera>,
    )>() {
        *state = step_with_volumes(state, &input.0, &cfg, collision, &volumes, dt);
        transform.translation = state.position;
        transform.rotation = state.body_rotation();
        if let Some(camera) = camera {
            camera.eye_height = state.eye_height;
            camera.pitch = state.pitch;
        }
    }
}

/// Adds player movement to FixedUpdate. Inserts a default [`MoveConfig`] and
/// [`SharedCollision`] (flat ground) unless already present.
pub struct MovementPlugin;

impl Plugin for MovementPlugin {
    fn build(&self, app: &mut App) {
        if app.world().resource::<MoveConfig>().is_none() {
            app.insert_resource(MoveConfig::default());
        }
        if app.world().resource::<SharedCollision>().is_none() {
            app.insert_resource(SharedCollision::default());
        }
        app.add_system(Stage::FixedUpdate, player_movement_system);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RenderSnapshot;
    use lg_math::Vec2;
    use std::time::Duration;

    #[test]
    fn players_move_and_render_smoothly() {
        let mut app = App::new(64);
        app.add_plugin(MovementPlugin);
        let cfg = MoveConfig::default();
        let p = spawn_player(app.world_mut(), 1, Vec3::ZERO, &cfg);
        app.world_mut().insert(p, Camera::default());
        app.world_mut()
            .get_mut::<CurrentInput>(p)
            .unwrap()
            .0
            .move_axis = Vec2::new(0.0, 1.0);

        let tick = Duration::from_secs(1) / 64;
        for _ in 0..64 {
            app.update(tick);
        }
        let state = *app.world().get::<MoveState>(p).unwrap();
        assert!(state.on_ground);
        assert!(
            state.position.z < -3.0,
            "moved forward: {}",
            state.position.z
        );
        let t = app.world().get::<Transform>(p).unwrap();
        assert_eq!(t.translation, state.position);

        // Half a tick later the snapshot sits between previous and current position.
        app.update(tick / 2);
        let prev = app
            .world()
            .get::<PreviousTransform>(p)
            .unwrap()
            .0
            .translation;
        let snap = app.world().resource::<RenderSnapshot>().unwrap();
        let drawn = snap.objects[0].transform.translation;
        assert!((drawn - prev.lerp(state.position, 0.5)).length() < 1e-5);
        let eye = snap.camera.transform.translation;
        assert!((eye.y - (drawn.y + cfg.stand_eye_height)).abs() < 1e-5);
    }

    #[test]
    fn non_players_are_not_moved() {
        let mut app = App::new(64);
        app.add_plugin(MovementPlugin);
        // Has MoveState but no Player marker: must be skipped.
        let e = app.world_mut().spawn((
            MoveState::new(Vec3::new(0.0, 5.0, 0.0), &MoveConfig::default()),
            CurrentInput::default(),
            Transform::IDENTITY,
        ));
        app.update(Duration::from_secs(1) / 64);
        assert_eq!(app.world().get::<MoveState>(e).unwrap().position.y, 5.0);
    }
}
