//! Lights as ECS entities: [`DirectionalLight`], [`PointLight`], [`SpotLight`], plus the
//! world-wide [`Environment`] resource (sky, ambient light, exposure).
//!
//! ## Why entities?
//!
//! Same reason as the level pieces (`level.rs`): everything that works on entities then
//! works on lights for free. Tools (the editor, the LLM through MCP) spawn, move, recolor
//! and delete them with undo; scene files save and load them; the renderer reads the
//! *current* values every frame. A light is `(Name, Transform, <light component>)`:
//!
//! - position = `Transform::translation` (point and spot lights);
//! - direction = `Transform::rotation` applied to **-Z** (the same "forward" as cameras
//!   and players), for directional and spot lights. So a light with an identity rotation
//!   shines toward -Z, horizontally; pitch it down to light the floor. Scale is ignored.
//!
//! Lights are *visual only*: no gameplay system reads them, the dedicated server never
//! spawns them, and nothing here is simulation code (so it does not need to be
//! bit-exact; it still uses `libm` because this crate's clippy guard forbids std trig).
//!
//! ## Units (read `docs/learn/12-lights.md` for the why)
//!
//! We use *physically shaped* units on an engine scale: the formulas are the real ones
//! (inverse-square falloff, Lambert's cosine, `albedo / pi`), but the numbers are small so
//! that exposure stays near 1 (real sunlight is ~100 000 lux, which would need a camera
//! exposure of ~1e-5; fine for a film renderer, confusing for a learner).
//!
//! - [`DirectionalLight::illuminance`]: light arriving on a surface that faces the light,
//!   "lux-like". The default sun is `8.17` (`2.6 * pi`, the old hard-coded sun).
//! - [`PointLight::intensity`] / [`SpotLight::intensity`]: "candela-like" (light per unit
//!   solid angle). A surface facing the light at distance `d` meters receives
//!   `intensity / d²`: a point light of intensity 8.17 lights a surface 1 m away as
//!   brightly as the default sun. (Total emitted power, "lumen-like", is `4 * pi *
//!   intensity` for a point light.)
//! - `color`: linear RGB, a *tint* (keep its brightest channel near 1 and put the
//!   brightness in the intensity).
//! - [`Environment::exposure`]: a linear multiplier before tonemapping (one photographic
//!   stop, EV, is a factor of 2).
//!
//! ## From the World to the GPU
//!
//! [`gather_lights`] turns every light entity into a [`GatheredLight`] (world-space
//! position/direction, premultiplied color, cosines of the spot angles): plain data the
//! apps hand to the renderer every frame. It also enforces the GPU buffer's light cap.

use lg_ecs::{Entity, World};
use lg_math::{Quat, Transform, Vec3};

use crate::exposure::{self, ExposureMode, Metering};

/// The old hard-coded sun's direction *toward* the sun (about 45 degrees up, from the
/// +X/+Z quadrant). The default "Sun" entity points its -Z axis the opposite way.
pub const DEFAULT_SUN_TOWARD: Vec3 = Vec3::new(0.55, 0.70, 0.45);

/// How many lights the renderer's per-frame light buffer holds. Beyond it
/// [`gather_lights`] keeps the directional lights and the local lights closest to the
/// camera, and reports how many it dropped.
pub const MAX_LIGHTS: usize = 256;

/// A light infinitely far away (the sun, the moon): every ray toward it is parallel, so
/// only its direction matters, not its position.
///
/// Direction: the entity's `Transform` rotation applied to -Z is the direction the light
/// *travels* (forward = -Z, like a camera looking along its beam). The first directional
/// light also draws the sun disk in the sky.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct DirectionalLight {
    /// Linear RGB tint (keep the largest channel near 1; brightness is `illuminance`).
    pub color: Vec3,
    /// Light arriving on a surface facing the light ("lux-like" engine units, see
    /// docs/learn/12-lights.md). 8.17 = the default sun.
    #[reflect(range(0.0, 10000.0))]
    pub illuminance: f32,
    /// Angular radius of the light's disk in degrees (the real sun: 0.27). Larger values
    /// give softer shadow edges (penumbrae), sampled with one noisy ray per pixel.
    #[reflect(range(0.0, 20.0))]
    pub angular_radius_deg: f32,
    /// Trace a shadow ray for this light (off: it lights through walls, but is cheaper).
    pub cast_shadows: bool,
}

