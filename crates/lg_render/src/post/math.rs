//! CPU copies of the post-processing math (the GLSL lives in `shaders/post_*.comp` and
//! `shaders/post_common.glsl`). Like `denoise/math.rs`, most of this is not called by the
//! renderer at run time: it exists so the formulas can be unit tested. Keep the two in
//! sync (same names, same constants; `shader_constants_match` checks the constants).
//!
//! See `docs/learn/15-anti-aliasing-and-upscaling.md` for the why behind each function.

use lg_math::{Mat4, Vec2, Vec3};

// ---- Render resolution ----------------------------------------------------------------

/// Smallest render scale: below half resolution in each axis (a quarter of the pixels)
/// there is too little information left for any upscaler to look sharp.
pub const MIN_RENDER_SCALE: f32 = 0.5;
/// Largest render scale: native resolution (no upscaling).
pub const MAX_RENDER_SCALE: f32 = 1.0;

/// `scale` clamped into `MIN_RENDER_SCALE..=MAX_RENDER_SCALE` (NaN -> native).
#[must_use]
pub fn sanitize_render_scale(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.clamp(MIN_RENDER_SCALE, MAX_RENDER_SCALE)
    } else {
        MAX_RENDER_SCALE
    }
}

/// The size the scene is ray traced (and denoised) at for an `output` rectangle (the
/// window, or the editor's viewport) and a render `scale`.
///
/// Each side is rounded to the nearest pixel and is at least 1, at most the output side;
/// at scale 1 it is exactly the output size. The two sides are rounded independently, so
/// a render pixel can be a hair non-square (1001 x 563 at 0.67 -> 671 x 377: aspect
/// 1.7798 vs 1.7780). That is harmless because the camera's aspect ratio always comes
/// from the *output* rectangle (see `Renderer::render_frame`): the image is never
/// stretched, a render pixel just covers 1.4925 x 1.4934 output pixels.
#[must_use]
pub fn render_extent(output: (u32, u32), scale: f32) -> (u32, u32) {
    let scale = sanitize_render_scale(scale);
    let side = |o: u32| -> u32 {
        if scale >= MAX_RENDER_SCALE {
            return o.max(1);
        }
        ((o as f32 * scale).round() as u32).clamp(1, o.max(1))
    };
    (side(output.0), side(output.1))
}

// ---- Sub-pixel jitter -----------------------------------------------------------------

/// The `index`-th element (1-based is customary: index 0 gives 0) of the Halton sequence
/// in `base`: the digits of `index` in `base`, mirrored around the radix point
/// ("radical inverse"). Base 2: 1/2, 1/4, 3/4, 1/8, 5/8, 3/8, 7/8, ...
///
/// Why Halton: consecutive values fill `[0, 1)` evenly (a *low-discrepancy* sequence), so
/// after any few frames the jittered samples already cover the pixel well, unlike random
/// offsets, which clump. Bases 2 and 3 (coprime) for x and y give a well-spread 2D set.
#[must_use]
pub fn halton(mut index: u32, base: u32) -> f32 {
    let base = base.max(2);
    let mut result = 0.0f64;
    let mut fraction = 1.0f64;
    while index > 0 {
        fraction /= f64::from(base);
        result += fraction * f64::from(index % base);
        index /= base;
    }
    result as f32
}

/// How many different jitter positions the TAA cycles through, for `render` -> `output`
/// pixel rows. At native resolution 8 positions (a common choice: enough to cover a
/// pixel, short enough that the cycle does not show as slow crawling). When upscaling,
/// each *output* pixel only gets a sample from every (output/render)² frames on
/// average, so the cycle grows with the square of the ratio (the rule AMD recommends
/// for FSR 2), capped at 32: 8 at 1.0, 18 at 0.67, 32 at 0.5.
#[must_use]
pub fn jitter_phase_count(render_height: u32, output_height: u32) -> u32 {
    let ratio = output_height.max(1) as f32 / render_height.max(1) as f32;
    ((8.0 * ratio * ratio).ceil() as u32).clamp(8, 32)
}

