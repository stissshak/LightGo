//! Camera exposure as level data: manual or automatic ("eye adaptation"), and
//! [`ExposureZone`]s that change the automatic range in parts of a level. Read
//! `docs/learn/30-exposure-and-sky-light.md` first.
//!
//! ## What the numbers mean
//!
//! The renderer's lighting is *linear*: a surface twice as bright has twice the value. A
//! screen shows 0..1, so every frame is multiplied by an **exposure** and then squeezed by
//! the tone mapping curve (ACES). `Environment::exposure` is that multiplier in
//! [`ExposureMode::Manual`]: one number for the whole level, as before this module.
//!
//! [`ExposureMode::Auto`] measures the image instead (a luminance histogram on the GPU,
//! `lg_render::exposure`) and turns the measurement into an **EV** ("exposure value",
//! stops: +1 EV = twice as bright):
//!
//! ```text
//! metered EV = log2(average scene luminance / CALIBRATION_LUMINANCE)
//! target EV  = clamp(metered EV, min_ev, max_ev)
//! EV         = EV + (target EV - EV) * (1 - exp(-dt * speed))   (eye adaptation, per frame)
//! multiplier = Environment::exposure * 2^(compensation - EV)
//! ```
//!
//! So EV 0 is "a scene as bright as the default daylight test level", where Auto gives
//! exactly the manual exposure: switching an existing level to Auto keeps its daylight
//! look, and `min_ev`/`max_ev` say how many stops darker/brighter scenes may be corrected.
//! A dark room (EV -3) is brightened by at most `2^-min_ev`; a level maker locks the
//! exposure with `min_ev == max_ev`.
//!
//! Rendering only: nothing here is simulation, no gameplay system reads it, and the
//! dedicated server ignores it (it is just data in the scene file).

use lg_ecs::World;
use lg_math::{Transform, Vec3};

use crate::lights::Environment;

/// The scene luminance (linear, the renderer's units, before exposure) that meters as
/// EV 0: about the log-average luminance the default daylight test level shows from its
/// spawn (measured, docs/learn/30 "Calibration"). The CPU copy of the GPU constant lives in
/// `lg_render::exposure::math`; a test there checks they are equal.
pub const CALIBRATION_LUMINANCE: f32 = 0.6;

/// How the frame's exposure is chosen ([`Environment::exposure_mode`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, lg_reflect::Reflect)]
pub enum ExposureMode {
    /// One fixed multiplier for the whole level ([`Environment::exposure`]). The default:
    /// every level made before auto exposure existed looks exactly as it did, and
    /// competitive maps often prefer a fixed exposure (nothing changes while you play).
    #[default]
    Manual,
    /// Eye adaptation: the renderer measures the image and adapts the exposure over time,
    /// within `exposure_min_ev..exposure_max_ev`.
    Auto,
}

impl ExposureMode {
    /// Every mode, in menu order.
    pub const ALL: [Self; 2] = [Self::Manual, Self::Auto];

    /// Lowercase name (`manual`, `auto`), for env vars and logs.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }

    /// Inverse of [`ExposureMode::name`] (case-insensitive).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|m| m.name().eq_ignore_ascii_case(name.trim()))
    }
}

/// Which pixels the automatic exposure listens to ([`Environment::exposure_metering`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, lg_reflect::Reflect)]
pub enum Metering {
    /// Every pixel counts the same.
    Average,
    /// Pixels near the screen center (where the crosshair and the enemy are) count more;
    /// the corners still count a quarter. The default for a shooter.
    #[default]
    CenterWeighted,
}

impl Metering {
    /// Every mode, in menu order.
    pub const ALL: [Self; 2] = [Self::Average, Self::CenterWeighted];
}

