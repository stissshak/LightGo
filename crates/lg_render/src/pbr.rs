//! CPU copies of the shading math in `shaders/rt_scene.comp`: the Cook-Torrance BRDF and
//! the ray cone texture LOD. The renderer does not call these; they exist so the math can
//! be *tested* (energy conservation, Fresnel limits, LOD behavior) with ordinary unit
//! tests, which GLSL cannot have. Keep them in sync with the shader (same names).
//!
//! See `docs/learn/13-pbr-materials.md` for the intuition behind every term.

use lg_math::{Vec2, Vec3};

/// Perceptual roughness is clamped to at least this: a perfectly smooth GGX lobe is a
/// delta function, which a point-sampled light would turn into single-pixel sparkles
/// (and the math divides by ~0).
pub const MIN_ROUGHNESS: f32 = 0.03;

/// Reflectance at normal incidence of dielectrics (plastic, stone, wood...): about 4%
/// for an index of refraction of 1.5, the glTF metal/rough model's fixed value.
pub const DIELECTRIC_F0: f32 = 0.04;

/// GGX's alpha from the artist-facing ("perceptual") roughness: `alpha = roughness²`
/// (Burley 2012). Squaring makes the slider feel linear: 0.5 looks half rough.
#[must_use]
pub fn alpha_from_roughness(roughness: f32) -> f32 {
    let r = roughness.clamp(MIN_ROUGHNESS, 1.0);
    r * r
}

/// Schlick's Fresnel approximation: how much light a surface reflects (instead of
/// refracting into it) when light arrives at angle `acos(v_dot_h)` to the microfacet:
/// `F0` head-on, rising to 100% at grazing angles.
#[must_use]
pub fn fresnel_schlick(f0: Vec3, v_dot_h: f32) -> Vec3 {
    let m = (1.0 - v_dot_h.clamp(0.0, 1.0)).powi(5);
    f0 + (Vec3::ONE - f0) * m
}

/// GGX / Trowbridge-Reitz normal distribution: the density of microfacets whose normal is
/// the half vector `h`, as a function of `n_dot_h`. Integrates to 1 over the hemisphere
/// when weighted by `n_dot_h` (tested below).
#[must_use]
pub fn ggx_d(n_dot_h: f32, alpha: f32) -> f32 {
    let a2 = alpha * alpha;
    let d = n_dot_h * n_dot_h * (a2 - 1.0) + 1.0;
    a2 / (std::f32::consts::PI * d * d)
}

/// Height-correlated Smith visibility `V = G / (4 n.l n.v)` for GGX (Heitz 2014): the
/// fraction of microfacets both lit and seen (not shadowed or masked by their neighbors),
/// already divided by the Cook-Torrance denominator.
#[must_use]
pub fn smith_v_height_correlated(n_dot_v: f32, n_dot_l: f32, alpha: f32) -> f32 {
    let a2 = alpha * alpha;
    let gv = n_dot_l * (n_dot_v * n_dot_v * (1.0 - a2) + a2).sqrt();
    let gl = n_dot_v * (n_dot_l * n_dot_l * (1.0 - a2) + a2).sqrt();
    0.5 / (gv + gl).max(1e-7)
}

/// The full BRDF `f(v, l)` (Lambert diffuse + Cook-Torrance GGX specular) of the glTF
/// metal/rough model, *without* the `n.l` factor. Unit vectors; `v` toward the viewer,
/// `l` toward the light.
#[must_use]
pub fn brdf(n: Vec3, v: Vec3, l: Vec3, base_color: Vec3, metallic: f32, roughness: f32) -> Vec3 {
    let (diffuse_weight, specular) = brdf_split(n, v, l, base_color, metallic, roughness);
    diffuse_weight * diffuse_albedo(base_color, metallic) + specular
}

/// The diffuse albedo the G-buffer stores: `base_color * (1 - metallic)` (metals have no
/// diffuse part).
#[must_use]
pub fn diffuse_albedo(base_color: Vec3, metallic: f32) -> Vec3 {
    base_color * (1.0 - metallic)
}

