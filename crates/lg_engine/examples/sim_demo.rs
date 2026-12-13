//! Headless simulation demo: one player in a box room, driven by a scripted input.
//!
//! Script (64 Hz, 5 simulated seconds = 320 ticks):
//! - 0.0 - 1.0 s: walk forward (accelerate to max ground speed);
//! - 1.0 - 3.5 s: air-strafe jumping: hold strafe-right, keep turning right, re-press jump
//!   on landing. Speed climbs above the 7 m/s ground limit, until the player clips the east
//!   wall mid-air (speed drops: the into-wall part of the velocity is removed);
//! - 3.5 - 5.0 s: walk forward-right into the west wall and slide along it.
//!
//! Expect: ~7.0 m/s at 0.5 s, ~8.4 m/s at 2.0 s, x pinned at -2.6 (wall at -3 minus the
//! 0.4 m half width) near the end.
//!
//! Run: `cargo run -p lg_engine --example sim_demo`
//! Add `-- --realtime` to drive it with `App::run_headless` (takes 5 real seconds, like a
//! dedicated server would), `-- --every-tick` to print every tick.

use std::time::Duration;

use lg_core::Tick;
use lg_ecs::World;
use lg_engine::movement::{Aabb, AabbWorld, MoveConfig, MoveState};
use lg_engine::{
    App, AppExit, CurrentInput, CurrentTick, MovementPlugin, Player, SharedCollision, Stage,
    spawn_player,
};
use lg_math::{Vec2, Vec3};

const HZ: u32 = 64;
const TICKS: u32 = 5 * HZ;

/// A closed room: floor at y = 0, walls 4 m high, inner area x in [-3, 8], z in [-12, 10].
fn box_room() -> AabbWorld {
    let mut w = AabbWorld::with_ground(0.0);
    let (x0, x1, z0, z1, h, t) = (-3.0, 8.0, -12.0, 10.0, 4.0, 1.0);
    w.add_box(Aabb::new(
        Vec3::new(x0 - t, 0.0, z0 - t),
        Vec3::new(x0, h, z1 + t),
    )); // west
    w.add_box(Aabb::new(
        Vec3::new(x1, 0.0, z0 - t),
        Vec3::new(x1 + t, h, z1 + t),
    )); // east
    w.add_box(Aabb::new(Vec3::new(x0, 0.0, z0 - t), Vec3::new(x1, h, z0))); // north (far)
    w.add_box(Aabb::new(Vec3::new(x0, 0.0, z1), Vec3::new(x1, h, z1 + t))); // south
    w
}

/// The scripted "player". A real client would sample the keyboard/mouse here instead.
/// Note it only depends on the tick number, so the run is fully reproducible.
fn scripted_input(tick: Tick) -> lg_engine::PlayerInput {
    let t = tick.0;
    let mut input = lg_engine::PlayerInput {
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

fn input_system(world: &mut World) {
    let tick = world.resource::<CurrentTick>().unwrap().0;
    for (_player, input) in world.query::<(&Player, &mut CurrentInput)>() {
        input.0 = scripted_input(tick);
    }
}

/// Present when `--every-tick` was passed.
struct EveryTick;

fn report_system(world: &mut World) {
    let tick = world.resource::<CurrentTick>().unwrap().0;
    if tick.0.is_multiple_of(32) || tick.0 == 1 || world.resource::<EveryTick>().is_some() {
        for (player, s) in world.query_ref::<(&Player, &MoveState)>() {
            println!(
                "tick {:>3} ({:4.2} s) player {}: pos ({:>6.2}, {:>5.2}, {:>6.2})  speed {:>5.2} m/s  {}{}",
                tick.0,
                tick.0 as f32 / HZ as f32,
                player.id,
                s.position.x,
                s.position.y,
                s.position.z,
                s.horizontal_speed(),
                if s.on_ground { "ground" } else { "air" },
                if s.crouched { " crouched" } else { "" },
            );
        }
    }
    if tick.0 >= TICKS {
        world.insert_resource(AppExit);
    }
}

fn main() {
    lg_core::log_init::init();
    let realtime = std::env::args().any(|a| a == "--realtime");

    let mut app = App::new(HZ);
    if std::env::args().any(|a| a == "--every-tick") {
        app.insert_resource(EveryTick);
    }
    let cfg = MoveConfig::default();
    app.insert_resource(cfg);
    app.insert_resource(SharedCollision::new(box_room()));
    // Order matters: input, then movement, then reporting.
    app.add_system(Stage::FixedUpdate, input_system);
    app.add_plugin(MovementPlugin);
    app.add_system(Stage::FixedUpdate, report_system);
    spawn_player(app.world_mut(), 1, Vec3::new(0.0, 0.0, 8.0), &cfg);

    if realtime {
        app.run_headless(HZ);
    } else {
        // Simulated time: feed exactly one tick of "frame time" per update, as fast as
        // the CPU allows.
        let tick = Duration::from_secs(1) / HZ;
        while app.world().resource::<AppExit>().is_none() {
            app.update(tick);
        }
    }

    let s = app
        .world()
        .query_ref::<&MoveState>()
        .next()
        .copied()
        .unwrap();
    println!(
        "done after {} ticks: pos ({:.3}, {:.3}, {:.3}), yaw {:.3} rad",
        app.current_tick().0,
        s.position.x,
        s.position.y,
        s.position.z,
        s.yaw
    );
}
