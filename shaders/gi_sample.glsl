// DDGI lookups: how a surface point reads the probe volume (docs/learn/20, "Shading with
// the probes"). Included by scene_shading.glsl after gi_common.glsl and the texture set
// (it samples the atlases with the shared bilinear sampler `u_sampler`).

#ifndef GI_SAMPLE_GLSL
#define GI_SAMPLE_GLSL

// Atlas texture coordinates of direction `dir` in probe i's tile: the octahedral position
// scaled into the tile's interior (skipping the 1-texel border), in [0, 1] of the whole
// atlas. Bilinear filtering near the interior's edge reads the border, which holds the
// texels from the other side of the octahedral seam: the lookup wraps around the sphere.
vec2 gi_atlas_uv(uint i, vec3 dir, uint interior, vec2 atlas_size) {
    vec2 oct = gi_oct_encode(dir) * 0.5 + 0.5;  // 0..1 across the interior
    vec2 texel = vec2(gi_tile_origin(i, interior)) + 1.0 + oct * float(interior);
    return texel / atlas_size;
}

// The atlas sizes in texels, from the layout (cheaper than a textureSize query per fetch).
vec2 gi_atlas_size(uint interior) {
    return vec2(gi_atlas.xy * (interior + 2u));
}

vec3 gi_probe_irradiance(uint i, vec3 dir) {
    vec2 size = gi_atlas_size(GI_IRRADIANCE_TEXELS);
    return textureLod(sampler2D(gi_irradiance_tex, u_sampler),
                      gi_atlas_uv(i, dir, GI_IRRADIANCE_TEXELS, size), 0.0).rgb;
}

vec2 gi_probe_distance(uint i, vec3 dir) {
    vec2 size = gi_atlas_size(GI_DISTANCE_TEXELS);
    return textureLod(sampler2D(gi_distance_tex, u_sampler),
                      gi_atlas_uv(i, dir, GI_DISTANCE_TEXELS, size), 0.0).rg;
}

// Chebyshev's inequality as a soft visibility test (variance shadow maps, Donnelly &
// Lauritzen 2006; DDGI section 4.2). The probe stored, in the direction of our point, the
// mean distance `mean` to the first surface it sees and the mean squared distance. If our
// point is closer than `mean` it is visible (1). If it is farther, something is probably
// in between; the inequality P(d >= dist) <= var / (var + (dist - mean)^2) bounds how
// likely the probe still sees it, smoothly (no hard shadow-map edge, which would show the
// probe grid). Cubed: DDGI's sharpening, so partially occluded probes fade out faster.
// CPU copy and tests: gi/math.rs `chebyshev_visibility`.
float gi_chebyshev(vec2 moments, float dist) {
    if (dist <= moments.x) {
        return 1.0;
    }
    float variance = abs(moments.y - moments.x * moments.x);
    float d = dist - moments.x;
    float v = variance / max(variance + d * d, 1e-6);
    return v * v * v;
}

// How much the volume applies at `p`: 1 inside the probe box, fading linearly to 0 at
// `gi_params2.w` meters outside it (lookups there extrapolate from the border probes).
// Outside, shading falls back to the flat hemisphere ambient. CPU copy: gi/math.rs
// `edge_weight`.
float gi_edge_weight(vec3 p) {
    vec3 lo = gi_origin.xyz;
    vec3 hi = lo + vec3(gi_counts.xyz - 1u) * gi_spacing.xyz;
    vec3 outside = max(max(lo - p, p - hi), vec3(0.0));
    return clamp(1.0 - length(outside) / max(gi_params2.w, 1e-3), 0.0, 1.0);
}

