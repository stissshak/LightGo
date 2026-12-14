//! Dynamic diffuse global illumination (DDGI) as level data: the [`GiVolume`] component,
//! the probe grid it describes ([`ProbeGrid`]) and the volume a level gets when it has
//! none ([`auto_fit`]). Read `docs/learn/20-global-illumination.md` first.
//!
//! ## What a GI volume is
//!
//! A box (the entity's `Transform::translation` is its center, `half_extents` its size)
//! filled with a regular 3D grid of **light probes**, `probe_spacing` meters apart. Every
//! frame the renderer shoots `rays_per_probe` rays from every probe, shades what they hit
//! (direct light + the probes' own previous answer = infinite bounces) and stores, per
//! probe, how much light arrives from every direction (an *irradiance* map) and how far
//! the nearest surfaces are (a *distance* map, used to stop light leaking through walls).
//! Surfaces then look up the 8 probes around them instead of the flat ambient color.
//!
//! The box is axis-aligned: the entity's rotation and scale are ignored (a rotated grid
//! would only make the lookups more expensive; a level can always be covered by a box).
//!
//! ## Why the grid math lives here
//!
//! The renderer does not depend on this crate (and the server never renders), so the app
//! turns the volume into plain numbers (`ProbeGrid`: first probe, spacing, counts) and
//! hands them to the renderer. Keeping the grid decision here means the editor (probe
//! counts in the inspector, wireframes) and the renderer agree on it by construction.
//!
//! GI is visual only: nothing here is simulation code, no gameplay system reads it.

use lg_ecs::{Entity, World};
use lg_math::{Transform, Vec3};

/// Most probes one volume may have (the renderer allocates its atlases for this many at
/// most). 16 x 8 x 32 = 4096 already covers a 60 x 28 x 124 m level at 4 m spacing; more
/// probes cost memory (~3.5 KB each) and, above all, rays per frame.
pub const MAX_PROBES: u32 = 8192;

/// Most probes an *auto-fitted* volume gets (a level that never asked for GI should not
/// pay for a dense grid): the spacing grows until the grid fits.
pub const AUTO_MAX_PROBES: u32 = 2048;

/// Spacing (meters) an auto-fitted volume starts from: about a room's half width, so a
/// typical arena room has 2-3 probes across (enough to tell its walls apart).
pub const AUTO_SPACING: f32 = 2.0;

/// Margin (meters) an auto-fitted volume adds around the level bounds, so probes on the
/// border sit just outside the outer walls instead of inside them.
pub const AUTO_MARGIN: f32 = 0.5;

/// A box of light probes for dynamic diffuse global illumination (DDGI, see
/// docs/learn/20-global-illumination.md): bounce light, colored light bleeding from walls,
/// lit shadows. The entity's Transform translation is the box center (rotation and scale
/// are ignored). One volume is used (the first enabled one); a level without any gets one
/// fitted around its bounds automatically.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct GiVolume {
    /// Half the box size in meters along x, y, z (the box is center +- half_extents,
    /// axis-aligned).
    pub half_extents: Vec3,
    /// Meters between neighboring probes (smaller = more detail and more cost; the count
    /// is capped at 8192 probes by widening the spacing).
    #[reflect(range(0.25, 50.0))]
    pub probe_spacing: f32,
    /// Rays traced from every probe each frame (the quality setting can lower it). More =
    /// less flicker, more cost.
    #[reflect(range(16, 256))]
    pub rays_per_probe: u32,
    /// How much of last frame's probe value is kept each update (0.9..0.99): higher =
    /// smoother and slower to react to lights switching.
    #[reflect(range(0.0, 0.995))]
    pub hysteresis: f32,
    /// Meters the lookup point is pushed off a surface along its normal before probes are
    /// tested for visibility (fights leaks and "self-shadowing" at contact).
    #[reflect(range(0.0, 5.0))]
    pub normal_bias: f32,
    /// Meters the lookup point is pushed toward the viewer (same purpose; mostly matters
    /// on surfaces seen at grazing angles).
    #[reflect(range(0.0, 5.0))]
    pub view_bias: f32,
    /// Multiplies the indirect light on screen (1 = physically consistent). Does not feed
    /// back into the bounces.
    #[reflect(range(0.0, 10.0))]
    pub intensity: f32,
    /// Off: this volume is ignored (and, if it is the level's only one, the level has no
    /// GI at all: the flat ambient light is used).
    pub enabled: bool,
}