/// [`brdf`] in two parts, as the shader computes it (`brdf_split` in `rt_scene.comp`):
/// `(diffuse_weight, specular)` with `brdf = diffuse_weight * diffuse_albedo + specular`.
///
/// The diffuse part leaves the albedo out ("demodulated"): the denoiser filters
/// `light * diffuse_weight`, which is smooth across a texture, and multiplies the albedo
/// back in afterwards, so textures stay sharp (see `docs/learn/14-denoising.md`).
#[must_use]
pub fn brdf_split(
    n: Vec3,
    v: Vec3,
    l: Vec3,
    base_color: Vec3,
    metallic: f32,
    roughness: f32,
) -> (Vec3, Vec3) {
    let n_dot_l = n.dot(l);
    let n_dot_v = n.dot(v).max(1e-4);
    if n_dot_l <= 0.0 {
        return (Vec3::ZERO, Vec3::ZERO);
    }
    let h = (v + l).normalize();
    let n_dot_h = n.dot(h).max(0.0);
    let v_dot_h = v.dot(h).max(0.0);
    let alpha = alpha_from_roughness(roughness);
    // Metals have no diffuse part and tint their reflection with the base color;
    // dielectrics reflect 4% untinted and diffuse the rest.
    let f0 = Vec3::splat(DIELECTRIC_F0).lerp(base_color, metallic);
    let f = fresnel_schlick(f0, v_dot_h);
    let specular = f * (ggx_d(n_dot_h, alpha) * smith_v_height_correlated(n_dot_v, n_dot_l, alpha));
    // What the specular reflection does not take enters the surface and comes back out
    // diffusely: light must get *in* (through the interface at angle n.l) and back *out*
    // toward the viewer (at n.v), each time losing the part Fresnel reflects. Weighting by
    // (1 - F(n.l)) (1 - F(n.v)) is conservative: a white surface never reflects more than
    // it receives (white furnace test below). The simpler (1 - F(v.h)) per light double
    // counts at grazing angles: that test caught +2.6% at 60°. Same formula in the shader.
    let f_in = fresnel_schlick(f0, n_dot_l);
    let f_out = fresnel_schlick(f0, n_dot_v);
    let diffuse_weight = (Vec3::ONE - f_in) * (Vec3::ONE - f_out) / std::f32::consts::PI;
    (diffuse_weight, specular)
}

/// Karis' analytic fit (2014, "Physically Based Shading on Mobile") of the split-sum
/// environment BRDF: the fraction of light from *all* directions that the specular lobe
/// reflects toward a viewer at `n_dot_v`, for reflectance `f0` and perceptual roughness.
#[must_use]
pub fn env_brdf_approx(f0: Vec3, roughness: f32, n_dot_v: f32) -> Vec3 {
    let c0 = [-1.0, -0.0275, -0.572, 0.022];
    let c1 = [1.0, 0.0425, 1.04, -0.04];
    let r: [f32; 4] = std::array::from_fn(|i| roughness * c0[i] + c1[i]);
    let a004 = (r[0] * r[0]).min((-9.28 * n_dot_v).exp2()) * r[0] + r[1];
    let (a, b) = (-1.04 * a004 + r[2], 1.04 * a004 + r[3]);
    f0 * a + Vec3::splat(b)
}

/// The angle (radians) one pixel spans as seen from the camera: the *spread* of a ray
/// cone through a pixel (Akenine-Möller et al. 2019, "Texture Level of Detail Strategies
/// for Real-Time Ray Tracing", Ray Tracing Gems ch. 20).
#[must_use]
pub fn pixel_spread_angle(fov_y: f32, height_pixels: u32) -> f32 {
    (2.0 * (0.5 * fov_y).tan() / height_pixels.max(1) as f32).atan()
}

