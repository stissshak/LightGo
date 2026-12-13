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

use lg_ecs::World;
use lg_engine::movement::{MoveConfig, MoveState};
use lg_engine::{
    App, AppExit, CurrentInput, CurrentTick, MovementPlugin, Player, SharedCollision, Stage,
    spawn_player,
};

// The room and the input script live in `lg_engine::demo`, so the golden-value test can
// run exactly the same scene (see `demo::tests::golden_demo_final_position`).
use lg_engine::demo::{HZ, SPAWN, TICKS, box_room, scripted_input};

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
    spawn_player(app.world_mut(), 1, SPAWN, &cfg);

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
