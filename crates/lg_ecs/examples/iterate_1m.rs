//! Rough iteration benchmark: 1M entities with (Position, Velocity).
//!
//! Run with optimizations, otherwise the numbers are meaningless:
//! `cargo run --release -p lg_ecs --example iterate_1m`
//!
//! Half the entities also carry a `Health` component, so the query has to walk two
//! archetypes; a few with only `Position` must be skipped.

use std::hint::black_box;
use std::time::Instant;

use lg_ecs::World;

#[derive(Clone, Copy)]
struct Position([f32; 3]);
#[derive(Clone, Copy)]
struct Velocity([f32; 3]);
struct Health(#[allow(dead_code)] u32);

const N: usize = 1_000_000;
const DT: f32 = 1.0 / 64.0;

fn main() {
    let mut world = World::new();

    let t = Instant::now();
    for i in 0..N {
        let p = Position([i as f32, 0.0, 0.0]);
        let v = Velocity([1.0, 2.0, 3.0]);
        if i % 2 == 0 {
            world.spawn((p, v));
        } else {
            world.spawn((p, v, Health(100)));
        }
    }
    for i in 0..1000 {
        world.spawn((Position([i as f32, 0.0, 0.0]),));
    }
    println!("spawn {N} entities: {:?}", t.elapsed());

    // Warm-up pass (page faults, caches), then timed passes.
    integrate(&mut world);
    let passes = 20;
    let mut best = f64::MAX;
    let mut total = 0.0;
    for _ in 0..passes {
        let t = Instant::now();
        let n = integrate(&mut world);
        let ms = t.elapsed().as_secs_f64() * 1e3;
        assert_eq!(n, N);
        best = best.min(ms);
        total += ms;
    }
    println!(
        "query (&mut Position, &Velocity) over {N} entities: best {best:.3} ms, mean {:.3} ms ({passes} passes)",
        total / passes as f64
    );
    println!("≈ {:.2} ns/entity (best)", best * 1e6 / N as f64);
}

/// One "movement system" pass. Returns how many entities it touched.
fn integrate(world: &mut World) -> usize {
    let mut n = 0;
    for (pos, vel) in world.query::<(&mut Position, &Velocity)>() {
        for k in 0..3 {
            pos.0[k] += vel.0[k] * DT;
        }
        n += 1;
    }
    black_box(n)
}