/// A box in which the automatic exposure uses other limits: a dark cave that may
/// brighten more, a bright courtyard that must not, a corridor where the exposure is
/// locked. Like Unreal's post-process volumes, but only for exposure. The entity's
/// Transform translation is the box center (rotation and scale are ignored). Its values
/// replace the `Environment`'s while the *camera* is inside, blending over
/// `blend_distance` meters outside the box. Only used in [`ExposureMode::Auto`].
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct ExposureZone {
    /// Half the box size in meters along x, y, z (center +- half_extents, axis-aligned).
    pub half_extents: Vec3,
    /// Meters outside the box over which the zone fades out (0 = a hard switch at the
    /// box faces; the adaptation speed still smooths it).
    #[reflect(range(0.0, 100.0))]
    pub blend_distance: f32,
    /// Overlapping zones apply in increasing priority (the highest wins where both are
    /// fully in effect).
    #[reflect(range(-1000, 1000))]
    pub priority: i32,
    /// The darkest scene brightness (EV) corrected for inside the zone.
    #[reflect(range(-16.0, 16.0))]
    pub min_ev: f32,
    /// The brightest scene brightness (EV) corrected for inside the zone.
    #[reflect(range(-16.0, 16.0))]
    pub max_ev: f32,
    /// Exposure compensation inside the zone, in EV (+1 = twice as bright).
    #[reflect(range(-10.0, 10.0))]
    pub compensation: f32,
    /// Off: the zone is ignored.
    pub enabled: bool,
}

impl Default for ExposureZone {
    fn default() -> Self {
        Self {
            half_extents: Vec3::new(4.0, 2.0, 4.0),
            blend_distance: 2.0,
            priority: 0,
            min_ev: DEFAULT_MIN_EV,
            max_ev: DEFAULT_MAX_EV,
            compensation: 0.0,
            enabled: true,
        }
    }
}

/// Default [`Environment::exposure_min_ev`]: auto exposure brightens dark scenes by at
/// most 2 stops (4x). Modest on purpose: a player in a dark room must still see the enemy
/// in the bright doorway (a wide range would blow the doorway out to white).
pub const DEFAULT_MIN_EV: f32 = -2.0;
/// Default [`Environment::exposure_max_ev`]: darkens bright scenes by at most 1 stop.
pub const DEFAULT_MAX_EV: f32 = 1.0;
/// Default [`Environment::exposure_speed_up`] (1/s): adapting to a brighter scene
/// (leaving a tunnel) takes about a third of a second.
pub const DEFAULT_SPEED_UP: f32 = 3.0;
/// Default [`Environment::exposure_speed_down`] (1/s): adapting to a darker scene takes
/// about a second (eyes adapt to darkness more slowly than to light).
pub const DEFAULT_SPEED_DOWN: f32 = 1.0;
/// Default [`Environment::exposure_low_percent`]: the darkest half of the pixels is
/// ignored (shadows, black corners).
pub const DEFAULT_LOW_PERCENT: f32 = 50.0;
/// Default [`Environment::exposure_high_percent`]: the brightest 10% are ignored (the
/// sun, glints, emissive lamps).
pub const DEFAULT_HIGH_PERCENT: f32 = 90.0;

/// Everything the renderer needs to expose a frame, after the camera's
/// [`ExposureZone`]s are applied ([`resolve_exposure`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExposureParams {
    /// Manual or Auto.
    pub mode: ExposureMode,
    /// The manual multiplier; in Auto the multiplier at EV 0.
    pub exposure: f32,
    /// Auto: compensation in EV.
    pub compensation: f32,
    /// Auto: the EV range the meter is clamped to.
    pub min_ev: f32,
    pub max_ev: f32,
    /// Auto: adaptation speeds (1/s) toward a brighter / darker scene.
    pub speed_up: f32,
    pub speed_down: f32,
    /// Auto: metering pattern and the histogram window (percent of the weighted pixels).
    pub metering: Metering,
    pub low_percent: f32,
    pub high_percent: f32,
}

impl ExposureParams {
    /// The environment's own settings (no zones).
    #[must_use]
    pub fn of(env: &Environment) -> Self {
        Self {
            mode: env.exposure_mode,
            exposure: env.exposure,
            compensation: env.exposure_compensation,
            min_ev: env.exposure_min_ev,
            max_ev: env.exposure_max_ev,
            speed_up: env.exposure_speed_up,
            speed_down: env.exposure_speed_down,
            metering: env.exposure_metering,
            low_percent: env.exposure_low_percent,
            high_percent: env.exposure_high_percent,
        }
        .sanitized()
    }