impl Default for DirectionalLight {
    /// The look of the old hard-coded sun: slightly warm, illuminance 2.6 * pi (the old
    /// constant already contained Lambert's 1/pi), real-sun-sized soft edges.
    fn default() -> Self {
        Self {
            color: Vec3::new(1.0, 2.45 / 2.6, 2.2 / 2.6),
            illuminance: 2.6 * std::f32::consts::PI,
            angular_radius_deg: 0.27,
            cast_shadows: true,
        }
    }
}

/// A light bulb: shines equally in every direction from the entity's position, falling
/// off with the inverse square of the distance, and cut off smoothly at `range`.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct PointLight {
    /// Linear RGB tint (keep the largest channel near 1; brightness is `intensity`).
    pub color: Vec3,
    /// "Candela-like" intensity: a surface facing the light `d` meters away receives
    /// `intensity / d²` (8.17 at 1 m = as bright as the default sun).
    #[reflect(range(0.0, 1000000.0))]
    pub intensity: f32,
    /// Meters. The light fades smoothly to exactly zero at this distance, so the shader
    /// can skip it entirely for points farther away (range culling). At least 0.01.
    #[reflect(range(0.0, 1000.0))]
    pub range: f32,
    /// Meters: the size of the glowing sphere. 0 = a perfect point (razor-sharp
    /// shadows); larger = softer shadow edges. Also keeps the light finite up close.
    #[reflect(range(0.0, 10.0))]
    pub radius: f32,
    /// Trace a shadow ray for this light.
    pub cast_shadows: bool,
}

impl Default for PointLight {
    fn default() -> Self {
        Self {
            color: Vec3::new(1.0, 0.85, 0.65),
            intensity: 20.0,
            range: 10.0,
            radius: 0.05,
            cast_shadows: true,
        }
    }
}

/// A point light restricted to a cone (a flashlight, a stage light). Direction: the
/// entity's rotation applied to -Z. Between `inner_angle_deg` and `outer_angle_deg` (both
/// measured from the cone's axis, i.e. *half* angles) the light fades out smoothly.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct SpotLight {
    /// Linear RGB tint (keep the largest channel near 1; brightness is `intensity`).
    pub color: Vec3,
    /// "Candela-like" intensity along the axis (see `PointLight::intensity`).
    #[reflect(range(0.0, 1000000.0))]
    pub intensity: f32,
    /// Meters; smooth cutoff as for point lights.
    #[reflect(range(0.0, 1000.0))]
    pub range: f32,
    /// Meters: size of the emitter (soft shadow edges).
    #[reflect(range(0.0, 10.0))]
    pub radius: f32,
    /// Degrees from the axis where the fade-out starts (full intensity inside).
    #[reflect(range(0.0, 89.0))]
    pub inner_angle_deg: f32,
    /// Degrees from the axis where the light reaches zero (the cone's edge). At least
    /// 0.1; an `inner_angle_deg` larger than this is treated as equal to it.
    #[reflect(range(0.0, 89.9))]
    pub outer_angle_deg: f32,
    /// Trace a shadow ray for this light.
    pub cast_shadows: bool,
}

impl Default for SpotLight {
    fn default() -> Self {
        Self {
            color: Vec3::ONE,
            intensity: 60.0,
            range: 15.0,
            radius: 0.05,
            inner_angle_deg: 20.0,
            outer_angle_deg: 30.0,
            cast_shadows: true,
        }
    }
}

