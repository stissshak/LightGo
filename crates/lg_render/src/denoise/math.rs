//! CPU copies of the denoiser's per-pixel math (the GLSL lives in `shaders/denoise_*.comp`
//! and `shaders/gbuffer.glsl`). The renderer does not call most of these on the CPU: like
//! `pbr.rs`, they exist so the formulas can be *tested* (GLSL has no unit tests). Keep the
//! two in sync: same names, same constants.
//!
//! See `docs/learn/14-denoising.md` for the why behind every function here.

use lg_math::{Mat4, Quat, Transform, Vec2, Vec3, Vec4, camera};

// ---- G-buffer encodings ---------------------------------------------------------------

/// Octahedral encoding of a unit vector into two numbers in `[-1, 1]` (Cigolle et al.
/// 2014, "A Survey of Efficient Representations for Independent Unit Vectors").
///
/// Why: a normal has only two degrees of freedom (it is a point on a sphere), so storing
/// three floats wastes a third of the memory, and the denoiser reads the normal of 25
/// neighbors per pixel per filter pass: bytes are time. The octahedral map projects the
/// sphere onto an octahedron (|x| + |y| + |z| = 1), then unfolds the lower half over the
/// upper one into a square. Unlike spherical angles it has no singularity at the poles
/// and spreads precision evenly, so 2 x 16 bits give an error below 0.05 degrees.
#[must_use]
pub fn oct_encode(n: Vec3) -> Vec2 {
    let l1 = n.x.abs() + n.y.abs() + n.z.abs();
    let p = Vec2::new(n.x, n.y) / l1.max(1e-20);
    if n.z >= 0.0 {
        p
    } else {
        // Fold the lower hemisphere over the diagonals.
        (Vec2::ONE - Vec2::new(p.y.abs(), p.x.abs())) * sign_not_zero(p)
    }
}

/// Inverse of [`oct_encode`] (returns a unit vector).
#[must_use]
pub fn oct_decode(e: Vec2) -> Vec3 {
    let z = 1.0 - e.x.abs() - e.y.abs();
    let mut xy = e;
    if z < 0.0 {
        xy = (Vec2::ONE - Vec2::new(e.y.abs(), e.x.abs())) * sign_not_zero(e);
    }
    Vec3::new(xy.x, xy.y, z).normalize()
}

/// `±1` per component, never 0 (so a vector on an axis still folds correctly).
fn sign_not_zero(v: Vec2) -> Vec2 {
    Vec2::new(
        if v.x >= 0.0 { 1.0 } else { -1.0 },
        if v.y >= 0.0 { 1.0 } else { -1.0 },
    )
}

/// GLSL `packSnorm2x16`: two numbers in `[-1, 1]` as 16-bit signed integers, x in the
/// low half. How the G-buffer stores the octahedral normal in one `u32`.
#[must_use]
pub fn pack_snorm_2x16(v: Vec2) -> u32 {
    let q = |f: f32| (f.clamp(-1.0, 1.0) * 32767.0).round() as i16 as u16;
    u32::from(q(v.x)) | (u32::from(q(v.y)) << 16)
}

/// GLSL `unpackSnorm2x16`.
#[must_use]
pub fn unpack_snorm_2x16(p: u32) -> Vec2 {
    let f = |h: u16| (f32::from(h as i16) / 32767.0).clamp(-1.0, 1.0);
    Vec2::new(f(p as u16), f((p >> 16) as u16))
}

/// A unit normal as the G-buffer stores it (`pack_normal` in `gbuffer.glsl`).
#[must_use]
pub fn pack_normal(n: Vec3) -> u32 {
    pack_snorm_2x16(oct_encode(n))
}

/// Inverse of [`pack_normal`].
#[must_use]
pub fn unpack_normal(p: u32) -> Vec3 {
    oct_decode(unpack_snorm_2x16(p))
}

// ---- Cameras and reprojection ---------------------------------------------------------

/// The projection matrix the renderer uses (Vulkan conventions: depth 0..1, +y down in
/// NDC). Near/far only shape the matrix: ray tracing has no depth buffer to quantize.
#[must_use]
pub fn projection(fov_y: f32, aspect: f32) -> Mat4 {
    camera::rh::proj::vulkan::perspective(fov_y, aspect, Z_NEAR, Z_FAR)
}

/// Near and far planes of [`projection`] (meters).
pub const Z_NEAR: f32 = 0.05;
pub const Z_FAR: f32 = 1000.0;

/// The camera's world -> camera matrix (scale ignored, like the renderer).
#[must_use]
pub fn view_matrix(camera: &Transform) -> Mat4 {
    camera_to_world(camera).inverse()
}

/// The camera's own placement, camera -> world (rotation + translation only).
#[must_use]
pub fn camera_to_world(camera: &Transform) -> Mat4 {
    Mat4::from_rotation_translation(normalize_or_identity(camera.rotation), camera.translation)
}

fn normalize_or_identity(q: Quat) -> Quat {
    let len = q.length();
    if len.is_finite() && len > 1e-6 {
        q / len
    } else {
        Quat::IDENTITY
    }
}

/// World -> clip space of a camera: `projection * view`. Kept from one frame to the next
/// as the *previous* view-projection, which is how a pixel finds where its surface was on
/// screen last frame.
#[must_use]
pub fn view_projection(camera: &Transform, fov_y: f32, aspect: f32) -> Mat4 {
    projection(fov_y, aspect) * view_matrix(camera)
}

/// Where a world-space point lands on a `size`-pixel screen for `view_proj`: pixel
/// coordinates (continuous, `(0.5, 0.5)` = center of the top-left pixel) and the linear
/// view depth (meters along the view axis, = clip w). `None` behind the camera.
#[must_use]
pub fn project_to_pixel(view_proj: Mat4, world: Vec3, size: Vec2) -> Option<(Vec2, f32)> {
    let clip = view_proj * world.extend(1.0);
    if clip.w <= 1e-6 {
        return None;
    }
    let ndc = Vec2::new(clip.x, clip.y) / clip.w;
    Some(((ndc * 0.5 + 0.5) * size, clip.w))
}

/// The world-space direction of the camera ray through the *center* of `pixel`, exactly
/// as `rt_scene.comp` builds it from the inverse matrices.
#[must_use]
pub fn pixel_ray(inv_view: Mat4, inv_proj: Mat4, pixel: Vec2, size: Vec2) -> Vec3 {
    let ndc = (pixel + 0.5) / size * 2.0 - 1.0;
    let target = inv_proj * Vec4::new(ndc.x, ndc.y, 1.0, 1.0);
    let cam_dir = (target.truncate() / target.w).normalize();
    (inv_view * cam_dir.extend(0.0)).truncate().normalize()
}

/// The screen-space motion vector of a surface point (`gb_motion.xy`): where its pixel
/// center was last frame minus where it is now, in pixels.
///
/// - `world`: the point now (world space).
/// - `prev_from_world`: the point's object moved back to last frame: `prev_model *
///   model⁻¹` (identity for static geometry, see [`prev_from_current`]).
/// - `prev_view_proj`: last frame's camera.
///
/// Also returns the depth the point had last frame (`gb_motion.z`), which the temporal
/// pass compares with the previous depth buffer to detect disocclusion. `None` if the
/// point was behind the previous camera (no history possible).
#[must_use]
pub fn motion_vector(
    prev_view_proj: Mat4,
    prev_from_world: Mat4,
    world: Vec3,
    pixel: Vec2,
    size: Vec2,
) -> Option<(Vec2, f32)> {
    let prev_world = prev_from_world.transform_point3(world);
    let (prev_pixel, prev_depth) = project_to_pixel(prev_view_proj, prev_world, size)?;
    Some((prev_pixel - (pixel + 0.5), prev_depth))
}

/// The matrix taking a point of an object *now* to where the same point of the object
/// was last frame: `prev * current⁻¹`. Identity when it did not move. A degenerate
/// current matrix (zero scale) has no inverse: identity (= treat as static).
#[must_use]
pub fn prev_from_current(prev: Mat4, current: Mat4) -> Mat4 {
    let det = current.determinant();
    if !det.is_finite() || det.abs() < 1e-12 {
        return Mat4::IDENTITY;
    }
    prev * current.inverse()
}

// ---- Temporal accumulation --------------------------------------------------------------

/// The four texels a bilinear fetch at continuous pixel position `pos` (pixel centers at
/// `+0.5`) blends, and their weights (sum 1). Order: (0,0), (1,0), (0,1), (1,1).
#[must_use]
pub fn bilinear_taps(pos: Vec2) -> ([[i32; 2]; 4], [f32; 4]) {
    let p = pos - 0.5;
    let base = p.floor();
    let f = p - base;
    let (x, y) = (base.x as i32, base.y as i32);
    (
        [[x, y], [x + 1, y], [x, y + 1], [x + 1, y + 1]],
        [
            (1.0 - f.x) * (1.0 - f.y),
            f.x * (1.0 - f.y),
            (1.0 - f.x) * f.y,
            f.x * f.y,
        ],
    )
}

/// Relative depth slack of the history test (2% of the depth), on top of the gradient
/// term: covers float rounding and the half-precision `gb_motion.z`.
pub const HISTORY_DEPTH_RELATIVE: f32 = 0.02;
/// How many "pixels of depth slope" a history tap may differ by: a tap is up to one pixel
/// away from the exact reprojected position, and on a surface seen at a grazing angle
/// depth changes a lot from one pixel to the next.
pub const HISTORY_DEPTH_GRADIENT: f32 = 2.0;
/// Smallest cosine between the normal now and the history tap's (about 37 degrees).
pub const HISTORY_NORMAL_COS: f32 = 0.8;

/// Is the previous frame's texel the same surface as this pixel? (`tap_consistent` in
/// `denoise_temporal.comp`). Disocclusion detection: if something else was visible there
/// last frame (another object, a wall that was in front, the sky), its history must not
/// leak into this pixel.
///
/// - `expected_depth`: the depth this pixel's point had last frame ([`motion_vector`]).
/// - `prev_depth`: the depth stored in the previous depth buffer at the tap (0 = sky).
/// - `depth_slope`: how much depth changes per pixel here (`|dz/dx| + |dz/dy|`).
/// - normals (unit) and object ids (mesh index + 1; 0 = sky) now and at the tap.
#[must_use]
pub fn tap_consistent(
    expected_depth: f32,
    prev_depth: f32,
    depth_slope: f32,
    normal: Vec3,
    prev_normal: Vec3,
    id: u32,
    prev_id: u32,
) -> bool {
    if prev_depth <= 0.0 || id != prev_id {
        return false;
    }
    let tolerance = HISTORY_DEPTH_RELATIVE * expected_depth + HISTORY_DEPTH_GRADIENT * depth_slope;
    (expected_depth - prev_depth).abs() <= tolerance
        && normal.dot(prev_normal) >= HISTORY_NORMAL_COS
}