// The irradiance the probes give surface point `p` (DDGI section 4: trilinear over the 8
// probes of its grid cell, each weighted by how much it faces the surface and by whether
// it can see the point). `g`: geometric normal facing the viewer (for the bias), `v`: unit
// vector toward the viewer (camera, or the probe whose ray hit `p`), `n`: shading normal
// (looked up: the light arriving around n). `dir2`: a second lookup direction sharing all
// the weights (the reflection direction for rough specular, docs/learn/20), result in
// `irr_dir2`. `mode` (texture fetches per probe are what the lookup costs, see
// docs/learn/20 "Cost"):
//   GI_LOOKUP_DIFFUSE  irradiance around n with the visibility test (2 fetches);
//   GI_LOOKUP_DIR2     ...plus irradiance along dir2 (3 fetches);
//   GI_LOOKUP_CHEAP    irradiance around n, *no* visibility test (1 fetch): for surfaces
//                      seen in reflections, where a little leaking is hard to notice
//                      (blurred, small, behind a Fresnel weight) but the cost is paid for
//                      every reflection ray.
const uint GI_LOOKUP_DIFFUSE = 0u;
const uint GI_LOOKUP_DIR2 = 1u;
const uint GI_LOOKUP_CHEAP = 2u;
//
// Returns "radiance-like" irradiance E / pi: what a white Lambertian surface reflects
// (multiply by the albedo; same units as hemisphere_ambient). The return value is the
// volume weight: 0 = no GI here (off, outside, or no usable probe), use the fallback.
float gi_lookup(vec3 p, vec3 g, vec3 v, vec3 n, vec3 dir2, uint mode, out vec3 irr_n,
                out vec3 irr_dir2) {
    irr_n = vec3(0.0);
    irr_dir2 = vec3(0.0);
    if (!gi_enabled()) {
        return 0.0;
    }
    float edge = gi_edge_weight(p);
    if (edge <= 0.0) {
        return 0.0;
    }
    // Bias: look up from a point pushed off the surface (normal) and toward the viewer.
    // Without it the point sits *on* the surface the probes' distance maps recorded, so
    // half the Chebyshev tests come out "occluded by itself" (blotchy dark patches), and
    // a probe just behind a thin wall can pass the test at the wall's front face.
    vec3 biased = p + g * gi_params.y + v * gi_params.z;
    vec3 rel = (biased - gi_origin.xyz) / gi_spacing.xyz;
    vec3 base = clamp(floor(rel), vec3(0.0), vec3(gi_counts.xyz - 2u));
    vec3 alpha = clamp(rel - base, vec3(0.0), vec3(1.0));
    uvec3 base_probe = uvec3(base);

    vec3 sum_n = vec3(0.0);
    vec3 sum_2 = vec3(0.0);
    float sum_w = 0.0;
    for (uint k = 0u; k < 8u; ++k) {
        uvec3 offset = uvec3(k & 1u, (k >> 1u) & 1u, (k >> 2u) & 1u);
        uint i = gi_probe_index(base_probe + offset);
        vec4 data = gi_probe_data[i];
        if (data.w != GI_PROBE_ACTIVE) {
            continue;  // not updated yet, or buried in a wall
        }
        vec3 probe = gi_origin.xyz + vec3(base_probe + offset) * gi_spacing.xyz + data.xyz;
        // Trilinear weight of this corner (1 - alpha toward base, alpha toward base + 1).
        vec3 tri = mix(1.0 - alpha, alpha, vec3(offset));
        float trilinear = tri.x * tri.y * tri.z;

        // "Wrap" shading of the direction to the probe: a probe behind the surface sees
        // the back side of the world and should count little, but not zero (or a surface
        // whose probes are all behind it would go black). (cos + 1) / 2, squared, + 0.2.
        vec3 to_probe = normalize(probe - p);
        float facing = (dot(to_probe, n) + 1.0) * 0.5;
        float weight = facing * facing + 0.2;

        // Visibility: does the probe see the (biased) point?
        vec3 probe_to_point = biased - probe;
        float dist = length(probe_to_point);
        if (mode != GI_LOOKUP_CHEAP) {
            vec2 moments = gi_probe_distance(i, probe_to_point / max(dist, 1e-4));
            // Never quite 0: if every probe is "occluded" (e.g. a point inside a closed
            // crate), the normalization below still yields a sensible average.
            weight *= max(gi_chebyshev(moments, dist), 0.05);
        }

        // Crush tiny weights (DDGI): a probe that barely counts should not count at all,
        // otherwise its light can still bleed in after the normalization below.
        const float CRUSH = 0.2;
        if (weight < CRUSH) {
            weight *= weight * weight / (CRUSH * CRUSH);
        }
        weight *= trilinear;

        sum_n += weight * gi_probe_irradiance(i, n);
        if (mode == GI_LOOKUP_DIR2) {
            sum_2 += weight * gi_probe_irradiance(i, dir2);
        }
        sum_w += weight;
    }
    if (sum_w <= 1e-6) {
        return 0.0;
    }
    irr_n = sum_n / sum_w;
    irr_dir2 = sum_2 / sum_w;
    return edge;
}

