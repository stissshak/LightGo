//! CPU copies of the reference path tracer's sampling math (`shaders/reference_pt.comp`),
//! so it can be unit tested: GLSL cannot be. Same names as the shader; keep them in sync.
//!
//! The theory is the owner's lectures 12 ("Интеграл освещённости. Трассировка путей") and
//! 13 ("Продвинутые методы трассировки путей"); `docs/learn/27-reference-path-tracer.md`
//! walks through every function here with the lectures' formulas.
//!
//! Contents:
//! - quasi-Monte Carlo numbers (*квази-Монте-Карло*): the Sobol (0,2)-sequence, Owen
//!   scrambled per pixel and per pair of dimensions (Burley 2020), so every pair of
//!   dimensions is *stratified* (*стратификация*) over the samples of a pixel;
//! - the BSDF sampling of our material (Lambert + GGX, `pbr.rs`): which lobe, the
//!   directions, and the mixture density `p_bsdf`;
//! - light sampling (*выборка источников*): uniform directions in the cone a sphere light
//!   or the sun disk covers, with its density `p_light`;
//! - MIS weights (*многократная выборка по значимости*): balance and power heuristics;
//! - Russian roulette (*русская рулетка*).

use std::f32::consts::PI;

use lg_math::{Vec2, Vec3};

use crate::denoise::math::{hash_u32, luminance};
use crate::pbr;

// ---- Quasi-Monte Carlo: Owen-scrambled Sobol --------------------------------------------

/// First Sobol dimension: the van der Corput sequence in base 2 (the bits of the index
/// mirrored around the binary point: 1 -> 0.5, 2 -> 0.25, 3 -> 0.75...). As a 32-bit
/// fixed-point fraction.
#[must_use]
pub fn sobol_dim0(index: u32) -> u32 {
    index.reverse_bits()
}

/// Second Sobol dimension (32-bit fixed point). Its direction numbers are Pascal's
/// triangle mod 2: start with the top bit and xor the vector with itself shifted right
/// by one at every step. Together with [`sobol_dim0`] this is a *(0,2)-sequence*: every
/// aligned block of `2^m` points has exactly one point in each of the `2^m` cells of
/// every `2^a x 2^b` grid with `a + b = m` (tested below). That is stratification that
/// works for *any* power-of-two count, without knowing the count in advance (lecture 13,
/// "Квази-Монте-Карло": "первые 2^m точек стратифицированы").
#[must_use]
pub fn sobol_dim1(mut index: u32) -> u32 {
    let mut result = 0;
    let mut v = 1u32 << 31;
    while index != 0 {
        if index & 1 != 0 {
            result ^= v;
        }
        index >>= 1;
        v ^= v >> 1;
    }
    result
}

/// Laine-Karras style hash permutation: every bit is flipped depending only on the seed
/// and on the bits *below* it (adding a seed carries upward; multiplying by an even
/// constant moves bits upward). On a *bit-reversed* number that is exactly an Owen
/// scramble: each binary digit after the point is flipped depending only on the digits
/// before it, which keeps the net structure of [`sobol_dim0`] / [`sobol_dim1`].
/// Constants from Burley 2020, "Practical Hash-based Owen Scrambling" (JCGT 9(4)).
#[must_use]
pub fn laine_karras_permutation(mut x: u32, seed: u32) -> u32 {
    x = x.wrapping_add(seed);
    x ^= x.wrapping_mul(0x6c50_b47c);
    x ^= x.wrapping_mul(0xb82f_1e52);
    x ^= x.wrapping_mul(0xc7af_e638);
    x ^= x.wrapping_mul(0x8d22_f6e6);
    x
}

/// Owen scrambling (*перемешивание Оуэна*) of a 32-bit fixed-point number in [0, 1).
#[must_use]
pub fn nested_uniform_scramble(x: u32, seed: u32) -> u32 {
    laine_karras_permutation(x.reverse_bits(), seed).reverse_bits()
}

/// The per-pixel seed of every random number of that pixel.
#[must_use]
pub fn pixel_seed(x: u32, y: u32) -> u32 {
    hash_u32(x ^ hash_u32(y.wrapping_add(0x9e37_79b9)))
}

