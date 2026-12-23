use super::*;
use lg_core::Tick;

const DT: f32 = 1.0 / 64.0;

fn cfg() -> MoveConfig {
    MoveConfig::default()
}

fn forward_input() -> PlayerInput {
    PlayerInput {
        move_axis: Vec2::new(0.0, 1.0),
        ..PlayerInput::default()
    }
}

/// Run `ticks` steps with the same input, returning the final state.
fn run(
    mut s: MoveState,
    input: &PlayerInput,
    world: &dyn CollisionWorld,
    ticks: usize,
) -> MoveState {
    for _ in 0..ticks {
        s = step(&s, input, &cfg(), world, DT);
    }
    s
}

/// A player standing on flat ground at the origin (already settled).
fn settled(world: &dyn CollisionWorld) -> MoveState {
    run(
        MoveState::new(Vec3::ZERO, &cfg()),
        &PlayerInput::default(),
        world,
        2,
    )
}

#[test]
fn standing_still_stays_put() {
    let world = AabbWorld::with_ground(0.0);
    let s0 = settled(&world);
    assert!(s0.on_ground);
    let s1 = run(s0, &PlayerInput::default(), &world, 640);
    assert_eq!(s1, s0, "10 s of no input must change nothing");
    assert_eq!(s1.position.y, SKIN);
}

#[test]
fn reaches_but_does_not_exceed_max_speed() {
    let world = AabbWorld::with_ground(0.0);
    let mut s = settled(&world);
    let mut max_seen = 0.0f32;
    for _ in 0..192 {
        s = step(&s, &forward_input(), &cfg(), &world, DT);
        max_seen = max_seen.max(s.horizontal_speed());
    }
    assert!(max_seen <= cfg().max_speed + 1e-4, "max {max_seen}");
    assert!((s.horizontal_speed() - cfg().max_speed).abs() < 1e-3);
    // Moving toward -Z (yaw 0 = forward is -Z).
    assert!(s.position.z < -10.0 && s.position.x.abs() < 1e-4);

    // Diagonal input is not faster.
    let diag = PlayerInput {
        move_axis: Vec2::new(1.0, 1.0),
        ..PlayerInput::default()
    };
    let s = run(settled(&world), &diag, &world, 192);
    assert!(s.horizontal_speed() <= cfg().max_speed + 1e-4);
}

#[test]
fn friction_stops_the_player() {
    let world = AabbWorld::with_ground(0.0);
    let s = run(settled(&world), &forward_input(), &world, 128);
    // Release: with friction 6 and stop speed 2.5, 7 m/s dies in well under a second.
    let s = run(s, &PlayerInput::default(), &world, 64);
    assert_eq!(s.velocity, Vec3::ZERO);
    let p = s.position;
    let s = run(s, &PlayerInput::default(), &world, 64);
    assert_eq!(s.position, p);
}

#[test]
fn jump_apex_matches_config() {
    let world = AabbWorld::with_ground(0.0);
    let mut s = settled(&world);
    let start_y = s.position.y;
    let jump = PlayerInput {
        jump: true,
        ..PlayerInput::default()
    };
    let mut apex = start_y;
    let mut landed_after = None;
    for i in 0..128 {
        s = step(&s, &jump, &cfg(), &world, DT);
        apex = apex.max(s.position.y);
        if i > 0 && s.on_ground {
            landed_after = Some(i);
            break;
        }
    }
    let height = apex - start_y;
    assert!(
        (height - cfg().jump_height).abs() < 0.01,
        "apex {height} vs {}",
        cfg().jump_height
    );
    // Flight time = 2 v / g = 2 * sqrt(2*20*1)/20 ~ 0.632 s ~ 40 ticks.
    let ticks = landed_after.expect("must land");
    assert!((39..=42).contains(&ticks), "landed after {ticks} ticks");
    // Holding jump does not re-jump without auto-bhop.
    let s = run(s, &jump, &world, 10);
    assert!(s.on_ground);
}

