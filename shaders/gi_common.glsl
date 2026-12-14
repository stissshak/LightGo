// Dynamic Diffuse Global Illumination (DDGI; Majercik et al. 2019, "Dynamic Diffuse Global
// Illumination with Ray-Traced Irradiance Fields"): the probe volume's descriptors and
// the math every GI shader shares. Read docs/learn/20-global-illumination.md first.
//
// Included by scene_shading.glsl (the shading passes and gi_trace.comp) and by the probe
// update passes (gi_update_*.comp, gi_probe_state.comp). All bindings live in set 0, the
// trace pass's per-frame set (trace_pass.rs); a shader that does not use a binding simply
// ignores it.
//
// Data (gi/pass.rs creates it, sizes and formats must match):
// - binding 6: the per-frame parameters (GiParams below, a uniform buffer);
// - binding 7/11: the irradiance atlas, sampled (bilinear, for lookups) / as a storage
//   image (the update pass writes it). RGBA16F. One tile of (8 + 2) x (8 + 2) texels per
//   probe: an octahedral map of the light arriving from every direction, plus a 1-texel
//   border copied from the opposite edge so bilinear filtering wraps correctly;
// - binding 8/12: the distance atlas, (8 + 2)^2 texels per probe, RG16F: mean distance
//   to the nearest surface and mean squared distance, per direction (Chebyshev test);
// - binding 9: per-probe data, vec4(relocation offset xyz, state w);
// - binding 10: this frame's ray results, vec4(radiance rgb, hit distance a) per ray.

#ifndef GI_COMMON_GLSL
#define GI_COMMON_GLSL

// Interior texels per side of a probe's tile (CPU copy: gi/math.rs).
const uint GI_IRRADIANCE_TEXELS = 8u;
// The DDGI paper uses 16 x 16 for distances. Measured here (RTX 4060 Laptop, 1080p,
// gi_demo): 16 x 16 cost ~0.55 ms more in the shading pass (each pixel reads 8 distance
// tiles in directions that vary per pixel: a 4x bigger footprint misses the texture cache
// far more) and 0.08 ms more in the update, with no visible difference in the test scenes
// at 1 to 2 m probe spacing. docs/learn/20, "Cost".
const uint GI_DISTANCE_TEXELS = 8u;
// Exponent of the distance update's cosine lobe (see gi_update.glsl).
const float GI_DISTANCE_SHARPNESS = 12.0;

// Probe states (probe data .w; CPU copy: gi/math.rs `ProbeState`).
const float GI_PROBE_FRESH = 0.0;     // never updated since the last reset: not used yet
const float GI_PROBE_ACTIVE = 1.0;    // used by lookups
const float GI_PROBE_INACTIVE = 2.0;  // inside geometry: never used (would leak darkness)

const float GI_PI = 3.14159265358979;

// Must match `GpuGiParams` in gi/pass.rs (std140, vec4s only: no padding surprises).
layout(set = 0, binding = 6, std140) uniform GiParams {
    vec4 gi_origin;      // xyz: position of probe (0, 0, 0); w: 1 = GI on, 0 = off
    vec4 gi_spacing;     // xyz: meters between probes; w: max ray distance stored
    uvec4 gi_counts;     // xyz: probes along x, y, z; w: total probe count
    uvec4 gi_update;     // x: rays per probe, y: first probe updated this frame,
                         // z: probes updated this frame (the batch), w: frame counter
    vec4 gi_params;      // x: hysteresis, y: normal bias, z: view bias, w: intensity
    vec4 gi_params2;     // x: debug view (1 = irradiance only), y: probe sphere radius
                         // (0 = hidden), z: relocate probes (1/0), w: edge fade (meters)
    vec4 gi_rotation[3]; // this frame's random rotation of the ray directions (columns)
    uvec4 gi_atlas;      // x: probes per atlas row, y: rows (atlas sizes without textureSize)
};

layout(set = 0, binding = 7) uniform texture2D gi_irradiance_tex;
layout(set = 0, binding = 8) uniform texture2D gi_distance_tex;
layout(set = 0, binding = 9, std430) buffer GiProbes { vec4 gi_probe_data[]; };
layout(set = 0, binding = 10, std430) buffer GiRays { vec4 gi_rays[]; };
layout(set = 0, binding = 11, rgba16f) uniform image2D gi_irradiance_img;
layout(set = 0, binding = 12, rg16f) uniform image2D gi_distance_img;