/// Resource: the world around the level (sky colors, ambient light) and the camera
/// exposure. One per world; tools read and change it with `get_resource` /
/// `set_resource`, and scene files save it.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct Environment {
    /// Sky color straight up (linear RGB; what camera rays that miss everything see).
    pub zenith_color: Vec3,
    /// Sky color at the horizon.
    pub horizon_color: Vec3,
    /// Color below the horizon (the "ground" of the background).
    pub ground_color: Vec3,
    /// Ambient light from above (surfaces facing up get this much "sky light"). A cheap
    /// stand-in for light bouncing around: no rays are traced for it.
    pub ambient_sky_color: Vec3,
    /// Ambient light from below (surfaces facing down: light bounced off the ground).
    pub ambient_ground_color: Vec3,
    /// Multiplies both ambient colors and the sky seen by bounce and reflection rays
    /// (0 = only direct light: pitch-black shadows).
    #[reflect(range(0.0, 100.0))]
    pub ambient_intensity: f32,
    /// Brightness multiplier before tonemapping, like a camera's exposure (x2 = one
    /// stop, +1 EV, brighter; 0 = black). The exposure in Manual mode; in Auto mode the
    /// exposure of a scene that meters EV 0 (the baseline the compensation and the
    /// metering adjust).
    #[reflect(range(0.0, 1000.0))]
    pub exposure: f32,
    /// Shadow rays per light per pixel for soft shadows (1..8): more = smoother
    /// penumbras, each one costs one ray. Lights with zero size and lights that barely
    /// reach a pixel always use 1. Rendering only (a quality/speed trade-off of the look).
    #[reflect(range(1, 8))]
    pub shadow_samples: u32,
    /// The sky lights the level: the flat ambient outside the GI volume (or with GI off),
    /// and the sky color that GI probe rays, reflection rays and the reference path
    /// tracer's bounces see when they leave the level. Off for closed indoor levels
    /// (Godot's "Read Sky Light" off): only lights and emissive surfaces light the level,
    /// so no sky light can leak in. Camera rays still show the sky.
    pub sky_light: bool,
    /// Manual: `exposure` always. Auto: eye adaptation, the renderer meters the image
    /// and adapts toward it within exposure_min_ev..exposure_max_ev (docs/learn/30).
    pub exposure_mode: ExposureMode,
    /// Auto: exposure compensation in EV (+1 = twice as bright, -1 = half).
    #[reflect(range(-10.0, 10.0))]
    pub exposure_compensation: f32,
    /// Auto: the darkest scene brightness, in EV (0 = the default daylight level, -2 =
    /// four times darker), that is still corrected. Darker scenes stay darker. Equal to
    /// exposure_max_ev = locked exposure.
    #[reflect(range(-16.0, 16.0))]
    pub exposure_min_ev: f32,
    /// Auto: the brightest scene brightness, in EV, that is still corrected.
    #[reflect(range(-16.0, 16.0))]
    pub exposure_max_ev: f32,
    /// Auto: adaptation speed (1/s) toward a brighter scene (higher = faster).
    #[reflect(range(0.01, 100.0))]
    pub exposure_speed_up: f32,
    /// Auto: adaptation speed (1/s) toward a darker scene.
    #[reflect(range(0.01, 100.0))]
    pub exposure_speed_down: f32,
    /// Auto: which pixels count (Average, or CenterWeighted: the screen center more).
    pub exposure_metering: Metering,
    /// Auto: ignore this percentage of the darkest pixels (0..100).
    #[reflect(range(0.0, 100.0))]
    pub exposure_low_percent: f32,
    /// Auto: ignore the pixels above this percentile, the brightest (0..100).
    #[reflect(range(0.0, 100.0))]
    pub exposure_high_percent: f32,
}

impl Default for Environment {
    /// The look of the original hard-coded sky (blue day sky, exposure 0.6).
    fn default() -> Self {
        Self {
            zenith_color: Vec3::new(0.10, 0.25, 0.65),
            horizon_color: Vec3::new(0.65, 0.72, 0.80),
            ground_color: Vec3::new(0.25, 0.23, 0.20),
            ambient_sky_color: Vec3::new(0.30, 0.36, 0.48),
            ambient_ground_color: Vec3::new(0.14, 0.13, 0.11),
            ambient_intensity: 1.0,
            exposure: 0.6,
            // 2, not more: the denoiser (docs/learn/14) makes 1 ray look cleaner than 4
            // raw ones; the second ray halves how much it leans on history (less lag when
            // lights or shadow casters move) for ~0.1 ms at 720p in lights_demo.
            shadow_samples: 2,
            sky_light: true,
            exposure_mode: ExposureMode::Manual,
            exposure_compensation: 0.0,
            exposure_min_ev: exposure::DEFAULT_MIN_EV,
            exposure_max_ev: exposure::DEFAULT_MAX_EV,
            exposure_speed_up: exposure::DEFAULT_SPEED_UP,
            exposure_speed_down: exposure::DEFAULT_SPEED_DOWN,
            exposure_metering: Metering::CenterWeighted,
            exposure_low_percent: exposure::DEFAULT_LOW_PERCENT,
            exposure_high_percent: exposure::DEFAULT_HIGH_PERCENT,
        }
    }
}

