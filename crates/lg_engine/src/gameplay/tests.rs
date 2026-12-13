use lg_math::Quat;

use super::*;
use crate::movement::AabbWorld;
use crate::{PlayerInput, sim_math, step};

const DT: f32 = 1.0 / 64.0;

fn cfg() -> MoveConfig {
    MoveConfig::default()
}

/// A world with a pad (entity 0) at the origin and nothing else.
fn pad_world(launch_velocity: Vec3) -> (World, Entity) {
    let mut world = World::new();
    let pad = world.spawn((
        Transform {
            translation: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            scale: Vec3::new(2.0, 0.2, 2.0),
        },
        TriggerVolume::default(),
        JumpPad { launch_velocity },
    ));
    (world, pad)
}

fn no_names(_: &World, _: &str) -> Option<Transform> {
    None
}

/// Settle a player on flat ground at `feet`.
fn standing(feet: Vec3, ground: &AabbWorld) -> MoveState {
    let mut s = MoveState::new(feet, &cfg());
    for _ in 0..10 {
        s = step(&s, &PlayerInput::default(), &cfg(), ground, DT);
    }
    assert!(s.on_ground);
    s
}

#[test]
fn jump_pad_trajectory_reaches_target_apex_and_lands_on_target() {
    let ground = AabbWorld::with_ground(0.0);
    let from = Vec3::ZERO;
    let target = Vec3::new(0.0, 0.0, -12.0);
    let apex = 4.0;
    let v = JumpPad::launch_toward(from, target, apex, cfg().gravity);
    let (world, pad) = pad_world(v);
    let volumes = GameplayVolumes::from_world(&world, &no_names);
    assert_eq!(volumes.volumes.len(), 1);

    let mut s = standing(from, &ground);
    let mut max_y = s.position.y;
    let mut launched = false;
    let mut landed_at = None;
    for _ in 0..400 {
        let moved = step(&s, &PlayerInput::default(), &cfg(), &ground, DT);
        let (next, hit) = apply_volumes(&moved, &cfg(), &volumes, DT);
        if hit == Some(VolumeHit::Launched(pad)) {
            assert!(!launched, "the pad must fire once");
            launched = true;
        }
        s = next;
        max_y = max_y.max(s.position.y);
        if launched && s.on_ground && s.position.z < -1.0 {
            landed_at = Some(s.position);
            break;
        }
    }
    assert!(launched);
    // Half-gravity integration follows the exact parabola, so only the sampling at tick
    // boundaries (and the SKIN hover) separates us from the analytic apex.
    assert!((max_y - apex).abs() < 0.05, "apex {max_y} vs {apex}");
    let landed = landed_at.expect("landed");
    assert!(
        (landed.z - target.z).abs() < 0.3,
        "landed at {landed}, target {target}"
    );
}

#[test]
fn launch_toward_straight_up() {
    let v = JumpPad::launch_toward(Vec3::ZERO, Vec3::ZERO, 5.0, 20.0);
    assert_eq!(v.x, 0.0);
    assert_eq!(v.z, 0.0);
    assert!((v.y - (2.0f32 * 20.0 * 5.0).sqrt()).abs() < 1e-5);
}

#[test]
fn cooldown_blocks_relaunch_then_expires() {
    let (world, pad) = pad_world(Vec3::new(0.0, 8.0, 0.0));
    let volumes = GameplayVolumes::from_world(&world, &no_names);
    let s = MoveState::new(Vec3::new(0.0, 0.05, 0.0), &cfg());

    let (a, hit) = apply_volumes(&s, &cfg(), &volumes, DT);
    assert_eq!(hit, Some(VolumeHit::Launched(pad)));
    assert_eq!(a.trigger_cooldown, cooldown_ticks(DT));
    assert_eq!(cooldown_ticks(DT), 16, "0.25 s at 64 Hz");

    // Still inside the volume (we don't move it here): no re-launch while cooling down.
    let mut b = MoveState {
        velocity: Vec3::ZERO,
        ..a
    };
    for i in 1..16 {
        let (next, hit) = apply_volumes(&b, &cfg(), &volumes, DT);
        assert_eq!(hit, None, "tick {i}");
        assert_eq!(next.velocity, Vec3::ZERO);
        b = next;
    }
    let (c, hit) = apply_volumes(&b, &cfg(), &volumes, DT);
    assert_eq!(hit, Some(VolumeHit::Launched(pad)), "cooldown expired");
    assert_eq!(c.velocity.y, 8.0);
}

#[test]
fn teleporter_moves_faces_and_counts() {
    let mut world = World::new();
    let exit = Transform {
        translation: Vec3::new(20.0, 1.0, 5.0),
        // Turned 90 deg left: facing -X.
        rotation: sim_math::quat_from_rotation_y(std::f32::consts::FRAC_PI_2),
        scale: Vec3::ONE,
    };
    let tp = world.spawn((
        Transform::IDENTITY,
        TriggerVolume::default(),
        Teleporter {
            destination: "exit".into(),
            keep_velocity: true,
            exit_speed: 3.0,
        },
    ));
    let find = |_: &World, name: &str| (name == "exit").then_some(exit);
    let volumes = GameplayVolumes::from_world(&world, &find);
    assert!(volumes.unresolved.is_empty());

    let s = MoveState {
        velocity: Vec3::new(5.0, 0.0, 0.0),
        ..MoveState::new(Vec3::new(0.0, -0.2, 0.0), &cfg())
    };
    let (t, hit) = apply_volumes(&s, &cfg(), &volumes, DT);
    assert_eq!(hit, Some(VolumeHit::Teleported(tp)));
    assert_eq!(t.position, exit.translation);
    assert_eq!(t.teleport_seq, 1);
    assert!((t.yaw - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
    // keep_velocity: the 5 m/s horizontal speed now points along the exit's -Z (= -X).
    assert!((t.velocity - Vec3::new(-5.0, 0.0, 0.0)).length() < 1e-4);

    // A missing destination is reported, not silently mapped to the origin.
    world
        .get_mut::<Teleporter>(tp)
        .unwrap()
        .destination
        .push('?');
    let volumes = GameplayVolumes::from_world(&world, &find);
    assert!(volumes.volumes.is_empty());
    assert_eq!(volumes.unresolved.len(), 1);
}

#[test]
fn without_volumes_the_step_is_unchanged() {
    // Apart from the cooldown countdown, an empty volume list must not touch the state:
    // the golden movement test (and old replays) stay valid.
    let ground = AabbWorld::with_ground(0.0);
    let s = standing(Vec3::ZERO, &ground);
    let input = PlayerInput {
        move_axis: lg_math::Vec2::new(0.3, 1.0),
        ..PlayerInput::default()
    };
    let plain = step(&s, &input, &cfg(), &ground, DT);
    let full = step_with_volumes(&s, &input, &cfg(), &ground, &GameplayVolumes::default(), DT);
    assert_eq!(plain, full);
}