    /// Finite numbers in range: min <= max, percents ordered in 0..=100, speeds > 0.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let finite = |v: f32, d: f32| if v.is_finite() { v } else { d };
        let min_ev = finite(self.min_ev, DEFAULT_MIN_EV).clamp(-16.0, 16.0);
        let max_ev = finite(self.max_ev, DEFAULT_MAX_EV).clamp(-16.0, 16.0);
        let low = finite(self.low_percent, DEFAULT_LOW_PERCENT).clamp(0.0, 100.0);
        let high = finite(self.high_percent, DEFAULT_HIGH_PERCENT).clamp(0.0, 100.0);
        Self {
            exposure: finite(self.exposure, 0.6).max(0.0),
            compensation: finite(self.compensation, 0.0).clamp(-10.0, 10.0),
            min_ev: min_ev.min(max_ev),
            max_ev: max_ev.max(min_ev),
            speed_up: finite(self.speed_up, DEFAULT_SPEED_UP).clamp(0.01, 100.0),
            speed_down: finite(self.speed_down, DEFAULT_SPEED_DOWN).clamp(0.01, 100.0),
            low_percent: low.min(high),
            high_percent: high.max(low),
            ..self
        }
    }
}

/// How much `zone` (centered at `center`) applies at `point`: 1 inside the box, falling
/// linearly to 0 at `blend_distance` meters outside it (0 everywhere outside with no blend
/// distance), 0 when disabled.
#[must_use]
pub fn zone_weight(zone: &ExposureZone, center: Vec3, point: Vec3) -> f32 {
    if !zone.enabled {
        return 0.0;
    }
    let half = zone.half_extents.abs();
    let outside = ((point - center).abs() - half).max(Vec3::ZERO).length();
    if outside <= 0.0 {
        return 1.0;
    }
    if zone.blend_distance <= 0.0 || !zone.blend_distance.is_finite() {
        return 0.0;
    }
    (1.0 - outside / zone.blend_distance).clamp(0.0, 1.0)
}

/// The exposure settings at camera position `camera`: the environment's, then every
/// enabled zone in increasing priority (ties in the given order) blended in by its
/// [`zone_weight`]: `value = mix(value, zone value, weight)` for min/max EV and the
/// compensation. Zones only matter in [`ExposureMode::Auto`] (they are applied anyway,
/// harmlessly, so the editor can show the result).
#[must_use]
pub fn resolve_exposure(
    env: &Environment,
    zones: &[(Transform, ExposureZone)],
    camera: Vec3,
) -> ExposureParams {
    let mut p = ExposureParams::of(env);
    let mut order: Vec<&(Transform, ExposureZone)> = zones.iter().collect();
    // Stable: equal priorities keep the caller's (entity) order.
    order.sort_by_key(|(_, z)| z.priority);
    for (t, z) in order {
        let w = zone_weight(z, t.translation, camera);
        if w <= 0.0 {
            continue;
        }
        let mix = |a: f32, b: f32| a + (b - a) * w;
        p.min_ev = mix(p.min_ev, z.min_ev);
        p.max_ev = mix(p.max_ev, z.max_ev);
        p.compensation = mix(p.compensation, z.compensation);
    }
    p.sanitized()
}

/// [`resolve_exposure`] for `world`: its `Environment` (default if missing) and every
/// [`ExposureZone`] entity (entities without a `Transform` sit at the origin), in entity
/// order.
#[must_use]
pub fn world_exposure(world: &World, camera: Vec3) -> ExposureParams {
    let env = world.resource::<Environment>().copied().unwrap_or_default();
    let mut zones: Vec<(lg_ecs::Entity, Transform, ExposureZone)> = world
        .query_ref::<(lg_ecs::Entity, &ExposureZone, Option<&Transform>)>()
        .map(|(e, z, t)| (e, t.copied().unwrap_or(Transform::IDENTITY), *z))
        .collect();
    zones.sort_by_key(|(e, _, _)| *e);
    let zones: Vec<(Transform, ExposureZone)> = zones.into_iter().map(|(_, t, z)| (t, z)).collect();
    resolve_exposure(&env, &zones, camera)
}