/// The rotation whose -Z axis points along `direction` (any length, not zero): how to
/// aim a light. Shortest arc from -Z, so the roll is whatever that arc gives (irrelevant
/// for a round light).
#[must_use]
pub fn rotation_looking_along(direction: Vec3) -> Quat {
    Quat::from_rotation_arc(Vec3::NEG_Z, direction.normalize_or(Vec3::NEG_Z))
}

/// The default "Sun": a [`DirectionalLight`] matching the old hard-coded sun, as the
/// components to spawn. Levels without any directional light get one (see
/// `lg_game::ensure_default_lighting`).
#[must_use]
pub fn default_sun() -> (Transform, DirectionalLight) {
    (
        Transform {
            // Placed above the level so its icon is easy to find in the editor; a
            // directional light's position does not affect lighting.
            translation: Vec3::new(0.0, 8.0, 0.0),
            rotation: rotation_looking_along(-DEFAULT_SUN_TOWARD),
            scale: Vec3::ONE,
        },
        DirectionalLight::default(),
    )
}

/// Which kind of light a [`GatheredLight`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightKind {
    Directional,
    Point,
    Spot,
}

/// One light in world space, ready for the GPU (the apps copy it into the renderer's
/// light type field by field).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GatheredLight {
    pub kind: LightKind,
    /// World position (point/spot; the entity's translation for directional lights).
    pub position: Vec3,
    /// Unit vector the light travels along (directional/spot: the entity's -Z).
    pub direction: Vec3,
    /// `color * intensity` (or `* illuminance`), linear RGB.
    pub radiance: Vec3,
    /// Meters (point/spot); `f32::INFINITY` for directional lights.
    pub range: f32,
    /// Point/spot: emitter radius in meters. Directional: `tan(angular radius)`, the
    /// radius of the sun's disk seen 1 m away (what the soft-shadow sampling needs).
    pub radius: f32,
    /// Spot: cosine of the inner / outer half angle (inner >= outer). Others: -1 (no
    /// cone).
    pub cos_inner: f32,
    pub cos_outer: f32,
    pub cast_shadows: bool,
}

/// What [`gather_lights`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GatherReport {
    /// Light entities in the world.
    pub total: usize,
    /// Lights left out because of the cap.
    pub dropped: usize,
}

/// Every light entity of `world` as [`GatheredLight`]s into `out` (cleared first): the
/// directional lights first (entity order), then point and spot lights.
///
/// At most `max` lights are kept. Over the cap, directional lights always stay (they light
/// everything), and local lights are kept by how close their range sphere comes to
/// `camera` (a light whose sphere contains the camera counts as distance 0; ties by
/// entity order, so the choice is stable from frame to frame). Entities without a
/// `Transform` use the identity transform.
pub fn gather_lights(
    world: &World,
    camera: Vec3,
    max: usize,
    out: &mut Vec<GatheredLight>,
) -> GatherReport {
    out.clear();
    let identity = Transform::IDENTITY;
    let forward = |t: &Transform| (t.rotation.normalize() * Vec3::NEG_Z).normalize_or(Vec3::NEG_Z);

    let mut directional: Vec<(Entity, GatheredLight)> = world
        .query_ref::<(Entity, &DirectionalLight, Option<&Transform>)>()
        .map(|(e, l, t)| {
            let t = t.unwrap_or(&identity);
            (
                e,
                GatheredLight {
                    kind: LightKind::Directional,
                    position: t.translation,
                    direction: forward(t),
                    radiance: l.color.max(Vec3::ZERO) * l.illuminance.max(0.0),
                    range: f32::INFINITY,
                    radius: libm::tanf(l.angular_radius_deg.clamp(0.0, 89.0).to_radians()),
                    cos_inner: -1.0,
                    cos_outer: -1.0,
                    cast_shadows: l.cast_shadows,
                },
            )
        })
        .collect();
    directional.sort_by_key(|(e, _)| *e);

    let mut local: Vec<(Entity, GatheredLight)> = world
        .query_ref::<(Entity, &PointLight, Option<&Transform>)>()
        .map(|(e, l, t)| {
            let t = t.unwrap_or(&identity);
            (
                e,
                GatheredLight {
                    kind: LightKind::Point,
                    position: t.translation,
                    direction: forward(t),
                    radiance: l.color.max(Vec3::ZERO) * l.intensity.max(0.0),
                    range: l.range.max(0.01),
                    radius: l.radius.max(0.0),
                    cos_inner: -1.0,
                    cos_outer: -1.0,
                    cast_shadows: l.cast_shadows,
                },
            )
        })
        .collect();
    local.extend(
        world
            .query_ref::<(Entity, &SpotLight, Option<&Transform>)>()
            .map(|(e, l, t)| {
                let t = t.unwrap_or(&identity);
                // Keep the cone well-formed whatever the fields say: outer in (0, 90),
                // inner no wider than outer.
                let outer = l.outer_angle_deg.clamp(0.1, 89.9);
                let inner = l.inner_angle_deg.clamp(0.0, outer);
                (
                    e,
                    GatheredLight {
                        kind: LightKind::Spot,
                        position: t.translation,
                        direction: forward(t),
                        radiance: l.color.max(Vec3::ZERO) * l.intensity.max(0.0),
                        range: l.range.max(0.01),
                        radius: l.radius.max(0.0),
                        cos_inner: libm::cosf(inner.to_radians()),
                        cos_outer: libm::cosf(outer.to_radians()),
                        cast_shadows: l.cast_shadows,
                    },
                )
            }),
    );
    local.sort_by_key(|(e, _)| *e);

    let total = directional.len() + local.len();
    if total > max {
        // Keep the local lights that matter most for this view: nearest range sphere.
        // `sort_by` is stable, so equal distances keep entity order.
        let gap = |l: &GatheredLight| ((l.position - camera).length() - l.range).max(0.0);
        local.sort_by(|(_, a), (_, b)| gap(a).total_cmp(&gap(b)));
    }
    out.extend(directional.into_iter().map(|(_, l)| l));
    out.extend(local.into_iter().map(|(_, l)| l));
    out.truncate(max);
    GatherReport {
        total,
        dropped: total - out.len(),
    }
}

