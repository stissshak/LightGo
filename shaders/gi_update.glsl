// DDGI pass 2: blend this frame's probe rays into the atlases (docs/learn/20, "Updating
// the probes"). Shared by gi_update_irradiance.comp and gi_update_distance.comp, which
// define GI_DISTANCE (or not) before including it.
//
// One workgroup per probe of the batch, one invocation per *interior texel* of its tile
// (8 x 8 each; the paper's distance maps are 16 x 16, see GI_DISTANCE_TEXELS). Every texel stands for a direction (octahedral
// decode of its center) and averages all of the probe's rays, weighted by how close each
// ray's direction is to it:
// - irradiance: weight max(0, cos): the cosine-weighted mean of the incoming radiance
//   over the hemisphere around the texel's direction = irradiance / pi ("what a white
//   wall facing that way would reflect"). Backface rays are skipped (no light there).
// - distance: weight max(0, cos)^GI_DISTANCE_SHARPNESS (a narrow lobe: distances must
//   stay sharp around edges, or the visibility test would blur walls away): mean hit
//   distance and mean squared distance, clamped to the probe's useful range. The paper
//   uses 16 x 16 texels with exponent 50 (lobe half-width ~10 degrees); our 8 x 8 texels
//   are ~2x farther apart, so the lobe is ~2x wider (exponent 12, ~20 degrees), or a
//   texel between rays would get almost no weight (noise).
//
// Then the temporal blend: new = lerp(this frame, last value, hysteresis). Each frame
// adds only a few percent of new information: with 128 rays a single frame's estimate is
// noisy, the blend averages ~1 / (1 - hysteresis) frames of rotated rays (~33 at 0.97).
// A probe updated for the first time takes its value as is (hysteresis 0).
//
// Last, the border: the 1-texel frame around the tile gets copies of the interior texels
// that are its neighbors *across the octahedral seam* (the mirrored texel of the same
// edge, the opposite corner for corners). Bilinear lookups near a tile's edge then blend
// with the right directions instead of the next probe's tile. Done here, by the thread
// that owns each edge texel, so no separate "border fixup" pass (or barrier) is needed.
// CPU copy and tests of the border rule: gi/math.rs `border_source`.

#include "gi_common.glsl"

#ifdef GI_DISTANCE
#define GI_TEXELS 8u
#else
#define GI_TEXELS 8u
#endif

layout(local_size_x = GI_TEXELS, local_size_y = GI_TEXELS, local_size_z = 1) in;

// This probe's rays, loaded once by the whole workgroup (each is read by every texel).
const uint GI_MAX_RAYS = 256u;
shared vec4 s_ray[GI_MAX_RAYS];
shared vec3 s_dir[GI_MAX_RAYS];

void store_texel(ivec2 tile, uvec2 t, vec4 value) {
#ifdef GI_DISTANCE
    imageStore(gi_distance_img, tile + ivec2(t), value);
#else
    imageStore(gi_irradiance_img, tile + ivec2(t), value);
#endif
}

void main() {
    uint slot = gl_WorkGroupID.x;
    if (slot >= gi_update.z) {
        return;  // uniform per workgroup: safe before the barrier below
    }
    uint probe = (gi_update.y + slot) % gi_counts.w;
    uint rays = min(gi_update.x, GI_MAX_RAYS);
    for (uint r = gl_LocalInvocationIndex; r < rays; r += GI_TEXELS * GI_TEXELS) {
        s_ray[r] = gi_rays[slot * gi_update.x + r];
        s_dir[r] = gi_ray_direction(r);
    }
    // Wait until every ray is in shared memory (and visible to the whole workgroup).
    barrier();

    uvec2 t = gl_LocalInvocationID.xy;  // interior texel 0..n-1
    vec3 texel_dir = gi_oct_decode((vec2(t) + 0.5) / float(GI_TEXELS) * 2.0 - 1.0);
    vec4 sum = vec4(0.0);  // rgb (or rg) weighted sum, a: total weight
    float max_distance = gi_spacing.w;
    for (uint r = 0u; r < rays; ++r) {
        float c = max(dot(texel_dir, s_dir[r]), 0.0);
#ifdef GI_DISTANCE
        float w = pow(c, GI_DISTANCE_SHARPNESS);
        float d = min(abs(s_ray[r].a), max_distance);
        sum += vec4(d * w, d * d * w, 0.0, w);
#else
        if (s_ray[r].a < 0.0) {
            continue;  // backface: inside geometry, no light to average
        }
        sum += vec4(s_ray[r].rgb * c, c);
#endif
    }

    ivec2 tile = gi_tile_origin(probe, GI_TEXELS);
    uvec2 dst = t + 1u;
    vec4 old = vec4(0.0);
#ifdef GI_DISTANCE
    old = imageLoad(gi_distance_img, tile + ivec2(dst));
#else
    old = imageLoad(gi_irradiance_img, tile + ivec2(dst));
#endif
    bool fresh = gi_probe_data[probe].w == GI_PROBE_FRESH;
    float hysteresis = fresh ? 0.0 : gi_params.x;
    vec4 value = old;
    if (sum.a > 1e-6) {
        vec3 estimate = sum.rgb / sum.a;
#ifndef GI_DISTANCE
        // Faster reaction to big changes (a light switched on or off): if this frame's
        // estimate differs from the stored value by more than ~25% of the brighter one,
        // keep less history this time (RTXGI does the same with a fixed threshold).
        // Noise alone rarely moves the *mean* of 128 rays that much.
        float l_new = dot(estimate, vec3(0.2126, 0.7152, 0.0722));
        float l_old = dot(old.rgb, vec3(0.2126, 0.7152, 0.0722));
        if (abs(l_new - l_old) > 0.25 * max(max(l_new, l_old), 0.05)) {
            hysteresis = min(hysteresis, 0.85);
        }
#endif
        value = vec4(mix(estimate, old.rgb, hysteresis), 1.0);
    }
    store_texel(tile, dst, value);

    // Border texels (tile coordinates, interior = 1..n): each edge texel is copied to the
    // border position mirrored across its edge, corners to the opposite corner.
    uint n = GI_TEXELS;
    uint x = dst.x;
    uint y = dst.y;
    if (y == 1u) {
        store_texel(tile, uvec2(n + 1u - x, 0u), value);
    }
    if (y == n) {
        store_texel(tile, uvec2(n + 1u - x, n + 1u), value);
    }
    if (x == 1u) {
        store_texel(tile, uvec2(0u, n + 1u - y), value);
    }
    if (x == n) {
        store_texel(tile, uvec2(n + 1u, n + 1u - y), value);
    }
    if (x == n && y == n) {
        store_texel(tile, uvec2(0u, 0u), value);
    }
    if (x == 1u && y == n) {
        store_texel(tile, uvec2(n + 1u, 0u), value);
    }
    if (x == n && y == 1u) {
        store_texel(tile, uvec2(0u, n + 1u), value);
    }
    if (x == 1u && y == 1u) {
        store_texel(tile, uvec2(n + 1u, n + 1u), value);
    }
}