/// 24 bits of a 32-bit fixed-point number as a float in [0, 1) (24 bits: exactly what an
/// f32 mantissa holds, so the result is never rounded up to 1.0).
#[must_use]
pub fn to_unit(x: u32) -> f32 {
    (x >> 8) as f32 * (1.0 / 16_777_216.0)
}

/// Two quasi-random numbers in [0, 1): sample `index` of the pixel with seed `pixel` for
/// the pair of dimensions `dim`.
///
/// Lecture 13 ("Стратификация"): "стратифицируют каждую пару измерений отдельно и
/// случайно переставляют точки разных пар между собой". Exactly that (Burley 2020's
/// "padded" Owen-scrambled Sobol): each pair of dimensions gets the same 2D Sobol points,
/// but (1) Owen scrambled with its own seed (a randomized QMC point set: unbiased, and
/// pixels do not repeat each other) and (2) visited in its own shuffled order (the index
/// is scrambled too), so pairs are independent of each other. Shuffling the index keeps
/// every aligned power-of-two block of indices a block, so the first 1, 2, 4, 8...
/// samples of each pair stay stratified.
#[must_use]
pub fn qmc2(index: u32, dim: u32, pixel: u32) -> Vec2 {
    let seed = hash_u32(pixel ^ hash_u32(dim.wrapping_add(0x68bc_21eb)));
    let i = nested_uniform_scramble(index, seed);
    let x = nested_uniform_scramble(sobol_dim0(i), hash_u32(seed ^ 0xa511_e9b3));
    let y = nested_uniform_scramble(sobol_dim1(i), hash_u32(seed ^ 0x63d8_3595));
    Vec2::new(to_unit(x), to_unit(y))
}

/// Pair of dimensions of the sub-pixel position (anti-aliasing: the samples of a pixel
/// spread over its area, lecture 12 "по площади пикселя").
pub const DIM_PIXEL: u32 = 0;

/// Pair of dimensions of the BSDF direction at path vertex `bounce` (0 = the surface the
/// camera sees).
#[must_use]
pub fn dim_bsdf(bounce: u32) -> u32 {
    1 + 2 * bounce
}

/// Pair of dimensions at vertex `bounce`: x picks the BSDF lobe, y is the Russian
/// roulette number for continuing *past* that vertex.
#[must_use]
pub fn dim_lobe_rr(bounce: u32) -> u32 {
    2 + 2 * bounce
}

/// Pair of dimensions of the point sampled on light `light` at vertex `bounce` (one
/// shadow ray per light per vertex). Far above the BSDF pairs, so they never collide.
#[must_use]
pub fn dim_light(bounce: u32, light: u32) -> u32 {
    0x0001_0000 + bounce * crate::MAX_LIGHTS as u32 + light
}

// ---- Directions -------------------------------------------------------------------------

/// Cosine-weighted direction around +Z (Malley's method, lecture 12 "Как получить нужное
/// распределение"): a uniform point in the unit disk (`r = sqrt(u.x)`), lifted onto the
/// hemisphere. Density `p(ω) = cos θ / π`.
#[must_use]
pub fn sample_cosine(u: Vec2) -> Vec3 {
    let r = u.x.sqrt();
    let phi = 2.0 * PI * u.y;
    Vec3::new(r * phi.cos(), r * phi.sin(), (1.0 - u.x).max(0.0).sqrt())
}

/// Uniform direction inside the cone around +Z whose half-angle has `1 - cos θmax =
/// one_minus_cos` (lecture 12 "Выборка источников света": directions uniform in the cone
/// a sphere occupies). Density `1 / (2π (1 - cos θmax))`. Written with `1 - cos` rather
/// than `cos`: for the sun (half a degree) `cos θmax` is 0.99996, and `1 - cos` computed
/// from it would keep only one significant digit in f32.
#[must_use]
pub fn sample_cone(u: Vec2, one_minus_cos: f32) -> Vec3 {
    let a = u.x * one_minus_cos; // 1 - cos θ, uniform in [0, 1 - cos θmax]
    let cos_theta = 1.0 - a;
    let sin_theta = (a * (2.0 - a)).max(0.0).sqrt(); // sin² = 1 - cos² = a (2 - a)
    let phi = 2.0 * PI * u.y;
    Vec3::new(sin_theta * phi.cos(), sin_theta * phi.sin(), cos_theta)
}