#[cfg(test)]
mod tests {
    use lg_reflect::{Reflect, Value};

    use super::*;
    use crate::reflect::register_world_types;

    fn close(a: Vec3, b: Vec3) -> bool {
        (a - b).abs().max_element() < 1e-5
    }

    #[test]
    fn default_sun_matches_the_old_hard_coded_sun() {
        let (t, sun) = default_sun();
        let mut world = World::new();
        world.spawn((t, sun));
        let mut out = Vec::new();
        gather_lights(&world, Vec3::ZERO, MAX_LIGHTS, &mut out);
        assert_eq!(out.len(), 1);
        let l = out[0];
        assert_eq!(l.kind, LightKind::Directional);
        // Travels away from the sun.
        assert!(close(l.direction, -DEFAULT_SUN_TOWARD.normalize()), "{l:?}");
        // color * illuminance / pi = the old SUN_COLOR (2.6, 2.45, 2.2).
        assert!(
            close(l.radiance / std::f32::consts::PI, Vec3::new(2.6, 2.45, 2.2)),
            "{l:?}"
        );
        // tan(0.27 deg) ~ 0.0047: a 1 m tall wall's shadow edge blurs over ~1 cm.
        assert!((l.radius - 0.004_712).abs() < 1e-5, "{}", l.radius);
    }