/// How much of *this* frame goes into the running average (`mix(history, new, alpha)`).
///
/// An exponential moving average with a fixed `alpha` forgets old frames at a steady rate
/// but starts badly: after a disocclusion, frame 1 would be weighted only `alpha`
/// against garbage. So for the first frames of a history we take the plain average of
/// all frames so far (`1 / length`), then settle at `alpha`. `length` counts this frame.
#[must_use]
pub fn history_alpha(length: f32, temporal_alpha: f32) -> f32 {
    temporal_alpha.max(1.0 / length.max(1.0))
}

/// Blend factor of the *specular* history (`denoise_temporal.comp`).
///
/// A glossy reflection slides over its surface when the camera moves sideways, so its
/// history goes stale: it then keeps only a short history (alpha
/// [`SPECULAR_GLOSSY_ALPHA`], ~2 frames). But a short history also throws away most of
/// the averaging, and between roughness ~0.15 and ~0.5 one reflection ray per pixel is
/// very noisy (`docs/learn/19`, section 3). Staleness comes only from *parallax*
/// (`reflection_parallax`, pixels per frame the reflection slid relative to the
/// surface), and only matters when the slide is a good part of the reflection's own blur
/// width: `threshold_px` ([`specular_parallax_threshold`]). A still camera (or one that
/// only turns) keeps the long history on every surface; a blurry reflection keeps it
/// while strafing; a mirror sliding by the threshold or more gets the glossy rule. Rough
/// surfaces always behave like diffuse. Never below the diffuse rule.
#[must_use]
pub fn specular_alpha(
    roughness: f32,
    parallax_px: f32,
    threshold_px: f32,
    length: f32,
    temporal_alpha: f32,
) -> f32 {
    let t = smoothstep(0.15, 0.5, roughness);
    let glossy = (1.0 - t) * (parallax_px / threshold_px.max(1e-6)).clamp(0.0, 1.0);
    let alpha = temporal_alpha + (SPECULAR_GLOSSY_ALPHA - temporal_alpha) * glossy;
    history_alpha(length, alpha.max(temporal_alpha))
}

/// How far (pixels per frame) a reflection may slide before its history counts as
/// fully stale ([`specular_alpha`]): half of its blur width on screen
/// ([`reflection_blur_px`]), at least [`SPECULAR_PARALLAX_PX`]. The first version used
/// the fixed 2 px for every surface; the pillars (roughness 0.25, reflections blurred over
/// ~60 px) then lost their history to every strafe and showed the one-ray grain exactly
/// while moving (docs/learn/19, "Noise while moving").
#[must_use]
pub fn specular_parallax_threshold(
    roughness: f32,
    surface_distance: f32,
    hit_distance: f32,
    curvature: f32,
    pixel_angle: f32,
) -> f32 {
    let hit = if hit_distance > 0.0 {
        hit_distance
    } else {
        SPECULAR_FAR_HIT
    };
    let blur = reflection_blur_px(roughness, surface_distance, hit, curvature, pixel_angle);
    SPECULAR_PARALLAX_PX.max(SPECULAR_PARALLAX_BLUR * blur)
}

/// Fraction of a reflection's blur width it may slide per frame and stay "fresh"
/// ([`specular_parallax_threshold`]).
pub const SPECULAR_PARALLAX_BLUR: f32 = 0.5;

/// Specular history blend factor for mirror-like surfaces (roughness <= 0.15) while the
/// reflection slides over them.
pub const SPECULAR_GLOSSY_ALPHA: f32 = 0.5;

/// Reflection parallax (pixels per frame) at which a glossy surface gets its full short
/// history ([`specular_alpha`]). About the shift the 3x3 neighborhood clamp can still
/// catch.
pub const SPECULAR_PARALLAX_PX: f32 = 2.0;

/// Hit distance used for the parallax of pixels without a traced reflection (direct
/// highlights) and for sky misses: far enough to behave like a direction.
pub const SPECULAR_FAR_HIT: f32 = 1000.0;

/// How far (in pixels) a reflection slid over its surface since last frame: the distance
/// between where last frame's camera saw the *virtual point* (the reflected object's
/// mirror image, [`reflection_virtual_point`]) and where it saw the *surface point*.
/// Zero for a still camera and for a camera that only rotates (both points lie on the
/// same view ray, which rotates as a whole); grows with sideways motion and with the
/// distance between surface and reflected object. `None` if either point was behind
/// last frame's camera (the shader then counts the pixel as moving fast).
#[must_use]
pub fn reflection_parallax(
    prev_view_proj: Mat4,
    camera: Vec3,
    surface: Vec3,
    hit_distance: f32,
    size: Vec2,
) -> Option<f32> {
    let hit = if hit_distance > 0.0 {
        hit_distance
    } else {
        SPECULAR_FAR_HIT
    };
    let virtual_point = reflection_virtual_point(camera, surface, hit);
    let (virtual_px, _) = project_to_pixel(prev_view_proj, virtual_point, size)?;
    let (surface_px, _) = project_to_pixel(prev_view_proj, surface, size)?;
    Some((virtual_px - surface_px).length())
}

/// Blur width on screen (pixels, [`reflection_blur_px`]) from which the rules below apply:
/// the reflection must be blurrier than the 5x5 box they compare a pixel with, or real
/// detail in a mirror would count as noise (docs/learn/19, "Flickering highlights").
pub const BLURRY_REFLECTION_PX: f32 = 8.0;

/// Share of `temporal_alpha` a blurry traced reflection uses ([`reflection_temporal_alpha`]).
pub const REFLECTION_ALPHA_SCALE: f32 = 0.3;

/// Weight of the newest frame in the history of a blurry traced reflection while nothing
/// moves (`denoise_common.glsl`): pass it to [`specular_alpha`] as `temporal_alpha`.
/// 0.1 -> 0.037, ~27 frames: one reflection ray per pixel is far noisier than direct light.
/// 1 stays 1 (no history).
#[must_use]
pub fn reflection_temporal_alpha(temporal_alpha: f32) -> f32 {
    let scale = REFLECTION_ALPHA_SCALE + (1.0 - REFLECTION_ALPHA_SCALE) * temporal_alpha;
    temporal_alpha * scale
}

/// The history blur's radius as a fraction of the reflection's own blur width.
pub const HISTORY_BLUR_FRACTION: f32 = 0.06;
/// Largest radius of the history blur, render pixels.
pub const HISTORY_BLUR_MAX_RADIUS: f32 = 8.0;

/// Radius (pixels) of the small blur a reflection's history gets every frame
/// (`denoise_temporal.comp` `blurred_history`; docs/learn/19, "Flickering highlights").
/// Below 1 px the shader skips it (mirrors, contact reflections).
#[must_use]
pub fn history_blur_radius(blur_px: f32) -> f32 {
    (HISTORY_BLUR_FRACTION * blur_px).min(HISTORY_BLUR_MAX_RADIUS)
}

/// How many standard deviations above its neighborhood's mean a new reflection value may be.
pub const FIREFLY_SIGMA: f32 = 2.0;

/// Outlier limit (`denoise_temporal.comp`): what to multiply this frame's specular with so
/// that its luminance is at most `mean + FIREFLY_SIGMA * sigma` of the pixels around it.
#[must_use]
pub fn firefly_scale(luminance: f32, mean: f32, sigma: f32) -> f32 {
    ((mean + FIREFLY_SIGMA * sigma) / luminance.max(1e-6)).min(1.0)
}

/// Distance between history and neighborhood mean, in standard errors of that mean, from
/// which the reflected light counts as "maybe changed" / "certainly changed".
pub const CHANGE_ERRORS_MIN: f32 = 1.0;
pub const CHANGE_ERRORS_MAX: f32 = 2.5;
/// History weight of the new frame where the reflected light certainly changed.
pub const CHANGE_ALPHA: f32 = 0.3;

/// Raise the blend factor `alpha` where the reflected light itself changed (one channel;
/// the shader takes the worst of three). `sigma` = spread of one ray, `count` = pixels in
/// the box: the box *mean* is known `sqrt(count)` times better than one ray, so it can tell
/// an outdated history from a noisy one much sooner than the clamp (`k * sigma`) can.
#[must_use]
pub fn change_alpha(alpha: f32, history: f32, mean: f32, sigma: f32, count: f32) -> f32 {
    let error = sigma / count.sqrt() + 0.02 * mean + 1e-4;
    let changed = smoothstep(
        CHANGE_ERRORS_MIN,
        CHANGE_ERRORS_MAX,
        (history - mean).abs() / error,
    );
    alpha.max(alpha + (CHANGE_ALPHA - alpha) * changed)
}

/// How many standard deviations of the neighborhood (3x3 pixels, 5x5 for a blurry
/// reflection with lamp highlights in it) the specular history may lie from the neighborhood
/// mean before it is clamped (glossy -> rough).
#[must_use]
pub fn specular_clamp_sigma(roughness: f32) -> f32 {
    1.0 + 2.0 * smoothstep(0.15, 0.5, roughness)
}

/// The *virtual point* of a reflection (CPU copy of `denoise_temporal.comp`): what a
/// mirror shows looks like an object standing `hit_distance` *behind* the mirror, along
/// the view ray (the mirror image of the scene). When the camera moves, a reflection
/// moves on screen like that virtual point, not like the mirror surface, so its history
/// must be fetched where last frame's camera saw the virtual point.
#[must_use]
pub fn reflection_virtual_point(camera: Vec3, surface: Vec3, hit_distance: f32) -> Vec3 {
    let to_surface = surface - camera;
    let distance = to_surface.length();
    camera + to_surface / distance.max(1e-6) * (distance + hit_distance)
}