/// The sub-pixel offset of frame `frame` (in render pixels, each axis in `[-0.5, 0.5)`):
/// Halton(2, 3), elements 1..=`phases`, repeating. The primary ray of render pixel `p`
/// goes through `p + 0.5 + offset` instead of the pixel center.
#[must_use]
pub fn jitter_offset(frame: u32, phases: u32) -> Vec2 {
    let i = frame % phases.max(1) + 1;
    Vec2::new(halton(i, 2) - 0.5, halton(i, 3) - 0.5)
}

/// `proj` shifted so that pixel *centers* of the jittered image sit at `p + 0.5 + jitter`
/// of the unjittered one (jitter in pixels of a `size`-pixel image).
///
/// How: a translation of clip space by `t` moves NDC by `t` (clip x' = x + t·w, divided
/// by w). One pixel is `2 / size` in NDC (NDC spans -1..1). A *sample* that moves by
/// `+jitter` pixels means the *image* moves by `-jitter`: whatever was at unjittered
/// screen position `s` is now drawn at `s - jitter`. Vulkan's NDC y points down like
/// pixel rows, so both axes use the same sign.
///
/// Only x and y change: depth and clip w (= the linear view depth the motion vectors and
/// the denoiser store) are the same with or without jitter.
#[must_use]
pub fn jittered_projection(proj: Mat4, jitter_px: Vec2, size: Vec2) -> Mat4 {
    let t = -2.0 * jitter_px / size.max(Vec2::ONE);
    Mat4::from_translation(Vec3::new(t.x, t.y, 0.0)) * proj
}

/// Extra texture LOD bias with TAA, on top of the resolution term of
/// [`texture_lod_bias`]: the TAA averages samples spread over the whole pixel, which
/// filters textures a second time (after the mip map's own filtering), so TAA'd textures
/// look softer than one sample per pixel. A negative bias picks a sharper mip; the
/// temporal accumulation absorbs the extra aliasing that would otherwise cause.
pub const TAA_EXTRA_LOD_BIAS: f32 = -1.0;

/// Texture mip bias for the trace pass. With TAA: `log2(render / output)` (textures as
/// detailed as the *output* resolution needs, since the upscaler reconstructs it) plus
/// [`TAA_EXTRA_LOD_BIAS`] (the rule AMD documents for FSR 2; DLSS's is the same idea).
/// Without TAA, 0: a single-frame image has no way to resolve the extra texture
/// aliasing a negative bias brings, so it would shimmer.
#[must_use]
pub fn texture_lod_bias(temporal: bool, render_height: u32, output_height: u32) -> f32 {
    if !temporal {
        return 0.0;
    }
    let ratio = render_height.max(1) as f32 / output_height.max(1) as f32;
    ratio.log2() + TAA_EXTRA_LOD_BIAS
}

// ---- Color spaces ----------------------------------------------------------------------

/// RGB -> YCoCg (luma, orange chroma, green chroma). Why: TAA's neighborhood box is an
/// axis-aligned box. In RGB the colors of a neighborhood lie along a diagonal (brightness
/// changes all three channels together), so an RGB box is loose and lets wrong history
/// through. YCoCg puts brightness on one axis and color on the other two, so the box hugs
/// the neighborhood tightly (Karis 2014). It is also exact and cheap to invert (only
/// adds and shifts), unlike YCbCr's irrational coefficients.
#[must_use]
pub fn rgb_to_ycocg(c: Vec3) -> Vec3 {
    Vec3::new(
        0.25 * c.x + 0.5 * c.y + 0.25 * c.z,
        0.5 * c.x - 0.5 * c.z,
        -0.25 * c.x + 0.5 * c.y - 0.25 * c.z,
    )
}

/// Inverse of [`rgb_to_ycocg`].
#[must_use]
pub fn ycocg_to_rgb(c: Vec3) -> Vec3 {
    let tmp = c.x - c.z;
    Vec3::new(tmp + c.y, c.x + c.z, tmp - c.y)
}

/// Rec. 709 luminance of linear RGB.
#[must_use]
pub fn luminance(c: Vec3) -> f32 {
    c.dot(Vec3::new(0.2126, 0.7152, 0.0722))
}

/// Luma for edge detection (FXAA, SMAA): the square root of the linear luminance, a cheap
/// stand-in for gamma encoding. Edge detectors compare *perceived* contrast: in linear
/// light a 0.01 -> 0.02 step in a dark corner is a "small" difference although the eye
/// sees it as large, and both algorithms' thresholds were tuned on gamma-encoded images.
#[must_use]
pub fn perceptual_luma(c: Vec3) -> f32 {
    luminance(c).max(0.0).sqrt()
}