#[cfg(test)]
mod tests {
    use lg_reflect::{ReflectWorldExt, Value};

    use super::*;
    use crate::reflect::register_world_types;

    fn auto_env() -> Environment {
        Environment {
            exposure_mode: ExposureMode::Auto,
            exposure_min_ev: -2.0,
            exposure_max_ev: 1.0,
            exposure_compensation: 0.5,
            ..Environment::default()
        }
    }

    fn zone_at(center: Vec3, z: ExposureZone) -> (Transform, ExposureZone) {
        (Transform::from_translation(center), z)
    }

    #[test]
    fn zone_weight_is_one_inside_and_fades_outside() {
        let z = ExposureZone {
            half_extents: Vec3::splat(2.0),
            blend_distance: 4.0,
            ..ExposureZone::default()
        };
        let c = Vec3::new(10.0, 0.0, 0.0);
        assert_eq!(zone_weight(&z, c, c), 1.0);
        assert_eq!(zone_weight(&z, c, c + Vec3::new(2.0, -2.0, 2.0)), 1.0);
        assert!((zone_weight(&z, c, c + Vec3::new(4.0, 0.0, 0.0)) - 0.5).abs() < 1e-6);
        assert_eq!(zone_weight(&z, c, c + Vec3::new(6.0, 0.0, 0.0)), 0.0);
        assert_eq!(zone_weight(&z, c, c + Vec3::new(60.0, 0.0, 0.0)), 0.0);
        // No blend distance: a hard switch at the faces.
        let hard = ExposureZone {
            blend_distance: 0.0,
            ..z
        };
        assert_eq!(zone_weight(&hard, c, c + Vec3::new(2.0, 0.0, 0.0)), 1.0);
        assert_eq!(zone_weight(&hard, c, c + Vec3::new(2.01, 0.0, 0.0)), 0.0);
        // Disabled: nothing anywhere.
        let off = ExposureZone {
            enabled: false,
            ..z
        };
        assert_eq!(zone_weight(&off, c, c), 0.0);
    }

    #[test]
    fn zones_blend_by_camera_position_and_priority() {
        let env = auto_env();
        let cave = ExposureZone {
            half_extents: Vec3::splat(1.0),
            blend_distance: 2.0,
            min_ev: -4.0,
            max_ev: -4.0,
            compensation: 0.0,
            ..ExposureZone::default()
        };
        let zones = [zone_at(Vec3::ZERO, cave)];
        // Outside the blend: the environment's values.
        let p = resolve_exposure(&env, &zones, Vec3::new(10.0, 0.0, 0.0));
        assert_eq!((p.min_ev, p.max_ev, p.compensation), (-2.0, 1.0, 0.5));
        // Inside: the zone's (locked at -4).
        let p = resolve_exposure(&env, &zones, Vec3::ZERO);
        assert_eq!((p.min_ev, p.max_ev, p.compensation), (-4.0, -4.0, 0.0));
        // Halfway through the blend: halfway between.
        let p = resolve_exposure(&env, &zones, Vec3::new(2.0, 0.0, 0.0));
        assert!((p.min_ev + 3.0).abs() < 1e-5, "{p:?}");
        assert!((p.max_ev + 1.5).abs() < 1e-5, "{p:?}");
        assert!((p.compensation - 0.25).abs() < 1e-5, "{p:?}");

        // Two overlapping zones: the higher priority applies last (wins), whatever the
        // order they are listed in.
        let lock = ExposureZone {
            min_ev: 3.0,
            max_ev: 3.0,
            priority: 5,
            ..cave
        };
        for zones in [
            [zone_at(Vec3::ZERO, cave), zone_at(Vec3::ZERO, lock)],
            [zone_at(Vec3::ZERO, lock), zone_at(Vec3::ZERO, cave)],
        ] {
            let p = resolve_exposure(&env, &zones, Vec3::ZERO);
            assert_eq!((p.min_ev, p.max_ev), (3.0, 3.0));
        }
    }

