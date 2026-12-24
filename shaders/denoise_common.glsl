// Shared by the denoiser passes (denoise_*.comp): the push constant block and helpers.
// Include after gbuffer.glsl. Must match `DenoisePush` in `denoise/pass.rs` (224 bytes).

layout(push_constant) uniform DenoisePush {
    uvec2 render_size;     // pixels to process, from the images' top-left (the viewport)
    uint cur;              // parity: index of this frame's copy of double-buffered images
    uint flags;            // bit 0: reset history (ignore everything from last frame)
    uint src;              // filter_img index to read (variance, a-trous, composite)
    uint dst;              // filter_img index to write (temporal, variance, a-trous)
    uint step_size;        // a-trous: distance in pixels between taps (1, 2, 4, 8, 16)
    uint debug_view;       // composite: what to show (see `DebugView` in denoise/mod.rs)
    float temporal_alpha;  // weight of the new frame in the color history (e.g. 0.1)
    float moments_alpha;   // same for the luminance moments (e.g. 0.2)
    float exposure;        // composite: multiplier before tonemapping
    float phi_luminance;   // a-trous edge-stopping strengths (see denoise/math.rs)
    float phi_normal;
    float phi_depth;
    float max_history;     // cap of the history length, in frames
    uint enabled;          // composite: 1 = use the denoised lighting, 0 = the raw one
    // Temporal pass, specular virtual motion (docs/learn/19):
    mat4 prev_view_proj;   // world -> clip of last frame's camera (unjittered)
    mat4 inv_view_proj;    // clip -> world of this frame's camera (unjittered)
    vec4 camera_position;  // xyz: this frame's camera position
    // Reflections (docs/learn/19, "Noise while moving"): x = radians one render pixel
    // spans (turns a lobe angle into pixels), y = neighbor rays the resolve pass reuses
    // (0 = off), z = frame counter (rotates the reuse pattern), w = the reflection rays'
    // sample bias (docs/learn/19, "Round 2": their density is 1 / (1 - bias) times VNDF's).
    vec4 reflect_params;
} pc;

const uint FLAG_RESET = 1u;
// Temporal pass: the reflection resolve pass ran; the resolved specular (and the
// smoothed hit distance in .a) is in filter_img[PONG], not lit_specular.
const uint FLAG_RESOLVED = 4u;
// Temporal pass: the reflection rays also saw lamp highlights on what they hit
// (RenderSettings.reflected_highlights): rare, very bright samples.
const uint FLAG_REFLECTED_HIGHLIGHTS = 128u;
const uint PONG = 3u;
// Temporal pass: an A-SVGF gradient image (one texel per 3x3 stratum) is in
// filter_img[pc.src]; use it to cut the history where the lighting changed.
const uint FLAG_GRADIENT = 2u;

bool inside(ivec2 q) {
    return q.x >= 0 && q.y >= 0 && q.x < int(pc.render_size.x) && q.y < int(pc.render_size.y);
}

// Linear depth of this frame's G-buffer at q (0 = sky or outside the image).
float depth_at(ivec2 q) {
    if (!inside(q)) {
        return 0.0;
    }
    return decode_depth(imageLoad(gb_depth_normal[pc.cur], q).xy);
}

// The smaller of two one-sided differences, ignoring sky neighbors (0 if both are sky).
float one_sided_slope(float z, float a, float b) {
    float da = a > 0.0 ? abs(a - z) : 1e30;
    float db = b > 0.0 ? abs(b - z) : 1e30;
    float d = min(da, db);
    return d < 1e29 ? d : 0.0;
}

// How much the depth changes per pixel around p: |dz/dx| + |dz/dy|, what a rasterizer's
// fwidth(z) gives. Taking the *smaller* side means a silhouette right next to p (a big
// jump on one side) is not mistaken for a steep surface.
float depth_slope(ivec2 p, float z) {
    float dx = one_sided_slope(z, depth_at(p - ivec2(1, 0)), depth_at(p + ivec2(1, 0)));
    float dy = one_sided_slope(z, depth_at(p - ivec2(0, 1)), depth_at(p + ivec2(0, 1)));
    return dx + dy;
}

// Edge-stopping weights of the a-trous filter (CPU copies + tests: denoise/math.rs).
float normal_weight(vec3 n_p, vec3 n_q, float phi) {
    return pow(max(dot(n_p, n_q), 0.0), phi);
}

float depth_exponent(float z_p, float z_q, float slope, float offset_px, float phi) {
    float expected = phi * slope * offset_px;
    return abs(z_p - z_q) / max(expected, 1e-6 * max(z_p, 1e-3));
}

float luminance_exponent(float l_p, float l_q, float variance, float phi) {
    return abs(l_p - l_q) / (phi * sqrt(max(variance, 0.0)) + 1e-6);
}

// --- Reflections (CPU copies + tests: denoise/math.rs) ---