// --- Debug: the probes as small spheres (RenderSettings.gi_probes) ---
//
// March the camera ray through the probe grid's cells, centered on the probes (a 3D DDA,
// Amanatides & Woo 1987: step to whichever cell boundary is nearest), and test the one
// sphere each visited cell owns. The first hit is the nearest (cells are visited in
// order). A sphere shows its probe's stored irradiance in the direction of its surface
// normal: you see the octahedral map wrapped back onto the sphere. Inactive probes (inside
// geometry) are dark red, fresh ones black. Returns the hit distance (< t_max) or -1.
float gi_probe_spheres(vec3 origin, vec3 dir, float t_max, out vec3 color, out vec3 normal) {
    color = vec3(0.0);
    normal = vec3(0.0, 1.0, 0.0);
    float radius = gi_params2.y;
    if (!gi_enabled() || radius <= 0.0) {
        return -1.0;
    }
    // Grid space: probe (i, j, k) owns the unit cell [i, i+1) x [j, j+1) x [k, k+1).
    vec3 o = (origin - gi_origin.xyz) / gi_spacing.xyz + 0.5;
    vec3 d = dir / gi_spacing.xyz;
    // No exact zeros: 1 / 0 would turn the boundary distances below into NaNs.
    d = vec3(d.x >= 0.0 ? 1.0 : -1.0, d.y >= 0.0 ? 1.0 : -1.0, d.z >= 0.0 ? 1.0 : -1.0)
      * max(abs(d), vec3(1e-8));
    vec3 counts = vec3(gi_counts.xyz);
    // Clip the ray against the grid's box [0, counts] (slab test).
    vec3 inv = 1.0 / d;
    vec3 t0 = (vec3(0.0) - o) * inv;
    vec3 t1 = (counts - o) * inv;
    vec3 tmin3 = min(t0, t1);
    vec3 tmax3 = max(t0, t1);
    float t_enter = max(max(max(tmin3.x, tmin3.y), tmin3.z), 0.0);
    float t_exit = min(min(min(tmax3.x, tmax3.y), tmax3.z), t_max);
    if (t_enter >= t_exit) {
        return -1.0;
    }
    vec3 start = o + d * (t_enter + 1e-4);
    ivec3 cell = clamp(ivec3(floor(start)), ivec3(0), ivec3(gi_counts.xyz) - 1);
    ivec3 step_dir = ivec3(sign(d));
    // Ray parameter at which the next x / y / z cell boundary is crossed, and per cell.
    vec3 next = (vec3(cell) + max(vec3(step_dir), vec3(0.0)) - o) * inv;
    vec3 delta = abs(inv);
    uint max_steps = gi_counts.x + gi_counts.y + gi_counts.z;
    for (uint s = 0u; s < max_steps; ++s) {
        if (any(lessThan(cell, ivec3(0))) || any(greaterThanEqual(cell, ivec3(gi_counts.xyz)))) {
            break;
        }
        uint i = gi_probe_index(uvec3(cell));
        vec3 center = gi_probe_position(i);
        // Ray-sphere: |origin + t dir - center|^2 = r^2 (dir is unit length).
        vec3 oc = origin - center;
        float b = dot(oc, dir);
        float c = dot(oc, oc) - radius * radius;
        float h = b * b - c;
        if (h >= 0.0) {
            float t = -b - sqrt(h);
            if (t > 0.0 && t < t_max) {
                normal = normalize(origin + t * dir - center);
                float state = gi_probe_data[i].w;
                color = state == GI_PROBE_ACTIVE ? gi_probe_irradiance(i, normal)
                      : (state == GI_PROBE_INACTIVE ? vec3(0.25, 0.0, 0.0) : vec3(0.0));
                return t;
            }
        }
        float t_next = min(min(next.x, next.y), next.z);
        if (t_next > t_exit) {
            break;
        }
        if (next.x <= next.y && next.x <= next.z) {
            cell.x += step_dir.x;
            next.x += delta.x;
        } else if (next.y <= next.z) {
            cell.y += step_dir.y;
            next.y += delta.y;
        } else {
            cell.z += step_dir.z;
            next.z += delta.z;
        }
    }
    return -1.0;
}

#endif