/// Solid angle of a cone with `1 - cos θmax = one_minus_cos`: `2π (1 - cos θmax)`.
#[must_use]
pub fn cone_solid_angle(one_minus_cos: f32) -> f32 {
    2.0 * PI * one_minus_cos
}

/// `1 - cos θmax` of a cone with `sin² θmax = sin2`, computed without cancellation:
/// `1 - sqrt(1 - s) = s / (1 + sqrt(1 - s))`.
#[must_use]
pub fn one_minus_cos_from_sin2(sin2: f32) -> f32 {
    sin2 / (1.0 + (1.0 - sin2).max(0.0).sqrt())
}

// ---- Lights -----------------------------------------------------------------------------

/// The cone a sphere light of radius `radius` covers from `dist2` (squared distance to
/// its center) away, as `sin² θmax = R² / d²`; `None` for a point light (radius 0) or a
/// point inside the sphere: those are sampled as a point (a delta light: no MIS).
#[must_use]
pub fn sphere_light_sin2(dist2: f32, radius: f32) -> Option<f32> {
    if radius <= 0.0 || dist2 <= radius * radius {
        return None;
    }
    Some(radius * radius / dist2)
}

/// Radiance of a sphere light of intensity `intensity` (the engine's `radiance.rgb`
/// times the range window and spot cone at the shading point) and radius `radius`:
/// `L = I / (π R²)`. Why: a sphere of radiance `L` seen from `d` gives a surface facing
/// it the irradiance `π L sin² θmax = π L R² / d²` (lecture 11: a disk of radiance `L`
/// filling the cone). With this `L` that is exactly `I / d²`, the engine's inverse-square
/// law, at *every* distance outside the sphere, and `I / R²` touching it: the clamp
/// `1 / max(d², R²)` of the real-time shader (`direct_light`) comes out by itself.
#[must_use]
pub fn sphere_light_radiance(intensity: Vec3, radius: f32) -> Vec3 {
    intensity / (PI * radius * radius)
}

/// Point light (radius 0, or the shading point inside the sphere): the same
/// `I / max(d², max(R, 1 cm)²)` as the real-time `direct_light`.
#[must_use]
pub fn point_light_irradiance(intensity: Vec3, dist2: f32, radius: f32) -> Vec3 {
    let r = radius.max(0.01);
    intensity / dist2.max(r * r)
}

/// The sun disk (a directional light whose `radiance.w` is the tangent of its angular
/// radius): `sin² θmax` of its cone, `None` for a zero-size (delta) sun.
#[must_use]
pub fn sun_sin2(tan_radius: f32) -> Option<f32> {
    if tan_radius <= 0.0 {
        return None;
    }
    let t2 = tan_radius * tan_radius;
    Some(t2 / (1.0 + t2))
}

/// Radiance of a sun disk that gives the irradiance `irradiance` (the engine's
/// `radiance.rgb`: "what a surface facing the sun receives") from a cone with `sin²
/// θmax = sin2`: `L = E / (π sin² θmax)` (same reasoning as [`sphere_light_radiance`]).
#[must_use]
pub fn sun_radiance(irradiance: Vec3, sin2: f32) -> Vec3 {
    irradiance / (PI * sin2)
}

// ---- The material's BSDF sampling --------------------------------------------------------

/// Probability of sampling the specular (GGX) lobe rather than the diffuse one: the
/// lobes' rough share of the reflected light, the Fresnel reflectance at the viewing
/// angle against the diffuse albedo that is left. Kept within [0.1, 0.9] while both
/// lobes reflect something, so neither is starved; 1 without a diffuse part (metals).
/// Any choice keeps the estimator unbiased (the density below is the whole mixture); a
/// good one only lowers the noise.
#[must_use]
pub fn specular_probability(f0: Vec3, albedo: Vec3, n_dot_v: f32) -> f32 {
    let fs = luminance(pbr::fresnel_schlick(f0, n_dot_v));
    let fd = luminance(albedo) * (1.0 - fs);
    if fd <= 0.0 {
        return 1.0;
    }
    (fs / (fs + fd)).clamp(0.1, 0.9)
}