impl Default for GiVolume {
    fn default() -> Self {
        Self {
            half_extents: Vec3::new(10.0, 4.0, 10.0),
            probe_spacing: AUTO_SPACING,
            rays_per_probe: 128,
            // Majercik et al. use 0.97: ~33 frames to settle (half a second at 60 FPS).
            hysteresis: 0.97,
            // About 1/20 and 1/7 of the default spacing: enough to step off the surface
            // and out of the probe's "shadow" of the surface itself (see docs/learn/20).
            normal_bias: 0.1,
            view_bias: 0.3,
            intensity: 1.0,
            enabled: true,
        }
    }
}

/// The probe lattice of a volume: probe `(x, y, z)` sits at `origin + (x, y, z) *
/// spacing`, for `x < counts[0]` etc. Probes are numbered x first, then y, then z
/// ([`ProbeGrid::index`]); the renderer's atlases use the same numbering.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbeGrid {
    /// Position of probe (0, 0, 0): the box's min corner.
    pub origin: Vec3,
    /// Meters between probes along each axis (the box size split evenly).
    pub spacing: Vec3,
    /// Probes along x, y, z (each at least 2, so every point has 8 surrounding probes).
    pub counts: [u32; 3],
}

impl ProbeGrid {
    /// The grid filling the box `center +- half_extents` with about `spacing` meters
    /// between probes, at most `max_probes` probes (the spacing grows by 10% steps until
    /// it fits). Each axis gets `floor(size / spacing) + 1` probes (at least 2), and the
    /// spacing is then stretched so the first and last probes sit exactly on the box
    /// faces.
    #[must_use]
    pub fn new(center: Vec3, half_extents: Vec3, spacing: f32, max_probes: u32) -> Self {
        let half = half_extents.abs().max(Vec3::splat(0.05));
        let size = half * 2.0;
        let counts = Self::counts_for(size, Self::fit_spacing(half_extents, spacing, max_probes));
        let steps = Vec3::new(
            (counts[0] - 1) as f32,
            (counts[1] - 1) as f32,
            (counts[2] - 1) as f32,
        );
        Self {
            origin: center - half,
            spacing: size / steps,
            counts,
        }
    }

    /// The target spacing [`ProbeGrid::new`] really uses for a box of `half_extents`:
    /// `spacing` (sanitized), widened by 10% steps until at most `max_probes` fit.
    #[must_use]
    pub fn fit_spacing(half_extents: Vec3, spacing: f32, max_probes: u32) -> f32 {
        let size = half_extents.abs().max(Vec3::splat(0.05)) * 2.0;
        let mut target = if spacing.is_finite() {
            spacing.max(0.1)
        } else {
            AUTO_SPACING
        };
        // Terminates: counts fall to [2, 2, 2] = 8 probes as the spacing grows.
        while Self::counts_for(size, target).iter().product::<u32>() > max_probes.max(8) {
            target *= 1.1;
        }
        target
    }

    /// The grid of `volume` placed at `transform` (translation = center), capped at
    /// [`MAX_PROBES`].
    #[must_use]
    pub fn of_volume(transform: &Transform, volume: &GiVolume) -> Self {
        Self::new(
            transform.translation,
            volume.half_extents,
            volume.probe_spacing,
            MAX_PROBES,
        )
    }

    fn counts_for(size: Vec3, spacing: f32) -> [u32; 3] {
        let n = |s: f32| ((s / spacing).floor() as u32 + 1).clamp(2, 4096);
        [n(size.x), n(size.y), n(size.z)]
    }

    /// Total number of probes.
    #[must_use]
    pub fn probe_count(&self) -> u32 {
        self.counts.iter().product()
    }

    /// Linear index of probe `(x, y, z)`: x fastest, then y, then z (the GPU uses the same
    /// order, `gi_common.glsl` `gi_probe_index`).
    #[must_use]
    pub fn index(&self, x: u32, y: u32, z: u32) -> u32 {
        x + self.counts[0] * (y + self.counts[1] * z)
    }

    /// Inverse of [`ProbeGrid::index`].
    #[must_use]
    pub fn coords(&self, index: u32) -> [u32; 3] {
        let x = index % self.counts[0];
        let y = (index / self.counts[0]) % self.counts[1];
        let z = index / (self.counts[0] * self.counts[1]);
        [x, y, z]
    }

    /// World position of probe `(x, y, z)` (before the renderer's per-probe relocation).
    #[must_use]
    pub fn position(&self, x: u32, y: u32, z: u32) -> Vec3 {
        self.origin + Vec3::new(x as f32, y as f32, z as f32) * self.spacing
    }

