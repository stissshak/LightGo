//! CPU copies of the DDGI shader math (`shaders/gi_*.glsl`), with tests. The shaders are
//! the real thing; these exist so the formulas can be checked (round trips, edge cases)
//! without a GPU, and so the layout decisions (atlas size, batches) have one home.
//! Change a formula here and in the shader together.

use lg_math::{Mat3, Quat, Vec2, Vec3};

/// Interior texels per side of a probe's irradiance tile (`GI_IRRADIANCE_TEXELS`).
pub const IRRADIANCE_TEXELS: u32 = 8;
/// Interior texels per side of a probe's distance tile (`GI_DISTANCE_TEXELS`; 8, not
/// the paper's 16: measured cheaper with no visible loss, see gi_common.glsl).
pub const DISTANCE_TEXELS: u32 = 8;
/// Most rays a probe traces per frame (`GI_MAX_RAYS` in gi_update.glsl: shared memory).
pub const MAX_RAYS_PER_PROBE: u32 = 256;
/// Fewest rays per probe (below that a frame's estimate is too noisy to blend).
pub const MIN_RAYS_PER_PROBE: u32 = 16;
/// Rays traced per frame at most, all probes together. A volume with more probes than
/// `RAY_BUDGET / rays_per_probe` updates a rotating subset each frame (every probe is
/// still updated every few frames). 256 Ki rays: 2048 probes x 128 rays.
pub const RAY_BUDGET: u32 = 256 * 1024;
/// Backface distances are stored multiplied by this, negated (`GI_BACKFACE_SCALE`).
pub const BACKFACE_SCALE: f32 = 0.2;
/// More backface hits than this fraction of a probe's rays: inside geometry.
pub const BACKFACE_FRACTION: f32 = 0.25;
/// Relocation offsets stay within this fraction of the spacing per axis.
pub const MAX_OFFSET: f32 = 0.45;
/// Updates (per probe) after a reset during which probes may relocate.
pub const RELOCATION_UPDATES: u32 = 48;

/// Probe states (`.w` of the probe data; `GI_PROBE_*` in gi_common.glsl).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeState {
    /// Not updated since the last reset: lookups skip it.
    Fresh = 0,
    /// Used by lookups.
    Active = 1,
    /// Inside geometry: never used.
    Inactive = 2,
}

/// Octahedral encoding of a unit vector into `[-1, 1]^2` (`gi_oct_encode`).
#[must_use]
pub fn oct_encode(n: Vec3) -> Vec2 {
    let l1 = (n.x.abs() + n.y.abs() + n.z.abs()).max(1e-20);
    let p = Vec2::new(n.x, n.y) / l1;
    if n.z >= 0.0 {
        p
    } else {
        let sign = Vec2::new(
            if p.x >= 0.0 { 1.0 } else { -1.0 },
            if p.y >= 0.0 { 1.0 } else { -1.0 },
        );
        (Vec2::ONE - Vec2::new(p.y, p.x).abs()) * sign
    }
}

/// Inverse of [`oct_encode`] (`gi_oct_decode`).
#[must_use]
pub fn oct_decode(e: Vec2) -> Vec3 {
    let z = 1.0 - e.x.abs() - e.y.abs();
    let xy = if z < 0.0 {
        let sign = Vec2::new(
            if e.x >= 0.0 { 1.0 } else { -1.0 },
            if e.y >= 0.0 { 1.0 } else { -1.0 },
        );
        (Vec2::ONE - Vec2::new(e.y, e.x).abs()) * sign
    } else {
        e
    };
    Vec3::new(xy.x, xy.y, z).normalize()
}

/// The direction an interior texel `(x, y)` of an `n x n` tile stands for (its center,
/// decoded): what the update shader averages the rays around.
#[must_use]
pub fn texel_direction(x: u32, y: u32, n: u32) -> Vec3 {
    let uv = (Vec2::new(x as f32, y as f32) + 0.5) / n as f32 * 2.0 - 1.0;
    oct_decode(uv)
}

/// Point `i` of `n` of the spherical Fibonacci pattern (`gi_spherical_fibonacci`).
#[must_use]
pub fn spherical_fibonacci(i: u32, n: u32) -> Vec3 {
    let phi = 2.0 * std::f32::consts::PI * (i as f32 * 0.618_034).fract();
    let cos_theta = 1.0 - (2.0 * i as f32 + 1.0) / n as f32;
    let sin_theta = (1.0 - cos_theta * cos_theta).clamp(0.0, 1.0).sqrt();
    Vec3::new(phi.cos() * sin_theta, phi.sin() * sin_theta, cos_theta)
}