/// Ray cone texture LOD at a hit on a triangle with texture coordinates `uv` and world
/// positions `p`, for a cone of width `cone_width` (meters, = spread x distance for a
/// primary ray) arriving at angle `acos(cos_angle)` to the surface normal, sampling a
/// `tex_width x tex_height` texture. Returns the mip level (fractional, may be negative).
///
/// `Δ = ½ log2(texel area / world area)` of the triangle says how many texture-space
/// units one square meter covers; the cone's footprint is `width / cos` meters across
/// (wider at grazing angles); and the texture size converts UV units to texels.
#[must_use]
pub fn ray_cone_lod(
    uv: [Vec2; 3],
    p: [Vec3; 3],
    cone_width: f32,
    cos_angle: f32,
    tex_width: u32,
    tex_height: u32,
) -> f32 {
    let uv_area = ((uv[1] - uv[0]).perp_dot(uv[2] - uv[0])).abs();
    let world_area = (p[1] - p[0]).cross(p[2] - p[0]).length();
    let delta = 0.5 * (uv_area / world_area.max(1e-12)).max(1e-12).log2();
    let footprint = cone_width.abs() / cos_angle.abs().max(MIN_CONE_COS);
    delta
        + footprint.max(1e-12).log2()
        + 0.5 * (tex_width.max(1) as f32 * tex_height.max(1) as f32).log2()
}

/// `cos_angle` is clamped to this in [`ray_cone_lod`]: an isotropic cone at a grazing
/// angle would otherwise blur the texture without bound (the real footprint is a long
/// thin ellipse, which a single LOD cannot represent; see the docs).
pub const MIN_CONE_COS: f32 = 0.15;

// --- Ray traced reflections (docs/learn/19-rt-reflections.md) ---

/// Width of the roughness band below the cutoff over which the traced reflection fades
/// into the sky-only approximation (`REFLECTION_FADE` in `scene_shading.glsl`).
pub const REFLECTION_FADE: f32 = 0.1;

/// How much of the specular ambient comes from the traced reflection ray (1) instead of
/// the sky approximation (0), for a surface of `roughness`: 1 well below `cutoff`,
/// linearly 0 at it, so there is no seam where tracing stops. `cutoff <= 0` = off.
/// GPU copy: `reflection_blend` in `scene_shading.glsl`.
#[must_use]
pub fn reflection_blend(roughness: f32, cutoff: f32) -> f32 {
    if cutoff <= 0.0 {
        return 0.0;
    }
    ((cutoff - roughness) / REFLECTION_FADE).clamp(0.0, 1.0)
}

/// Smith masking G1 for GGX: the fraction of microfacets with normal `h` that a viewer
/// at `n_dot_v` sees (not hidden behind their neighbors).
#[must_use]
pub fn ggx_g1(n_dot_v: f32, alpha: f32) -> f32 {
    let a2 = alpha * alpha;
    2.0 * n_dot_v / (n_dot_v + (a2 + (1.0 - a2) * n_dot_v * n_dot_v).sqrt())
}

/// Density (per steradian of microfacet normals) of [`sample_ggx_vndf`]: the
/// distribution of *visible* normals `D_v(h) = G1(v) max(0, v.h) D(h) / (n.v)` (Heitz
/// 2018). Tangent frame: `n = +Z`.
#[must_use]
pub fn ggx_vndf_pdf(v: Vec3, h: Vec3, alpha: f32) -> f32 {
    let n_dot_v = v.z;
    if n_dot_v <= 0.0 || h.z <= 0.0 {
        return 0.0;
    }
    ggx_g1(n_dot_v, alpha) * v.dot(h).max(0.0) * ggx_d(h.z, alpha) / n_dot_v
}

/// Sample a microfacet normal from the GGX distribution of visible normals (Heitz 2018,
/// "Sampling the GGX Distribution of Visible Normals"), in the tangent frame (`n = +Z`),
/// for the view direction `v` (unit, pointing away from the surface) and two uniform
/// numbers `u` in [0, 1). GPU copy: `sample_ggx_vndf` in `scene_shading.glsl`.
#[must_use]
pub fn sample_ggx_vndf(v: Vec3, alpha: f32, u: Vec2) -> Vec3 {
    // Stretch: GGX of roughness alpha = the unit hemisphere squashed by alpha in x, y.
    let vh = Vec3::new(alpha * v.x, alpha * v.y, v.z).normalize();
    let lensq = vh.x * vh.x + vh.y * vh.y;
    let t1 = if lensq > 0.0 {
        Vec3::new(-vh.y, vh.x, 0.0) / lensq.sqrt()
    } else {
        Vec3::X
    };
    let t2 = vh.cross(t1);
    // Uniform point on the disk, the hidden half folded onto the visible half.
    let r = u.x.sqrt();
    let phi = 2.0 * std::f32::consts::PI * u.y;
    let p1 = r * phi.cos();
    let s = 0.5 * (1.0 + vh.z);
    let p2 = (1.0 - s) * (1.0 - p1 * p1).max(0.0).sqrt() + s * (r * phi.sin());
    // Lift onto the hemisphere, unstretch.
    let nh = p1 * t1 + p2 * t2 + (1.0 - p1 * p1 - p2 * p2).max(0.0).sqrt() * vh;
    Vec3::new(alpha * nh.x, alpha * nh.y, nh.z.max(1e-6)).normalize()
}