    /// The box the probes span (first probe to last probe).
    #[must_use]
    pub fn bounds(&self) -> (Vec3, Vec3) {
        let [x, y, z] = self.counts;
        (self.origin, self.position(x - 1, y - 1, z - 1))
    }

    /// The grid cell containing world point `p`: the probe with the smallest coordinates
    /// of the 8 surrounding `p` (clamped to the grid), and where `p` lies in that cell
    /// (0..1 per axis: the trilinear weights). Points outside the box are clamped onto it.
    /// Same math as `gi_common.glsl` `gi_cell`.
    #[must_use]
    pub fn cell(&self, p: Vec3) -> ([u32; 3], Vec3) {
        let rel = (p - self.origin) / self.spacing;
        let max = Vec3::new(
            (self.counts[0] - 2) as f32,
            (self.counts[1] - 2) as f32,
            (self.counts[2] - 2) as f32,
        );
        let base = rel.floor().clamp(Vec3::ZERO, max);
        let alpha = (rel - base).clamp(Vec3::ZERO, Vec3::ONE);
        ([base.x as u32, base.y as u32, base.z as u32], alpha)
    }
}

/// The volume a level without a [`GiVolume`] gets: the level bounds (`min`, `max`, e.g.
/// the box around every level mesh) plus [`AUTO_MARGIN`], probes [`AUTO_SPACING`] apart,
/// at most [`AUTO_MAX_PROBES`] (wider spacing for big levels). Returns the volume's
/// center (its Transform translation) and the volume.
///
/// Why automatic: every level made before GI existed should get bounce light without
/// anyone placing a volume, the same way levels without a sun get the default sun.
#[must_use]
pub fn auto_fit(min: Vec3, max: Vec3) -> (Vec3, GiVolume) {
    let lo = min.min(max);
    let hi = min.max(max);
    let center = (lo + hi) * 0.5;
    let half = (hi - lo) * 0.5 + Vec3::splat(AUTO_MARGIN);
    // Pick the spacing the cap allows (the same search ProbeGrid::new does), so the
    // volume's own `probe_spacing` field says what the grid really uses.
    let spacing = ProbeGrid::fit_spacing(half, AUTO_SPACING, AUTO_MAX_PROBES);
    (
        center,
        GiVolume {
            half_extents: half,
            probe_spacing: spacing,
            ..GiVolume::default()
        },
    )
}

/// Where a world's GI comes from this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GiSource {
    /// A [`GiVolume`] entity (the first enabled one, in entity order).
    Volume(Entity, Transform, GiVolume),
    /// No volume entity: fitted around the level bounds ([`auto_fit`]).
    Auto(Vec3, GiVolume),
    /// GI is off for this level: its volume entities are all disabled, or there is no
    /// volume and no level geometry to fit one around.
    None,
}

impl GiSource {
    /// The probe grid and volume settings, if there is GI.
    #[must_use]
    pub fn grid(&self) -> Option<(ProbeGrid, GiVolume)> {
        match *self {
            Self::Volume(_, t, v) => Some((ProbeGrid::of_volume(&t, &v), v)),
            Self::Auto(center, v) => Some((
                ProbeGrid::new(center, v.half_extents, v.probe_spacing, AUTO_MAX_PROBES),
                v,
            )),
            Self::None => None,
        }
    }
}

/// The GI volume of `world`: its first enabled [`GiVolume`] entity (entities without a
/// `Transform` are centered at the origin), else one fitted around `level_bounds` (the
/// renderer's level box, `None` = nothing to fit around). A world whose volumes are all
/// disabled has no GI.
///
/// Multiple volumes (e.g. a dense one indoors inside a coarse one outdoors) are a planned
/// extension: the shader would pick, per pixel, the densest volume containing the point
/// and blend at its edges (docs/learn/20, "More than one volume").
#[must_use]
pub fn gi_source(world: &World, level_bounds: Option<(Vec3, Vec3)>) -> GiSource {
    let mut volumes: Vec<(Entity, Transform, GiVolume)> = world
        .query_ref::<(Entity, &GiVolume, Option<&Transform>)>()
        .map(|(e, v, t)| (e, t.copied().unwrap_or(Transform::IDENTITY), *v))
        .collect();
    volumes.sort_by_key(|(e, _, _)| *e);
    if let Some(&(e, t, v)) = volumes.iter().find(|(_, _, v)| v.enabled) {
        return GiSource::Volume(e, t, v);
    }
    if !volumes.is_empty() {
        return GiSource::None;
    }
    match level_bounds {
        Some((min, max)) if min.is_finite() && max.is_finite() => {
            let (center, volume) = auto_fit(min, max);
            GiSource::Auto(center, volume)
        }
        _ => GiSource::None,
    }
}