/// How much of the specular history is fetched with the *virtual* motion (1) versus the
/// surface motion (0). A mirror reflection follows the virtual point exactly; a rough
/// surface's reflection is a blur of many directions that mostly sticks to the surface
/// (its lobe is wide, so parallax barely shows), so it uses surface motion like diffuse.
#[must_use]
pub fn specular_virtual_weight(roughness: f32) -> f32 {
    1.0 - smoothstep(0.1, 0.6, roughness)
}

// ---- Reflections: blur width, ray reuse, spatial filter (docs/learn/19) ----------------

/// Angular width (radians) of the cone around the mirror direction that holds ~75% of a
/// GGX lobe's energy (`specular_lobe_angle` in `denoise_common.glsl`). GGX half vectors
/// satisfy `P(tan² θh < x) = x / (α² + x)`, so 75% lie within `tan θh = √3 α`; the
/// reflected direction turns twice as far as the half vector.
#[must_use]
pub fn specular_lobe_angle(roughness: f32) -> f32 {
    let alpha = roughness * roughness;
    2.0 * (3f32.sqrt() * alpha).atan()
}

/// How wide (render pixels) a reflection is blurred on screen (`reflection_blur_px` in
/// `denoise_common.glsl`): the lobe spreads the reflected point (its virtual image,
/// `hit_distance` behind the mirror) over `angle * hit_distance`, which the camera sees
/// from `surface_distance + hit_distance` away. Contact reflections are sharp, far ones
/// blurry, as in NVIDIA's ReBLUR. `pixel_angle`: radians one render pixel spans.
///
/// That is the flat-mirror width. On a curved surface (`curvature`: radians the normal
/// turns per pixel, `surface_curvature` in the shader) the reflected direction turns
/// `2 * curvature` per pixel, so the lobe covers only `angle / (2 * curvature)` pixels:
/// the smaller width wins (pbr_demo's spheres were over-blurred without it).
#[must_use]
pub fn reflection_blur_px(
    roughness: f32,
    surface_distance: f32,
    hit_distance: f32,
    curvature: f32,
    pixel_angle: f32,
) -> f32 {
    let angle = specular_lobe_angle(roughness);
    let f = hit_distance / (surface_distance + hit_distance).max(1e-4);
    let flat = angle * f / pixel_angle.max(1e-6);
    flat.min(angle / (2.0 * curvature).max(1e-6))
}

/// Reflection resolve (`denoise_reflect.comp`): the tap radius is this fraction of the
/// reflection's blur width...
pub const REUSE_BLUR_FRACTION: f32 = 0.5;
/// ...at most this many render pixels...
pub const REUSE_MAX_RADIUS: f32 = 16.0;
/// ...with the hit distance counted as at least this fraction of the virtual depth (one
/// ray's hit distance is noisy; a contact hit must not switch reuse off for its pixel).
pub const REUSE_MIN_HIT_FRACTION: f32 = 0.25;
/// Largest weight a borrowed sample can get (a direction in the tail of the neighbor's
/// lobe but the center of ours has a tiny pdf: without a cap it would be a firefly).
pub const REUSE_MAX_WEIGHT: f32 = 4.0;

/// Tap radius (render pixels) of the reflection resolve; below 1 nothing is reused.
/// Half the reflection's blur width (with the minimum hit fraction), curvature-limited
/// like [`reflection_blur_px`].
#[must_use]
pub fn reuse_radius(
    roughness: f32,
    surface_distance: f32,
    hit_distance: f32,
    curvature: f32,
    pixel_angle: f32,
) -> f32 {
    let lobe = specular_lobe_angle(roughness);
    let f =
        (hit_distance / (surface_distance + hit_distance).max(1e-4)).max(REUSE_MIN_HIT_FRACTION);
    let blur = (lobe * f / pixel_angle.max(1e-6)).min(lobe / (2.0 * curvature).max(1e-6));
    (REUSE_BLUR_FRACTION * blur).min(REUSE_MAX_RADIUS)
}

/// Density (per steradian) with which the shading pass picked the reflected direction
/// `l` for the view `v` (VNDF sampling of `h`, then reflection about it):
/// `D_v(h) / (4 v·h) = G1(v) D(h) / (4 n·v)`. Unit vectors, world space.
#[must_use]
pub fn reflection_pdf(n: Vec3, v: Vec3, l: Vec3, alpha: f32) -> f32 {
    let n_dot_v = n.dot(v).max(1e-4);
    let h = (v + l).normalize();
    crate::pbr::ggx_g1(n_dot_v, alpha) * crate::pbr::ggx_d(n.dot(h).max(0.0), alpha)
        / (4.0 * n_dot_v)
}

/// The GGX specular BRDF times `n·l`, without Fresnel (it cancels in the ratio
/// estimator): `D(h) V(v, l) n·l` with the height-correlated Smith `V`.
#[must_use]
pub fn reflection_brdf_cos(n: Vec3, v: Vec3, l: Vec3, alpha: f32) -> f32 {
    let n_dot_l = n.dot(l);
    if n_dot_l <= 0.0 {
        return 0.0;
    }
    let n_dot_v = n.dot(v).max(1e-4);
    let h = (v + l).normalize();
    crate::pbr::ggx_d(n.dot(h).max(0.0), alpha)
        * crate::pbr::smith_v_height_correlated(n_dot_v, n_dot_l, alpha)
        * n_dot_l
}

/// Weight of a reflection sample in the ratio estimator (`denoise_reflect.comp`): how
/// likely *our* BRDF (`n`, `v`, `alpha`) is to send light along `l` (toward the sample's
/// hit point), divided by the density with which the sample's own pixel picked it
/// (`pdf`, [`reflection_pdf`] at that pixel), capped at [`REUSE_MAX_WEIGHT`].
#[must_use]
pub fn reuse_weight(n: Vec3, v: Vec3, alpha: f32, l: Vec3, pdf: f32) -> f32 {
    if pdf <= 0.0 {
        return 0.0;
    }
    (reflection_brdf_cos(n, v, l, alpha) / pdf).min(REUSE_MAX_WEIGHT)
}

/// The ratio estimator: `Σ w_i L_i / Σ w_i` (Heitz et al. 2018). Normalizing by the
/// weights, not the count, makes unknown scale factors cancel and keeps the estimate
/// inside the range of the samples (no fireflies from a lucky weight).
#[must_use]
pub fn ratio_estimate(samples: &[(f32, Vec3)]) -> Vec3 {
    let (sum, w) = samples
        .iter()
        .fold((Vec3::ZERO, 0.0), |(s, w), &(wi, li)| (s + wi * li, w + wi));
    if w > 0.0 { sum / w } else { Vec3::ZERO }
}

/// The weighted average of hit distances `(w, t)` seen from a surface `surface_distance`
/// from the camera, averaged as the fraction `t / (d + t)` of the virtual image's depth
/// (what parallax and blur depend on), so one sky hit (1000 m) cannot swamp a wall 5 m
/// away the way a plain average of `t` would.
#[must_use]
pub fn average_hit_distance(surface_distance: f32, hits: &[(f32, f32)]) -> f32 {
    let d = surface_distance;
    let (f, w) = hits.iter().fold((0.0, 0.0), |(f, w), &(wi, t)| {
        (f + wi * t / (d + t), w + wi)
    });
    let f = (f / w.max(1e-12)).min(0.999);
    (f * d / (1.0 - f)).max(1e-3)
}

/// Spatial specular filter (composite pass): the fraction of the reflection's blur
/// width used as radius with a long history...
pub const FILTER_BLUR_FRACTION_LONG: f32 = 0.15;
/// ...and with a history of one frame (linear in between)...
pub const FILTER_BLUR_FRACTION_SHORT: f32 = 0.35;
/// ...the history length (frames) from which it counts as long...
pub const FILTER_SHORT_HISTORY: f32 = 8.0;
/// ...and the largest radius (render pixels; the filter takes [`FILTER_TAPS`] taps).
pub const FILTER_MAX_RADIUS: f32 = 8.0;
/// Taps of the spatial specular filter (Vogel disk, rotated per pixel) besides the center.
pub const FILTER_TAPS: u32 = 12;
/// History fix (ReBLUR; docs/learn/19, "Round 2"): the largest radius with a one-frame
/// history (blended toward [`FILTER_MAX_RADIUS`] as the history grows to
/// [`FILTER_SHORT_HISTORY`] frames); such pixels also take twice the taps.
pub const FILTER_SHORT_MAX_RADIUS: f32 = 16.0;

/// Taps of the sparse specular filter: twice [`FILTER_TAPS`] while the history is short
/// (the history fix), so the wider disk is not sampled more sparsely.
#[must_use]
pub fn specular_filter_taps(history_frames: f32) -> u32 {
    if history_frames < FILTER_SHORT_HISTORY {
        2 * FILTER_TAPS
    } else {
        FILTER_TAPS
    }
}
/// Up to this radius the filter takes every pixel of the square (at most 5x5) instead
/// of the sparse disk: a few sparse taps print a dither pattern on small highlights.
pub const FILTER_DENSE_RADIUS: f32 = 2.9;

/// Smallest filter radius by roughness: the first version's fixed kernel (none below
/// 0.08, 3x3 below 0.2, 5x5 above). The blur width is ~0 on small curved objects and for
/// contact reflections, but one ray per pixel is still grainy there.
#[must_use]
pub fn specular_filter_floor(roughness: f32) -> f32 {
    if roughness < 0.08 {
        0.0
    } else if roughness < 0.2 {
        1.5
    } else {
        2.83
    }
}

/// Radius (render pixels) of the spatial specular filter: a fraction of the reflection's
/// blur width ([`reflection_blur_px`]), wider while the specular history is short
/// (`history_frames`, the frames it averages). A mirror or a contact reflection gets
/// ~0 (stays sharp); a mid-rough metal reflecting the far wall gets up to
/// [`FILTER_MAX_RADIUS`]. The roughness-only 0/3x3/5x5 rule of the first version, too
/// narrow for the pillars (their reflection is ~60 px wide), stays as the floor
/// ([`specular_filter_floor`]).
#[must_use]
pub fn specular_filter_radius(
    roughness: f32,
    surface_distance: f32,
    hit_distance: f32,
    curvature: f32,
    history_frames: f32,
    pixel_angle: f32,
) -> f32 {
    let short =
        ((FILTER_SHORT_HISTORY - history_frames) / (FILTER_SHORT_HISTORY - 1.0)).clamp(0.0, 1.0);
    let fraction = FILTER_BLUR_FRACTION_LONG
        + (FILTER_BLUR_FRACTION_SHORT - FILTER_BLUR_FRACTION_LONG) * short;
    let blur = reflection_blur_px(
        roughness,
        surface_distance,
        hit_distance,
        curvature,
        pixel_angle,
    );
    let max_radius = FILTER_MAX_RADIUS + (FILTER_SHORT_MAX_RADIUS - FILTER_MAX_RADIUS) * short;
    (fraction * blur).clamp(specular_filter_floor(roughness), max_radius)
}

