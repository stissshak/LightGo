// Shared by the denoiser passes (denoise_*.comp): the push constant block and helpers.
// Include after gbuffer.glsl. Must match `DenoisePush` in `denoise/pass.rs` (208 bytes).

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
} pc;

const uint FLAG_RESET = 1u;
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