// ---- TAA ---------------------------------------------------------------------------------

/// Variance clipping box half-width in standard deviations (Salvi 2016 suggests 1..1.25).
/// Smaller rejects more stale history (less ghosting) but also more *good* history on
/// sub-pixel detail (more flicker). Measured (docs/learn/15, "Why TAA looks soft"): at
/// 1.0 the box clips the *true* value of thin texture detail (a dark mortar line among
/// bright bricks lies outside mean ± 1σ of its own neighborhood), pulling it toward the
/// local mean every frame, a small extra blur. 1.25 keeps more of it.
pub const TAA_CLIP_GAMMA: f32 = 1.25;
/// Smallest size of the clip box in color (Co, Cg), as a share of its size in brightness
/// ([`clip_to_box`]; docs/learn/15, "Neighborhood clamping"). Larger keeps edges next to very
/// bright surfaces calmer, but lets a faintly colored ghost live longer.
pub const TAA_CHROMA_FLOOR: f32 = 0.05;
/// Weight of the current frame for a still pixel (1/alpha ~ the frames averaged).
pub const TAA_ALPHA_STILL: f32 = 0.1;
/// Weight of the current frame for a fast-moving pixel: every reprojection resamples the
/// history (a little blur each time), so moving pixels keep less of it.
pub const TAA_ALPHA_MOVING: f32 = 0.2;
/// Speed (output pixels per frame) at which [`TAA_ALPHA_MOVING`] is reached.
pub const TAA_SPEED_FOR_MOVING: f32 = 8.0;
/// Exponent factor of the wide filter (a Gaussian fit of a Blackman-Harris window, as in
/// Unreal Engine 4's TAA): `exp(-2.29 d²)`. Used for the confidence (`d` in output
/// pixels) and for the spatial reconstruction of pixels without history (`d` in render
/// pixels).
pub const TAA_FILTER_SHARPNESS: f32 = 2.29;
/// Exponent factor of the narrow filter that weighs this frame's samples for the color
/// accumulated into the history: `exp(-9 d²)` (σ ≈ 0.24 output pixels). Narrow on
/// purpose: the history should average *point* samples taken inside the pixel (that is
/// supersampling); the wide filter here made the converged image visibly blurry.
pub const TAA_COLOR_SHARPNESS: f32 = 9.0;

/// [`TAA_COLOR_SHARPNESS`] at native resolution (render = output): `exp(-40 d²)`
/// (σ ≈ 0.11 px), practically "the one sample nearest to the pixel center" (a delta).
/// At native every output pixel has its own render pixel, so there is nothing to
/// interpolate: any neighbor weight only smears this frame's sample into the pixel
/// next to it, which the history then keeps (measured: one frame of native TAA had
/// ~45% less high-frequency energy than the frame without the neighbor weights).
pub const TAA_COLOR_SHARPNESS_NATIVE: f32 = 40.0;

/// Color-kernel exponent factor for `render_per_output` render pixels per output pixel
/// (1 = native, 0.5 = half resolution): the delta-like native kernel at 1, the wider
/// one as soon as the TAA upscales (then samples are sparse and the kernel must reach
/// the neighbors to fill the gaps), blended in between so the look does not jump.
#[must_use]
pub fn color_sharpness(render_per_output: f32) -> f32 {
    let t = ((render_per_output - 0.8) / 0.2).clamp(0.0, 1.0);
    TAA_COLOR_SHARPNESS + (TAA_COLOR_SHARPNESS_NATIVE - TAA_COLOR_SHARPNESS) * t
}

/// Weight of a sample `d` output pixels from the output pixel's center in the wide
/// filter: 1 at the center, ~0.32 half a diagonal away. The largest one over the 3x3
/// samples is the frame's *confidence* for that pixel ([`taa_alpha`]).
#[must_use]
pub fn reconstruction_weight(d: Vec2) -> f32 {
    (-TAA_FILTER_SHARPNESS * d.length_squared()).exp()
}

/// Weight of a sample in the color accumulated into the history (narrow filter).
#[must_use]
pub fn color_weight(d: Vec2) -> f32 {
    (-TAA_COLOR_SHARPNESS * d.length_squared()).exp()
}