/// Density of a reflected direction sampled from the GGX distribution of visible
/// normals (Heitz 2018): `p(ω_i) = G1(ω_o) D(h) / (4 n·ω_o)`. The VNDF density of `h`
/// is `G1 (ω_o·h) D / (n·ω_o)`, and reflecting divides by the Jacobian `4 (ω_o·h)`
/// (lecture 11: "dh = dω_o / (4|ω_o·h|)").
#[must_use]
pub fn ggx_reflection_pdf(n_dot_v: f32, n_dot_h: f32, alpha: f32) -> f32 {
    pbr::ggx_g1(n_dot_v, alpha) * pbr::ggx_d(n_dot_h, alpha) / (4.0 * n_dot_v)
}

/// The whole mixture density `p_bsdf = P_spec p_ggx + (1 - P_spec) cos θ / π` of a
/// direction with `n_dot_l`, `n_dot_h` (to the half vector), seen from `n_dot_v`. One
/// sample from a *mixture* weighted by its full density is itself a (one-sample) MIS
/// over the two lobes with the balance heuristic: unbiased whichever lobe made it.
#[must_use]
pub fn bsdf_pdf(n_dot_v: f32, n_dot_l: f32, n_dot_h: f32, alpha: f32, p_spec: f32) -> f32 {
    if n_dot_l <= 0.0 {
        return 0.0;
    }
    let n_dot_v = n_dot_v.max(1e-4);
    p_spec * ggx_reflection_pdf(n_dot_v, n_dot_h.max(0.0), alpha) + (1.0 - p_spec) * n_dot_l / PI
}

/// One BSDF sample in the tangent frame (`n = +Z`, `v` toward the viewer): the direction
/// `l` and the path weight `f cos θ / p_bsdf` (lecture 12: "вес пути β *= f cos / p"),
/// and the density. `u_lobe` picks the lobe, `u` the direction. `None` when the sampled
/// direction is below the surface (a microfacet can reflect into it): the path ends, which
/// is unbiased, because `f cos θ` is 0 there anyway.
#[must_use]
pub fn sample_bsdf(
    v: Vec3,
    base_color: Vec3,
    metallic: f32,
    roughness: f32,
    u_lobe: f32,
    u: Vec2,
) -> Option<(Vec3, Vec3, f32)> {
    let alpha = pbr::alpha_from_roughness(roughness);
    let f0 = Vec3::splat(pbr::DIELECTRIC_F0).lerp(base_color, metallic);
    let albedo = pbr::diffuse_albedo(base_color, metallic);
    let n_dot_v = v.z.max(1e-4);
    let p_spec = specular_probability(f0, albedo, n_dot_v);
    let l = if u_lobe < p_spec {
        let h = pbr::sample_ggx_vndf(v, alpha, u);
        2.0 * v.dot(h) * h - v // reflect(-v, h)
    } else {
        sample_cosine(u)
    };
    if l.z <= 0.0 {
        return None;
    }
    let h = (v + l).normalize();
    let pdf = bsdf_pdf(n_dot_v, l.z, h.z, alpha, p_spec);
    let f = pbr::brdf(Vec3::Z, v, l, base_color, metallic, roughness);
    (pdf > 0.0).then(|| (l, f * l.z / pdf, pdf))
}

// ---- MIS and Russian roulette ------------------------------------------------------------

/// Balance heuristic (lecture 13: `w_s = n_s p_s / Σ n_t p_t`, one sample per strategy):
/// the weight of a sample strategy `a` made, when strategy `b` could have made it too.
#[must_use]
pub fn balance_heuristic(pa: f32, pb: f32) -> f32 {
    if pa + pb <= 0.0 {
        return 0.0;
    }
    pa / (pa + pb)
}

/// Power heuristic with β = 2 (lecture 13: "w_s ∝ (n_s p_s)²", "на практике часто
/// немного лучше"): what the path tracer uses. `pb = 0` (the other strategy cannot make
/// this sample, e.g. a point light for BSDF sampling) gives weight 1.
#[must_use]
pub fn power_heuristic(pa: f32, pb: f32) -> f32 {
    let (a2, b2) = (pa * pa, pb * pb);
    if a2 + b2 <= 0.0 {
        return 0.0;
    }
    a2 / (a2 + b2)
}

/// Russian roulette starts once the path has bounced this many times (lecture 12: "на
/// первых 2–3 отскоках рулетку обычно не применяют"; its pseudo-code: `depth >= 3`).
pub const RR_START_BOUNCE: u32 = 3;