/// Edge-stopping weight of one spatial specular tap: same surface (normal, depth within
/// the local slope) and similar roughness (a rough tap blurs a glossy pixel's sharp
/// reflection). Gaussian falloff with distance, `exp(-d² / (radius² / 2))`. The center
/// tap has weight 1.
#[must_use]
#[allow(clippy::too_many_arguments)] // mirrors the GLSL helper one-to-one
pub fn specular_filter_weight(
    offset: [i32; 2],
    radius: f32,
    n_p: Vec3,
    n_q: Vec3,
    z_p: f32,
    z_q: f32,
    slope: f32,
    rough_p: f32,
    rough_q: f32,
) -> f32 {
    if z_q <= 0.0 {
        return 0.0;
    }
    let d2 = (offset[0] * offset[0] + offset[1] * offset[1]) as f32;
    let spatial = (-d2 / (0.5 * radius * radius).max(1e-6)).exp();
    let normal = normal_weight(n_p, n_q, PHI_NORMAL);
    let offset_px = d2.sqrt();
    let depth = (-depth_exponent(z_p, z_q, slope, offset_px, PHI_DEPTH)).exp();
    let rough = (-(rough_p - rough_q).abs() * 10.0).exp();
    spatial * normal * depth * rough
}

/// GLSL `smoothstep`.
#[must_use]
pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Variance of a signal from its first two moments: `E[x²] - E[x]²` (never negative:
/// rounding can make the difference slightly negative).
#[must_use]
pub fn variance_from_moments(m1: f32, m2: f32) -> f32 {
    (m2 - m1 * m1).max(0.0)
}

/// Below this history length the temporal moments are too few to trust: the variance is
/// estimated spatially (7x7 neighborhood) instead, as in SVGF.
pub const MIN_HISTORY_FOR_TEMPORAL_VARIANCE: f32 = 4.0;

// ---- The à-trous wavelet filter ---------------------------------------------------------

/// One dimension of the 3-tap B-spline kernel `[1, 2, 1] / 4`, scaled so the center is 1
/// (`h[|offset|]`). The 2D weight of tap `(x, y)` is `h[|x|] * h[|y|]`.
///
/// SVGF uses the 5-tap B3 spline `[1, 4, 6, 4, 1] / 16`. We measured it at 1.4 ms for four
/// iterations at 1280x720 on an RTX 4060 Laptop; the 3x3 kernel costs well under half
/// (9 taps instead of 25) and one extra iteration gives back the reach.
pub const ATROUS_KERNEL: [f32; 2] = [1.0, 0.5];

/// Spatial (kernel) weight of tap `(dx, dy)`, `dx, dy` in `-1..=1`.
#[must_use]
pub fn atrous_kernel_weight(dx: i32, dy: i32) -> f32 {
    ATROUS_KERNEL[dx.unsigned_abs() as usize] * ATROUS_KERNEL[dy.unsigned_abs() as usize]
}

/// Distance in pixels between taps in iteration `i` (0-based): 1, 2, 4, 8, 16. "À trous"
/// (French: "with holes"): the same 3x3 kernel spread wider each time, so five passes of
/// 9 taps cover a 63-pixel-wide footprint (instead of one pass of 3969 taps).
#[must_use]
pub fn atrous_step(iteration: u32) -> u32 {
    1 << iteration.min(15)
}

/// Width in pixels of the footprint `iterations` passes cover together.
#[must_use]
pub fn atrous_footprint(iterations: u32) -> u32 {
    (0..iterations).map(|i| 2 * atrous_step(i)).sum::<u32>() + 1
}

/// Exponent of the normal weight (`phiNormal` in SVGF): high = only nearly parallel
/// normals blend.
pub const PHI_NORMAL: f32 = 64.0;
/// Scale of the luminance weight (`phiColor`): how many standard deviations of the noise
/// two pixels may differ by and still blend.
pub const PHI_LUMINANCE: f32 = 4.0;
/// Scale of the depth weight (`phiDepth`), in units of "expected depth change".
pub const PHI_DEPTH: f32 = 1.0;

/// Edge-stopping on normals: `max(0, n_p . n_q)^phi`. 1 for parallel normals, falls off
/// quickly: a crease between two faces stops the blur.
#[must_use]
pub fn normal_weight(n_p: Vec3, n_q: Vec3, phi: f32) -> f32 {
    n_p.dot(n_q).max(0.0).powf(phi)
}

/// Edge-stopping on depth, as an exponent (the caller adds the exponents and calls `exp`
/// once): `|z_p - z_q| / (phi * |gradient . offset|)`. `depth_slope` is the change of depth
/// per pixel at `p`, `offset_px` the distance to `q` in pixels: a smooth slanted floor has
/// a large slope, so far taps on it are expected to differ, but a step (an object edge)
/// differs far more than the slope predicts.
#[must_use]
pub fn depth_exponent(z_p: f32, z_q: f32, depth_slope: f32, offset_px: f32, phi: f32) -> f32 {
    let expected = phi * depth_slope * offset_px;
    (z_p - z_q).abs() / expected.max(1e-6 * z_p.max(1e-3))
}

/// Edge-stopping on the noisy signal itself, as an exponent: `|l_p - l_q| / (phi * σ)`
/// with `σ` = standard deviation of the noise at `p`. Where the estimate is noisy (large
/// variance) bright and dark neighbors blend; once it has converged (small variance) a real
/// lighting edge (shadow boundary) keeps its sharpness.
#[must_use]
pub fn luminance_exponent(l_p: f32, l_q: f32, variance: f32, phi: f32) -> f32 {
    (l_p - l_q).abs() / (phi * variance.max(0.0).sqrt() + 1e-6)
}

/// All three edge-stopping functions together, as one weight in `[0, 1]`.
#[must_use]
pub fn edge_weight(normal_w: f32, depth_exponent: f32, luminance_exponent: f32) -> f32 {
    normal_w * (-depth_exponent.max(0.0) - luminance_exponent.max(0.0)).exp()
}

/// Variance after a weighted average: averaging `k` independent samples with weights
/// `w_i` gives variance `Σ w_i² var_i / (Σ w_i)²`. The à-trous pass propagates it this
/// way, so later (wider) passes know how much noise is left.
#[must_use]
pub fn filtered_variance(weights: &[f32], variances: &[f32]) -> f32 {
    let sum_w: f32 = weights.iter().sum();
    let sum: f32 = weights.iter().zip(variances).map(|(w, v)| w * w * v).sum();
    sum / (sum_w * sum_w).max(1e-12)
}

/// Rec. 709 luminance of linear RGB (the shaders' `luminance`).
#[must_use]
pub fn luminance(c: Vec3) -> f32 {
    c.dot(Vec3::new(0.2126, 0.7152, 0.0722))
}

// ---- A-SVGF temporal gradients (docs/learn/14, "Temporal gradients") -------------------

/// Side of a gradient *stratum* in pixels: the image is cut into 3x3 tiles and one pixel
/// per tile is re-shaded each frame (1/9 of the lighting cost of the trace).
pub const GRADIENT_STRATUM: u32 = 3;

/// Gradient image size (strata per row / column) for a `size`-pixel frame: partial tiles
/// at the right and bottom edges count (their chosen pixel may fall outside: skipped).
#[must_use]
pub fn gradient_extent(size: (u32, u32)) -> (u32, u32) {
    (
        size.0.div_ceil(GRADIENT_STRATUM),
        size.1.div_ceil(GRADIENT_STRATUM),
    )
}

/// A small integer hash (Wellons' "lowbias32"): turns a stratum's coordinates into a
/// per-stratum phase so neighboring strata do not pick the same pixel in the same frame
/// (a regular pattern would show as a grid in the reconstructed gradient).
#[must_use]
pub fn hash_u32(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^= x >> 16;
    x
}

/// Which pixel of stratum `stratum` is re-shaded in frame `frame` (CPU copy of
/// `gradient_pixel` in rt_scene.comp). Rotating: (per-stratum phase + frame) mod 9, so
/// every pixel of a tile gets its turn within 9 frames (the gradient sees all of it) and
/// the pixel differs from last frame's.
#[must_use]
pub fn gradient_pixel(stratum: (u32, u32), frame: u32) -> (u32, u32) {
    let phase = hash_u32(stratum.0 ^ stratum.1.wrapping_mul(0x9e37_79b9));
    let k = phase.wrapping_add(frame) % (GRADIENT_STRATUM * GRADIENT_STRATUM);
    (
        stratum.0 * GRADIENT_STRATUM + k % GRADIENT_STRATUM,
        stratum.1 * GRADIENT_STRATUM + k / GRADIENT_STRATUM,
    )
}

/// Smallest luminance the normalization divides by: below it (black, unlit) a tiny
/// absolute change would read as a huge relative one.
pub const GRADIENT_MIN_LUMINANCE: f32 = 1e-3;

/// The normalized temporal gradient λ in `[0, 1]` (Schied et al. 2018, eq. 5): how much
/// the lighting changed, relative to its size. `delta` = |new - old| luminance of the
/// same sample (same random numbers, same surface point) shaded this frame and last
/// frame, `max` = max(new, old); both *filtered* over neighboring strata first (sums of
/// deltas over sums of maxima, which is more robust than averaging ratios). 0 = the
/// lighting is the same (keep the history), 1 = it changed completely (drop it).
#[must_use]
pub fn gradient_lambda(delta: f32, max: f32) -> f32 {
    if max.is_nan() || delta.is_nan() {
        return 0.0;
    }
    (delta.abs() / max.max(GRADIENT_MIN_LUMINANCE)).clamp(0.0, 1.0)
}

/// How a gradient λ changes the temporal blend (CPU copy of the temporal shader): the
/// new frame's weight moves from `alpha` toward 1 (`(1 - λ) α + λ`), and the history
/// length shrinks by (1 - λ) (at least 1), so the pixel's history also *stays* young
/// for a while and the spatial filter and `1 / len` alpha keep it responsive.
#[must_use]
pub fn gradient_temporal(alpha: f32, history_len: f32, lambda: f32) -> (f32, f32) {
    let l = lambda.clamp(0.0, 1.0);
    let a = alpha + (1.0 - alpha) * l;
    (a, (history_len * (1.0 - l)).max(1.0))
}

/// The 3-tap B-spline-ish kernel [1/4, 1/2, 1/4] of the gradient à-trous passes, as 2D
/// weights for tap offsets -1..=1 (product of the 1D weights).
#[must_use]
pub fn gradient_kernel(dx: i32, dy: i32) -> f32 {
    let w = |d: i32| if d == 0 { 0.5 } else { 0.25 };
    w(dx) * w(dy)
}

/// Gradient à-trous iterations (steps 1, 2, 4 strata = up to ±7 strata = ±21 pixels).
pub const GRADIENT_ATROUS_ITERATIONS: u32 = 3;

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() <= eps
    }

    #[test]
    fn octahedral_normals_round_trip() {
        // Axes, diagonals, both hemispheres, and a spread of random-ish directions.
        let mut dirs = vec![
            Vec3::X,
            Vec3::NEG_X,
            Vec3::Y,
            Vec3::NEG_Y,
            Vec3::Z,
            Vec3::NEG_Z,
            Vec3::ONE.normalize(),
            Vec3::new(1.0, -1.0, -1.0).normalize(),
        ];
        for i in 0..200 {
            let a = i as f32 * 2.399_963; // golden angle
            let z = 1.0 - 2.0 * (i as f32 + 0.5) / 200.0;
            let r = (1.0 - z * z).sqrt();
            dirs.push(Vec3::new(r * a.cos(), r * a.sin(), z));
        }
        for n in dirs {
            let e = oct_encode(n);
            assert!(e.x.abs() <= 1.0 && e.y.abs() <= 1.0, "{n} -> {e}");
            let back = oct_decode(e);
            assert!(back.dot(n) > 0.999_999, "float: {n} -> {back}");
            // Through the 2 x 16-bit G-buffer encoding: error under 0.05 degrees.
            let packed = unpack_normal(pack_normal(n));
            let angle_deg = packed.dot(n).clamp(-1.0, 1.0).acos().to_degrees();
            assert!(angle_deg < 0.05, "{n} -> {packed}: {angle_deg} degrees");
        }
    }

    #[test]
    fn snorm_packing_matches_glsl() {
        assert_eq!(pack_snorm_2x16(Vec2::new(1.0, -1.0)), 0x8001_7fff);
        assert_eq!(pack_snorm_2x16(Vec2::ZERO), 0);
        assert_eq!(unpack_snorm_2x16(0x8001_7fff), Vec2::new(1.0, -1.0));
        // -32768 also decodes to -1 (GLSL clamps it).
        assert_eq!(unpack_snorm_2x16(0x8000_8000), Vec2::new(-1.0, -1.0));
    }

    fn cam(pos: Vec3, yaw_deg: f32, pitch_deg: f32) -> Transform {
        Transform {
            translation: pos,
            rotation: Quat::from_rotation_y(yaw_deg.to_radians())
                * Quat::from_rotation_x(pitch_deg.to_radians()),
            scale: Vec3::ONE,
        }
    }

    #[test]
    fn projection_inverts_the_shaders_pixel_rays() {
        // The shader shoots rays through pixel centers with the inverse matrices; projecting
        // a point on such a ray with the forward view-projection must land on that center.
        let size = Vec2::new(1280.0, 720.0);
        let camera = cam(Vec3::new(1.0, 1.7, 4.0), 30.0, -10.0);
        let fov = 70f32.to_radians();
        let proj = projection(fov, size.x / size.y);
        let vp = view_projection(&camera, fov, size.x / size.y);
        for pixel in [
            Vec2::new(0.0, 0.0),
            Vec2::new(639.0, 359.0),
            Vec2::new(1279.0, 100.0),
        ] {
            let dir = pixel_ray(camera_to_world(&camera), proj.inverse(), pixel, size);
            let t = 7.5;
            let point = camera.translation + dir * t;
            let (px, depth) = project_to_pixel(vp, point, size).unwrap();
            assert!(px.distance(pixel + 0.5) < 1e-2, "{pixel} -> {px}");
            // Linear view depth = distance along the view axis (camera -Z).
            let forward = camera.rotation * Vec3::NEG_Z;
            assert!(close(depth, t * dir.dot(forward), 1e-3));
        }
        // Behind the camera: no pixel.
        let behind = camera.translation - (camera.rotation * Vec3::NEG_Z);
        assert!(project_to_pixel(vp, behind, size).is_none());
    }

    #[test]
    fn static_scene_with_a_still_camera_has_zero_motion() {
        let size = Vec2::new(800.0, 600.0);
        let camera = cam(Vec3::new(0.0, 2.0, 0.0), -40.0, -5.0);
        let vp = view_projection(&camera, 1.2, size.x / size.y);
        let pixel = Vec2::new(321.0, 123.0);
        let dir = pixel_ray(
            camera_to_world(&camera),
            projection(1.2, size.x / size.y).inverse(),
            pixel,
            size,
        );
        let world = camera.translation + dir * 12.0;
        let (motion, prev_depth) = motion_vector(vp, Mat4::IDENTITY, world, pixel, size).unwrap();
        assert!(motion.length() < 1e-2, "{motion}");
        assert!(prev_depth > 0.0);
    }

    #[test]
    fn camera_strafe_moves_near_points_more_than_far_ones() {
        // Strafing right by 10 cm: the scene slides left on screen, near points more
        // (parallax). The motion vector points to where the point *was*: to the right.
        let size = Vec2::new(1280.0, 720.0);
        let aspect = size.x / size.y;
        let now = cam(Vec3::new(0.1, 1.5, 0.0), 0.0, 0.0);
        let before = cam(Vec3::new(0.0, 1.5, 0.0), 0.0, 0.0);
        let prev_vp = view_projection(&before, 1.2, aspect);
        let inv_proj = projection(1.2, aspect).inverse();
        let pixel = Vec2::new(640.0, 360.0);
        let dir = pixel_ray(camera_to_world(&now), inv_proj, pixel, size);
        let near = motion_vector(
            prev_vp,
            Mat4::IDENTITY,
            now.translation + dir * 2.0,
            pixel,
            size,
        )
        .unwrap()
        .0;
        let far = motion_vector(
            prev_vp,
            Mat4::IDENTITY,
            now.translation + dir * 20.0,
            pixel,
            size,
        )
        .unwrap()
        .0;
        assert!(near.x > 0.0 && far.x > 0.0, "{near} {far}");
        assert!(near.x > 5.0 * far.x, "parallax: {near} vs {far}");
        assert!(near.y.abs() < 1e-3);
    }

    #[test]
    fn moving_objects_use_their_previous_transform() {
        // A box moved +1 m in x since last frame, camera still: a point on it maps back
        // to where it was, 1 m to the left.
        let size = Vec2::new(1000.0, 1000.0);
        let camera = cam(Vec3::new(0.0, 0.0, 10.0), 0.0, 0.0);
        let vp = view_projection(&camera, 90f32.to_radians(), 1.0);
        let prev_model = Mat4::from_translation(Vec3::new(-1.0, 0.0, 0.0));
        let model = Mat4::IDENTITY;
        let back = prev_from_current(prev_model, model);
        let world = Vec3::new(0.0, 0.0, 0.0); // center of screen
        let (px, _) = project_to_pixel(vp, world, size).unwrap();
        let pixel = px - 0.5;
        let (motion, depth) = motion_vector(vp, back, world, pixel, size).unwrap();
        // 1 m at 10 m distance with a 90 degree FOV over 1000 px: 1/10 * 500 px = 50 px.
        assert!(close(motion.x, -50.0, 0.05), "{motion}");
        assert!(close(depth, 10.0, 1e-3));
        // Static instance, or a degenerate current matrix: identity.
        assert_eq!(prev_from_current(model, model), Mat4::IDENTITY);
        assert_eq!(
            prev_from_current(model, Mat4::from_scale(Vec3::ZERO)),
            Mat4::IDENTITY
        );
    }

    #[test]
    fn bilinear_taps_and_weights() {
        // Exactly on a pixel center: one tap with weight 1.
        let (taps, w) = bilinear_taps(Vec2::new(10.5, 20.5));
        assert_eq!(taps[0], [10, 20]);
        assert_eq!(w, [1.0, 0.0, 0.0, 0.0]);
        // Halfway between four centers: a quarter each.
        let (taps, w) = bilinear_taps(Vec2::new(11.0, 21.0));
        assert_eq!(taps, [[10, 20], [11, 20], [10, 21], [11, 21]]);
        assert_eq!(w, [0.25; 4]);
        let (_, w) = bilinear_taps(Vec2::new(3.2, 7.9));
        assert!(close(w.iter().sum::<f32>(), 1.0, 1e-6));
    }

    #[test]
    fn history_rejects_other_surfaces() {
        let n = Vec3::Y;
        // Same surface: accepted.
        assert!(tap_consistent(10.0, 10.05, 0.01, n, n, 3, 3));
        // Another object, or the sky, under the tap: rejected.
        assert!(!tap_consistent(10.0, 10.0, 0.01, n, n, 3, 4));
        assert!(!tap_consistent(10.0, 0.0, 0.01, n, n, 0, 0));
        // A wall 1 m in front (disocclusion): rejected.
        assert!(!tap_consistent(10.0, 9.0, 0.01, n, n, 3, 3));
        // ...unless the surface is so slanted that depth changes by meters per pixel.
        assert!(tap_consistent(10.0, 9.0, 0.6, n, n, 3, 3));
        // A crease: normals 90 degrees apart.
        assert!(!tap_consistent(10.0, 10.0, 0.01, n, Vec3::X, 3, 3));
    }

    #[test]
    fn alpha_starts_as_a_plain_average_then_settles() {
        assert_eq!(history_alpha(1.0, 0.1), 1.0); // fresh: this frame only
        assert_eq!(history_alpha(2.0, 0.1), 0.5);
        assert_eq!(history_alpha(4.0, 0.1), 0.25);
        assert_eq!(history_alpha(30.0, 0.1), 0.1); // settled
        // Specular, camera sliding: mirrors keep little history, rough surfaces as much
        // as diffuse.
        let px = SPECULAR_PARALLAX_PX;
        let fast = 2.0 * px;
        assert_eq!(
            specular_alpha(0.05, fast, px, 30.0, 0.1),
            SPECULAR_GLOSSY_ALPHA
        );
        assert_eq!(specular_alpha(0.9, fast, px, 30.0, 0.1), 0.1);
        assert!(specular_alpha(0.3, fast, px, 30.0, 0.1) > 0.1);
        assert_eq!(specular_alpha(0.9, fast, px, 2.0, 0.1), 0.5);
        assert!(specular_clamp_sigma(0.0) < specular_clamp_sigma(1.0));
    }

    #[test]
    fn variance_from_moments_is_never_negative() {
        // Samples 0 and 1 half the time: mean 0.5, E[x²] 0.5, variance 0.25.
        assert!(close(variance_from_moments(0.5, 0.5), 0.25, 1e-6));
        assert_eq!(variance_from_moments(1.0, 0.999_999), 0.0);
    }

    #[test]
    fn atrous_kernel_is_the_b_spline() {
        // Normalized over the 3x3 footprint, the weights are [1 2 1]/4 squared.
        let total: f32 = (-1..=1)
            .flat_map(|y| (-1..=1).map(move |x| atrous_kernel_weight(x, y)))
            .sum();
        let one_d = [0.25, 0.5, 0.25];
        for y in -1..=1i32 {
            for x in -1..=1i32 {
                let expected = one_d[(x + 1) as usize] * one_d[(y + 1) as usize];
                let w = atrous_kernel_weight(x, y) / total;
                assert!(close(w, expected, 1e-6), "({x},{y}): {w} vs {expected}");
            }
        }
        assert_eq!(atrous_kernel_weight(0, 0), 1.0);
        assert_eq!(atrous_kernel_weight(-1, 1), atrous_kernel_weight(1, -1));
        // Steps double; each pass reaches one step on each side, so five passes cover
        // 2 * (1 + 2 + 4 + 8 + 16) + 1 = 63 pixels across.
        assert_eq!(
            (0..5).map(atrous_step).collect::<Vec<_>>(),
            [1, 2, 4, 8, 16]
        );
        assert_eq!(atrous_footprint(5), 63);
        assert_eq!(atrous_footprint(1), 3);
    }

    #[test]
    fn edge_stopping_functions_behave() {
        // Normals: parallel 1, perpendicular 0, a few degrees apart still high, a 30
        // degree crease nearly 0.
        assert_eq!(normal_weight(Vec3::Y, Vec3::Y, PHI_NORMAL), 1.0);
        assert_eq!(normal_weight(Vec3::Y, Vec3::X, PHI_NORMAL), 0.0);
        let tilt = |deg: f32| Quat::from_rotation_z(deg.to_radians()) * Vec3::Y;
        assert!(normal_weight(Vec3::Y, tilt(3.0), PHI_NORMAL) > 0.9);
        assert!(normal_weight(Vec3::Y, tilt(30.0), PHI_NORMAL) < 1e-3);

        // Depth: along a slanted plane the difference matches the slope (weight e^-1 at
        // most); across an object edge it is far larger (weight ~0).
        let slope = 0.05;
        let along = depth_exponent(10.0, 10.0 + 2.0 * slope, slope, 2.0, PHI_DEPTH);
        // The shader's hoisted form (reciprocals outside the tap loop) agrees.
        let hoisted = (2.0 * slope) / (2.0 * (PHI_DEPTH * slope).max(1e-6 * 10.0));
        assert!(close(along, hoisted, 1e-4));
        assert!(along <= 1.0 + 1e-4, "{along}");
        let edge = depth_exponent(10.0, 12.0, slope, 2.0, PHI_DEPTH);
        assert!(edge > 15.0, "{edge}");

        // Luminance: with high variance (noisy) a 0-vs-1 difference blends; once the
        // variance is small, the same difference is a real edge and stops the blur.
        let noisy = luminance_exponent(0.0, 1.0, 0.25, PHI_LUMINANCE);
        let converged = luminance_exponent(0.0, 1.0, 0.0001, PHI_LUMINANCE);
        assert!(edge_weight(1.0, 0.0, noisy) > 0.5);
        assert!(edge_weight(1.0, 0.0, converged) < 1e-6);
        // Identical pixels: weight 1.
        assert_eq!(
            edge_weight(1.0, 0.0, luminance_exponent(0.3, 0.3, 0.01, 4.0)),
            1.0
        );
    }

    #[test]
    fn filtering_reduces_variance() {
        // Averaging 4 equal-weight samples of variance 1: variance 1/4.
        assert!(close(filtered_variance(&[1.0; 4], &[1.0; 4]), 0.25, 1e-6));
        // One sample: unchanged.
        assert!(close(filtered_variance(&[0.7], &[2.0]), 2.0, 1e-6));
        assert!(close(luminance(Vec3::ONE), 1.0, 1e-6));
    }

    #[test]
    fn gradient_strata_cover_the_image_and_rotate() {
        assert_eq!(gradient_extent((1920, 1080)), (640, 360));
        assert_eq!(gradient_extent((10, 4)), (4, 2));
        // Each stratum visits all 9 of its pixels in 9 consecutive frames, inside the tile.
        for stratum in [(0, 0), (5, 7), (639, 359)] {
            let mut seen = std::collections::HashSet::new();
            for frame in 100..109 {
                let (x, y) = gradient_pixel(stratum, frame);
                assert!(x / 3 == stratum.0 && y / 3 == stratum.1);
                seen.insert((x, y));
                // Never the same pixel two frames in a row.
                assert_ne!(gradient_pixel(stratum, frame + 1), (x, y));
            }
            assert_eq!(seen.len(), 9);
        }
        // Neighbors do not all pick the same offset in one frame.
        let offsets: std::collections::HashSet<_> = (0..16)
            .map(|i| {
                let (x, y) = gradient_pixel((i, 3), 42);
                (x % 3, y % 3)
            })
            .collect();
        assert!(offsets.len() >= 5, "{offsets:?}");
        // Must match the shader's copy of the hash.
        let glsl = include_str!("../../../../shaders/scene_shading.glsl");
        assert!(glsl.contains("0x7feb352du") && glsl.contains("0x846ca68bu"));
    }

    #[test]
    fn gradient_normalization() {
        assert_eq!(gradient_lambda(0.0, 1.0), 0.0);
        assert_eq!(gradient_lambda(1.0, 1.0), 1.0); // lit -> black: changed completely
        assert!((gradient_lambda(0.25, 1.0) - 0.25).abs() < 1e-6);
        // Scale invariant: the same relative change in a dim and a bright area.
        assert!((gradient_lambda(0.02, 0.1) - gradient_lambda(2.0, 10.0)).abs() < 1e-6);
        // Black stays calm (no division by ~0), garbage is ignored.
        assert!(gradient_lambda(1e-5, 0.0) < 0.02);
        assert_eq!(gradient_lambda(f32::NAN, 1.0), 0.0);
        assert_eq!(gradient_lambda(-0.5, 1.0), 0.5);
        assert_eq!(gradient_lambda(3.0, 1.0), 1.0);
    }

    #[test]
    fn gradient_cuts_the_history() {
        // No change: the blend is untouched.
        assert_eq!(gradient_temporal(0.1, 32.0, 0.0), (0.1, 32.0));
        // Full change: only the new frame, history restarts.
        assert_eq!(gradient_temporal(0.1, 32.0, 1.0), (1.0, 1.0));
        let (a, len) = gradient_temporal(0.1, 32.0, 0.5);
        assert!((a - 0.55).abs() < 1e-6 && (len - 16.0).abs() < 1e-6);
    }

    #[test]
    fn gradient_kernel_is_normalized() {
        let mut sum = 0.0;
        for dy in -1..=1 {
            for dx in -1..=1 {
                sum += gradient_kernel(dx, dy);
            }
        }
        assert!((sum - 1.0).abs() < 1e-6);
        assert_eq!(gradient_kernel(0, 0), 0.25);
    }

    /// A mirror floor (y = 0) reflects a point P. Seen from any camera, the reflection
    /// lies on the line to P's mirror image P'. The virtual point reconstructed from the
    /// surface hit + the reflection's hit distance must be P', and reprojecting it with
    /// last frame's camera must land where last frame's camera saw the reflection, which
    /// the *surface* motion does not.
    #[test]
    fn virtual_point_reprojects_mirror_reflection() {
        let object = Vec3::new(0.3, 1.0, -3.0);
        let image = Vec3::new(object.x, -object.y, object.z);
        // Where the line camera -> mirror image crosses the floor (the reflecting point).
        let mirror_hit = |camera: Vec3| {
            let t = camera.y / (camera.y - image.y);
            camera + (image - camera) * t
        };
        let size = Vec2::new(1280.0, 720.0);
        let look = |position: Vec3| Transform {
            translation: position,
            rotation: Quat::from_rotation_x(-0.35),
            ..Transform::IDENTITY
        };
        let prev_camera = Vec3::new(0.0, 2.0, 5.0);
        let camera = Vec3::new(0.8, 2.1, 4.6); // translated this frame
        let prev_vp = view_projection(&look(prev_camera), 1.0, size.x / size.y);

        let surface = mirror_hit(camera);
        let hit_distance = (object - surface).length();
        let virtual_point = reflection_virtual_point(camera, surface, hit_distance);
        assert!(
            (virtual_point - image).length() < 1e-4,
            "{virtual_point} vs {image}"
        );

        // Last frame the reflection was seen at the old mirror hit's pixel.
        let (expected, _) = project_to_pixel(prev_vp, mirror_hit(prev_camera), size).unwrap();
        let (virtual_px, _) = project_to_pixel(prev_vp, virtual_point, size).unwrap();
        let (surface_px, _) = project_to_pixel(prev_vp, surface, size).unwrap();
        assert!(
            (virtual_px - expected).length() < 0.01,
            "{virtual_px} vs {expected}"
        );
        // The surface motion vector would fetch history from somewhere else entirely.
        assert!((surface_px - expected).length() > 20.0);
        // No reflection distance: the virtual point is the surface itself.
        assert!((reflection_virtual_point(camera, surface, 0.0) - surface).length() < 1e-5);
    }

    #[test]
    fn still_camera_keeps_the_long_specular_history() {
        // The pillar case: metal at roughness 0.25. Nothing moves: average as long as
        // diffuse light does, whatever the roughness (the 1-spp reflection noise needs it).
        for roughness in [0.0, 0.1, 0.25, 0.4, 0.9] {
            assert_eq!(
                specular_alpha(roughness, 0.0, SPECULAR_PARALLAX_PX, 30.0, 0.1),
                0.1,
                "{roughness}"
            );
        }
        // The short glossy history returns gradually with the parallax...
        let a = |px| specular_alpha(0.25, px, SPECULAR_PARALLAX_PX, 30.0, 0.1);
        assert!(a(0.5) > a(0.0) && a(1.0) > a(0.5) && a(2.0) > a(1.0));
        assert_eq!(a(SPECULAR_PARALLAX_PX), a(10.0 * SPECULAR_PARALLAX_PX));
        // ...and a fresh history is still the plain average of the frames so far.
        assert_eq!(
            specular_alpha(0.25, 0.0, SPECULAR_PARALLAX_PX, 2.0, 0.1),
            0.5
        );
    }

    #[test]
    fn traced_reflections_average_longer() {
        let a = reflection_temporal_alpha(0.1);
        assert!(close(a, 0.037, 1e-6), "{a}");
        assert_eq!(reflection_temporal_alpha(1.0), 1.0); // "no history" stays that
        // Still camera: the long average; sliding fast: the same short one as before.
        let px = SPECULAR_PARALLAX_PX;
        assert!(close(specular_alpha(0.1, 0.0, px, 32.0, a), a, 1e-6));
        assert_eq!(specular_alpha(0.1, 9.0, px, 32.0, a), SPECULAR_GLOSSY_ALPHA);
    }

    #[test]
    fn history_blur_stays_a_small_part_of_the_reflections_own_blur() {
        // Mirrors: under a pixel, so none. The pillar: a few pixels.
        let blur = |r| reflection_blur_px(r, 3.5, 10.0, 0.0, PIXEL_ANGLE);
        assert!(history_blur_radius(blur(0.03)) < 1.0);
        let r = history_blur_radius(blur(0.25));
        assert!((2.0..=HISTORY_BLUR_MAX_RADIUS).contains(&r), "{r}");
        // It adds up over the frames the history holds. Taps spread evenly over a disk of
        // radius r have a variance of at most r^2 / 4 per axis; n steps add n of those.
        // The lobe: 75% inside `blur`, a Gaussian of that size has sigma = blur / 1.67.
        // Widths add as squares, so the reflection gets less than 4% wider.
        let frames = 1.0 / reflection_temporal_alpha(0.1);
        let lobe_var = (blur(0.25) / 1.67).powi(2);
        let wider = (1.0 + frames * r * r / 4.0 / lobe_var).sqrt();
        assert!(wider < 1.04, "{wider}");
    }

    #[test]
    fn firefly_limit_only_cuts_outliers() {
        // Every fifth ray finds the highlight (value 10): mean 2, sigma 4. It passes.
        assert_eq!(firefly_scale(10.0, 2.0, 4.0), 1.0);
        // One in 25: mean 0.4, sigma ~1.96: cut to mean + 2 sigma.
        assert!(close(
            10.0 * firefly_scale(10.0, 0.4, 1.96),
            0.4 + 2.0 * 1.96,
            1e-4
        ));
        assert_eq!(firefly_scale(0.0, 0.0, 0.0), 0.0); // black: no NaN
    }

    #[test]
    fn a_changed_reflection_is_forgotten_faster() {
        let a = reflection_temporal_alpha(0.1);
        // The mean of 25 rays with sigma 1 is known to about 0.2: a history 0.1 away is
        // noise, one 0.8 away is inside the clamp box (1.4 sigma) but clearly outdated.
        assert!(close(change_alpha(a, 1.1, 1.0, 1.0, 25.0), a, 1e-6));
        assert!(close(
            change_alpha(a, 1.8, 1.0, 1.0, 25.0),
            CHANGE_ALPHA,
            1e-6
        ));
        // It never lengthens a history that is short for another reason.
        assert_eq!(change_alpha(0.5, 9.0, 1.0, 1.0, 25.0), 0.5);
    }

    #[test]
    fn temporal_alpha_one_keeps_no_reflection_history() {
        // temporal_alpha = 1 means "no history" (docs/learn/14). A glossy reflection sliding
        // at full parallax aims for alpha 0.5, which must not bring half of the history back.
        let long = reflection_temporal_alpha(1.0);
        for roughness in [0.02, 0.25, 0.4] {
            let alpha = specular_alpha(roughness, 99.0, SPECULAR_PARALLAX_PX, 30.0, long);
            assert_eq!(alpha, 1.0);
            // The "did the light change" rule (alpha 0.3) must not lower it either.
            assert_eq!(change_alpha(alpha, 9.0, 1.0, 1.0, 25.0), 1.0);
        }
        // The shader once lost this lower bound while this copy still had it.
        let glsl = include_str!("../../../../shaders/denoise_temporal.comp");
        assert!(glsl.contains("max(mix(alpha_long, SPECULAR_GLOSSY_ALPHA, glossy), alpha_long)"));
    }

    #[test]
    fn reflection_history_constants_match_the_shaders() {
        let temporal = include_str!("../../../../shaders/denoise_temporal.comp");
        let common = include_str!("../../../../shaders/denoise_common.glsl");
        for (glsl, name, value) in [
            (common, "REFLECTION_ALPHA_SCALE", REFLECTION_ALPHA_SCALE),
            (temporal, "BLURRY_REFLECTION_PX", BLURRY_REFLECTION_PX),
            (temporal, "HISTORY_BLUR_FRACTION", HISTORY_BLUR_FRACTION),
            (temporal, "HISTORY_BLUR_MAX_RADIUS", HISTORY_BLUR_MAX_RADIUS),
            (temporal, "FIREFLY_SIGMA", FIREFLY_SIGMA),
            (temporal, "CHANGE_ERRORS_MIN", CHANGE_ERRORS_MIN),
            (temporal, "CHANGE_ERRORS_MAX", CHANGE_ERRORS_MAX),
            (temporal, "CHANGE_ALPHA", CHANGE_ALPHA),
        ] {
            assert!(
                glsl.contains(&format!("const float {name} = {value:?};")),
                "{name}"
            );
        }
    }

    #[test]
    fn reflection_parallax_is_zero_unless_the_camera_slides() {
        let size = Vec2::new(1280.0, 720.0);
        let look = |position: Vec3, yaw: f32| Transform {
            translation: position,
            rotation: Quat::from_rotation_y(yaw) * Quat::from_rotation_x(-0.2),
            ..Transform::IDENTITY
        };
        // A point on a pillar 3 m ahead, reflecting something 4 m behind it.
        let camera = Vec3::new(0.0, 1.7, 0.0);
        let surface = Vec3::new(0.2, 1.2, -3.0);
        let vp = |t: &Transform| view_projection(t, 1.2, size.x / size.y);
        let parallax =
            |prev: &Transform| reflection_parallax(vp(prev), camera, surface, 4.0, size).unwrap();
        // Still camera: no parallax.
        assert!(parallax(&look(camera, 0.1)) < 1e-3);
        // Turned since last frame (same position): the view ray turned as a whole, the
        // surface and its virtual point stay on one ray. Still no parallax.
        assert!(parallax(&look(camera, 0.15)) < 1e-2);
        // Slid 5 cm sideways: the reflection slides over the surface by several pixels.
        let slid = parallax(&look(camera - Vec3::new(0.05, 0.0, 0.0), 0.1));
        assert!(slid > SPECULAR_PARALLAX_PX, "{slid}");
        // A farther reflected object slides more (no traced hit = far away, like the sky).
        let far = reflection_parallax(
            vp(&look(camera - Vec3::new(0.05, 0.0, 0.0), 0.1)),
            camera,
            surface,
            0.0,
            size,
        )
        .unwrap();
        assert!(far > slid, "{far} vs {slid}");
    }

    #[test]
    fn specular_virtual_weight_follows_roughness() {
        assert_eq!(specular_virtual_weight(0.0), 1.0);
        assert_eq!(specular_virtual_weight(1.0), 0.0);
        assert!(specular_virtual_weight(0.3) > specular_virtual_weight(0.4));
    }

    /// 1080p at 80 degrees vertical FOV: radians per pixel.
    const PIXEL_ANGLE: f32 = 1.396 / 1080.0;

    #[test]
    fn reflection_blur_follows_roughness_and_hit_distance() {
        // Mirrors: sub-pixel. The pillars (0.25) reflecting the far wall: tens of pixels.
        assert!(reflection_blur_px(0.03, 3.5, 10.0, 0.0, PIXEL_ANGLE) < 2.0);
        let pillar = reflection_blur_px(0.25, 3.5, 10.0, 0.0, PIXEL_ANGLE);
        assert!((40.0..200.0).contains(&pillar), "{pillar}");
        // Contact (short hit) is sharp, the sky blurriest; rougher is blurrier.
        assert!(reflection_blur_px(0.25, 3.5, 0.02, 0.0, PIXEL_ANGLE) < 1.0);
        assert!(reflection_blur_px(0.25, 3.5, 1000.0, 0.0, PIXEL_ANGLE) > pillar);
        assert!(reflection_blur_px(0.4, 3.5, 10.0, 0.0, PIXEL_ANGLE) > pillar);
        // Curvature limits it: a sphere ~30 px in radius (normal turns 1/30 rad per
        // pixel) shows the far wall's reflection only lobe / (2/30) ~ 3 px wide.
        let sphere = reflection_blur_px(0.25, 3.5, 10.0, 1.0 / 30.0, PIXEL_ANGLE);
        assert!((2.0..5.0).contains(&sphere), "{sphere}");
        assert!(reuse_radius(0.25, 3.5, 10.0, 1.0 / 30.0, PIXEL_ANGLE) < 3.0);
        // The lobe angle: ~0.22 rad at 0.25, monotonic.
        assert!(close(specular_lobe_angle(0.25), 0.215, 0.005));
        assert!(specular_lobe_angle(0.1) < specular_lobe_angle(0.2));
    }

    #[test]
    fn parallax_threshold_keeps_blurry_reflections_history() {
        // A mirror goes stale after 2 px of sliding, the pillar only after tens.
        assert_eq!(
            specular_parallax_threshold(0.02, 3.5, 10.0, 0.0, PIXEL_ANGLE),
            SPECULAR_PARALLAX_PX
        );
        let pillar = specular_parallax_threshold(0.25, 3.5, 10.0, 0.0, PIXEL_ANGLE);
        assert!(pillar > 10.0, "{pillar}");
        // Strafing at 5 m/s past the pillar slides its reflection ~5 px per frame: the
        // pillar keeps most of its history, a mirror gets the short one.
        let pillar_alpha = specular_alpha(0.25, 5.0, pillar, 30.0, 0.1);
        assert!(pillar_alpha < 0.25, "{pillar_alpha}");
        assert_eq!(
            specular_alpha(0.02, 5.0, SPECULAR_PARALLAX_PX, 30.0, 0.1),
            SPECULAR_GLOSSY_ALPHA
        );
    }

    #[test]
    fn ratio_estimator_weights() {
        let n = Vec3::Y;
        let v = Vec3::new(0.3, 0.8, 0.0).normalize();
        let alpha = 0.25f32 * 0.25;
        let mirror = (-v).reflect(n);
        // Own sample: f cos / pdf = G2 / G1, a little below 1.
        let pdf = reflection_pdf(n, v, mirror, alpha);
        let w_self = reuse_weight(n, v, alpha, mirror, pdf);
        assert!(w_self > 0.7 && w_self <= 1.0 + 1e-4, "{w_self}");
        // A neighbor on the same plane, same view, same ray: the same weight.
        assert!(close(reuse_weight(n, v, alpha, mirror, pdf), w_self, 1e-6));
        // A direction far outside our lobe: (almost) no weight, however it was sampled.
        let off = Vec3::new(0.6, 0.8, 0.0).normalize();
        assert!(reuse_weight(n, v, alpha, off, pdf) < 1e-3);
        // Below our surface: zero. No pdf: zero.
        assert_eq!(reuse_weight(n, v, alpha, -Vec3::Y, pdf), 0.0);
        assert_eq!(reuse_weight(n, v, alpha, mirror, 0.0), 0.0);
        // Capped: a direction the neighbor almost never picks.
        assert!(reuse_weight(n, v, alpha, mirror, 1e-9) <= REUSE_MAX_WEIGHT);
        // The estimate stays inside the samples' range and is exact for constant light.
        let l = Vec3::splat(2.0);
        assert_eq!(ratio_estimate(&[(0.3, l), (3.0, l), (1.0, l)]), l);
        let mixed = ratio_estimate(&[(1.0, Vec3::ZERO), (3.0, Vec3::ONE)]);
        assert!(close(mixed.x, 0.75, 1e-6));
        assert_eq!(ratio_estimate(&[]), Vec3::ZERO);
    }

    #[test]
    fn ratio_estimator_resolves_our_lobe_from_a_neighbors_rays() {
        // Rays sampled from a *neighbor's* lobe (tilted normal, other view direction),
        // re-weighted with our BRDF, must estimate *our* lobe average of the incoming
        // light, like rays sampled from our own lobe do (up to the capped weights).
        let alpha = 0.3f32 * 0.3;
        let n = Vec3::Y;
        let v = Vec3::new(0.4, 0.9, 0.1).normalize();
        let n_q = Vec3::new(0.08, 1.0, 0.0).normalize();
        let v_q = Vec3::new(0.35, 0.9, 0.15).normalize();
        // A light field that varies across the lobe: brighter toward +x.
        let light = |l: Vec3| Vec3::splat(1.0 + 2.0 * l.x.max(0.0));
        let frame = |n: Vec3| {
            let t = n.cross(Vec3::Z).normalize();
            (t, n.cross(t))
        };
        // Low-discrepancy sample points (R2 sequence).
        let u = |i: u32| {
            Vec2::new(
                (0.5 + i as f32 * 0.754_877_7).fract(),
                (0.5 + i as f32 * 0.569_840_3).fract(),
            )
        };
        let draw = |n: Vec3, v: Vec3, i: u32| {
            let (t, b) = frame(n);
            let ve = Vec3::new(v.dot(t), v.dot(b), v.dot(n));
            let h = crate::pbr::sample_ggx_vndf(ve, alpha, u(i));
            let h = t * h.x + b * h.y + n * h.z;
            (-v).reflect(h)
        };
        let count = 20_000;
        // Reference: our own lobe, own pdf.
        let own: Vec<(f32, Vec3)> = (0..count)
            .map(|i| draw(n, v, i))
            .map(|l| {
                (
                    reuse_weight(n, v, alpha, l, reflection_pdf(n, v, l, alpha)),
                    light(l),
                )
            })
            .collect();
        // Borrowed: the neighbor's lobe, its pdf, our BRDF.
        let borrowed: Vec<(f32, Vec3)> = (0..count)
            .map(|i| draw(n_q, v_q, i))
            .map(|l| {
                let pdf = reflection_pdf(n_q, v_q, l, alpha);
                (reuse_weight(n, v, alpha, l, pdf), light(l))
            })
            .collect();
        let a = ratio_estimate(&own).x;
        let b = ratio_estimate(&borrowed).x;
        assert!(close(a, b, 0.03 * a), "own lobe {a} vs borrowed {b}");
        // Without the re-weighting (plain average of the neighbor's rays) it is off.
        let plain = borrowed.iter().map(|s| s.1.x).sum::<f32>() / count as f32;
        assert!(
            (plain - a).abs() > (b - a).abs(),
            "plain {plain}, ratio {b}, own {a}"
        );
    }

    #[test]
    fn hit_distance_average_is_not_swamped_by_the_sky() {
        // A wall 5 m behind the mirror and the sky: the plain average would say ~500 m.
        let t = average_hit_distance(3.0, &[(1.0, 5.0), (1.0, 1000.0)]);
        assert!(t > 5.0 && t < 50.0, "{t}");
        assert!(close(average_hit_distance(3.0, &[(2.0, 4.0)]), 4.0, 1e-3));
    }

    #[test]
    fn reuse_radius_follows_the_blur() {
        assert!(reuse_radius(0.03, 3.5, 10.0, 0.0, PIXEL_ANGLE) < 1.0); // mirror: no reuse
        let pillar = reuse_radius(0.25, 3.5, 10.0, 0.0, PIXEL_ANGLE);
        assert!(pillar > 8.0 && pillar <= REUSE_MAX_RADIUS, "{pillar}");
        // A contact hit still reuses (minimum hit fraction), capped for very rough ones.
        assert!(reuse_radius(0.25, 3.5, 0.01, 0.0, PIXEL_ANGLE) > 4.0);
        assert_eq!(
            reuse_radius(0.6, 3.5, 1000.0, 0.0, PIXEL_ANGLE),
            REUSE_MAX_RADIUS
        );
    }

    #[test]
    fn specular_filter_radius_follows_blur_and_history() {
        // Mirrors stay sharp; a contact reflection on a rough-ish surface gets only the
        // floor (the old fixed 5x5).
        assert!(specular_filter_radius(0.03, 3.5, 10.0, 0.0, 10.0, PIXEL_ANGLE) < 1.0);
        assert_eq!(
            specular_filter_radius(0.25, 3.5, 0.05, 0.0, 10.0, PIXEL_ANGLE),
            specular_filter_floor(0.25)
        );
        // A small sphere (normal turns 0.03 rad per pixel) reflecting the far wall: its
        // reflection is a few pixels wide, not the flat mirror's ~100, so the filter
        // stays at the floor instead of blurring it flat.
        assert_eq!(
            specular_filter_radius(0.25, 3.5, 10.0, 0.03, 10.0, PIXEL_ANGLE),
            specular_filter_floor(0.25)
        );
        // The pillar: wide, wider (up to the cap) while the history is short.
        let long = specular_filter_radius(0.25, 3.5, 0.5, 0.0, 10.0, PIXEL_ANGLE);
        let short = specular_filter_radius(0.25, 3.5, 0.5, 0.0, 1.0, PIXEL_ANGLE);
        assert!(long >= 2.0 && short > long, "{long} {short}");
        // History fix: a far, blurry reflection with a fresh history may use up to twice
        // the radius (and twice the taps); with a long history the old cap holds.
        let fresh = specular_filter_radius(0.5, 3.5, 1000.0, 0.0, 1.0, PIXEL_ANGLE);
        assert!(
            fresh > FILTER_MAX_RADIUS && fresh <= FILTER_SHORT_MAX_RADIUS,
            "{fresh}"
        );
        assert!(
            specular_filter_radius(0.5, 3.5, 1000.0, 0.0, 10.0, PIXEL_ANGLE) <= FILTER_MAX_RADIUS
        );
        assert_eq!(specular_filter_taps(1.0), 2 * FILTER_TAPS);
        assert_eq!(specular_filter_taps(10.0), FILTER_TAPS);
    }

    #[test]
    fn specular_filter_weights_are_sane() {
        let n = Vec3::Y;
        let w = |o, n_q, z_q, r_q| specular_filter_weight(o, 4.0, n, n_q, 5.0, z_q, 0.01, 0.5, r_q);
        // The center has weight 1; weights fall off with distance.
        assert!(close(w([0, 0], n, 5.0, 0.5), 1.0, 1e-6));
        assert!(w([1, 0], n, 5.0, 0.5) > w([2, 0], n, 5.0, 0.5));
        assert!(w([2, 2], n, 5.0, 0.5) > 0.0);
        // Another surface (normal, depth), the sky, or another roughness: rejected.
        assert!(w([1, 0], Vec3::X, 5.0, 0.5) < 1e-3);
        assert!(w([1, 0], n, 6.0, 0.5) < 1e-3);
        assert_eq!(w([1, 0], n, 0.0, 0.5), 0.0);
        assert!(w([1, 0], n, 5.0, 0.0) < 0.01);
    }
}