/// The axis-aligned box a neighborhood's history may lie in: mean ± gamma · standard
/// deviation per YCoCg channel, intersected with the neighborhood's min/max box.
/// Returns `(min, max)`.
#[must_use]
pub fn variance_box(samples: &[Vec3], gamma: f32) -> (Vec3, Vec3) {
    let n = samples.len().max(1) as f32;
    let mut m1 = Vec3::ZERO;
    let mut m2 = Vec3::ZERO;
    let mut lo = Vec3::splat(f32::INFINITY);
    let mut hi = Vec3::splat(f32::NEG_INFINITY);
    for &s in samples {
        m1 += s;
        m2 += s * s;
        lo = lo.min(s);
        hi = hi.max(s);
    }
    let mean = m1 / n;
    let sigma = (m2 / n - mean * mean).max(Vec3::ZERO).sqrt();
    let vmin = (mean - gamma * sigma).max(lo);
    let vmax = (mean + gamma * sigma).min(hi);
    (vmin, vmax)
}

/// Move `history` toward the center of the box `(lo, hi)` until it is inside
/// ("clipping", Playdead's INSIDE TAA; Salvi 2016). Clamping each channel separately
/// would also put it in the box, but can produce a color that was in *neither* the
/// history nor the neighborhood (each channel snapped on its own); clipping walks along
/// the line between the history and the box center, so the result stays a blend of the
/// two.
///
/// In `YCoCg`; the box counts as at least [`TAA_CHROMA_FLOOR`] times as wide in color as in
/// brightness, so that color noise cannot drag the brightness along the line.
#[must_use]
pub fn clip_to_box(history: Vec3, lo: Vec3, hi: Vec3) -> Vec3 {
    let center = 0.5 * (hi + lo);
    let mut extent = 0.5 * (hi - lo) + Vec3::splat(1e-5);
    let floor = TAA_CHROMA_FLOOR * extent.x;
    extent = extent.max(Vec3::new(0.0, floor, floor));
    let v = history - center;
    let units = (v / extent).abs();
    let m = units.x.max(units.y).max(units.z);
    if m > 1.0 { center + v / m } else { history }
}

/// Weight of the current frame in the TAA blend.
///
/// - `speed`: the pixel's motion in output pixels per frame. Fast motion -> more of the
///   current frame (less resampling blur, less ghosting).
/// - `confidence`: how close this frame's nearest jittered sample came to the output
///   pixel's center (the largest [`reconstruction_weight`], 0..1). When upscaling, an
///   output pixel that no sample came near this frame keeps its history; one that got a
///   sample right at its center takes the full weight. That is the "jitter-aware sample
///   weighting" of TAAU, and why detail converges *above* the render resolution.
#[must_use]
pub fn taa_alpha(speed: f32, confidence: f32) -> f32 {
    let t = (speed / TAA_SPEED_FOR_MOVING).clamp(0.0, 1.0);
    let base = TAA_ALPHA_STILL + (TAA_ALPHA_MOVING - TAA_ALPHA_STILL) * t;
    base * confidence.clamp(0.0, 1.0)
}

// ---- Resampling ----------------------------------------------------------------------------

/// Catmull-Rom cubic weights of the four texels around a sample that lies fraction `t`
/// (0..1) of the way from texel 1 to texel 2. Sum to 1; 0/1/0/0 at `t = 0` (so it passes
/// through the texel values: no blur at whole-texel positions, unlike bilinear's
/// averaging between frames). The negative outer lobes are what keep it sharp.
///
/// The shader evaluates the 4x4 taps with 9 bilinear fetches (`sample_catmull_rom` in
/// `post_common.glsl`): texels 1 and 2 have weights of the same sign, so one bilinear
/// fetch at `1 + w2 / (w1 + w2)` returns `(w1 v1 + w2 v2) / (w1 + w2)`.
#[must_use]
pub fn catmull_rom_weights(t: f32) -> [f32; 4] {
    [
        t * (-0.5 + t * (1.0 - 0.5 * t)),
        1.0 + t * t * (-2.5 + 1.5 * t),
        t * (0.5 + t * (2.0 - 1.5 * t)),
        t * t * (-0.5 + 0.5 * t),
    ]
}