#[cfg(test)]
mod tests {
    use lg_reflect::{Reflect, ReflectWorldExt, Value};

    use super::*;
    use crate::reflect::register_world_types;

    #[test]
    fn grid_counts_and_spacing_fill_the_box() {
        // 20 x 8 x 20 m at 2 m: 11 x 5 x 11 probes, exactly 2 m apart, corners on the box.
        let g = ProbeGrid::new(
            Vec3::new(0.0, 4.0, 0.0),
            Vec3::new(10.0, 4.0, 10.0),
            2.0,
            9999,
        );
        assert_eq!(g.counts, [11, 5, 11]);
        assert_eq!(g.probe_count(), 605);
        assert!((g.spacing - Vec3::splat(2.0)).length() < 1e-5);
        assert_eq!(g.origin, Vec3::new(-10.0, 0.0, -10.0));
        let (lo, hi) = g.bounds();
        assert!((lo - Vec3::new(-10.0, 0.0, -10.0)).length() < 1e-5);
        assert!((hi - Vec3::new(10.0, 8.0, 10.0)).length() < 1e-4);
        // A size that is not a multiple: 5 m at 2 m -> 3 probes, stretched to 2.5 m.
        let g = ProbeGrid::new(Vec3::ZERO, Vec3::splat(2.5), 2.0, 9999);
        assert_eq!(g.counts, [3, 3, 3]);
        assert!((g.spacing.x - 2.5).abs() < 1e-6);
        // A tiny box still has 2 probes per axis (8 around every point).
        let g = ProbeGrid::new(Vec3::ZERO, Vec3::splat(0.1), 2.0, 9999);
        assert_eq!(g.counts, [2, 2, 2]);
    }

    #[test]
    fn grid_is_capped_by_widening_the_spacing() {
        let g = ProbeGrid::new(Vec3::ZERO, Vec3::splat(100.0), 1.0, 1000);
        assert!(g.probe_count() <= 1000, "{:?}", g.counts);
        assert!(
            g.probe_count() > 500,
            "not much below the cap: {:?}",
            g.counts
        );
        // Garbage spacing falls back to the default rather than exploding.
        let g = ProbeGrid::new(Vec3::ZERO, Vec3::splat(4.0), f32::NAN, MAX_PROBES);
        assert_eq!(g.counts, [5, 5, 5]);
        let g = ProbeGrid::new(Vec3::ZERO, Vec3::splat(4.0), 0.0, MAX_PROBES);
        assert!(g.probe_count() <= MAX_PROBES);
    }

    #[test]
    fn probe_index_and_coords_round_trip() {
        let g = ProbeGrid::new(Vec3::ZERO, Vec3::new(3.0, 1.0, 2.0), 1.0, 9999);
        assert_eq!(g.counts, [7, 3, 5]);
        let mut seen = vec![false; g.probe_count() as usize];
        for z in 0..5 {
            for y in 0..3 {
                for x in 0..7 {
                    let i = g.index(x, y, z);
                    assert_eq!(g.coords(i), [x, y, z]);
                    assert!(!seen[i as usize]);
                    seen[i as usize] = true;
                }
            }
        }
        // x fastest, then y, then z (the GPU's order).
        assert_eq!(g.index(1, 0, 0), 1);
        assert_eq!(g.index(0, 1, 0), 7);
        assert_eq!(g.index(0, 0, 1), 21);
        assert_eq!(g.position(1, 2, 3), Vec3::new(-2.0, 1.0, 1.0));
    }

    #[test]
    fn cell_lookup_gives_base_probe_and_trilinear_weights() {
        let g = ProbeGrid::new(Vec3::splat(2.0), Vec3::splat(2.0), 1.0, 9999);
        // Probes at 0, 1, 2, 3, 4 on each axis.
        let (base, a) = g.cell(Vec3::new(1.25, 0.5, 3.75));
        assert_eq!(base, [1, 0, 3]);
        assert!((a - Vec3::new(0.25, 0.5, 0.75)).length() < 1e-5);
        // On the last probe: the last cell, weight 1 on its far corner (no out-of-range
        // base probe).
        let (base, a) = g.cell(Vec3::splat(4.0));
        assert_eq!(base, [3, 3, 3]);
        assert_eq!(a, Vec3::ONE);
        // Outside the box: clamped onto it.
        let (base, a) = g.cell(Vec3::new(-5.0, 9.0, 2.0));
        assert_eq!(base, [0, 3, 2]);
        assert_eq!(a, Vec3::new(0.0, 1.0, 0.0));
    }

