// Shared by the post-processing passes (post_*.comp): anti-aliasing (FXAA, SMAA, TAA),
// upscaling and sharpening. Must match `post/pass.rs` (bindings, `PostPush`) and the CPU
// copies of the math in `post/math.rs` (constants are checked by a test there).
//
// Every color image is RGBA16F, as big as the swapchain, and this frame's content sits
// in its top-left corner: `render_size` pixels for images at render resolution (the
// composite output, FXAA/SMAA results), `output_size` pixels for images at output
// resolution (TAA history, upscaled, sharpened). Keeping one size for all of them means
// changing the render scale or the editor viewport never reallocates anything.
//
// Images are bound twice: as *textures* (read through a sampler: bilinear filtering for
// free, which FXAA, SMAA and the bicubic resampling rely on) and as *storage images*
// (written with imageStore). They stay in the GENERAL layout, valid for both.

// --- Set 0: post-processing images (post/pass.rs) ---
// Bilinear, clamp-to-edge.
layout(set = 0, binding = 0) uniform sampler s_linear;
// [0] scene (composite output, render res), [1] A, [2] B (scratch), [3], [4] TAA history.
layout(set = 0, binding = 1) uniform texture2D post_tex[5];
layout(set = 0, binding = 2, rgba16f) uniform image2D post_img[5];
// SMAA: edges (rg: left/top edge of each pixel) and blending weights (rgba), 8 bits each.
layout(set = 0, binding = 3) uniform texture2D smaa_edges_tex;
layout(set = 0, binding = 4, rgba8) uniform image2D smaa_edges_img;
layout(set = 0, binding = 5) uniform texture2D smaa_weights_tex;
layout(set = 0, binding = 6, rgba8) uniform image2D smaa_weights_img;
// SMAA's precomputed lookup textures (data/smaa/, MIT, Jimenez et al.).
layout(set = 0, binding = 7) uniform texture2D smaa_area_tex;
layout(set = 0, binding = 8) uniform texture2D smaa_search_tex;

const uint POST_SCENE = 0u;

layout(push_constant) uniform PostPush {
    uvec2 render_size;   // pixels of render-resolution images (from the top-left)
    uvec2 output_size;   // pixels of output-resolution images
    vec2 jitter;         // this frame's sub-pixel offset of the primary rays (render px)
    uint src;            // post_tex index to read
    uint dst;            // post_img index to write
    uint gbuffer_parity; // which copy of the double-buffered G-buffer is this frame's
    uint flags;          // bit 0: reset (ignore the TAA history)
    float sharpness;     // CAS strength 0..1
} pc;

const uint POST_FLAG_RESET = 1u;

// Tunables of the TAA (CPU copies and tests: post/math.rs).
const float TAA_CLIP_GAMMA = 1.25;
const float TAA_CHROMA_FLOOR = 0.05;
const float TAA_ALPHA_STILL = 0.1;
const float TAA_ALPHA_MOVING = 0.2;
const float TAA_SPEED_FOR_MOVING = 8.0;
const float TAA_FILTER_SHARPNESS = 2.29;
const float TAA_COLOR_SHARPNESS = 9.0;
const float TAA_COLOR_SHARPNESS_NATIVE = 40.0;

// Color-kernel exponent factor (CPU copy and tests: `color_sharpness`): a delta at native
// resolution (nothing to interpolate, neighbors would only smear), wide when upscaling.
float taa_color_sharpness(float render_per_output) {
    float t = clamp((render_per_output - 0.8) / 0.2, 0.0, 1.0);
    return mix(TAA_COLOR_SHARPNESS, TAA_COLOR_SHARPNESS_NATIVE, t);
}

// One over the size of every post image (they all have the swapchain's size).
vec2 post_texel_size() {
    return 1.0 / vec2(textureSize(sampler2D(post_tex[POST_SCENE], s_linear), 0));
}

// Bilinear fetch of post image `index` at continuous pixel position `p` (texel centers at
// +0.5), clamped so the filter never reaches outside the `rect` pixels that hold data:
// beyond them is stale content of another frame or another resolution.
vec3 sample_px(uint index, vec2 p, uvec2 rect) {
    vec2 q = clamp(p, vec2(0.5), vec2(rect) - 0.5);
    return textureLod(sampler2D(post_tex[index], s_linear), q * post_texel_size(), 0.0).rgb;
}