    #[test]
    fn params_are_sanitized() {
        let env = Environment {
            exposure_min_ev: 3.0,
            exposure_max_ev: -1.0,
            exposure_low_percent: 95.0,
            exposure_high_percent: 20.0,
            exposure_speed_up: -1.0,
            exposure_speed_down: f32::NAN,
            exposure: -1.0,
            ..Environment::default()
        };
        let p = ExposureParams::of(&env);
        assert!(p.min_ev <= p.max_ev);
        assert!(p.low_percent <= p.high_percent);
        assert!(p.speed_up > 0.0 && p.speed_down == DEFAULT_SPEED_DOWN);
        assert_eq!(p.exposure, 0.0);
    }

    #[test]
    fn manual_is_the_default_so_old_scenes_keep_their_look() {
        let env = Environment::default();
        assert_eq!(env.exposure_mode, ExposureMode::Manual);
        assert_eq!(env.exposure, 0.6);
        assert!(env.sky_light);
        // An old scene's Environment (no exposure fields at all) reads as Manual with its
        // own exposure.
        let env: Environment = lg_reflect::from_json(r#"{"exposure": 2.0}"#).unwrap();
        assert_eq!(env.exposure_mode, ExposureMode::Manual);
        assert_eq!(env.exposure, 2.0);
        assert!(env.sky_light);
    }

    #[test]
    fn exposure_settings_are_reflected_by_name() {
        let mut world = lg_ecs::World::new();
        register_world_types(&mut world);
        world.insert_resource(Environment::default());
        let registry = world.registry().unwrap().clone();
        let r = registry.resource("Environment").expect("registered");
        assert!(r.saved_in_scenes(), "level data");
        r.set_path(&mut world, "exposure_mode", Value::from("Auto"))
            .unwrap();
        r.set_path(&mut world, "exposure_metering", Value::from("Average"))
            .unwrap();
        r.set_path(&mut world, "sky_light", Value::Bool(false))
            .unwrap();
        let env = *world.resource::<Environment>().unwrap();
        assert_eq!(env.exposure_mode, ExposureMode::Auto);
        assert_eq!(env.exposure_metering, Metering::Average);
        assert!(!env.sky_light);
        // Ranges are enforced like everywhere else.
        assert!(
            r.set_path(&mut world, "exposure_min_ev", Value::Float(-100.0))
                .is_err()
        );
        assert!(
            r.set_path(&mut world, "exposure_mode", Value::from("Eye"))
                .is_err()
        );
        assert_eq!(ExposureMode::from_name(" AUTO "), Some(ExposureMode::Auto));
        assert_eq!(
            ExposureMode::from_name("manual"),
            Some(ExposureMode::Manual)
        );
        assert_eq!(ExposureMode::from_name("eye"), None);
    }

    #[test]
    fn exposure_zone_round_trips_through_the_registry() {
        let mut world = lg_ecs::World::new();
        register_world_types(&mut world);
        let e = world.spawn((
            Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)),
            ExposureZone {
                min_ev: -3.0,
                ..ExposureZone::default()
            },
        ));
        let registry = world.registry().unwrap().clone();
        let value = registry
            .get("ExposureZone")
            .unwrap()
            .get(&world, e)
            .unwrap();
        let copy = world.spawn(());
        registry
            .get("ExposureZone")
            .unwrap()
            .insert(&mut world, copy, &value)
            .unwrap();
        assert_eq!(
            world.get::<ExposureZone>(copy),
            world.get::<ExposureZone>(e)
        );
        // world_exposure sees it (Auto or not: zones are resolved either way).
        let p = world_exposure(&world, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(p.min_ev, -3.0);
    }
}