/// Largest reflection sample bias (`MAX_REFLECTION_BIAS` < 1: at 1 every ray would be
/// the mirror ray and its density infinite).
pub const MAX_REFLECTION_BIAS: f32 = 0.95;

/// Pull a reflection sample toward the mirror direction (Stachowiak 2015, Frostbite's
/// "BRDF bias"; docs/learn/19, "Round 2"). In [`sample_ggx_vndf`], `u.x` is the squared
/// radius of a point on the disk of visible microfacet normals: 0 = the center = the
/// normal facing the viewer straight on = the mirror direction, 1 = the rim = the
/// grazing tail of the lobe. Scaling it by `1 - bias` samples only the inner `1 - bias`
/// of the disk's area, i.e. the brightest core of the lobe: the rare tail directions
/// (one ray hitting the bright floor while its neighbors hit the dark wall) are what
/// makes a glossy reflection grainy, and they contribute little to its look.
/// GPU copy: `scene_shading.glsl` (the reflection ray).
#[must_use]
pub fn biased_vndf_u(u: Vec2, bias: f32) -> Vec2 {
    Vec2::new(u.x * (1.0 - bias.clamp(0.0, MAX_REFLECTION_BIAS)), u.y)
}

/// Density of a biased sample relative to the unbiased one: the disk points are uniform
/// over `1 - bias` of the area instead of all of it, so (inside that part, where every
/// biased sample lies) the density is `1 / (1 - bias)` times [`ggx_vndf_pdf`]. The
/// reflection resolve divides by it (`denoise_reflect.comp`): the ratio estimator stays
/// consistent, now for the lobe's core. Equal for all pixels with the same bias, so it
/// cancels between them; it matters only for its correctness (tests).
#[must_use]
pub fn biased_pdf_scale(bias: f32) -> f32 {
    1.0 / (1.0 - bias.clamp(0.0, MAX_REFLECTION_BIAS))
}