// Catmull-Rom bicubic sample at pixel position `p` with 9 bilinear fetches instead of 16
// point fetches (CPU copy and tests: `catmull_rom_weights`; technique from Matt Pettineo,
// "Bicubic filtering in fewer taps"). Sharper than bilinear: it passes exactly through the
// texel values instead of averaging neighbors. Used to resample the TAA history (every
// frame's reprojection would otherwise blur it a little more) and for the plain upscale.
// The result can overshoot slightly at hard edges (negative lobes): callers clamp.
vec3 sample_catmull_rom(uint index, vec2 p, uvec2 rect) {
    vec2 t1 = floor(p - 0.5) + 0.5;  // center of texel 1 (texel 2 is t1 + 1)
    vec2 f = p - t1;
    vec2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    vec2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    vec2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    vec2 w3 = f * f * (-0.5 + 0.5 * f);
    vec2 w12 = w1 + w2;
    vec2 t12 = t1 + w2 / w12;  // one bilinear fetch blends texels 1 and 2
    vec2 t0 = t1 - 1.0;
    vec2 t3 = t1 + 2.0;
    vec3 r = vec3(0.0);
    r += sample_px(index, vec2(t0.x, t0.y), rect) * w0.x * w0.y;
    r += sample_px(index, vec2(t12.x, t0.y), rect) * w12.x * w0.y;
    r += sample_px(index, vec2(t3.x, t0.y), rect) * w3.x * w0.y;
    r += sample_px(index, vec2(t0.x, t12.y), rect) * w0.x * w12.y;
    r += sample_px(index, vec2(t12.x, t12.y), rect) * w12.x * w12.y;
    r += sample_px(index, vec2(t3.x, t12.y), rect) * w3.x * w12.y;
    r += sample_px(index, vec2(t0.x, t3.y), rect) * w0.x * w3.y;
    r += sample_px(index, vec2(t12.x, t3.y), rect) * w12.x * w3.y;
    r += sample_px(index, vec2(t3.x, t3.y), rect) * w3.x * w3.y;
    return r;
}

// Rec. 709 luminance of linear RGB.
float post_luminance(vec3 c) {
    return dot(c, vec3(0.2126, 0.7152, 0.0722));
}

// Luma for edge detection (FXAA, SMAA): sqrt of the linear luminance, a cheap stand-in
// for gamma encoding (CPU copy: `perceptual_luma`). Both algorithms' thresholds are
// tuned for perceived (gamma-encoded) contrast.
float perceptual_luma(vec3 c) {
    return sqrt(max(post_luminance(c), 0.0));
}

// YCoCg: luma + two chroma axes (CPU copy and tests: `rgb_to_ycocg`). TAA's color box is
// much tighter here than in RGB.
vec3 rgb_to_ycocg(vec3 c) {
    return vec3(0.25 * c.r + 0.5 * c.g + 0.25 * c.b, 0.5 * c.r - 0.5 * c.b,
                -0.25 * c.r + 0.5 * c.g - 0.25 * c.b);
}

vec3 ycocg_to_rgb(vec3 c) {
    float tmp = c.x - c.z;
    return vec3(tmp + c.y, c.x + c.z, tmp - c.y);
}

// Pull `history` (YCoCg) toward the box center until it is inside (CPU copy + tests:
// `clip_to_box`). The box is at least TAA_CHROMA_FLOOR times as wide in color (yz) as in
// brightness (x). Next to a white-hot surface it is huge in brightness but almost flat in
// color: invisible color noise then counted as "far outside" and dragged a dark pixel
// halfway to white, so the edge sparkled (docs/learn/15, "Neighborhood clamping").
vec3 clip_to_box(vec3 history, vec3 lo, vec3 hi) {
    vec3 center = 0.5 * (hi + lo);
    vec3 extent = 0.5 * (hi - lo) + 1e-5;
    extent.yz = max(extent.yz, vec2(TAA_CHROMA_FLOOR * extent.x));
    vec3 v = history - center;
    vec3 units = abs(v / extent);
    float m = max(units.x, max(units.y, units.z));
    return m > 1.0 ? center + v / m : history;
}

// Weight of the current frame (CPU copy: `taa_alpha`).
float taa_alpha(float speed, float confidence) {
    float t = clamp(speed / TAA_SPEED_FOR_MOVING, 0.0, 1.0);
    return mix(TAA_ALPHA_STILL, TAA_ALPHA_MOVING, t) * clamp(confidence, 0.0, 1.0);
}