/// A pseudo-random rotation for frame `frame` (uniform over all rotations: Shoemake's
/// method, three uniform numbers -> a unit quaternion), as the three columns the shader
/// gets (`gi_rotation`). Deterministic per frame, so a frame can be reproduced.
#[must_use]
pub fn random_rotation(frame: u32) -> Mat3 {
    let u = |k: u32| {
        (hash_u32(frame.wrapping_mul(3).wrapping_add(k)) >> 8) as f32 / (1u32 << 24) as f32
    };
    let (u1, u2, u3) = (u(0), u(1), u(2));
    let tau = 2.0 * std::f32::consts::PI;
    let a = (1.0 - u1).sqrt();
    let b = u1.sqrt();
    let q = Quat::from_xyzw(
        a * (tau * u2).sin(),
        a * (tau * u2).cos(),
        b * (tau * u3).sin(),
        b * (tau * u3).cos(),
    );
    Mat3::from_quat(q.normalize())
}

/// An integer hash with good avalanche (the shaders' `hash_u32`, "lowbias32").
#[must_use]
pub fn hash_u32(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^= x >> 16;
    x
}

/// Atlas layout for `capacity` probes: probes per row (about square), and the texel size
/// of the irradiance and distance atlases (tiles of interior + 2 border texels).
#[must_use]
pub fn atlas_layout(capacity: u32) -> AtlasLayout {
    let capacity = capacity.max(1);
    let per_row = (capacity as f32).sqrt().ceil() as u32;
    let rows = capacity.div_ceil(per_row);
    let size = |interior: u32| (per_row * (interior + 2), rows * (interior + 2));
    AtlasLayout {
        per_row,
        rows,
        irradiance: size(IRRADIANCE_TEXELS),
        distance: size(DISTANCE_TEXELS),
    }
}

/// See [`atlas_layout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasLayout {
    pub per_row: u32,
    pub rows: u32,
    /// Irradiance atlas size in texels (width, height).
    pub irradiance: (u32, u32),
    /// Distance atlas size in texels.
    pub distance: (u32, u32),
}

/// Top-left texel of probe `i`'s tile (`gi_tile_origin`).
#[must_use]
pub fn tile_origin(i: u32, interior: u32, per_row: u32) -> (u32, u32) {
    (
        (i % per_row) * (interior + 2),
        (i / per_row) * (interior + 2),
    )
}

/// The border texels interior texel `(x, y)` (tile coordinates, interior = `1..=n`) is
/// copied to, as the update shader writes them.
#[must_use]
pub fn border_targets(n: u32, x: u32, y: u32) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    if y == 1 {
        out.push((n + 1 - x, 0));
    }
    if y == n {
        out.push((n + 1 - x, n + 1));
    }
    if x == 1 {
        out.push((0, n + 1 - y));
    }
    if x == n {
        out.push((n + 1, n + 1 - y));
    }
    if x == n && y == n {
        out.push((0, 0));
    }
    if x == 1 && y == n {
        out.push((n + 1, 0));
    }
    if x == n && y == 1 {
        out.push((0, n + 1));
    }
    if x == 1 && y == 1 {
        out.push((n + 1, n + 1));
    }
    out
}

/// Chebyshev visibility of a point `dist` meters from a probe whose distance map stores
/// `(mean, mean_sq)` in that direction (`gi_chebyshev`), cubed.
#[must_use]
pub fn chebyshev_visibility(mean: f32, mean_sq: f32, dist: f32) -> f32 {
    if dist <= mean {
        return 1.0;
    }
    let variance = (mean_sq - mean * mean).abs();
    let d = dist - mean;
    let v = variance / (variance + d * d).max(1e-6);
    v * v * v
}

/// The temporal blend of one irradiance texel (`gi_update.glsl`): `estimate` (this
/// frame) and `old` (stored), `hysteresis` (the volume's), `fresh` (first update after a
/// reset). Big changes (over 25% of the brighter luminance) keep at most 0.85 of the old.
#[must_use]
pub fn blend_irradiance(estimate: Vec3, old: Vec3, hysteresis: f32, fresh: bool) -> Vec3 {
    let mut h = if fresh { 0.0 } else { hysteresis };
    let lum = |c: Vec3| c.dot(Vec3::new(0.2126, 0.7152, 0.0722));
    let (l_new, l_old) = (lum(estimate), lum(old));
    if (l_new - l_old).abs() > 0.25 * l_new.max(l_old).max(0.05) {
        h = h.min(0.85);
    }
    estimate.lerp(old, h)
}

/// Volume weight at `p` (`gi_edge_weight`): 1 inside `[lo, hi]`, falling linearly to 0
/// at `fade` meters outside.
#[must_use]
pub fn edge_weight(p: Vec3, lo: Vec3, hi: Vec3, fade: f32) -> f32 {
    let outside = (lo - p).max(p - hi).max(Vec3::ZERO);
    (1.0 - outside.length() / fade.max(1e-3)).clamp(0.0, 1.0)
}

