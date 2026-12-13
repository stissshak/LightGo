//! The scripted demo scene shared by the `sim_demo` example and the golden-value test.
//!
//! Why is this in the library and not just in the example? The golden test
//! (`golden_demo_final_position`) must run *exactly* the same scene and input script as the
//! demo, so that "the demo still ends at the same spot, bit for bit" is checked by
//! `cargo test`. If someone changes the movement math, the libm version or the platform,
//! that test fails and tells them client/server agreement may be at risk.

use lg_core::Tick;
use lg_math::{Vec2, Vec3};

use crate::input::PlayerInput;
use crate::movement::{Aabb, AabbWorld};

/// Simulation rate of the demo (ticks per second).
pub const HZ: u32 = 64;
/// Demo length: 5 simulated seconds.
pub const TICKS: u32 = 5 * HZ;
/// Where the demo player spawns (feet).
pub const SPAWN: Vec3 = Vec3::new(0.0, 0.0, 8.0);

/// A closed room: floor at y = 0, walls 4 m high, inner area x in [-3, 8], z in [-12, 10].
#[must_use]
pub fn box_room() -> AabbWorld {
    let (x0, x1, z0, z1, h, t) = (-3.0, 8.0, -12.0, 10.0, 4.0, 1.0);
    AabbWorld::with_ground(0.0).with_boxes([
        Aabb::new(Vec3::new(x0 - t, 0.0, z0 - t), Vec3::new(x0, h, z1 + t)), // west
        Aabb::new(Vec3::new(x1, 0.0, z0 - t), Vec3::new(x1 + t, h, z1 + t)), // east
        Aabb::new(Vec3::new(x0, 0.0, z0 - t), Vec3::new(x1, h, z0)),         // north (far)
        Aabb::new(Vec3::new(x0, 0.0, z1), Vec3::new(x1, h, z1 + t)),         // south
    ])
}

/// The scripted "player". A real client would sample the keyboard/mouse here instead.
/// It only depends on the tick number, so the run is fully reproducible.
///
/// - ticks 0..64: walk forward;
/// - 64..224: air-strafe jumping (strafe right, turn right, re-press jump every other tick);
/// - afterwards: walk forward-right into the west wall and slide along it.
#[must_use]
pub fn scripted_input(tick: Tick) -> PlayerInput {
    let t = tick.0;
    let mut input = PlayerInput {
        tick,
        ..Default::default()
    };
    match t {
        0..64 => input.move_axis = Vec2::new(0.0, 1.0),
        64..224 => {
            // Air strafing: hold strafe-right, keep turning right, re-jump on landing.
            // Turning keeps the wish direction nearly perpendicular to the velocity, so the
            // air acceleration keeps adding speed (see docs/learn/04).
            input.move_axis = Vec2::new(1.0, 0.0);
            input.look_delta = Vec2::new(-0.03, 0.0); // + yaw = turn left, so - = right
            // Pressing on every other tick = a fresh press within 1 tick of landing.
            input.jump = t.is_multiple_of(2);
        }
        _ => input.move_axis = Vec2::new(1.0, 1.0),
    }
    // Simulate exactly what would arrive over the network.
    input.quantized()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::movement::{MoveConfig, MoveState, step};
    use crate::{App, CurrentInput, CurrentTick, MovementPlugin, Player, SharedCollision, Stage};

    /// Run the demo with plain `step` calls. `App` numbers the first tick 1 (the clock
    /// advances before FixedUpdate runs), so we do the same.
    fn run_pure() -> MoveState {
        let cfg = MoveConfig::default();
        let world = box_room();
        let dt = 1.0 / HZ as f32;
        let mut s = MoveState::new(SPAWN, &cfg);
        for t in 1..=TICKS {
            s = step(&s, &scripted_input(Tick(t)), &cfg, &world, dt);
        }
        s
    }

    /// Golden values: the exact bits of the demo's final state on the reference machine
    /// (Linux x86_64, libm 0.2.16). They must be identical on *every* platform, because
    /// that's what lets the server agree with a Windows client's prediction.
    ///
    /// If this fails after an intentional change to movement (new tuning, different
    /// collision), re-run the test, check the demo still behaves (`cargo run -p lg_engine
    /// --example sim_demo`), and update the constants. If it fails *without* a movement
    /// change (new OS, compiler, glam or libm version), that's a determinism bug: find it.
    #[test]
    fn golden_demo_final_position() {
        let s = run_pure();
        let got = [
            s.position.x.to_bits(),
            s.position.y.to_bits(),
            s.position.z.to_bits(),
            s.yaw.to_bits(),
        ];
        let expected: [u32; 4] = GOLDEN;
        assert_eq!(
            got, expected,
            "final pos {:?} yaw {} (bits {got:#010x?})",
            s.position, s.yaw
        );
    }

    /// Final (position.x, position.y, position.z, yaw) bits after [`TICKS`] ticks:
    /// about (-2.590, 0.010, -2.183), yaw 1.482 rad.
    const GOLDEN: [u32; 4] = [0xc025_c28f, 0x3c23_d6f8, 0xc00b_b7f5, 0x3fbd_ac9a];

    /// The ECS path (App + MovementPlugin, like the example) gives the same bits as the
    /// plain loop: the glue adds no hidden state.
    #[test]
    fn app_matches_pure_step() {
        fn input_system(world: &mut lg_ecs::World) {
            let tick = world.resource::<CurrentTick>().unwrap().0;
            for (_p, input) in world.query::<(&Player, &mut CurrentInput)>() {
                input.0 = scripted_input(tick);
            }
        }
        let cfg = MoveConfig::default();
        let mut app = App::new(HZ);
        app.insert_resource(cfg);
        app.insert_resource(SharedCollision::new(box_room()));
        app.add_system(Stage::FixedUpdate, input_system);
        app.add_plugin(MovementPlugin);
        crate::spawn_player(app.world_mut(), 1, SPAWN, &cfg);
        let tick = Duration::from_secs(1) / HZ;
        while app.current_tick().0 < TICKS {
            app.update(tick);
        }
        assert_eq!(app.current_tick().0, TICKS);
        let s = *app.world().query_ref::<&MoveState>().next().unwrap();
        assert_eq!(s, run_pure());
    }
}