bool gi_enabled() {
    return gi_origin.w != 0.0;
}

// --- Octahedral mapping (Cigolle et al. 2014, "A Survey of Efficient Representations
// for Independent Unit Vectors"). Fold the unit sphere onto an octahedron, then unfold the
// octahedron into the square [-1, 1]^2: the upper half (z >= 0) is the inner diamond, the
// lower half the four corner triangles. Every direction gets an almost equal share of
// texels, and the square has no seam inside it (unlike a lat-long map's poles). CPU copy
// and tests: gi/math.rs `oct_encode` / `oct_decode`.
vec2 gi_sign_not_zero(vec2 v) {
    return vec2(v.x >= 0.0 ? 1.0 : -1.0, v.y >= 0.0 ? 1.0 : -1.0);
}

vec2 gi_oct_encode(vec3 n) {
    vec2 p = n.xy / max(abs(n.x) + abs(n.y) + abs(n.z), 1e-20);
    return n.z >= 0.0 ? p : (1.0 - abs(p.yx)) * gi_sign_not_zero(p);
}

vec3 gi_oct_decode(vec2 e) {
    float z = 1.0 - abs(e.x) - abs(e.y);
    vec2 xy = z < 0.0 ? (1.0 - abs(e.yx)) * gi_sign_not_zero(e) : e;
    return normalize(vec3(xy, z));
}

// --- The probe grid (CPU copy: lg_engine::gi::ProbeGrid; x fastest, then y, then z) ---

uint gi_probe_index(uvec3 c) {
    return c.x + gi_counts.x * (c.y + gi_counts.y * c.z);
}

uvec3 gi_probe_coords(uint i) {
    return uvec3(i % gi_counts.x, (i / gi_counts.x) % gi_counts.y,
                 i / (gi_counts.x * gi_counts.y));
}

// Where probe i really is: its lattice point plus the offset probe relocation gave it
// (gi_probe_state.comp moves probes out of walls).
vec3 gi_probe_position(uint i) {
    return gi_origin.xyz + vec3(gi_probe_coords(i)) * gi_spacing.xyz + gi_probe_data[i].xyz;
}

// Top-left texel of probe i's tile (tile = interior + 1-texel border on each side).
// CPU copy: gi/math.rs `tile_origin`.
ivec2 gi_tile_origin(uint i, uint interior) {
    uint per_row = gi_atlas.x;
    return ivec2(uvec2(i % per_row, i / per_row) * (interior + 2u));
}

// --- Ray directions ---

// Point i of n on the unit sphere, "spherical Fibonacci" (Keinert et al. 2015): heights
// evenly spaced in z (equal areas, Archimedes' hat-box theorem), turning by the golden
// angle each step so no two points line up. Near-uniform coverage for any n, with no
// random clumps. CPU copy and tests: gi/math.rs `spherical_fibonacci`.
vec3 gi_spherical_fibonacci(uint i, uint n) {
    float phi = 2.0 * GI_PI * fract(float(i) * 0.61803398875);
    float cos_theta = 1.0 - (2.0 * float(i) + 1.0) / float(n);
    float sin_theta = sqrt(clamp(1.0 - cos_theta * cos_theta, 0.0, 1.0));
    return vec3(cos(phi) * sin_theta, sin(phi) * sin_theta, cos_theta);
}

// Ray i of every probe this frame: the fixed pattern turned by this frame's random
// rotation. Without the rotation every frame would sample the same directions, and a thin
// object between two rays would never be seen; rotating makes the temporal average
// (hysteresis) cover the whole sphere.
vec3 gi_ray_direction(uint i) {
    mat3 rot = mat3(gi_rotation[0].xyz, gi_rotation[1].xyz, gi_rotation[2].xyz);
    return rot * gi_spherical_fibonacci(i, gi_update.x);
}

// Backface hits are stored with a negative distance shrunk by this factor (as in the
// RTXGI SDK): the probe then "sees" the wall it is inside as very close, so its distance
// map hides it from everything on the other side, and probe classification counts them.
const float GI_BACKFACE_SCALE = 0.2;

#endif