#[test]
fn walls_block_and_player_slides_along() {
    // Wall at x in [2, 3], very long along z.
    let mut world = AabbWorld::with_ground(0.0);
    world.add_box(Aabb::new(
        Vec3::new(2.0, 0.0, -100.0),
        Vec3::new(3.0, 3.0, 100.0),
    ));
    // Walk forward-right (yaw 0: forward = -Z, right = +X) into the wall.
    let input = PlayerInput {
        move_axis: Vec2::new(1.0, 1.0),
        ..PlayerInput::default()
    };
    let s = run(settled(&world), &input, &world, 192);
    let limit = 2.0 - cfg().half_width;
    assert!(s.position.x < limit, "x {} went through", s.position.x);
    assert!(
        s.position.x > limit - 2.0 * SKIN,
        "x {} not against wall",
        s.position.x
    );
    assert!(
        s.position.z < -8.0,
        "should slide along -Z, z = {}",
        s.position.z
    );
    assert!(s.velocity.x.abs() < 1e-4);
    assert!(s.on_ground);
    // Sliding along the wall must not be faster than running freely.
    assert!(
        s.horizontal_speed() <= cfg().max_speed + 1e-4,
        "speed {}",
        s.horizontal_speed()
    );
}

#[test]
fn climbs_low_step_but_not_high_one() {
    let walk_into_step = |height: f32| {
        let mut world = AabbWorld::with_ground(0.0);
        // Step face at z = -1 (we walk toward -Z).
        world.add_box(Aabb::new(
            Vec3::new(-5.0, 0.0, -10.0),
            Vec3::new(5.0, height, -1.0),
        ));
        run(settled(&world), &forward_input(), &world, 96)
    };

    let low = walk_into_step(0.3);
    assert!(low.on_ground);
    assert!(
        (low.position.y - (0.3 + SKIN)).abs() < 1e-3,
        "y {}",
        low.position.y
    );
    assert!(low.position.z < -3.0, "z {}", low.position.z);

    let high = walk_into_step(0.6);
    assert!(high.position.y < 0.1, "y {}", high.position.y);
    assert!(
        high.position.z > -1.0 + cfg().half_width - 1e-3,
        "z {}",
        high.position.z
    );
}

#[test]
fn slope_limit() {
    // Plane through the origin tilted by `deg` around Z.
    let slope_world = |deg: f32| {
        let a = deg.to_radians();
        AabbWorld {
            boxes: vec![],
            half_spaces: vec![HalfSpace {
                normal: Vec3::new(sim_math::sin(a), sim_math::cos(a), 0.0),
                distance: 0.0,
            }],
        }
    };
    let drop_on = |world: &AabbWorld| {
        run(
            MoveState::new(Vec3::new(0.0, 3.0, 0.0), &cfg()),
            &PlayerInput::default(),
            world,
            192,
        )
    };

    let gentle = slope_world(30.0);
    let s = drop_on(&gentle);
    assert!(s.on_ground, "30 deg slope is walkable");
    let later = run(s, &PlayerInput::default(), &gentle, 128);
    assert!(
        (later.position - s.position).length() < 1e-4,
        "must not creep down a walkable slope"
    );

    let steep = slope_world(60.0);
    let s = drop_on(&steep);
    assert!(!s.on_ground, "60 deg slope is not ground");
    assert!(
        s.position.x > 1.0,
        "slides downhill (+X), x = {}",
        s.position.x
    );
}

#[test]
fn crouch_is_slower_lower_and_needs_headroom() {
    let mut world = AabbWorld::with_ground(0.0);
    let crouch_fwd = PlayerInput {
        move_axis: Vec2::new(0.0, 1.0),
        crouch: true,
        ..PlayerInput::default()
    };
    let s = run(settled(&world), &crouch_fwd, &world, 128);
    assert!(s.crouched);
    assert!((s.horizontal_speed() - cfg().max_speed * cfg().crouch_speed_factor).abs() < 1e-3);
    assert!((s.eye_height - cfg().crouch_eye_height).abs() < 1e-6);

    // Low ceiling right above a crouched player: releasing crouch must not stand up.
    world.add_box(Aabb::new(
        Vec3::new(-5.0, 1.5, -5.0),
        Vec3::new(5.0, 2.0, 5.0),
    ));
    let crouched = run(
        settled(&world),
        &PlayerInput {
            move_axis: Vec2::ZERO,
            ..crouch_fwd
        },
        &world,
        4,
    );
    let s = run(crouched, &PlayerInput::default(), &world, 32);
    assert!(s.crouched, "no headroom: stays crouched");
    let open = AabbWorld::with_ground(0.0);
    let s = run(crouched, &PlayerInput::default(), &open, 64);
    assert!(!s.crouched);
    assert!((s.eye_height - cfg().stand_eye_height).abs() < 1e-6);
}

