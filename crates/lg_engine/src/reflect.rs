//! Reflection registration for the engine's components.
//!
//! The components themselves carry `#[derive(lg_reflect::Reflect)]` next to their
//! definitions; this module just lists which of them the editor / LLM command API
//! (`lg_command`) may see. Registering is explicit (not automatic for every derive)
//! because only *registered* types can be looked up by name at runtime: the registry is
//! filled by code that runs, and Rust has no "run this for every type with a derive".
//!
//! Level pieces (`StaticMesh`, `BoxCollider`, `MaterialOverride`, see `level`) are
//! registered too: moving and recoloring the level is the main thing tools do.
//!
//! Lights (`DirectionalLight`, `PointLight`, `SpotLight`, see `lights`) are registered
//! too, so tools can add and tune them like any level piece.
//!
//! Arena gameplay volumes (`TriggerVolume`, `JumpPad`, `Teleporter`, see `gameplay`) are
//! registered so the editor and tools can place and tune them; scene files save them.
//! So is `GiVolume` (the box of global illumination probes, see `gi`).
//!
//! Resources: `MoveConfig` (movement tuning), so a tool can try "gravity 15" live with
//! `set_resource` (and undo it); `RenderSettings` (denoiser, debug views, anti-aliasing, render scale: rendering
//! only, not saved in scenes); `Environment` (sky, ambient, exposure), which scene files
//! also save (`register_scene_resource`: it describes the level, unlike movement tuning).
//!
//! Not registered on purpose: `CurrentInput` (per-tick network input, overwritten every
//! tick; editing it from a tool makes no sense).

use std::sync::OnceLock;

use lg_ecs::World;
use lg_math::Transform;
use lg_reflect::{ReflectWorldExt, TypeRegistry};

use crate::gameplay::{JumpPad, Teleporter, TriggerVolume};
use crate::exposure::ExposureZone;
use crate::gi::GiVolume;
use crate::interp::{Camera, PreviousTransform};
use crate::level::{BoxCollider, MaterialOverride, StaticMesh};
use crate::lights::{DirectionalLight, Environment, PointLight, SpotLight};
use crate::movement::{MoveConfig, MoveState};
use crate::pickup::Pickup;
use crate::player::Player;
use crate::render_settings::RenderSettings;

/// Add the engine's components to `registry`.
pub fn register_types(registry: &mut TypeRegistry) {
    registry
        .register::<Transform>()
        .register::<PreviousTransform>()
        .register::<Camera>()
        .register::<Player>()
        .register::<MoveState>()
        .register::<StaticMesh>()
        .register::<BoxCollider>()
        .register::<MaterialOverride>()
        .register::<DirectionalLight>()
        .register::<PointLight>()
        .register::<SpotLight>()
        .register::<TriggerVolume>()
        .register::<JumpPad>()
        .register::<Teleporter>()
        .register::<Pickup>()
        .register::<GiVolume>()
        .register::<ExposureZone>()
        .register_resource::<MoveConfig>()
        .register_resource::<RenderSettings>()
        .register_scene_resource::<Environment>();
}

/// The game's own reflected types ([`set_game_types`]), added after the engine's.
static GAME_TYPES: OnceLock<fn(&mut TypeRegistry)> = OnceLock::new();

/// Make [`register_world_types`] also register a game's components and resources, so
/// they appear in the editor's inspector and Add Component menu, in MCP tools, and in
/// scene files, everywhere a world is created. The game launcher calls this once at
/// startup (`lg_game::project::install`); later calls are ignored (returns `false`).
///
/// Why a hook instead of an argument? Worlds are created in many places (the client's
/// level world, the editor's edit and play worlds, tests); every one of them calls
/// `register_world_types`. A process runs one game, so one function pointer set at
/// startup reaches all of them without threading the game through each constructor.
/// A plain `fn` pointer (not a closure) keeps it `'static` and `Sync` for free.
pub fn set_game_types(register: fn(&mut TypeRegistry)) -> bool {
    GAME_TYPES.set(register).is_ok()
}

/// The engine's types ([`register_types`]) plus the installed game's
/// ([`set_game_types`]), on the world's [`TypeRegistry`] resource (inserted if missing).
pub fn register_world_types(world: &mut World) {
    let registry = world.registry_mut();
    register_types(registry);
    if let Some(game_types) = GAME_TYPES.get() {
        game_types(registry);
    }
}

#[cfg(test)]
mod tests {
    use lg_math::Vec3;
    use lg_reflect::{Reflect, Value};

    use super::*;
    use crate::player::spawn_player;

    #[test]
    fn engine_components_round_trip_through_the_registry() {
        let mut world = World::new();
        register_world_types(&mut world);
        let e = spawn_player(
            &mut world,
            3,
            Vec3::new(1.0, 2.0, 3.0),
            &MoveConfig::default(),
        );
        world.insert(e, Camera::default());

        let registry = world.registry().unwrap().clone();
        let comps = registry.components_of(&world, e).unwrap();
        let names: Vec<&str> = comps.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "Camera",
                "MoveState",
                "Player",
                "PreviousTransform",
                "Transform"
            ]
        );
        // CurrentInput is deliberately not reflected.
        assert_eq!(registry.unreflected_of(&world, e).len(), 1);

        // Rebuild every component from its value on a fresh entity: identical.
        let copy = world.spawn(());
        for (name, value) in &comps {
            registry
                .get(name)
                .unwrap()
                .insert(&mut world, copy, value)
                .unwrap();
        }
        assert_eq!(world.get::<MoveState>(copy), world.get::<MoveState>(e));
        assert_eq!(world.get::<Camera>(copy), world.get::<Camera>(e));
        assert_eq!(
            world.get::<PreviousTransform>(copy),
            world.get::<PreviousTransform>(e)
        );

        // Docs come from the `///` comments.
        let cam = Camera::schema();
        assert_eq!(
            cam.field("fov_y").unwrap().docs.as_deref(),
            Some("Vertical field of view in radians.")
        );
        // PreviousTransform is transparent: it looks exactly like a Transform.
        assert_eq!(
            PreviousTransform(Transform::IDENTITY).to_value(),
            Transform::IDENTITY.to_value()
        );
        // Player id is read-only.
        let player = registry.get("Player").unwrap();
        assert!(player.set_path(&mut world, e, "id", Value::Int(9)).is_err());
    }
}