// ---- Sharpening (CAS) ------------------------------------------------------------------------

/// The CAS kernel's negative lobe for a user `sharpness` in `0..=1` (AMD FidelityFX CAS):
/// `-1 / lerp(8, 5, sharpness)`, i.e. -0.125 (gentle) .. -0.2 (strong).
#[must_use]
pub fn cas_peak(sharpness: f32) -> f32 {
    -1.0 / (8.0 + (5.0 - 8.0) * sharpness.clamp(0.0, 1.0))
}

/// Contrast Adaptive Sharpening of one channel (AMD FidelityFX CAS, implemented from the
/// published algorithm): `n` is the 3x3 neighborhood, row by row (`n[4]` = the pixel).
///
/// A plain sharpen (center minus neighbors) amplifies everything, so already-sharp
/// high-contrast edges ring and clip. CAS scales the sharpening per pixel by how much
/// "headroom" the neighborhood has: `amp = sqrt(min(min, 1 - max) / max)` (with min/max
/// over the cross and the full 3x3, which doubles them). Flat or low-contrast areas get
/// the full amount, edges that already span 0..1 almost none.
#[must_use]
pub fn cas_channel(n: [f32; 9], sharpness: f32) -> f32 {
    let cross = [n[1], n[3], n[4], n[5], n[7]];
    let corners = [n[0], n[2], n[6], n[8]];
    let mn_cross = cross.iter().copied().fold(f32::INFINITY, f32::min);
    let mx_cross = cross.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mn = mn_cross + corners.iter().copied().fold(mn_cross, f32::min);
    let mx = mx_cross + corners.iter().copied().fold(mx_cross, f32::max);
    let amp = ((mn.min(2.0 - mx)) / mx.max(1e-5)).clamp(0.0, 1.0).sqrt();
    let w = amp * cas_peak(sharpness);
    ((n[1] + n[3] + n[5] + n[7]) * w + n[4]) / (1.0 + 4.0 * w)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() <= eps
    }

    #[test]
    fn halton_sequence() {
        let base2: Vec<f32> = (1..=8).map(|i| halton(i, 2)).collect();
        assert_eq!(base2, [0.5, 0.25, 0.75, 0.125, 0.625, 0.375, 0.875, 0.0625]);
        let base3: Vec<f32> = (1..=4).map(|i| halton(i, 3)).collect();
        for (a, b) in base3
            .iter()
            .zip([1.0 / 3.0, 2.0 / 3.0, 1.0 / 9.0, 4.0 / 9.0])
        {
            assert!(close(*a, b, 1e-6), "{base3:?}");
        }
        assert_eq!(halton(0, 2), 0.0);
        // Low discrepancy: the first 16 base-2 values put exactly 2 in each 1/8 interval.
        let mut bins = [0; 8];
        for i in 1..=16 {
            bins[(halton(i, 2) * 8.0) as usize] += 1;
        }
        assert_eq!(bins, [2; 8]);
    }

    #[test]
    fn jitter_offsets_cycle_and_stay_inside_the_pixel() {
        for phases in [8, 18, 32] {
            let mut mean = Vec2::ZERO;
            for f in 0..phases {
                let j = jitter_offset(f, phases);
                assert!(j.x >= -0.5 && j.x < 0.5 && j.y >= -0.5 && j.y < 0.5, "{j}");
                assert_eq!(j, jitter_offset(f + phases, phases), "repeats");
                mean += j;
            }
            // Evenly spread around the pixel center: the average offset is small.
            mean /= phases as f32;
            assert!(mean.length() < 0.1, "phases {phases}: mean {mean}");
        }
        // Consecutive frames differ.
        assert_ne!(jitter_offset(0, 8), jitter_offset(1, 8));
        assert_eq!(jitter_phase_count(1080, 1080), 8);
        assert_eq!(jitter_phase_count(723, 1080), 18);
        assert_eq!(jitter_phase_count(540, 1080), 32);
        assert_eq!(jitter_phase_count(0, 0), 8, "degenerate sizes do not panic");
    }

    #[test]
    fn jittered_projection_moves_samples_by_the_jitter() {
        use crate::denoise::math::{pixel_ray, project_to_pixel, projection};
        let size = Vec2::new(1280.0, 720.0);
        let proj = projection(70f32.to_radians(), size.x / size.y);
        let jitter = Vec2::new(0.3, -0.2);
        let jittered = jittered_projection(proj, jitter, size);
        // A ray through the *center* of pixel (100, 200) of the jittered image...
        let inv_view = Mat4::IDENTITY;
        let dir = pixel_ray(inv_view, jittered.inverse(), Vec2::new(100.0, 200.0), size);
        let point = dir * 7.0; // ...hits something 7 m along it.
        // In the unjittered image that point sits at the pixel center + jitter.
        let (unjittered_px, depth) = project_to_pixel(proj, point, size).unwrap();
        assert!(
            unjittered_px.abs_diff_eq(Vec2::new(100.5, 200.5) + jitter, 1e-3),
            "{unjittered_px}"
        );
        // In the jittered image it is exactly the pixel center again.
        let (jittered_px, jittered_depth) = project_to_pixel(jittered, point, size).unwrap();
        assert!(jittered_px.abs_diff_eq(Vec2::new(100.5, 200.5), 1e-3));
        // Depth (clip w) does not change: the denoiser's depth tests are unaffected.
        assert!(close(depth, jittered_depth, 1e-5));
        // Zero jitter = the plain projection.
        assert_eq!(jittered_projection(proj, Vec2::ZERO, size), proj);
    }

    #[test]
    fn texture_lod_bias_follows_the_resolution_ratio() {
        assert_eq!(texture_lod_bias(false, 540, 1080), 0.0);
        assert_eq!(texture_lod_bias(true, 1080, 1080), TAA_EXTRA_LOD_BIAS);
        // Half resolution: one mip sharper again.
        assert!(close(
            texture_lod_bias(true, 540, 1080),
            TAA_EXTRA_LOD_BIAS - 1.0,
            1e-6
        ));
        assert!(texture_lod_bias(true, 723, 1080) < TAA_EXTRA_LOD_BIAS);
    }

    #[test]
    fn ycocg_round_trip() {
        let colors = [
            Vec3::ZERO,
            Vec3::ONE,
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
            Vec3::new(0.0, 0.0, 1.0),
            Vec3::new(0.2, 0.7, 0.4),
            Vec3::new(5.0, 0.01, 2.5),
        ];
        for c in colors {
            let y = rgb_to_ycocg(c);
            assert!(ycocg_to_rgb(y).abs_diff_eq(c, 1e-6), "{c} -> {y}");
        }
        // Grey has no chroma; Y of white is 1.
        assert!(rgb_to_ycocg(Vec3::splat(0.5)).abs_diff_eq(Vec3::new(0.5, 0.0, 0.0), 1e-7));
        assert_eq!(rgb_to_ycocg(Vec3::ONE).x, 1.0);
    }

    #[test]
    fn variance_clip_keeps_good_history_and_pulls_back_bad_history() {
        // A neighborhood of greys between 0.4 and 0.6 (YCoCg: chroma 0).
        let samples: Vec<Vec3> = [0.4, 0.45, 0.5, 0.5, 0.5, 0.5, 0.55, 0.6, 0.5]
            .iter()
            .map(|&v| rgb_to_ycocg(Vec3::splat(v)))
            .collect();
        let (lo, hi) = variance_box(&samples, TAA_CLIP_GAMMA);
        assert!(lo.x > 0.4 && hi.x < 0.6, "tighter than min/max: {lo} {hi}");
        assert!(
            close(0.5 * (lo.x + hi.x), 0.5, 1e-5),
            "centered on the mean"
        );
        // History inside the box: untouched.
        let inside = rgb_to_ycocg(Vec3::splat(0.5));
        assert_eq!(clip_to_box(inside, lo, hi), inside);
        // A stale bright red (ghost of something that moved away): pulled onto the box
        // surface, along the line toward the center (so less red *and* less bright).
        let ghost = rgb_to_ycocg(Vec3::new(1.0, 0.2, 0.2));
        let clipped = clip_to_box(ghost, lo, hi);
        assert!(
            clipped.x <= hi.x + 1e-5 && clipped.x >= lo.x - 1e-5,
            "{clipped}"
        );
        // Greys: the box has no width in color, only the floor.
        let floor = TAA_CHROMA_FLOOR * 0.5 * (hi.x - lo.x);
        assert!(clipped.y.abs() <= floor + 1e-4);
        let center = 0.5 * (lo + hi);
        let along = (clipped - center)
            .normalize()
            .dot((ghost - center).normalize());
        assert!(close(along, 1.0, 1e-4), "on the line history -> center");
        // A flat neighborhood: the box collapses to the color itself.
        let flat = vec![Vec3::new(0.3, 0.1, -0.05); 9];
        let (lo, hi) = variance_box(&flat, TAA_CLIP_GAMMA);
        assert!(clip_to_box(Vec3::ZERO, lo, hi).abs_diff_eq(flat[0], 1e-4));
    }

    #[test]
    fn color_noise_next_to_a_white_face_keeps_the_pixel_dark() {
        // Measured on lights_demo: a dark pillar face (luma 0.04) beside a white-hot one.
        // Huge range in brightness, almost none in color.
        let (lo, hi) = (Vec3::new(0.04, 0.0, 0.0), Vec3::new(0.98, 0.0008, 0.021));
        // The dark pixel's history, its Co off by twice the box: invisible noise. Without
        // the floor it was dragged halfway to the box center (luma 0.27).
        let history = Vec3::new(0.041, 0.0012, 0.01);
        assert_eq!(clip_to_box(history, lo, hi), history);
        // A clearly colored ghost is still pulled in.
        let ghost = Vec3::new(0.3, 0.2, 0.01);
        assert!(clip_to_box(ghost, lo, hi).y < 0.03);
    }

    #[test]
    fn taa_alpha_grows_with_speed_and_confidence() {
        assert!(close(taa_alpha(0.0, 1.0), TAA_ALPHA_STILL, 1e-7));
        assert!(close(taa_alpha(100.0, 1.0), TAA_ALPHA_MOVING, 1e-7));
        assert!(taa_alpha(4.0, 1.0) > taa_alpha(1.0, 1.0));
        assert!(taa_alpha(0.0, 0.3) < taa_alpha(0.0, 0.9));
        assert_eq!(taa_alpha(0.0, 0.0), 0.0);
        // The reconstruction filter: 1 at the center, symmetric, falling off.
        assert_eq!(reconstruction_weight(Vec2::ZERO), 1.0);
        let half_diag = reconstruction_weight(Vec2::splat(0.5));
        assert!(close(half_diag, (-2.29f32 * 0.5).exp(), 1e-6));
        assert_eq!(
            reconstruction_weight(Vec2::new(0.3, -0.1)),
            reconstruction_weight(Vec2::new(-0.3, 0.1))
        );
        // The color filter is much narrower: a neighbor 0.65 px away barely counts
        // against the sample 0.35 px away (no per-frame blur at native resolution).
        let (near, far) = (Vec2::new(0.35, 0.0), Vec2::new(0.65, 0.0));
        assert!(color_weight(far) / color_weight(near) < 0.1);
        assert!(reconstruction_weight(far) / reconstruction_weight(near) > 0.4);
    }

    #[test]
    fn catmull_rom_interpolates_and_reproduces_lines() {
        for i in 0..=10 {
            let t = i as f32 / 10.0;
            let w = catmull_rom_weights(t);
            assert!(close(w.iter().sum::<f32>(), 1.0, 1e-6), "t {t}: {w:?}");
            // Texels at x = -1, 0, 1, 2 with values on a line: the result is on the line.
            let line = |x: f32| 3.0 * x + 1.0;
            let v: f32 = (0..4).map(|k| w[k] * line(k as f32 - 1.0)).sum();
            assert!(close(v, line(t), 1e-5), "t {t}: {v}");
            // The 9-tap trick: texels 1 and 2 have same-signed weights, so one bilinear
            // fetch at offset w2 / (w1 + w2) replaces two point fetches.
            assert!(w[1] >= 0.0 && w[2] >= 0.0);
            let bilinear_at = |f: f32, a: f32, b: f32| a + (b - a) * f;
            let merged = (w[1] + w[2]) * bilinear_at(w[2] / (w[1] + w[2]), 5.0, 9.0);
            assert!(close(merged, w[1] * 5.0 + w[2] * 9.0, 1e-5));
        }
        assert_eq!(catmull_rom_weights(0.0), [0.0, 1.0, 0.0, 0.0]);
    }

    #[test]
    fn cas_sharpens_soft_detail_and_leaves_flat_areas_alone() {
        // Flat: unchanged.
        let flat = [0.5; 9];
        assert!(close(cas_channel(flat, 1.0), 0.5, 1e-6));
        // A soft bump: the center is pushed away from its neighbors.
        let bump = [0.4, 0.4, 0.4, 0.4, 0.5, 0.4, 0.4, 0.4, 0.4];
        let gentle = cas_channel(bump, 0.0);
        let strong = cas_channel(bump, 1.0);
        assert!(gentle > 0.5 && strong > gentle, "{gentle} {strong}");
        // A full-contrast edge (0 next to 1) has no headroom: barely touched, never
        // pushed outside 0..1.
        let edge = [0.0, 1.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0, 1.0];
        let e = cas_channel(edge, 1.0);
        assert!((0.0..=1.0).contains(&e), "{e}");
        assert!(close(cas_peak(0.0), -0.125, 1e-7) && close(cas_peak(1.0), -0.2, 1e-7));
    }

    #[test]
    fn render_extent_rounds_each_side() {
        assert_eq!(render_extent((1920, 1080), 1.0), (1920, 1080));
        assert_eq!(render_extent((1920, 1080), 0.5), (960, 540));
        assert_eq!(render_extent((1920, 1080), 0.67), (1286, 724));
        // Odd sizes (an editor viewport): rounded, never zero, never above the output.
        assert_eq!(render_extent((1001, 563), 0.67), (671, 377));
        assert_eq!(render_extent((1, 1), 0.5), (1, 1));
        assert_eq!(render_extent((3, 1), 0.5), (2, 1));
        // Out of range or nonsense scales are clamped.
        assert_eq!(render_extent((800, 600), 0.1), (400, 300));
        assert_eq!(render_extent((800, 600), 3.0), (800, 600));
        assert_eq!(render_extent((800, 600), f32::NAN), (800, 600));
        assert_eq!(sanitize_render_scale(0.75), 0.75);
    }

    #[test]
    fn color_kernel_is_a_delta_at_native_and_wide_when_upscaling() {
        assert_eq!(color_sharpness(1.0), TAA_COLOR_SHARPNESS_NATIVE);
        assert_eq!(color_sharpness(0.67), TAA_COLOR_SHARPNESS);
        assert_eq!(color_sharpness(0.5), TAA_COLOR_SHARPNESS);
        let mid = color_sharpness(0.9);
        assert!(mid > TAA_COLOR_SHARPNESS && mid < TAA_COLOR_SHARPNESS_NATIVE);
        // At native, the worst jitter (0.5, 0.5) puts the own sample and a neighbor at
        // distances 0.707 and 0.707 (a tie: fine); a typical jitter (0.3, 0.2) gives the
        // own sample > 99% of the weight against its nearest neighbor (0.7, 0.2).
        let k = color_sharpness(1.0);
        let own = (-k * Vec2::new(0.3, 0.2).length_squared()).exp();
        let neighbor = (-k * Vec2::new(0.7, 0.2).length_squared()).exp();
        assert!(neighbor / own < 0.01, "{}", neighbor / own);
    }

    #[test]
    fn shader_constants_match() {
        // The GLSL copies of the tunables (a typo there would silently change the look).
        let common = include_str!("../../../../shaders/post_common.glsl");
        for (name, value) in [
            ("TAA_CLIP_GAMMA", TAA_CLIP_GAMMA),
            ("TAA_CHROMA_FLOOR", TAA_CHROMA_FLOOR),
            ("TAA_ALPHA_STILL", TAA_ALPHA_STILL),
            ("TAA_ALPHA_MOVING", TAA_ALPHA_MOVING),
            ("TAA_SPEED_FOR_MOVING", TAA_SPEED_FOR_MOVING),
            ("TAA_FILTER_SHARPNESS", TAA_FILTER_SHARPNESS),
            ("TAA_COLOR_SHARPNESS", TAA_COLOR_SHARPNESS),
            ("TAA_COLOR_SHARPNESS_NATIVE", TAA_COLOR_SHARPNESS_NATIVE),
        ] {
            let line = format!("const float {name} = {value:?};");
            assert!(common.contains(&line), "post_common.glsl lacks `{line}`");
        }
    }
}