#[test]
fn look_accumulates_and_pitch_clamps() {
    let world = AabbWorld::with_ground(0.0);
    let look = PlayerInput {
        look_delta: Vec2::new(0.1, 0.1),
        ..PlayerInput::default()
    };
    let s = run(settled(&world), &look, &world, 100);
    assert_eq!(s.pitch, cfg().max_pitch);
    // 100 * 0.1 = 10 rad, wrapped to [-pi, pi).
    let expected = wrap_angle(10.0);
    assert!(
        (s.yaw - expected).abs() < 1e-4,
        "yaw {} vs {expected}",
        s.yaw
    );
    assert!((-PI..PI).contains(&s.yaw));
}

#[test]
fn air_strafing_gains_speed() {
    // No gravity, far from the ground: pure air movement.
    let world = AabbWorld::new();
    let cfg = MoveConfig {
        gravity: 0.0,
        ..cfg()
    };
    let mut s = MoveState::new(Vec3::new(0.0, 100.0, 0.0), &cfg);
    s.velocity = Vec3::new(0.0, 0.0, -cfg.max_speed);
    // Hold strafe-right and turn right, like a real strafe jump.
    let input = PlayerInput {
        move_axis: Vec2::new(1.0, 0.0),
        look_delta: Vec2::new(-0.03, 0.0),
        ..PlayerInput::default()
    };
    for _ in 0..64 {
        s = step(&s, &input, &cfg, &world, DT);
    }
    assert!(
        s.horizontal_speed() > cfg.max_speed + 1.0,
        "speed {}",
        s.horizontal_speed()
    );

    // Holding forward in the air does NOT gain speed beyond the cap.
    let mut s = MoveState::new(Vec3::new(0.0, 100.0, 0.0), &cfg);
    s.velocity = Vec3::new(0.0, 0.0, -cfg.max_speed);
    for _ in 0..64 {
        s = step(&s, &forward_input(), &cfg, &world, DT);
    }
    assert!((s.horizontal_speed() - cfg.max_speed).abs() < 1e-4);
}

/// Pseudo-random but reproducible input script (a tiny LCG, so no `rand` dependency).
fn scripted_inputs(n: u32) -> Vec<PlayerInput> {
    let mut seed: u32 = 0x1234_5678;
    let mut next = move || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f32::from((seed >> 16) as u16) / 65535.0 * 2.0 - 1.0
    };
    (0..n)
        .map(|i| {
            PlayerInput {
                tick: Tick(i),
                move_axis: Vec2::new(next(), next()),
                look_delta: Vec2::new(next() * 0.05, next() * 0.02),
                jump: next() > 0.6,
                crouch: next() > 0.8,
                ..PlayerInput::default()
            }
            // Simulate exactly what the server will see.
            .quantized()
        })
        .collect()
}

fn bits(s: &MoveState) -> Vec<u32> {
    let v = |v: Vec3| [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()];
    let mut out = Vec::new();
    out.extend(v(s.position));
    out.extend(v(s.velocity));
    out.extend(v(s.ground_normal));
    out.extend([
        s.yaw.to_bits(),
        s.pitch.to_bits(),
        s.eye_height.to_bits(),
        u32::from(s.on_ground),
        u32::from(s.crouched),
        u32::from(s.jump_held),
    ]);
    out
}

