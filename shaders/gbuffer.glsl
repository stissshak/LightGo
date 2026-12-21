// The G-buffer and the denoiser's images: one descriptor set shared by the ray traced
// primary pass (rt_scene.comp, which *writes* the G-buffer and the noisy lighting) and the
// denoiser passes (denoise_*.comp). Must match `denoise/pass.rs` (bindings, formats).
//
// Include after `#define DENOISE_SET n` (the set number differs: 2 in rt_scene.comp, 0 in
// the denoiser passes).
//
// What a "G-buffer" is: per pixel, the *geometry* of the visible surface (depth, normal,
// object id, motion) and its *material* (albedo, roughness), stored in images so later
// passes can work on surfaces without tracing again. The compute primary pass fills it
// (rt_scene.comp: a primary ray; hybrid_shade.comp: the triangle a raster pass found,
// docs/learn/18) and the denoiser does not notice the difference. That is the point of
// this interface.
//
// Images that must be compared with *last frame's* exist twice ([2], picked by the
// frame's parity: `cur` is written now, `1 - cur` holds the previous frame's).

#ifndef DENOISE_SET
#error "define DENOISE_SET before including gbuffer.glsl"
#endif

// x: linear view depth in meters as float bits (0 = sky); y: octahedral normal (snorm 2x16).
layout(set = DENOISE_SET, binding = 0, rg32ui) uniform uimage2D gb_depth_normal[2];
// Object id: mesh index + 1 (0 = sky). Two different objects never share history.
layout(set = DENOISE_SET, binding = 1, r32ui) uniform uimage2D gb_object[2];
// xy: motion vector in pixels (where this pixel's surface was last frame - here);
// z: the linear depth that surface point had last frame; w: written by the denoiser's
// temporal pass: the depth slope |dz/dx| + |dz/dy| (for its later passes).
layout(set = DENOISE_SET, binding = 2, rgba16f) uniform image2D gb_motion;
// rgb: diffuse albedo (base color * (1 - metallic)); a: perceptual roughness.
layout(set = DENOISE_SET, binding = 3, rgba8) uniform image2D gb_albedo;
// The split shading outputs (linear HDR, before exposure):
// direct diffuse lighting *demodulated* (divided by the albedo, i.e. never multiplied by
// it): the part the denoiser filters spatially; textures stay sharp.
layout(set = DENOISE_SET, binding = 4, rgba16f) uniform image2D lit_diffuse;
// direct specular lighting (temporal accumulation only, see denoise_temporal.comp).
layout(set = DENOISE_SET, binding = 5, rgba16f) uniform image2D lit_specular;
// noise-free light: emission + ambient (hemisphere, sky reflection) on hits, the sky on
// misses. Added after denoising, untouched.
layout(set = DENOISE_SET, binding = 6, rgba16f) uniform image2D lit_base;
// Temporal moments of the diffuse luminance: x = E[l], y = E[l^2] (variance estimate).
layout(set = DENOISE_SET, binding = 7, rg32f) uniform image2D hist_moments[2];
// Diffuse filter images: [0], [1] = diffuse history (by parity), [2], [3] = ping-pong
// scratch for the a-trous iterations. rgb = demodulated diffuse; a = variance.
layout(set = DENOISE_SET, binding = 8, rgba16f) uniform image2D filter_img[4];
// Specular history: rgb = accumulated specular; a = history length (frames), shared with
// the diffuse history (one reprojection decides both).
layout(set = DENOISE_SET, binding = 9, rgba16f) uniform image2D hist_specular[2];
// The renderer's output image (tonemapped, then blitted to the swapchain).
layout(set = DENOISE_SET, binding = 10, rgba16f) uniform image2D final_output;
// Raster primary visibility (RenderSettings.primary = Raster, docs/learn/18): written by
// the raster pass as a color attachment, read by hybrid_shade.comp. x: instance id + 1
// (0 = nothing drawn: sky), y: triangle index in its mesh. Unused by the RT path.
layout(set = DENOISE_SET, binding = 11, rg32ui) uniform uimage2D gb_visibility;
// The reflection ray of each pixel, kept apart so neighbors can *reuse* it (the
// reflection resolve pass, denoise_reflect.comp, docs/learn/19 "Noise while moving"):
// refl_sample.rgb = the radiance the ray brought back (firefly-clamped, before any
// weight); refl_weight.rgb = the weight it got in lit_specular (split-sum env BRDF *
// occlusion * cutoff blend; 0 = no reflection ray traced here). The ray's direction is
// octahedral-encoded in the two alpha channels (refl_sample.a = x, refl_weight.a = y);
// its length is lit_specular.a (the hit distance).
layout(set = DENOISE_SET, binding = 12, rgba16f) uniform image2D refl_sample;
layout(set = DENOISE_SET, binding = 13, rgba16f) uniform image2D refl_weight;
// Auto exposure (docs/learn/30, exposure/pass.rs): a buffer, not an image. The composite
// meters each pixel into `exposure_histogram` (when metering) and, in Auto mode, applies
// `exposure_value` instead of the push constant; exposure_adapt.comp turns the histogram
// into the next exposure and clears it. Lives on the GPU only: no CPU round trip, no
// stall (the CPU gets a copy two frames later, for the overlay).
layout(set = DENOISE_SET, binding = 14, std430) buffer ExposureState {
    float exposure_value;       // multiplier before tone mapping (Auto)
    float exposure_ev;          // adapted EV
    float exposure_target_ev;   // this frame's target EV (clamped meter reading)
    float exposure_metered_ev;  // the meter's reading before the clamp
    uint exposure_histogram[64];
};

// Octahedral normal encoding (CPU copy and tests: denoise/math.rs `oct_encode`). A unit
// vector has two degrees of freedom; this stores it as two numbers in [-1, 1] with even
// precision over the sphere.
vec2 sign_not_zero(vec2 v) {
    return vec2(v.x >= 0.0 ? 1.0 : -1.0, v.y >= 0.0 ? 1.0 : -1.0);
}

vec2 oct_encode(vec3 n) {
    vec2 p = n.xy / max(abs(n.x) + abs(n.y) + abs(n.z), 1e-20);
    return n.z >= 0.0 ? p : (1.0 - abs(p.yx)) * sign_not_zero(p);
}

vec3 oct_decode(vec2 e) {
    float z = 1.0 - abs(e.x) - abs(e.y);
    vec2 xy = z < 0.0 ? (1.0 - abs(e.yx)) * sign_not_zero(e) : e;
    return normalize(vec3(xy, z));
}

uvec2 encode_depth_normal(float depth, vec3 n) {
    return uvec2(floatBitsToUint(depth), packSnorm2x16(oct_encode(n)));
}

float decode_depth(uvec2 dn) {
    return uintBitsToFloat(dn.x);
}

vec3 decode_normal(uvec2 dn) {
    return oct_decode(unpackSnorm2x16(dn.y));
}

float luminance(vec3 c) {
    return dot(c, vec3(0.2126, 0.7152, 0.0722));
}
