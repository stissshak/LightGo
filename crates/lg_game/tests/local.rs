//! Local play ([`LocalHost`]): the server's rules in-process, as the offline client and
//! the editor's Play mode run them.
//!
//! - the player, hurt, walks over a health pack: the server heals them, the pack
//!   respawns, and the local session's HUD shows the new health;
//! - in-process demo bots fight with rifles: some bot takes damage, dies and respawns;
//! - the overhead of hosting a server + sessions in-process is small (printed).

use std::time::{Duration, Instant};

use lg_core::Tick;
use lg_ecs::World;
use lg_engine::demo::box_room;
use lg_engine::{GameplayVolumes, Pickup, PickupItems, PickupKind, PlayerInput};
use lg_game::{LocalHost, NetStatus, TICK_RATE_HZ};
use lg_math::{Transform, Vec2, Vec3};

/// A ~144 Hz frame.
const FRAME: Duration = Duration::from_micros(6_944);

fn health_pack() -> PickupItems {
    let mut world = World::new();
    world.spawn((
        Transform::from_translation(Vec3::new(0.0, 0.5, 0.0)),
        Pickup {
            kind: PickupKind::Health {
                amount: 25,
                overheal: false,
            },
            respawn_secs: 2.0,
            radius: 0.5,
        },
    ));
    PickupItems::from_world(&world, TICK_RATE_HZ)
}

#[test]
fn offline_player_picks_up_health_after_damage() {
    lg_core::log_init::init();
    let (mut host, mut own) =
        LocalHost::new(box_room(), GameplayVolumes::default(), health_pack(), 0);
    let mut hurt = false;
    let mut walk_from: Option<Tick> = None;
    let mut seen_gone = false;
    let mut seen_back = false;
    for _ in 0..(8 * 144) {
        let now = host.advance(FRAME);
        own.frame(now, FRAME.as_secs_f32(), &mut |tick, _| {
            // Stand for ~1 s (to be hurt), then walk forward (-Z, from spawn (0, 0, 3))
            // over the pack at the origin for 1 s.
            let start = *walk_from.get_or_insert(Tick(tick.0 + 64));
            let walking = tick.0 >= start.0 && tick.0 < start.0 + 64;
            PlayerInput {
                tick,
                move_axis: if walking { Vec2::Y } else { Vec2::ZERO },
                ..PlayerInput::default()
            }
            .quantized()
        });
        if !hurt && matches!(own.status(), NetStatus::Playing(_)) {
            if let Some(f) = host.server_mut().combat_mut().fighter_mut(0) {
                f.health = 40;
                hurt = true;
            }
        }
        let avail = own.pickups().first().is_some_and(|p| p.1);
        seen_gone |= !avail;
        seen_back |= seen_gone && avail;
    }
    assert!(hurt, "the local player joined");
    let health = host.server().combat().fighter(0).unwrap().health;
    assert_eq!(health, 65, "40 + 25 from the pack");
    assert_eq!(
        own.hud().health,
        65,
        "the HUD data shows the server's health"
    );
    assert!(seen_gone && seen_back, "the pack was taken and respawned");
}

#[test]
fn demo_bots_take_rifle_damage_and_respawn() {
    lg_core::log_init::init();
    let (mut host, mut own) = LocalHost::new(
        box_room(),
        GameplayVolumes::default(),
        PickupItems::default(),
        3,
    );
    assert_eq!(host.num_bots(), 3);
    let mut damaged = false;
    let mut died = false;
    let mut respawned = false;
    let started = Instant::now();
    let frames = 40 * 144;
    for _ in 0..frames {
        let now = host.advance(FRAME);
        // The player idles (the bots may shoot them too, that's fine).
        own.frame(now, FRAME.as_secs_f32(), &mut |tick, _| PlayerInput {
            tick,
            ..PlayerInput::default()
        });
        for id in 1..=3 {
            let Some(f) = host.server().combat().fighter(id) else {
                continue;
            };
            damaged |= f.health < 100;
            died |= f.deaths > 0;
            respawned |= f.deaths > 0 && f.respawn_tick.is_none();
        }
        if respawned {
            break;
        }
    }
    let elapsed = started.elapsed();
    let ticks = host.server().current_tick().0.max(1);
    eprintln!(
        "local overhead: {:.3} ms per tick (server + 4 sessions, {} ticks, debug or release as built)",
        elapsed.as_secs_f64() * 1e3 / f64::from(ticks),
        ticks
    );
    assert!(damaged, "a bot took damage");
    assert!(died, "a bot died");
    assert!(respawned, "a dead bot respawned");
    let kills: u16 = (0..=3)
        .filter_map(|id| host.server().combat().fighter(id))
        .map(|f| f.kills)
        .sum();
    assert!(kills > 0, "kills are counted");
    host.shutdown(&mut own);
}