#[test]
fn deterministic_bit_identical() {
    let mut world = AabbWorld::with_ground(0.0);
    for i in 0..6 {
        let x = i as f32 * 3.0 - 9.0;
        world.add_box(Aabb::new(
            Vec3::new(x, 0.0, -4.0 - i as f32),
            Vec3::new(x + 1.5, 0.3 * i as f32, -2.0 - i as f32),
        ));
    }
    let inputs = scripted_inputs(2000);

    let simulate = || {
        let mut s = MoveState::new(Vec3::ZERO, &cfg());
        let mut trace = Vec::with_capacity(inputs.len());
        for input in &inputs {
            s = step(&s, input, &cfg(), &world, DT);
            trace.push(bits(&s));
        }
        trace
    };
    let a = simulate();
    let b = simulate();
    assert_eq!(a, b);

    // Re-simulating from a mid-way state (what client reconciliation does) also matches.
    let mut s = MoveState::new(Vec3::ZERO, &cfg());
    for input in &inputs[..1000] {
        s = step(&s, input, &cfg(), &world, DT);
    }
    let resumed = s;
    let mut s2 = resumed;
    for (i, input) in inputs[1000..].iter().enumerate() {
        s2 = step(&s2, input, &cfg(), &world, DT);
        assert_eq!(bits(&s2), a[1000 + i]);
    }
}

#[test]
fn holding_jump_does_not_rejump_on_landing() {
    // Owner decision: no auto-bunnyhop. Each jump needs a fresh press, so holding the key
    // through a landing must leave you on the ground; releasing for one tick and pressing
    // again jumps.
    assert!(!cfg().auto_bunnyhop, "default config must not auto-bhop");
    let world = AabbWorld::with_ground(0.0);
    let jump = PlayerInput {
        jump: true,
        ..PlayerInput::default()
    };
    let mut s = settled(&world);
    // Hold jump for 2 s: exactly one take-off, then grounded for the rest.
    let mut takeoffs = 0;
    for _ in 0..128 {
        let before = s.on_ground;
        s = step(&s, &jump, &cfg(), &world, DT);
        if before && !s.on_ground {
            takeoffs += 1;
        }
    }
    assert_eq!(takeoffs, 1, "held jump must not re-jump after landing");
    assert!(s.on_ground && s.jump_held);
    assert_eq!(s.velocity.y, 0.0);

    // Release for one tick, press again: jumps.
    s = step(&s, &PlayerInput::default(), &cfg(), &world, DT);
    assert!(s.on_ground && !s.jump_held);
    s = step(&s, &jump, &cfg(), &world, DT);
    assert!(!s.on_ground && s.velocity.y > 0.0, "fresh press jumps");

    // With auto_bunnyhop enabled (not our default), holding re-jumps.
    let bhop = MoveConfig {
        auto_bunnyhop: true,
        ..cfg()
    };
    let mut s = settled(&world);
    let mut takeoffs = 0;
    for _ in 0..128 {
        let before = s.on_ground;
        s = step(&s, &jump, &bhop, &world, DT);
        if before && !s.on_ground {
            takeoffs += 1;
        }
    }
    assert!(takeoffs >= 2, "auto-bhop re-jumps, got {takeoffs}");
}

#[test]
fn validate_accepts_defaults_and_odd_gameplay_choices() {
    cfg().validate().unwrap();
    for c in [
        MoveConfig {
            gravity: 0.0, // space level
            friction: 0.0,
            ..cfg()
        },
        MoveConfig {
            gravity: -5.0,
            max_pitch: 0.0,
            eye_height_speed: 0.0,
            crouch_height: 1.8, // crouching does nothing
            ..cfg()
        },
    ] {
        c.validate().unwrap();
    }
}

/// Every config `validate` accepts must step without panicking: the limits of the clamps
/// in `step` are the reason `validate` exists.
#[test]
fn validate_rejects_what_step_cannot_handle() {
    let bad = [
        MoveConfig {
            max_pitch: -0.1,
            ..cfg()
        },
        MoveConfig {
            max_pitch: 2.0,
            ..cfg()
        },
        MoveConfig {
            eye_height_speed: -1.0,
            ..cfg()
        },
        MoveConfig {
            half_width: 0.0,
            ..cfg()
        },
        MoveConfig {
            crouch_height: 2.0,
            ..cfg()
        },
        MoveConfig {
            gravity: f32::NAN,
            ..cfg()
        },
        MoveConfig {
            step_height: f32::INFINITY,
            ..cfg()
        },
    ];
    for c in bad {
        assert!(c.validate().is_err(), "{c:?}");
    }
}