/// Probability of continuing a path of throughput `beta` (lecture 12: "q = min(max(β),
/// 0.95)"): dim paths stop more often. Continuing divides `beta` by it, so the expected
/// value is unchanged: `q · X/q + (1 - q) · 0 = X`.
#[must_use]
pub fn continue_probability(beta: Vec3) -> f32 {
    beta.max_element().clamp(0.0, 0.95)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Do `points` (2^m of them) put exactly one point into every cell of every
    /// `2^a x 2^(m-a)` grid? (the (0,m,2)-net property).
    fn is_net(points: &[Vec2]) -> bool {
        let m = points.len().trailing_zeros();
        assert_eq!(points.len(), 1 << m);
        (0..=m).all(|a| {
            let (nx, ny) = (1usize << a, 1usize << (m - a));
            let mut cells = vec![0u32; nx * ny];
            for p in points {
                let cx = ((p.x * nx as f32) as usize).min(nx - 1);
                let cy = ((p.y * ny as f32) as usize).min(ny - 1);
                cells[cy * nx + cx] += 1;
            }
            cells.iter().all(|&c| c == 1)
        })
    }

    #[test]
    fn sobol_dimensions_match_known_values() {
        let d0: Vec<f32> = (0..4).map(|i| to_unit(sobol_dim0(i))).collect();
        assert_eq!(d0, [0.0, 0.5, 0.25, 0.75]);
        let d1: Vec<f32> = (0..4).map(|i| to_unit(sobol_dim1(i))).collect();
        assert_eq!(d1, [0.0, 0.5, 0.75, 0.25]);
    }

    #[test]
    fn owen_scrambled_sobol_is_stratified_for_every_power_of_two() {
        for pixel in [pixel_seed(0, 0), pixel_seed(17, 3), pixel_seed(1919, 1079)] {
            for dim in [DIM_PIXEL, dim_bsdf(0), dim_lobe_rr(5), dim_light(2, 200)] {
                for m in 0..=10u32 {
                    let first: Vec<Vec2> = (0..1u32 << m).map(|i| qmc2(i, dim, pixel)).collect();
                    assert!(is_net(&first), "first 2^{m} samples, dim {dim}");
                    // The next aligned block is a net too: progressive rendering stays
                    // stratified at 2, 4, 8... samples *and* in between.
                    let next: Vec<Vec2> = (1u32 << m..2u32 << m)
                        .map(|i| qmc2(i, dim, pixel))
                        .collect();
                    assert!(is_net(&next), "samples 2^{m}..2^{}, dim {dim}", m + 1);
                }
            }
        }
    }

    #[test]
    fn scrambling_decorrelates_pixels_and_dimension_pairs() {
        // Pixels: the first sample of neighboring pixels differs.
        let a = qmc2(0, DIM_PIXEL, pixel_seed(10, 10));
        let b = qmc2(0, DIM_PIXEL, pixel_seed(11, 10));
        assert_ne!(a, b);
        // Dimension pairs: the covariance of two pairs over many samples is ~0 (the
        // unscrambled sequence would give the *same* points in every pair: covariance
        // 1/12 = 0.083).
        let n = 4096;
        let pixel = pixel_seed(5, 7);
        let mut cov = 0.0f64;
        for i in 0..n {
            let x = qmc2(i, dim_bsdf(0), pixel);
            let y = qmc2(i, dim_bsdf(1), pixel);
            cov += f64::from((x.x - 0.5) * (y.x - 0.5));
        }
        cov /= f64::from(n);
        assert!(cov.abs() < 0.005, "covariance {cov}");
        // Every number is in [0, 1).
        for i in 0..1000 {
            let p = qmc2(i, 3, pixel);
            assert!((0.0..1.0).contains(&p.x) && (0.0..1.0).contains(&p.y));
        }
    }

    #[test]
    fn stratified_estimates_converge_faster_than_independent_ones() {
        // Lecture 13: for a discontinuous function (the area of a quarter disk) the
        // error of stratified points falls faster than 1/sqrt(N). Compare at N = 1024
        // against the error 1/sqrt(N) gives for this integrand (std ~ 0.41/32 = 0.013).
        let pixel = pixel_seed(3, 4);
        let n = 1024;
        let inside = (0..n)
            .map(|i| qmc2(i, 9, pixel))
            .filter(|p| p.length_squared() < 1.0)
            .count();
        let estimate = inside as f32 / n as f32;
        assert!((estimate - PI / 4.0).abs() < 0.004, "{estimate}");
    }

    #[test]
    fn mis_weights_sum_to_one() {
        for (pa, pb) in [(1.0, 1.0), (0.3, 7.0), (1e5, 2.0), (4.0, 0.0)] {
            let p = power_heuristic(pa, pb) + power_heuristic(pb, pa);
            let b = balance_heuristic(pa, pb) + balance_heuristic(pb, pa);
            assert!(
                (p - 1.0).abs() < 1e-6 && (b - 1.0).abs() < 1e-6,
                "{pa} {pb}"
            );
        }
        // A strategy the other one cannot reproduce keeps its whole sample.
        assert_eq!(power_heuristic(3.0, 0.0), 1.0);
        assert_eq!(power_heuristic(0.0, 3.0), 0.0);
        // The power heuristic trusts the likelier strategy more than the balance one.
        assert!(power_heuristic(4.0, 1.0) > balance_heuristic(4.0, 1.0));
        // A very peaked GGX density stays finite in f32.
        let peak = ggx_reflection_pdf(1.0, 1.0, pbr::alpha_from_roughness(0.0));
        assert!(power_heuristic(peak, 0.5).is_finite() && peak > 1e4);
    }

    #[test]
    fn russian_roulette_keeps_the_expected_value() {
        for beta in [
            Vec3::splat(1.0),
            Vec3::new(0.2, 0.5, 0.1),
            Vec3::splat(0.01),
        ] {
            let q = continue_probability(beta);
            assert!(q > 0.0 && q <= 0.95);
            assert!((q - beta.max_element().min(0.95)).abs() < 1e-7);
            // Exact expectation: q * (X / q) + (1 - q) * 0 = X.
            let x = Vec3::new(3.0, 1.0, 0.5);
            assert!((q * (x * beta / q) - x * beta).abs().max_element() < 1e-6);
            // Simulated with the sampler's own numbers.
            let n = 1 << 14;
            let mean = (0..n)
                .map(|i| {
                    let u = qmc2(i, dim_lobe_rr(3), pixel_seed(1, 2)).y;
                    if u < q { 1.0 / q } else { 0.0 }
                })
                .sum::<f32>()
                / n as f32;
            assert!((mean - 1.0).abs() < 0.01, "beta {beta}: E = {mean}");
        }
        // A dead path never continues.
        assert_eq!(continue_probability(Vec3::ZERO), 0.0);
    }

    /// Light-sampling estimate of the irradiance on a surface facing a light (normal
    /// along the cone's axis): mean of `L cos θ / p` over cone samples.
    fn cone_irradiance(radiance: f32, sin2: f32, n: u32) -> f32 {
        let omc = one_minus_cos_from_sin2(sin2);
        let solid_angle = cone_solid_angle(omc);
        (0..n)
            .map(|i| radiance * sample_cone(qmc2(i, 0, 99), omc).z * solid_angle)
            .sum::<f32>()
            / n as f32
    }

    #[test]
    fn sphere_lights_follow_the_inverse_square_law() {
        let intensity = 10.0;
        let radius = 0.25;
        let radiance = sphere_light_radiance(Vec3::splat(intensity), radius).x;
        for d in [0.2501f32, 0.3, 0.5, 1.0, 4.0, 40.0] {
            let sin2 = sphere_light_sin2(d * d, radius).expect("outside the sphere");
            let e = cone_irradiance(radiance, sin2, 4096);
            let expected = intensity / (d * d);
            assert!(
                (e - expected).abs() < 2e-3 * expected,
                "d {d}: {e} vs {expected}"
            );
        }
        // Touching the sphere: the real-time clamp 1 / max(d², R²), continuous with the
        // point-light fallback inside.
        let touching = cone_irradiance(
            radiance,
            sphere_light_sin2(0.2501 * 0.2501, radius).unwrap(),
            4096,
        );
        let inside = point_light_irradiance(Vec3::splat(intensity), 0.2 * 0.2, radius).x;
        assert!(
            (touching - inside).abs() < 0.01 * inside,
            "{touching} vs {inside}"
        );
        assert!(sphere_light_sin2(0.2 * 0.2, radius).is_none());
        assert!(sphere_light_sin2(4.0, 0.0).is_none());
    }

    #[test]
    fn the_sun_disk_delivers_the_lights_irradiance() {
        for tan in [0.0047f32, 0.05, 0.3] {
            let sin2 = sun_sin2(tan).unwrap();
            let radiance = sun_radiance(Vec3::splat(3.0), sin2).x;
            let e = cone_irradiance(radiance, sin2, 4096);
            assert!((e - 3.0).abs() < 3e-3, "tan {tan}: {e}");
        }
        assert!(sun_sin2(0.0).is_none());
        // The cancellation-free 1 - cos matches the naive one where both are exact.
        let s = 0.36;
        let naive = 1.0 - (1.0 - s as f64).sqrt();
        assert!((f64::from(one_minus_cos_from_sin2(s)) - naive).abs() < 1e-7);
    }

    #[test]
    fn white_lambert_paths_have_weight_one() {
        // Lecture 12: "для ламбертовой поверхности вес пути f cos θ / p = ρ" (white: 1).
        for i in 0..64 {
            let l = sample_cosine(qmc2(i, 1, 2));
            let weight = (1.0 / PI) * l.z / (l.z / PI);
            assert!((weight - 1.0).abs() < 1e-6 && l.z >= 0.0);
            assert!((l.length() - 1.0).abs() < 1e-5);
        }
    }

    /// Directional albedo `∫ f cos dω` two ways: BSDF importance sampling (mean of the
    /// path weights) and plain uniform hemisphere sampling (`2π f cos`). They agree only
    /// if `sample_bsdf`'s directions really have the density `bsdf_pdf` says.
    #[test]
    fn bsdf_sampling_density_matches_the_samples() {
        let materials = [
            (Vec3::new(0.8, 0.6, 0.4), 0.0, 0.7),
            (Vec3::new(0.9, 0.9, 0.9), 0.0, 0.3),
            (Vec3::new(0.95, 0.64, 0.54), 1.0, 0.4),
            (Vec3::new(0.5, 0.5, 0.5), 0.5, 0.15),
        ];
        let n = 1 << 16;
        for (base, metallic, roughness) in materials {
            for theta in [0.2f32, 0.9, 1.3] {
                let v = Vec3::new(theta.sin(), 0.0, theta.cos());
                let mut importance = Vec3::ZERO;
                let mut uniform = Vec3::ZERO;
                for i in 0..n {
                    let u = qmc2(i, 1, 7);
                    let u_lobe = qmc2(i, 2, 7).x;
                    if let Some((_, weight, _)) =
                        sample_bsdf(v, base, metallic, roughness, u_lobe, u)
                    {
                        importance += weight;
                    }
                    // Uniform hemisphere: cos θ = u.x (lecture 12), p = 1 / 2π.
                    let w = qmc2(i, 3, 7);
                    let (ct, phi) = (w.x, 2.0 * PI * w.y);
                    let st = (1.0 - ct * ct).max(0.0).sqrt();
                    let l = Vec3::new(st * phi.cos(), st * phi.sin(), ct);
                    let f = pbr::brdf(Vec3::Z, v, l, base, metallic, roughness);
                    uniform += f * ct * 2.0 * PI;
                }
                importance /= n as f32;
                uniform /= n as f32;
                let err = (importance - uniform).abs().max_element();
                assert!(
                    err < 0.01 + 0.01 * uniform.max_element(),
                    "{base} m{metallic} r{roughness} θ{theta}: {importance} vs {uniform}"
                );
                // White furnace (lecture 11): never more light out than in.
                assert!(importance.max_element() <= 1.0 + 1e-2);
            }
        }
    }

    #[test]
    fn lobe_probability_stays_in_range() {
        let f0 = Vec3::splat(pbr::DIELECTRIC_F0);
        let p = specular_probability(f0, Vec3::splat(0.8), 1.0);
        assert!((0.1..=0.9).contains(&p));
        // Metal: no diffuse part, always the specular lobe.
        assert_eq!(specular_probability(Vec3::splat(0.9), Vec3::ZERO, 0.5), 1.0);
        // Grazing view: Fresnel rises, the specular lobe gets picked more.
        assert!(specular_probability(f0, Vec3::splat(0.8), 0.05) > p);
    }
}