    #[test]
    fn transform_gives_position_and_direction() {
        let mut world = World::new();
        // Pitched 90 degrees down: -Z turns into -Y.
        let down = rotation_looking_along(Vec3::NEG_Y);
        world.spawn((
            Transform {
                translation: Vec3::new(1.0, 3.0, -2.0),
                rotation: down,
                scale: Vec3::splat(5.0), // ignored
            },
            SpotLight {
                inner_angle_deg: 60.0, // wider than outer: clamped
                outer_angle_deg: 45.0,
                ..SpotLight::default()
            },
        ));
        world.spawn((
            Transform::from_translation(Vec3::new(4.0, 1.0, 0.0)),
            PointLight {
                color: Vec3::new(1.0, 0.5, 0.0),
                intensity: 10.0,
                ..PointLight::default()
            },
        ));
        // No Transform: identity (shines toward -Z from the origin).
        world.spawn((DirectionalLight::default(),));
        let mut out = Vec::new();
        let report = gather_lights(&world, Vec3::ZERO, MAX_LIGHTS, &mut out);
        assert_eq!(
            report,
            GatherReport {
                total: 3,
                dropped: 0
            }
        );
        let kinds: Vec<LightKind> = out.iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            [LightKind::Directional, LightKind::Spot, LightKind::Point],
            "directional first, then local lights in entity order"
        );
        assert!(close(out[0].direction, Vec3::NEG_Z));
        let spot = out[1];
        assert!(close(spot.position, Vec3::new(1.0, 3.0, -2.0)));
        assert!(close(spot.direction, Vec3::NEG_Y), "{spot:?}");
        let cos45 = std::f32::consts::FRAC_1_SQRT_2;
        assert!((spot.cos_outer - cos45).abs() < 1e-6);
        assert!(
            (spot.cos_inner - cos45).abs() < 1e-6,
            "inner clamped to outer"
        );
        let point = out[2];
        assert!(close(point.position, Vec3::new(4.0, 1.0, 0.0)));
        assert!(close(point.radiance, Vec3::new(10.0, 5.0, 0.0)));
        assert_eq!(point.range, 10.0);
    }

    #[test]
    fn over_the_cap_keeps_directional_and_nearest_lights() {
        let mut world = World::new();
        // Ten point lights along +X at x = 0, 10, 20, ... (range 1 each).
        let lights: Vec<Entity> = (0..10)
            .map(|i| {
                world.spawn((
                    Transform::from_translation(Vec3::new(10.0 * i as f32, 0.0, 0.0)),
                    PointLight {
                        range: 1.0,
                        ..PointLight::default()
                    },
                ))
            })
            .collect();
        // Spawned last, but directional lights are never dropped.
        world.spawn((Transform::IDENTITY, DirectionalLight::default()));
        let mut out = Vec::new();
        // Camera near x = 50: lights at 50, 40/60 (tie: entity order) are the closest.
        let report = gather_lights(&world, Vec3::new(50.0, 0.0, 0.0), 4, &mut out);
        assert_eq!(
            report,
            GatherReport {
                total: 11,
                dropped: 7
            }
        );
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].kind, LightKind::Directional);
        let xs: Vec<f32> = out[1..].iter().map(|l| l.position.x).collect();
        assert_eq!(xs, [50.0, 40.0, 60.0]);
        // Under the cap nothing is reordered or dropped.
        let report = gather_lights(&world, Vec3::ZERO, MAX_LIGHTS, &mut out);
        assert_eq!(report.dropped, 0);
        assert_eq!(out.len(), lights.len() + 1);
        assert_eq!(out[1].position.x, 0.0);
        assert_eq!(out[10].position.x, 90.0);
    }

    #[test]
    fn lights_and_environment_round_trip_through_reflection() {
        let mut world = World::new();
        register_world_types(&mut world);
        world.insert_resource(Environment::default());
        let registry = lg_reflect::ReflectWorldExt::registry(&world)
            .unwrap()
            .clone();
        let spot = SpotLight {
            color: Vec3::new(0.2, 0.4, 1.0),
            intensity: 123.0,
            inner_angle_deg: 10.0,
            ..SpotLight::default()
        };
        let e = world.spawn((Transform::IDENTITY, spot, PointLight::default()));
        world.insert(e, DirectionalLight::default());
        for (name, value) in registry.components_of(&world, e).unwrap() {
            let copy = world.spawn(());
            registry
                .get(&name)
                .unwrap()
                .insert(&mut world, copy, &value)
                .unwrap();
            assert_eq!(registry.get(&name).unwrap().get(&world, copy), Some(value));
        }
        assert_eq!(SpotLight::from_value(&spot.to_value()).unwrap(), spot);
        // Partial JSON fills the rest from Default.
        let partial = Value::parse_json(r#"{"intensity": 5}"#).unwrap();
        assert_eq!(
            PointLight::from_value(&partial).unwrap(),
            PointLight {
                intensity: 5.0,
                ..PointLight::default()
            }
        );
        // Ranges are enforced (a negative range would break the falloff math).
        let bad = Value::parse_json(r#"{"range": -1}"#).unwrap();
        assert!(PointLight::from_value(&bad).is_err());

        // The resource works through the registry (what get/set_resource use).
        let env = registry.resource("Environment").expect("registered");
        env.set_path(&mut world, "exposure", Value::Float(1.5))
            .unwrap();
        assert_eq!(world.resource::<Environment>().unwrap().exposure, 1.5);
        assert!(
            env.set_path(&mut world, "exposure", Value::Float(-1.0))
                .is_err()
        );
        // Field docs reach the schema (tools show them).
        let schema = PointLight::schema();
        assert!(
            schema
                .field("intensity")
                .and_then(|f| f.docs.as_deref())
                .is_some_and(|d| d.contains("Candela-like"))
        );
    }
}