    #[test]
    fn auto_fit_covers_the_level_with_capped_probes() {
        // A 40 x 6 x 30 m level.
        let (min, max) = (Vec3::new(-20.0, 0.0, -15.0), Vec3::new(20.0, 6.0, 15.0));
        let (center, v) = auto_fit(max, min); // corner order does not matter
        assert_eq!(center, Vec3::new(0.0, 3.0, 0.0));
        assert_eq!(v.half_extents, Vec3::new(20.5, 3.5, 15.5));
        assert!(v.enabled);
        let g = ProbeGrid::new(center, v.half_extents, v.probe_spacing, AUTO_MAX_PROBES);
        assert!(g.probe_count() <= AUTO_MAX_PROBES);
        // Fits at the default spacing: 21 x 4 x 16.
        assert_eq!(g.counts, [21, 4, 16]);
        let (lo, hi) = g.bounds();
        assert!(lo.cmple(min).all() && hi.cmpge(max - Vec3::splat(1e-4)).all());
        // A huge level: same cap, wider spacing, recorded in the volume.
        let (c, v) = auto_fit(Vec3::splat(-200.0), Vec3::splat(200.0));
        let g = ProbeGrid::new(c, v.half_extents, v.probe_spacing, AUTO_MAX_PROBES);
        assert!(g.probe_count() <= AUTO_MAX_PROBES);
        assert!(v.probe_spacing > 20.0, "{}", v.probe_spacing);
        assert_eq!(GiSource::Auto(c, v).grid().unwrap().0, g);
    }

    #[test]
    fn source_prefers_the_first_enabled_volume() {
        let mut world = World::new();
        let bounds = Some((Vec3::splat(-5.0), Vec3::splat(5.0)));
        assert!(matches!(gi_source(&world, bounds), GiSource::Auto(..)));
        assert_eq!(gi_source(&world, None), GiSource::None);
        let off = world.spawn((
            Transform::IDENTITY,
            GiVolume {
                enabled: false,
                ..GiVolume::default()
            },
        ));
        // Only a disabled volume: the level opted out.
        assert_eq!(gi_source(&world, bounds), GiSource::None);
        let t = Transform::from_translation(Vec3::new(1.0, 2.0, 3.0));
        let on = world.spawn((t, GiVolume::default()));
        match gi_source(&world, bounds) {
            GiSource::Volume(e, tr, v) => {
                assert_eq!((e, tr, v), (on, t, GiVolume::default()));
            }
            other => panic!("{other:?}"),
        }
        let (grid, _) = gi_source(&world, bounds).grid().unwrap();
        assert_eq!(grid.origin, Vec3::new(-9.0, -2.0, -7.0));
        let _ = off;
    }

    #[test]
    fn gi_volume_is_reflected_with_ranges_and_partial_json() {
        let mut world = World::new();
        register_world_types(&mut world);
        let e = world.spawn((Transform::IDENTITY, GiVolume::default()));
        let registry = world.registry().unwrap().clone();
        let r = registry.get("GiVolume").expect("registered");
        r.set_path(&mut world, e, "probe_spacing", Value::Float(1.5))
            .unwrap();
        r.set_path(&mut world, e, "rays_per_probe", Value::Int(64))
            .unwrap();
        r.set_path(&mut world, e, "enabled", Value::Bool(false))
            .unwrap();
        let v = *world.get::<GiVolume>(e).unwrap();
        assert_eq!(
            (v.probe_spacing, v.rays_per_probe, v.enabled),
            (1.5, 64, false)
        );
        // Out of range: rejected with a message.
        assert!(
            r.set_path(&mut world, e, "rays_per_probe", Value::Int(4096))
                .is_err()
        );
        assert!(
            r.set_path(&mut world, e, "hysteresis", Value::Float(1.0))
                .is_err()
        );
        assert!(
            r.set_path(&mut world, e, "probe_spacing", Value::Float(0.0))
                .is_err()
        );
        // Partial JSON fills the rest from Default; values round trip.
        let built: GiVolume = lg_reflect::from_json(r#"{"intensity": 2.0}"#).unwrap();
        assert_eq!(
            built,
            GiVolume {
                intensity: 2.0,
                ..GiVolume::default()
            }
        );
        assert_eq!(GiVolume::from_value(&v.to_value()).unwrap(), v);
    }
}