// This pixel's view ray direction and the distance to its surface along it, from the
// unjittered inverse view-projection (the G-buffer stores *linear* depth z, i.e. along
// the camera axis, not along the ray).
vec3 view_ray(ivec2 p, float z, out float distance) {
    vec2 ndc = (vec2(p) + 0.5) / vec2(pc.render_size) * 2.0 - 1.0;
    vec4 on_ray = pc.inv_view_proj * vec4(ndc, 0.5, 1.0);
    vec4 on_axis = pc.inv_view_proj * vec4(0.0, 0.0, 0.5, 1.0);
    vec3 cam = pc.camera_position.xyz;
    vec3 dir = normalize(on_ray.xyz / on_ray.w - cam);
    vec3 forward = normalize(on_axis.xyz / on_axis.w - cam);
    distance = z / max(dot(dir, forward), 1e-3);
    return dir;
}

// Angular width (radians) of the cone around the mirror direction that holds ~75% of a
// GGX lobe's energy. GGX's half vectors satisfy P(tan^2 theta_h < x) = x / (alpha^2 + x),
// so 75% lie within tan theta_h = sqrt(3) alpha; the reflected direction turns twice as
// far as the half vector. Roughness 0.25 -> ~0.22 rad (12 degrees), 0.05 -> ~0.009.
float specular_lobe_angle(float roughness) {
    float alpha = roughness * roughness;
    return 2.0 * atan(1.7320508 * alpha);
}

// How fast the surface turns: the largest angle (radians) between this pixel's normal and
// a direct neighbor's on the same surface (depth within 5%). 0 on flat walls; ~1/R on a
// sphere R pixels in radius; large on normal-mapped bumps.
float surface_curvature(ivec2 p, vec3 n, float z) {
    float k = 0.0;
    const ivec2 offsets[4] = ivec2[4](ivec2(1, 0), ivec2(-1, 0), ivec2(0, 1), ivec2(0, -1));
    for (int i = 0; i < 4; ++i) {
        ivec2 q = p + offsets[i];
        if (!inside(q)) {
            continue;
        }
        uvec2 dn = imageLoad(gb_depth_normal[pc.cur], q).xy;
        float z_q = decode_depth(dn);
        if (z_q > 0.0 && abs(z_q - z) < 0.05 * z) {
            k = max(k, acos(clamp(dot(n, decode_normal(dn)), -1.0, 1.0)));
        }
    }
    return k;
}

// How wide (render pixels) a reflection is blurred on screen: the lobe angle seen
// through the mirror. The reflected point lies hit_distance behind the surface (its
// virtual image), the lobe spreads it over angle * hit_distance there, and from the
// camera, (surface_distance + hit_distance) away, that covers angle * hit / (dist + hit)
// radians. Short hits (contact) are sharp, far ones (sky) blurry: the core idea of
// NVIDIA's ReBLUR, which sizes its blur this way.
// That holds for a *flat* mirror. A curved one (a metal sphere) shrinks the reflected
// image: the reflected direction turns 2 * curvature per pixel, so the lobe's angle spans
// only angle / (2 * curvature) pixels there. The smaller of the two wins, otherwise the
// spheres of pbr_demo were blurred far beyond their real gloss.
// CPU copy + tests: denoise/math.rs `reflection_blur_px`.
float reflection_blur_px(float roughness, float surface_distance, float hit_distance,
                         float curvature) {
    float angle = specular_lobe_angle(roughness);
    float f = hit_distance / max(surface_distance + hit_distance, 1e-4);
    float flat_px = angle * f / max(pc.reflect_params.x, 1e-6);
    return min(flat_px, angle / max(2.0 * curvature, 1e-6));
}

// `reflection_blur_px` at pixel p, measuring the curvature (4 extra G-buffer loads) only
// where it can matter: the curvature only *lowers* the width, so when the flat-mirror
// width is already at or below `needed_above` (the caller clamps to at least that) the
// flat width is the answer. Saves the loads on most pixels.
float reflection_blur_px_at(ivec2 p, vec3 n, float z, float roughness, float surface_distance,
                            float hit_distance, float needed_above) {
    float flat_px = reflection_blur_px(roughness, surface_distance, hit_distance, 0.0);
    if (flat_px <= needed_above) {
        return flat_px;
    }
    return reflection_blur_px(roughness, surface_distance, hit_distance,
                              surface_curvature(p, n, z));
}

// Weight of the newest frame in the history of a blurry traced reflection, while nothing
// moves: a third of `temporal_alpha` (0.1 -> 0.037, ~27 frames instead of 10),
// because one ray per pixel is far noisier than direct light. The mix keeps "alpha 1 = no
// history" true. CPU copy: denoise/math.rs `reflection_temporal_alpha`.
const float REFLECTION_ALPHA_SCALE = 0.3;
float reflection_temporal_alpha() {
    return pc.temporal_alpha * mix(REFLECTION_ALPHA_SCALE, 1.0, pc.temporal_alpha);
}