/// The probes one frame updates: `(first, count)` of a rotating window over
/// `probe_count` probes, at most [`RAY_BUDGET`] rays. `cursor` = the first probe of this
/// frame (advance it by `count` each frame, modulo `probe_count`).
#[must_use]
pub fn batch(probe_count: u32, rays_per_probe: u32, cursor: u32) -> (u32, u32) {
    let probe_count = probe_count.max(1);
    let per_frame = (RAY_BUDGET / rays_per_probe.max(1)).clamp(1, probe_count);
    (cursor % probe_count, per_frame)
}

/// Rays per probe actually traced: the smaller of the volume's and the quality setting's,
/// in [`MIN_RAYS_PER_PROBE`]..=[`MAX_RAYS_PER_PROBE`].
#[must_use]
pub fn effective_rays(volume: u32, setting: u32) -> u32 {
    volume
        .min(setting)
        .clamp(MIN_RAYS_PER_PROBE, MAX_RAYS_PER_PROBE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn octahedral_round_trip_and_texel_centers() {
        for i in 0..500 {
            let d = spherical_fibonacci(i, 500);
            let e = oct_encode(d);
            assert!(e.x.abs() <= 1.0 && e.y.abs() <= 1.0);
            assert!((oct_decode(e) - d).length() < 1e-5, "{d}");
        }
        // Axes land where expected: +z center, -z corners, +x / +y edge midpoints.
        assert_eq!(oct_encode(Vec3::Z), Vec2::ZERO);
        assert_eq!(oct_encode(Vec3::X), Vec2::new(1.0, 0.0));
        assert_eq!(oct_encode(Vec3::Y), Vec2::new(0.0, 1.0));
        assert_eq!(oct_encode(-Vec3::Z).abs(), Vec2::ONE);
        // Every texel center decodes to a unit vector, all distinct.
        let n = IRRADIANCE_TEXELS;
        let dirs: Vec<Vec3> = (0..n * n)
            .map(|k| texel_direction(k % n, k / n, n))
            .collect();
        for (a, da) in dirs.iter().enumerate() {
            assert!((da.length() - 1.0).abs() < 1e-5);
            for db in &dirs[a + 1..] {
                assert!((*da - *db).length() > 0.05);
            }
        }
    }

    #[test]
    fn spherical_fibonacci_covers_the_sphere_evenly() {
        for n in [16u32, 64, 128, 256] {
            let mut mean = Vec3::ZERO;
            for i in 0..n {
                let d = spherical_fibonacci(i, n);
                assert!((d.length() - 1.0).abs() < 1e-5);
                mean += d;
            }
            // Evenly spread points cancel out.
            assert!((mean / n as f32).length() < 0.05, "n {n}: {mean}");
        }
        // Every direction has a ray within ~25 degrees at 128 rays.
        let rays: Vec<Vec3> = (0..128).map(|i| spherical_fibonacci(i, 128)).collect();
        for k in 0..200 {
            let probe = spherical_fibonacci(k, 200);
            let best = rays.iter().map(|r| r.dot(probe)).fold(-1.0, f32::max);
            assert!(best > 0.9, "{probe}: {best}");
        }
    }

    #[test]
    fn random_rotations_are_rotations_and_vary() {
        let mut previous = Mat3::IDENTITY;
        for frame in 0..50 {
            let m = random_rotation(frame);
            assert!((m.determinant() - 1.0).abs() < 1e-4);
            assert!(
                (m * m.transpose() - Mat3::IDENTITY)
                    .abs()
                    .to_cols_array()
                    .iter()
                    .all(|v| *v < 1e-4)
            );
            assert_ne!(m, previous);
            previous = m;
        }
        assert_eq!(random_rotation(7), random_rotation(7));
    }

    #[test]
    fn atlas_layout_and_tiles() {
        let l = atlas_layout(8192);
        assert_eq!(l.per_row, 91);
        assert!(l.per_row * l.rows >= 8192);
        assert_eq!(l.irradiance, (91 * 10, 91 * 10));
        assert_eq!(l.distance, (91 * 10, 91 * 10));
        assert_eq!(atlas_layout(1).per_row, 1);
        assert_eq!(tile_origin(0, 8, 91), (0, 0));
        assert_eq!(tile_origin(92, 8, 91), (10, 10));
        assert_eq!(tile_origin(92, 16, 91), (18, 18)); // any tile size
        // The last probe's tile fits.
        let (x, y) = tile_origin(8191, DISTANCE_TEXELS, l.per_row);
        let tile = DISTANCE_TEXELS + 2;
        assert!(x + tile <= l.distance.0 && y + tile <= l.distance.1);
    }

    #[test]
    fn border_texels_are_written_exactly_once_from_the_octahedral_neighbor() {
        for n in [IRRADIANCE_TEXELS, DISTANCE_TEXELS] {
            let mut written = std::collections::HashMap::new();
            for y in 1..=n {
                for x in 1..=n {
                    for t in border_targets(n, x, y) {
                        assert!(written.insert(t, (x, y)).is_none(), "{t:?} twice");
                    }
                }
            }
            // Every border texel of the (n + 2)^2 tile, and nothing else.
            assert_eq!(written.len() as u32, 4 * (n + 1));
            for ((bx, by), (x, y)) in written {
                assert!(bx == 0 || by == 0 || bx == n + 1 || by == n + 1);
                // Its source's direction is the continuation of the sphere across the
                // seam: the border texel center (outside the square) folds back onto it.
                let uv = |px: u32, py: u32| {
                    (Vec2::new(px as f32, py as f32) - 1.0 + 0.5) / n as f32 * 2.0 - 1.0
                };
                let outside = uv(bx, by);
                // Fold a point outside the square back across the nearest edges (the
                // octahedral wrap), then compare with the source texel's center.
                let mut f = outside;
                if f.x.abs() > 1.0 {
                    f = Vec2::new(f.x.signum() * 2.0 - f.x, -f.y);
                }
                if f.y.abs() > 1.0 {
                    f = Vec2::new(-f.x, f.y.signum() * 2.0 - f.y);
                }
                assert!(
                    (f - uv(x, y)).length() < 1e-5,
                    "n {n} border {bx},{by} <- {x},{y}"
                );
            }
        }
    }

    #[test]
    fn chebyshev_weight() {
        // In front of the mean surface: fully visible.
        assert_eq!(chebyshev_visibility(2.0, 4.0, 1.0), 1.0);
        assert_eq!(chebyshev_visibility(2.0, 4.0, 2.0), 1.0);
        // Behind a sharp surface (no variance): hidden.
        assert!(chebyshev_visibility(2.0, 4.0, 2.5) < 1e-6);
        // Behind a fuzzy one: partially, falling with distance.
        let a = chebyshev_visibility(2.0, 4.5, 2.2);
        let b = chebyshev_visibility(2.0, 4.5, 3.0);
        assert!(a > b && b > 0.0 && a < 1.0, "{a} {b}");
        // Float noise making mean_sq < mean^2 does not produce NaN.
        assert!(chebyshev_visibility(2.0, 3.99, 2.5).is_finite());
    }

    #[test]
    fn hysteresis_blending() {
        let old = Vec3::splat(1.0);
        // Small change: the volume's hysteresis.
        let b = blend_irradiance(Vec3::splat(1.1), old, 0.97, false);
        assert!((b.x - (1.1 * 0.03 + 0.97)).abs() < 1e-6);
        // First update: no history.
        assert_eq!(
            blend_irradiance(Vec3::splat(0.3), old, 0.97, true),
            Vec3::splat(0.3)
        );
        // Big change (light switched off): at most 0.85 history.
        let b = blend_irradiance(Vec3::ZERO, old, 0.97, false);
        assert!((b.x - 0.85).abs() < 1e-6);
        // Repeated updates converge to the new value.
        let mut v = Vec3::ZERO;
        for _ in 0..300 {
            v = blend_irradiance(Vec3::splat(2.0), v, 0.97, false);
        }
        assert!((v.x - 2.0).abs() < 1e-3);
    }

    #[test]
    fn edge_weight_fades_outside_the_box() {
        let (lo, hi) = (Vec3::ZERO, Vec3::splat(10.0));
        assert_eq!(edge_weight(Vec3::splat(5.0), lo, hi, 1.0), 1.0);
        assert_eq!(edge_weight(Vec3::new(10.0, 5.0, 0.0), lo, hi, 1.0), 1.0);
        assert!((edge_weight(Vec3::new(10.5, 5.0, 5.0), lo, hi, 1.0) - 0.5).abs() < 1e-6);
        assert_eq!(edge_weight(Vec3::new(5.0, -3.0, 5.0), lo, hi, 1.0), 0.0);
    }

    #[test]
    fn batches_respect_the_ray_budget() {
        // Small volume: everything every frame.
        assert_eq!(batch(500, 128, 0), (0, 500));
        // Big volume: a rotating window of budget / rays probes.
        let (first, count) = batch(8192, 128, 4000);
        assert_eq!((first, count), (4000, RAY_BUDGET / 128));
        assert!(count * 128 <= RAY_BUDGET);
        assert_eq!(batch(8192, 128, 9000).0, 9000 % 8192);
        assert_eq!(effective_rays(128, 64), 64);
        assert_eq!(effective_rays(1000, 1000), MAX_RAYS_PER_PROBE);
        assert_eq!(effective_rays(1, 128), MIN_RAYS_PER_PROBE);
    }
}