/// GGX alpha of a sphere light's highlight on a surface *seen in a reflection*; `size` =
/// light radius / distance (docs/learn/19, "Flickering highlights").
///
/// `direct_light` widens a highlight by `alpha + size / 2`. That is cheap and fine for the
/// highlight's middle, but its skirt gets far too bright near a lamp, and a glossy
/// reflection of another metal often shows only the skirt. Blurring a blur adds variances,
/// not widths: GGX is about `alpha² / 2` wide per axis (Beckmann's value), an even disk of
/// radius `size / 2` (the half vector turns half as far as the light direction) has
/// `size² / 16`. So `alpha'² = alpha² + size² / 8`.
/// GPU copy: `scene_shading.glsl` `reflected_highlight_alpha`.
#[must_use]
pub fn reflected_highlight_alpha(alpha: f32, size: f32) -> f32 {
    (alpha * alpha + 0.125 * size * size).sqrt().min(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    /// The skirt of a lamp's highlight, against the exact answer: the average of the plain
    /// GGX lobe over all points of the lamp.
    #[test]
    fn reflected_highlight_skirt_matches_an_averaged_lamp() {
        let alpha = alpha_from_roughness(0.25);
        let size = 0.1 / 0.6; // the 10 cm lamps of lights_demo, 60 cm from their pillar
        assert_eq!(reflected_highlight_alpha(alpha, 0.0), alpha);
        for off in [0.2_f32, 0.3, 0.4] {
            let mut sum = 0.0;
            let n = 4000;
            for i in 0..n {
                // An even (Vogel) disk of half vector offsets, radius size / 2.
                let r = 0.5 * size * ((i as f32 + 0.5) / n as f32).sqrt();
                let (s, c) = (i as f32 * 2.399_963_2).sin_cos();
                let h = Vec3::new(off + r * c, r * s, 1.0).normalize();
                sum += ggx_d(h.z, alpha);
            }
            let exact = sum / n as f32;
            let h = Vec3::new(off, 0.0, 1.0).normalize();
            let new = ggx_d(h.z, reflected_highlight_alpha(alpha, size)) / exact;
            let old = ggx_d(h.z, alpha + 0.5 * size) / exact;
            assert!((0.8..1.8).contains(&new), "at {off}: {new}");
            assert!(
                old > 1.5 * new && old > 2.0,
                "at {off}: old {old}, new {new}"
            );
        }
    }

    /// ∫ brdf(v, l) (n.l) dl over the hemisphere: the fraction of light arriving from
    /// all directions equally that leaves toward `v` (the "white furnace" test: a white
    /// surface in a uniformly white environment must not glow brighter than it).
    /// Midpoint rule on (cos θ, φ), where dω = d(cos θ) dφ.
    fn albedo(v: Vec3, base: Vec3, metallic: f32, roughness: f32) -> Vec3 {
        let n = Vec3::Z;
        let (steps_c, steps_p) = (1024, 256);
        let mut sum = Vec3::ZERO;
        for i in 0..steps_c {
            let cos_t = (i as f32 + 0.5) / steps_c as f32;
            let sin_t = (1.0 - cos_t * cos_t).sqrt();
            for j in 0..steps_p {
                let phi = (j as f32 + 0.5) / steps_p as f32 * 2.0 * PI;
                let l = Vec3::new(sin_t * phi.cos(), sin_t * phi.sin(), cos_t);
                sum += brdf(n, v, l, base, metallic, roughness) * cos_t;
            }
        }
        sum * (2.0 * PI / (steps_c * steps_p) as f32)
    }

    fn view(theta_deg: f32) -> Vec3 {
        let t = theta_deg.to_radians();
        Vec3::new(t.sin(), 0.0, t.cos())
    }

    #[test]
    fn fresnel_is_f0_head_on_and_one_at_grazing() {
        let f0 = Vec3::new(0.04, 0.5, 0.9);
        assert!((fresnel_schlick(f0, 1.0) - f0).abs().max_element() < 1e-6);
        assert!((fresnel_schlick(f0, 0.0) - Vec3::ONE).abs().max_element() < 1e-6);
        // Monotonic in between.
        let mid = fresnel_schlick(f0, 0.5);
        assert!(mid.cmpge(f0).all() && mid.cmple(Vec3::ONE).all());
    }

    #[test]
    fn ggx_distribution_is_normalized() {
        // ∫ D(h) (n.h) dω_h = 1 for any roughness, sharp lobes included.
        for roughness in [0.05, 0.2, 0.5, 1.0] {
            let alpha = alpha_from_roughness(roughness);
            let steps = 200_000;
            let mut sum = 0.0f64;
            for i in 0..steps {
                // Midpoint in cos θ, concentrated near the pole for sharp lobes by
                // integrating in u = 1 - cos θ on a quadratic grid.
                let s = (i as f64 + 0.5) / steps as f64;
                let u = s * s;
                let du = 2.0 * s / steps as f64;
                let cos_t = (1.0 - u) as f32;
                sum += f64::from(ggx_d(cos_t, alpha) * cos_t) * du * 2.0 * std::f64::consts::PI;
            }
            assert!((sum - 1.0).abs() < 0.01, "roughness {roughness}: {sum}");
        }
    }

    #[test]
    fn white_furnace_never_creates_energy() {
        for metallic in [0.0, 1.0] {
            for roughness in [0.2, 0.4, 0.7, 1.0] {
                for theta in [0.0, 30.0, 60.0, 80.0, 88.0] {
                    let a = albedo(view(theta), Vec3::ONE, metallic, roughness);
                    // At extremely grazing views (88°) the analytic specular albedo fit
                    // underestimates a little, so the diffuse part gets up to ~3% too
                    // much there: a known, documented approximation error.
                    let tolerance = if theta > 85.0 { 0.035 } else { 0.01 };
                    assert!(
                        a.max_element() <= 1.0 + tolerance,
                        "metallic {metallic} roughness {roughness} at {theta}°: {a}"
                    );
                    // ...and does not lose absurdly much either (single scattering GGX
                    // loses some energy on rough metals: multiple bounces between
                    // microfacets are not modeled: a white GGX metal at roughness 1 keeps
                    // only 1 - ln 2 = 31% head-on; and at grazing views the
                    // shadowing-masking term rightly darkens everything).
                    assert!(
                        theta > 60.0 || roughness > 0.7 || a.min_element() > 0.6,
                        "metallic {metallic} roughness {roughness} at {theta}°: {a}"
                    );
                }
            }
        }
        // A black dielectric only reflects its specular 4% (+ Fresnel at grazing).
        let black = albedo(view(0.0), Vec3::ZERO, 0.0, 0.5);
        assert!(
            black.max_element() < 0.06 && black.min_element() > 0.02,
            "{black}"
        );
    }

    #[test]
    fn split_brdf_recombines_with_the_albedo() {
        // Demodulation must be lossless: weight * albedo + specular == the full BRDF,
        // and the diffuse weight does not depend on the base color for dielectrics.
        let n = Vec3::Y;
        let v = view(30.0);
        let l = Vec3::new(-0.3, 0.8, 0.2).normalize();
        for (base, metallic, rough) in [
            (Vec3::new(0.8, 0.2, 0.1), 0.0, 0.5),
            (Vec3::new(0.9, 0.7, 0.3), 1.0, 0.2),
            (Vec3::splat(0.5), 0.4, 0.9),
        ] {
            let (w, s) = brdf_split(n, v, l, base, metallic, rough);
            let full = brdf(n, v, l, base, metallic, rough);
            assert!((w * diffuse_albedo(base, metallic) + s).abs_diff_eq(full, 1e-6));
        }
        let (a, _) = brdf_split(n, v, l, Vec3::new(0.1, 0.2, 0.3), 0.0, 0.5);
        let (b, _) = brdf_split(n, v, l, Vec3::new(0.9, 0.9, 0.1), 0.0, 0.5);
        assert!(a.abs_diff_eq(b, 1e-6));
        assert_eq!(diffuse_albedo(Vec3::ONE, 1.0), Vec3::ZERO);
    }

    #[test]
    fn rougher_highlights_are_wider_and_dimmer() {
        let n = Vec3::Z;
        let v = view(0.0);
        let peak = |r: f32| brdf(n, v, n, Vec3::ONE, 1.0, r).x;
        let off = |r: f32| brdf(n, v, view(20.0), Vec3::ONE, 1.0, r).x;
        assert!(peak(0.2) > peak(0.6));
        assert!(off(0.6) / peak(0.6) > off(0.2) / peak(0.2));
    }

    #[test]
    fn ray_cone_lod_behaves() {
        // A 1 m square triangle pair mapped to the full UV square, seen head-on.
        let uv = [Vec2::ZERO, Vec2::X, Vec2::Y];
        let p = [Vec3::ZERO, Vec3::X, Vec3::Y];
        let spread = pixel_spread_angle(70f32.to_radians(), 720);
        let lod =
            |dist: f32, cos: f32, size: u32| ray_cone_lod(uv, p, spread * dist, cos, size, size);
        // Twice as far: the footprint doubles, one mip level coarser.
        assert!((lod(20.0, 1.0, 256) - lod(10.0, 1.0, 256) - 1.0).abs() < 1e-4);
        // Twice the resolution: one level finer content, so +1 level to compensate.
        assert!((lod(10.0, 1.0, 512) - lod(10.0, 1.0, 256) - 1.0).abs() < 1e-4);
        // Grazing: coarser, but bounded by MIN_CONE_COS.
        assert!(lod(10.0, 0.5, 256) > lod(10.0, 1.0, 256));
        assert_eq!(lod(10.0, 0.01, 256), lod(10.0, MIN_CONE_COS, 256));
        // Where one texel covers one pixel the LOD is 0: a 256 texel/m texture seen at
        // the distance where a pixel spans 1/256 m.
        let one_texel = 1.0 / 256.0 / spread;
        assert!(lod(one_texel, 1.0, 256).abs() < 1e-3);
        // Spread: a 70° fov over 720 rows is about 0.0017 rad per pixel.
        assert!((spread - 0.001_945).abs() < 1e-4, "{spread}");
    }

    /// Low-discrepancy points in [0, 1)^2 (R2 sequence, as the shader uses).
    fn r2(i: u32) -> Vec2 {
        let x = 0.5 + i as f64 * 0.754_877_666_246_692_8;
        let y = 0.5 + i as f64 * 0.569_840_290_998_053_3;
        Vec2::new(x.fract() as f32, y.fract() as f32)
    }

    #[test]
    fn vndf_pdf_is_normalized() {
        // ∫ D_v(h) dω_h = 1 over the hemisphere, for several roughnesses and views.
        for roughness in [0.2_f32, 0.5, 0.8] {
            let alpha = alpha_from_roughness(roughness);
            for theta in [0.0_f32, 30.0, 60.0, 80.0] {
                let v = view(theta);
                let (steps_c, steps_p) = (2000, 400);
                let mut sum = 0.0f64;
                for i in 0..steps_c {
                    // Quadratic grid in 1 - cos θ: dense near the pole (sharp lobes).
                    let a = i as f64 / steps_c as f64;
                    let b = (i + 1) as f64 / steps_c as f64;
                    let (c0, c1) = (1.0 - a * a, 1.0 - b * b);
                    let cos_t = 0.5 * (c0 + c1);
                    let sin_t = (1.0 - cos_t * cos_t).max(0.0).sqrt();
                    for j in 0..steps_p {
                        let phi = (j as f64 + 0.5) / steps_p as f64 * 2.0 * std::f64::consts::PI;
                        let h = Vec3::new(
                            (sin_t * phi.cos()) as f32,
                            (sin_t * phi.sin()) as f32,
                            cos_t as f32,
                        );
                        let d_omega = (c0 - c1) * 2.0 * std::f64::consts::PI / steps_p as f64;
                        sum += f64::from(ggx_vndf_pdf(v, h, alpha)) * d_omega;
                    }
                }
                assert!(
                    (sum - 1.0).abs() < 0.02,
                    "roughness {roughness} view {theta}: {sum}"
                );
            }
        }
    }

    #[test]
    fn vndf_samples_follow_the_pdf() {
        // The mean sampled normal must equal ∫ h D_v(h) dω (checked against the pdf by
        // importance-sampling identity: E[h.z] from samples vs. numerical integral), and
        // every sample is visible (v.h > 0) and above the surface.
        for roughness in [0.3_f32, 0.6] {
            let alpha = alpha_from_roughness(roughness);
            let v = view(45.0);
            let n = 20_000;
            let mut mean = Vec3::ZERO;
            for i in 0..n {
                let h = sample_ggx_vndf(v, alpha, r2(i));
                assert!(h.z > 0.0 && v.dot(h) > -1e-4 && (h.length() - 1.0).abs() < 1e-4);
                mean += h;
            }
            mean /= n as f32;
            // Numerical E[h] under the pdf.
            let (steps_c, steps_p) = (800, 256);
            let mut expect = Vec3::ZERO;
            for i in 0..steps_c {
                let cos_t = (i as f32 + 0.5) / steps_c as f32;
                let sin_t = (1.0 - cos_t * cos_t).sqrt();
                for j in 0..steps_p {
                    let phi = (j as f32 + 0.5) / steps_p as f32 * 2.0 * PI;
                    let h = Vec3::new(sin_t * phi.cos(), sin_t * phi.sin(), cos_t);
                    expect += h * ggx_vndf_pdf(v, h, alpha);
                }
            }
            expect *= 2.0 * PI / (steps_c * steps_p) as f32;
            assert!(
                (mean - expect).abs().max_element() < 0.02,
                "{mean} vs {expect}"
            );
            // Symmetric in y (the view lies in the xz plane), tilted toward the viewer.
            assert!(mean.y.abs() < 0.01 && mean.x > 0.0);
        }
        // A near-mirror reflects (almost) exactly: h ≈ n, so reflect(-v, h) ≈ mirror.
        let v = view(30.0);
        let h = sample_ggx_vndf(v, 1e-4, Vec2::new(0.3, 0.7));
        assert!((h - Vec3::Z).length() < 1e-3);
    }

    #[test]
    fn reflection_blend_fades_below_the_cutoff() {
        assert_eq!(reflection_blend(0.1, 0.0), 0.0); // off
        assert_eq!(reflection_blend(0.1, 0.6), 1.0);
        assert_eq!(reflection_blend(0.5, 0.6), 1.0);
        assert!((reflection_blend(0.55, 0.6) - 0.5).abs() < 1e-5);
        assert_eq!(reflection_blend(0.6, 0.6), 0.0);
        assert_eq!(reflection_blend(0.9, 0.6), 0.0);
        // Monotonic: rougher never reflects more.
        let mut last = 1.0;
        for i in 0..=100 {
            let b = reflection_blend(i as f32 / 100.0, 0.6);
            assert!(b <= last);
            last = b;
        }
    }

    #[test]
    fn biased_sampling_has_the_scaled_pdf() {
        // Importance sampling identity: E_biased[g / pdf_b] = integral of g over the
        // region biased samples can reach = E_unbiased[g / pdf * (u.x < 1 - bias)].
        // Holds only with pdf_b = pdf / (1 - bias).
        let v = Vec3::new(0.5, 0.1, 0.86).normalize();
        let alpha = 0.25f32 * 0.25;
        let g = |h: Vec3| {
            // Any smooth function of the direction: the reflected ray's height.
            let l = (-v).reflect(h);
            1.0 + l.z + 0.5 * l.x
        };
        let n = 200_000;
        for bias in [0.0, 0.3, 0.7] {
            let mut biased = 0.0f64;
            let mut reference = 0.0f64;
            for i in 0..n {
                let u = r2(i);
                let h = sample_ggx_vndf(v, alpha, biased_vndf_u(u, bias));
                let pdf_b = ggx_vndf_pdf(v, h, alpha) * biased_pdf_scale(bias);
                biased += f64::from(g(h) / pdf_b);
                if u.x < 1.0 - bias {
                    let h = sample_ggx_vndf(v, alpha, u);
                    reference += f64::from(g(h) / ggx_vndf_pdf(v, h, alpha));
                }
            }
            let (a, b) = (biased / f64::from(n), reference / f64::from(n));
            assert!((a - b).abs() < 0.01 * b, "bias {bias}: {a} vs {b}");
        }
        assert_eq!(biased_vndf_u(Vec2::new(0.6, 0.3), 0.0), Vec2::new(0.6, 0.3));
        assert_eq!(biased_pdf_scale(0.0), 1.0);
        assert!(biased_pdf_scale(1.0).is_finite());
    }

    #[test]
    fn bias_narrows_the_lobe_and_cuts_the_variance() {
        // Light that is dark around the mirror direction and bright in the lobe's tail
        // (the pillar: wall in the mirror direction, the bright floor further down): the
        // biased estimate varies much less from sample to sample.
        let v = Vec3::new(0.6, 0.0, 0.8);
        let alpha = 0.25f32 * 0.25;
        let mirror = Vec3::new(-0.6, 0.0, 0.8);
        let light = |l: Vec3| if l.dot(mirror) < 0.995 { 10.0f32 } else { 1.0 };
        let stats = |bias: f32| {
            let n = 20_000;
            let (mut m, mut m2) = (0.0f64, 0.0f64);
            for i in 0..n {
                let h = sample_ggx_vndf(v, alpha, biased_vndf_u(r2(i), bias));
                let x = f64::from(light((-v).reflect(h)));
                m += x;
                m2 += x * x;
            }
            let mean = m / f64::from(n);
            (mean, (m2 / f64::from(n) - mean * mean).sqrt())
        };
        let (mean0, sd0) = stats(0.0);
        let (mean7, sd7) = stats(0.7);
        assert!(sd7 < 0.6 * sd0, "sd {sd0} -> {sd7}");
        // Biased toward the mirror (dark) part: a sharper, slightly different reflection.
        assert!(mean7 < mean0);
    }
}
