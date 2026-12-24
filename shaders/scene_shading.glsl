// The scene shading code shared by the two primary-visibility paths (docs/learn/18):
// - rt_scene.comp: primary visibility by a ray query (RenderSettings.primary = RayTraced);
// - hybrid_shade.comp (`#define RASTER_PRIMARY`): primary visibility read from the
//   visibility buffer the raster pass (gbuffer_raster.vert/.frag) wrote;
// - raster_shade.comp (`RASTER_PRIMARY` + `NO_RAY_TRACING`): the same for GPUs without ray
//   tracing (docs/learn/32). NO_RAY_TRACING removes every ray and what only rays feed:
//   lights cast no shadows, smooth surfaces keep the sky approximation. Code that traces
//   must sit inside `#ifndef NO_RAY_TRACING` (lg_render tests the built SPIR-V).
// Everything after "which triangle is visible at this pixel" (material, lights, ray-query
// shadows, ambient, G-buffer and split lighting outputs, A-SVGF gradient mode) is this
// one file, so the two paths cannot drift apart. Include right after `#version 460`.
//
// Ray traced scene: PBR materials, lights with ray traced (soft) shadows, sky, tonemap.
//
// One compute shader invocation per pixel:
// 1. Primary ray from the camera into the TLAS (ray query, closest hit). Alpha-tested
//    (MASK) triangles come back as *candidates*; we sample their base color alpha and
//    confirm or skip them (the ray-query version of an any-hit shader).
// 2. On a hit: fetch the triangle's vertices through buffer references (GPU pointers),
//    interpolate normal / UV / tangent with the barycentrics, find the material (by
//    address) and sample its textures from the bindless array at a level of detail from
//    a *ray cone* (compute shaders have no screen-space derivatives, see docs/learn/13).
// 3. For every light (binding 5): skip it if the point is out of its range or cone, or
//    faces away; otherwise evaluate the BRDF (Lambert diffuse + Cook-Torrance GGX
//    specular, Smith height-correlated visibility, Schlick Fresnel) and trace
//    `shadow_samples` shadow rays toward points of the light's disk (soft shadows,
//    low-discrepancy sampling; alpha-tested occluders are tested too).
// 4. Ambient: the hemisphere sky light for the diffuse part, the sky gradient in the
//    reflection direction for the specular part (rough approximation, no rays), both
//    scaled by the occlusion texture. Plus emission.
// 5. On a miss: sky gradient with a sun disk (the first directional light).
// 6. Write the G-buffer (depth, normal, object id, motion vector, albedo, roughness) and
//    the lighting *split in three* (set 2, gbuffer.glsl): direct diffuse divided by the
//    albedo ("demodulated"), direct specular, and the noise-free rest (ambient, emission,
//    sky). The denoiser (denoise_*.comp) filters the noisy parts, then multiplies the
//    albedo back in, adds the rest, and tonemaps.
//
// See docs/learn/05-scenes-and-shadows.md, 12-lights.md, 13-pbr-materials.md and
// 14-denoising.md.
#ifndef NO_RAY_TRACING
#extension GL_EXT_ray_query : require
#endif
// Buffer references: declare a buffer *type*, then turn a 64-bit device address into a
// "pointer" of that type at run time. `_uvec2` lets the address be a uvec2 (low, high
// halves), so we do not need 64-bit integer support (shaderInt64) in the shader.
#extension GL_EXT_buffer_reference : require
#extension GL_EXT_buffer_reference_uvec2 : require
// `nonuniformEXT`: index the texture array with a value that differs between pixels of
// one GPU wave (bindless textures, see textures.rs).
#extension GL_EXT_nonuniform_qualifier : require

layout(local_size_x = 8, local_size_y = 8, local_size_z = 1) in;

// --- Descriptors, set 0 (must match trace_pass.rs) ---
#ifndef NO_RAY_TRACING
layout(set = 0, binding = 0) uniform accelerationStructureEXT u_tlas;
#endif
// (Binding 1 used to be the output image; the G-buffer in set 2 replaced it.)

// Per-mesh info, indexed by the instance's custom index (= index in this table: level
// meshes first, then meshes registered with Renderer::add_mesh). Must match
// `GpuMeshInfo` in scene.rs (four uvec2 = 32 bytes).
struct MeshInfo {
    uvec2 position_address;   // -> Positions
    uvec2 attribute_address;  // -> Attributes
    uvec2 index_address;      // -> Indices
    uvec2 material_address;   // -> MaterialRef
};
layout(set = 0, binding = 2, std430) readonly buffer MeshInfos { MeshInfo mesh_infos[]; };

// Per-instance data, one entry per TLAS instance of *this frame*, indexed by the instance
// id. Must match `GpuInstanceData` in dynamic.rs (112 bytes).
struct InstanceData {
    vec4 tint;               // rgb multiplies the base color; (1,1,1,1) = unchanged
    vec4 color_override;     // rgb replaces the base color factor, blended by a
    vec4 surface_override;   // x roughness, y metallic: replace when >= 0
    vec4 emissive_override;  // w = 1: rgb replaces the emission
    // Rows of the 3x4 matrix taking a world point on this instance *now* to where that
    // point was last frame (identity for static geometry): per-object motion vectors.
    vec4 motion[3];
};
layout(set = 0, binding = 4, std430) readonly buffer Instances { InstanceData instance_data[]; };

// Lights and environment, rewritten by the CPU every frame. Must match `lights.rs`.
struct Light {
    vec4 position;   // xyz: world position (point/spot); w: kind (0 dir, 1 point, 2 spot)
    vec4 direction;  // xyz: unit vector the light travels along; w: range in meters
    vec4 radiance;   // rgb: color * intensity; w: emitter radius (m), or tan(angular
                     // radius) for directional lights
    vec4 params;     // x: cos(outer angle), y: 1 / (cos(inner) - cos(outer)), z: shadows
};
// Spatiotemporal blue noise for the reflection rays (blue_noise.rs): 64 x 64 texels x 32
// frames of two 8-bit numbers, packed two texels per uint (texel 2k in the low 16 bits).
layout(set = 0, binding = 13, std430) readonly buffer BlueNoise { uint stbn[]; };

layout(set = 0, binding = 5, std430) readonly buffer Lighting {
    vec4 env_zenith;          // rgb: sky straight up; w: exposure
    vec4 env_horizon;         // rgb: sky at the horizon; w: sky light strength (the ambient
                              // intensity; 0 with Environment.sky_light off, docs/learn/30):
                              // scales every term where the sky *lights* something
    vec4 env_ground;          // rgb: background below the horizon
    vec4 env_ambient_sky;     // rgb: ambient light from above
    vec4 env_ambient_ground;  // rgb: ambient light from below
    uvec4 light_info;         // x: light count, y: frame counter, z: sun index (~0: none),
                              // w: shadow samples per light (1..8)
    Light lights[];
};

// --- Set 1: the bindless texture array (textures.rs) ---
layout(set = 1, binding = 0) uniform sampler u_sampler;
layout(set = 1, binding = 1) uniform texture2D u_textures[];

// --- Set 0, bindings 6-12: the DDGI probe volume (docs/learn/20, gi/pass.rs) ---
#include "gi_common.glsl"
#include "gi_sample.glsl"

// --- Set 2: the G-buffer and split lighting outputs (denoise/pass.rs) ---
#define DENOISE_SET 2
#include "gbuffer.glsl"

// One material (scene.rs `GpuMaterial`, 96 bytes), reached by address.
struct Material {
    vec4 base_color;  // linear RGBA factor
    vec4 emissive;    // rgb: emission factor
    vec4 params;      // x metallic, y roughness, z normal scale, w occlusion strength
    vec4 params2;     // x alpha cutoff (0 = opaque), y world UV scale (0 = mesh UVs)
    uvec4 textures;   // slots: base color, metallic-roughness, normal, occlusion
    uvec4 textures2;  // x: emissive slot
};
layout(buffer_reference, std430, buffer_reference_align = 16) readonly buffer MaterialRef {
    Material m;
};

// Vertex streams (scene.rs): positions 3 floats per vertex; attributes 9 floats (normal
// xyz, uv, tangent xyzw). Float arrays, not vec3: std430 would pad a vec3 to 16 bytes.
layout(buffer_reference, std430, buffer_reference_align = 4) readonly buffer Positions {
    float p[];
};
layout(buffer_reference, std430, buffer_reference_align = 4) readonly buffer Attributes {
    float a[];
};
layout(buffer_reference, std430, buffer_reference_align = 4) readonly buffer Indices {
    uint i[];
};

const float KIND_DIRECTIONAL = 0.0;
const float KIND_SPOT = 2.0;

#ifdef REFERENCE_PUSH
// --- Push constants of the reference path tracer (reference_pt.comp; must match
// ReferencePush in reference/pass.rs). The shared code below only reads `lod_bias`. ---
layout(push_constant) uniform PushConstants {
    mat4 inv_view;        // camera space -> world space
    mat4 inv_proj;        // clip space -> camera space (unjittered)
    uvec2 render_size;    // pixels to trace, from the image's top-left
    float pixel_spread;   // radians one pixel spans (ray cone texture LOD)
    float lod_bias;       // added to every texture LOD (0 in reference mode)
    uint sample_index;    // samples already accumulated (0 = start over)
    uint max_depth;       // bounces
    uint flags;           // REF_FLAG_* (reference_pt.comp)
    uint parity;          // which copy of the double-buffered G-buffer images to write
} pc;
#else
// --- Push constants (must match TracePushConstants in trace_pass.rs) ---
layout(push_constant) uniform PushConstants {
    mat4 inv_view;        // camera space -> world space (the camera's own transform)
    mat4 inv_proj;        // clip space -> camera space
    mat4 prev_view_proj;  // world -> clip space of *last frame's* camera (motion vectors)
    uvec2 render_size;    // pixels to trace, from the image's top-left (the shown viewport)
    float time;           // seconds since start (unused; handy for debugging)
    float pixel_spread;   // radians one pixel spans: the ray cone's spread angle
    uint parity;          // which copy of the double-buffered G-buffer images to write
    float lod_bias;       // added to every texture LOD (negative with TAA: sharper)
    vec2 jitter;          // sub-pixel offset of the primary rays (TAA), render pixels
    vec2 gradient_offset; // gradient pass: last frame's jitter - this frame's (pixels)
    uint gradient_mode;   // 1: the A-SVGF temporal gradient pass (see gradient_pass())
    // Ray traced reflections (docs/learn/19): surfaces smoother than this roughness trace
    // one reflection ray; 0 = reflections off (every pixel uses the sky-only specular
    // ambient). Sits in what used to be the padding before `instances_address`.
    float reflection_cutoff;
    // Raster path only: GPU address of this frame's TLAS instance array
    // (VkAccelerationStructureInstanceKHR[]): the transform and mesh of each instance id
    // the visibility buffer names. The ray traced path gets those from the ray query.
    uvec2 instances_address;
    // Reflection rays: how far each GGX sample is pulled toward the mirror direction
    // (0 = the true lobe; docs/learn/19, "Round 2").
    float reflection_bias;
    // 1: a reflection ray also sees the lights' highlights on what it hits (see
    // trace_reflection; docs/learn/19, "Highlights inside reflections").
    uint reflected_highlights;
} pc;
#endif  // REFERENCE_PUSH

const float PI = 3.14159265358979;

// How far (meters) shadow rays start off the surface, along the geometric normal. Without
// it the shadow ray can re-hit the very triangle it starts on, due to float rounding of
// the hit point, which speckles lit surfaces with dark dots ("shadow acne").
const float SHADOW_BIAS = 0.002;
const float FAR = 10000.0;
// Hit distance stored for a reflection ray that saw the sky. The sky is "infinitely" far,
// but 1 km already makes the virtual point move like a direction (the parallax of the
// camera's few meters of motion is negligible), and stays well inside f16 range.
const float REFLECTION_MISS_DISTANCE = 1000.0;

// Must match pbr.rs.
const float MIN_ROUGHNESS = 0.03;
const float DIELECTRIC_F0 = 0.04;
const float MIN_CONE_COS = 0.15;

// --- Sky ---

// The sky gradient alone: zenith fading to the horizon color; below the horizon the
// ground tone. Also what specular reflections see (the sun is handled as a light).
vec3 sky_background(vec3 dir) {
    float up = clamp(dir.y, -1.0, 1.0);
    return up >= 0.0 ? mix(env_horizon.rgb, env_zenith.rgb, pow(up, 0.5))
                     : mix(env_horizon.rgb, env_ground.rgb, min(-up * 4.0, 1.0));
}

// What a camera ray that misses everything sees: the gradient plus a sun disk (about 1
// degree across) and a soft glow, for the first directional light.
vec3 sky(vec3 dir) {
    vec3 color = sky_background(dir);
    uint sun = light_info.z;
    if (sun < light_info.x) {
        // radiance / pi = the brightness a white surface facing the sun gets.
        vec3 to_sun = -lights[sun].direction.xyz;
        vec3 sun_color = lights[sun].radiance.rgb / PI;
        float cos_angle = dot(dir, to_sun);
        color += sun_color * 20.0 * smoothstep(0.99985, 0.99995, cos_angle);
        color += sun_color * 0.15 * pow(max(cos_angle, 0.0), 64.0);
    }
    return color;
}

// Light arriving from the sky dome onto a surface with world normal n, approximated as a
// blend between "sky color" (normal points up) and "bounce from the ground" (points down).
// This is the classic hemisphere light: two colors and a lerp, no rays. With GI on it is
// only the fallback *outside* the probe volume (indirect_light below; inside, the probes
// already see the real sky through their rays, so adding this too would count the sky
// twice), and where no probe is usable yet (right after a reset). Zero for levels without
// sky light (Environment.sky_light, docs/learn/30).
vec3 hemisphere_ambient(vec3 n) {
    return mix(env_ambient_ground.rgb, env_ambient_sky.rgb, n.y * 0.5 + 0.5) * env_horizon.w;
}

// Indirect light (radiance-like irradiance E / pi: multiply by the albedo) arriving at
// surface point `p` around shading normal `n` (`diffuse`), and the GI along a second
// direction `dir2` (`along_dir2`, the reflection direction for rough specular): the DDGI
// probes where the volume covers `p`, blended into the flat hemisphere ambient at its
// edges and outside it (docs/learn/20). `g`: geometric normal facing `v`; `v`: unit
// vector toward whoever looks at `p`. `scale`: multiplies the GI part (the volume's
// intensity on screen; 1 inside the bounce chain, see gi_trace.comp). Returns the GI
// weight (0 = fallback only), so callers can blend their own fallback for `along_dir2`.
// `mode`: which lookup (GI_LOOKUP_*, gi_sample.glsl); `along_dir2` is only filled with
// GI_LOOKUP_DIR2.
float indirect_light(vec3 p, vec3 g, vec3 v, vec3 n, vec3 dir2, uint mode, float scale,
                     out vec3 diffuse, out vec3 along_dir2) {
    vec3 irr_n, irr_2;
    float w = gi_lookup(p, g, v, n, dir2, mode, irr_n, irr_2);
    diffuse = mix(hemisphere_ambient(n), irr_n * scale, w);
    along_dir2 = irr_2 * scale;
    return w;
}

// --- Sampling for soft shadows ---

// Interleaved gradient noise (Jimenez 2014, "Next Generation Post Processing in Call of
// Duty: Advanced Warfare"): one number in [0, 1) per pixel such that neighboring pixels
// get well-spread, different values (close to blue noise, for one multiply-add). White
// noise (an independent random number per pixel) clumps: some neighborhoods get many
// similar values by chance, which reads as visible grain. IGN spreads the error evenly,
// so it looks like a fine pattern instead, and it averages out with fewer samples.
float ign(vec2 pixel) {
    return fract(52.9829189 * fract(dot(pixel, vec2(0.06711056, 0.00583715))));
}

// Two well-spread numbers for (pixel, light), shifted every frame by the golden ratio
// (the most irrational number: successive frames' offsets fill [0, 1) evenly, so a later
// temporal denoiser sees different, well-distributed samples each frame).
// Frames to go back from the current frame counter when picking the random numbers:
// 0 normally; 1 while the temporal gradient pass re-shades a sample with *last* frame's
// random numbers (see gradient_pass()).
uint g_frame_back = 0u;

vec2 shadow_base_sample(ivec2 pixel, uint light) {
    float frame = float((light_info.y - g_frame_back) % 1024u);
    vec2 p = vec2(pixel) + vec2(float(light) * 5.588238, float(light) * 3.1415);
    vec2 u = vec2(ign(p), ign(p + vec2(47.0, 17.0)));
    return fract(u + frame * vec2(0.61803399, 0.75487767));
}

// Two numbers in [0, 1) from the spatiotemporal blue noise texture (blue_noise.rs, docs/
// learn/19 "Round 2"): the 64 x 64 texture tiles the screen, the frame counter picks one of
// its 32 frames. Neighboring pixels get well-spread numbers (blue in space) and so does
// each pixel over consecutive frames (blue in time). `salt` shifts the tile for a second,
// independent use. CPU copy + tests: blue_noise.rs `texel_index`, `sample`.
vec2 stbn_sample(ivec2 pixel, uint salt) {
    uvec2 q = (uvec2(pixel) + uvec2(salt * 23u, salt * 41u)) % 64u;
    uint t = (light_info.y - g_frame_back) % 32u;
    uint i = (t * 64u + q.y) * 64u + q.x;
    uint bits = (stbn[i >> 1u] >> (16u * (i & 1u))) & 0xffffu;
    return (vec2(float(bits & 0xffu), float(bits >> 8u)) + 0.5) / 256.0;
}

// Sample k of n: the base point moved along the R2 sequence (Roberts 2018, the 2D
// generalization of the golden ratio). Its first n points cover the unit square evenly
// ("stratified": no two samples bunch up, no big gaps), unlike n random points.
vec2 shadow_sample(vec2 base, uint k) {
    return fract(base + float(k) * vec2(0.75487766, 0.56984029));
}

// A point in the unit disk from a point in the unit square. sqrt(u) for the radius:
// without it the points would bunch up in the middle (a ring of radius r has
// circumference ~ r).
vec2 square_to_disk(vec2 u) {
    float r = sqrt(u.x);
    float phi = 2.0 * PI * u.y;
    return r * vec2(cos(phi), sin(phi));
}

// Two unit vectors t, b perpendicular to unit n and to each other (Duff et al. 2017,
// "Building an Orthonormal Basis, Revisited": no branch on a near-parallel helper axis).
void orthonormal_basis(vec3 n, out vec3 t, out vec3 b) {
    float s = n.z >= 0.0 ? 1.0 : -1.0;
    float a = -1.0 / (s + n.z);
    float c = n.x * n.y * a;
    t = vec3(1.0 + s * n.x * n.x * a, s * c, -s * n.x);
    b = vec3(c, s + n.y * n.y * a, -n.y);
}

// (Tonemapping moved to denoise_composite.comp: it must come *after* denoising.)

// --- Geometry fetch ---

uvec3 load_indices(MeshInfo info, int prim) {
    Indices ib = Indices(info.index_address);
    return uvec3(ib.i[3 * prim + 0], ib.i[3 * prim + 1], ib.i[3 * prim + 2]);
}

vec3 load_position(MeshInfo info, uint index) {
    Positions pb = Positions(info.position_address);
    return vec3(pb.p[3 * index + 0], pb.p[3 * index + 1], pb.p[3 * index + 2]);
}

vec3 load_normal(Attributes ab, uint index) {
    return vec3(ab.a[9 * index + 0], ab.a[9 * index + 1], ab.a[9 * index + 2]);
}

vec2 load_uv(Attributes ab, uint index) {
    return vec2(ab.a[9 * index + 3], ab.a[9 * index + 4]);
}

vec4 load_tangent(Attributes ab, uint index) {
    return vec4(ab.a[9 * index + 5], ab.a[9 * index + 6], ab.a[9 * index + 7],
                ab.a[9 * index + 8]);
}

// "World UVs" for box-built levels (material extra lightgo_world_uv, see lg_assets):
// project the *scaled* object-space position onto the two axes of the triangle's
// dominant face direction, so texel density is the same on a 40 m floor and a 1 m crate
// built from the same unit cube. `v` runs down (-y) on walls so textures stand upright.
vec2 world_uv(vec3 p_scaled, vec3 face, float scale) {
    vec3 a = abs(face);
    vec2 uv;
    if (a.y >= a.x && a.y >= a.z) {
        uv = p_scaled.xz;
    } else if (a.x >= a.z) {
        uv = vec2(p_scaled.z, -p_scaled.y);
    } else {
        uv = vec2(p_scaled.x, -p_scaled.y);
    }
    return uv * scale;
}

// The texture coordinates of a triangle's three corners: mesh UVs, or world UVs.
void corner_uvs(MeshInfo info, Material mat, uvec3 idx, vec3 p0, vec3 p1, vec3 p2,
                mat4x3 object_to_world, out vec2 uv0, out vec2 uv1, out vec2 uv2) {
    if (mat.params2.y > 0.0) {
        // Instance scale = length of each column of the object-to-world matrix (columns
        // are the object's axes in world space: rotation times scale).
        vec3 scale = vec3(length(object_to_world[0]), length(object_to_world[1]),
                          length(object_to_world[2]));
        vec3 face = cross(p1 - p0, p2 - p0) * vec3(scale.y * scale.z, scale.x * scale.z,
                                                   scale.x * scale.y);
        uv0 = world_uv(p0 * scale, face, mat.params2.y);
        uv1 = world_uv(p1 * scale, face, mat.params2.y);
        uv2 = world_uv(p2 * scale, face, mat.params2.y);
    } else {
        Attributes ab = Attributes(info.attribute_address);
        uv0 = load_uv(ab, idx.x);
        uv1 = load_uv(ab, idx.y);
        uv2 = load_uv(ab, idx.z);
    }
}

// --- Textures and ray cone LOD ---

// The "base" mip level of a hit, without the texture's own size (ray cones,
// Akenine-Möller et al. 2019; CPU copy and tests in pbr.rs `ray_cone_lod`):
//   0.5 * log2(uv area / world area)  how many UV units one meter of this triangle covers,
// + log2(cone width / |cos|)          how many meters the pixel's cone covers here (wider
//                                     when the surface is seen at a grazing angle).
// A texture then adds 0.5 * log2(width * height) to convert UV units into texels.
//
// Why compute it at all? Rasterizers get the LOD for free from screen-space derivatives
// of the UVs between neighboring pixels of a 2x2 quad. A compute shader tracing rays has
// no such quads (and secondary rays have no "neighbors" at all), so `texture()` cannot
// pick a mip level: we must use `textureLod` with an explicit level. Sampling level 0
// everywhere would alias (shimmering moiré in the distance) and thrash the texture cache.
float cone_lod_base(vec2 uv0, vec2 uv1, vec2 uv2, vec3 world_e1, vec3 world_e2,
                    float cone_width, float cos_angle) {
    vec2 d1 = uv1 - uv0;
    vec2 d2 = uv2 - uv0;
    float uv_area = abs(d1.x * d2.y - d2.x * d1.y);
    float world_area = length(cross(world_e1, world_e2));
    float footprint = cone_width / max(abs(cos_angle), MIN_CONE_COS);
    return 0.5 * log2(max(uv_area, 1e-12) / max(world_area, 1e-12)) + log2(max(footprint, 1e-12));
}

vec4 sample_texture(uint slot, vec2 uv, float lod_base) {
    lod_base += pc.lod_bias;
    // textureLod, not texture(): see cone_lod_base. The sampler is shared (set 1,
    // binding 0); the texture is picked per pixel from the bindless array.
    ivec2 size = textureSize(sampler2D(u_textures[nonuniformEXT(slot)], u_sampler), 0);
    float lod = lod_base + 0.5 * log2(float(size.x) * float(size.y));
    return textureLod(sampler2D(u_textures[nonuniformEXT(slot)], u_sampler), uv, lod);
}

// Alpha test of a *candidate* hit on a non-opaque (MASK) triangle: should the ray stop
// here? This is the ray-query equivalent of an any-hit shader.
bool alpha_test(int mesh, int prim, vec2 bary, mat4x3 object_to_world, vec3 dir,
                float cone_width) {
    MeshInfo info = mesh_infos[mesh];
    Material mat = MaterialRef(info.material_address).m;
    if (mat.params2.x <= 0.0) {
        return true;  // opaque material (only alpha-tested meshes report candidates)
    }
    uvec3 idx = load_indices(info, prim);
    vec3 p0 = load_position(info, idx.x);
    vec3 p1 = load_position(info, idx.y);
    vec3 p2 = load_position(info, idx.z);
    vec2 uv0, uv1, uv2;
    corner_uvs(info, mat, idx, p0, p1, p2, object_to_world, uv0, uv1, uv2);
    vec3 w = vec3(1.0 - bary.x - bary.y, bary.x, bary.y);
    vec2 uv = uv0 * w.x + uv1 * w.y + uv2 * w.z;
    mat3 m = mat3(object_to_world);
    vec3 e1 = m * (p1 - p0);
    vec3 e2 = m * (p2 - p0);
    float cos_angle = dot(normalize(cross(e1, e2)), dir);
    float lod = cone_lod_base(uv0, uv1, uv2, e1, e2, cone_width, cos_angle);
    float alpha = mat.base_color.a * sample_texture(mat.textures.x, uv, lod).a;
    return alpha >= mat.params2.x;
}

#ifndef NO_RAY_TRACING
// True if nothing blocks the segment from `origin` along unit `dir` for `t_max` meters.
// `cone_width`: footprint for the alpha test's texture LOD (the shading point's).
bool unoccluded(vec3 origin, vec3 dir, float t_max, float cone_width) {
    rayQueryEXT shadow;
    // TerminateOnFirstHit: we only need "is there anything?", not the closest hit, so the
    // hardware may stop at the first (confirmed) triangle it finds. Much cheaper than a
    // closest hit. Not Opaque: alpha-tested leaves must let light through their holes.
    rayQueryInitializeEXT(shadow, u_tlas, gl_RayFlagsTerminateOnFirstHitEXT, 0xFF, origin,
                          0.0, dir, t_max);
    while (rayQueryProceedEXT(shadow)) {
        if (rayQueryGetIntersectionTypeEXT(shadow, false) ==
                gl_RayQueryCandidateIntersectionTriangleEXT &&
            alpha_test(rayQueryGetIntersectionInstanceCustomIndexEXT(shadow, false),
                       rayQueryGetIntersectionPrimitiveIndexEXT(shadow, false),
                       rayQueryGetIntersectionBarycentricsEXT(shadow, false),
                       rayQueryGetIntersectionObjectToWorldEXT(shadow, false), dir,
                       cone_width)) {
            rayQueryConfirmIntersectionEXT(shadow);
        }
    }
    return rayQueryGetIntersectionTypeEXT(shadow, true) == gl_RayQueryCommittedIntersectionNoneEXT;
}
#endif  // !NO_RAY_TRACING

// --- The BRDF (CPU copy and tests: pbr.rs) ---

// Schlick: reflectance F0 head-on, rising to 1 at grazing angles.
vec3 fresnel_schlick(vec3 f0, float v_dot_h) {
    float m = pow(1.0 - clamp(v_dot_h, 0.0, 1.0), 5.0);
    return f0 + (1.0 - f0) * m;
}

// GGX normal distribution: how many microfacets face along h.
float ggx_d(float n_dot_h, float alpha) {
    float a2 = alpha * alpha;
    float d = n_dot_h * n_dot_h * (a2 - 1.0) + 1.0;
    return a2 / (PI * d * d);
}

// Height-correlated Smith visibility G / (4 n.l n.v) (Heitz 2014): the share of
// microfacets neither shadowed (from the light) nor masked (from the eye).
float smith_v_height_correlated(float n_dot_v, float n_dot_l, float alpha) {
    float a2 = alpha * alpha;
    float gv = n_dot_l * sqrt(n_dot_v * n_dot_v * (1.0 - a2) + a2);
    float gl = n_dot_v * sqrt(n_dot_l * n_dot_l * (1.0 - a2) + a2);
    return 0.5 / max(gv + gl, 1e-7);
}

// f(v, l) without the n.l factor, in two parts (CPU copy: pbr.rs `brdf_split`):
// - `diffuse_weight`: Lambert diffuse for what Fresnel did not reflect, *without* the
//   albedo (base color * (1 - metallic)). The full diffuse term is diffuse_weight * albedo;
//   keeping the albedo out ("demodulation") lets the denoiser blur the lighting without
//   blurring the textures. The weight (1 - F(n.l)) (1 - F(n.v)): light enters through the
//   surface and leaves it again, losing the Fresnel-reflected part both times;
//   conservative (energy <= 1, tested in pbr.rs).
// - `specular`: Cook-Torrance D * V * F. `alpha` = roughness².
void brdf_split(vec3 n, vec3 v, vec3 l, vec3 f0, float alpha, out vec3 diffuse_weight,
                out vec3 specular) {
    float n_dot_l = max(dot(n, l), 0.0);
    float n_dot_v = max(dot(n, v), 1e-4);
    vec3 h = normalize(v + l);
    float n_dot_h = max(dot(n, h), 0.0);
    float v_dot_h = max(dot(v, h), 0.0);
    vec3 f = fresnel_schlick(f0, v_dot_h);
    specular = f * (ggx_d(n_dot_h, alpha) * smith_v_height_correlated(n_dot_v, n_dot_l, alpha));
    diffuse_weight = (1.0 - fresnel_schlick(f0, n_dot_l)) * (1.0 - fresnel_schlick(f0, n_dot_v))
                   / PI;
}

// Karis' analytic fit (2014, "Physically Based Shading on Mobile") of the pre-integrated
// split-sum environment BRDF: how much of the environment a surface reflects in total,
// for its F0, roughness and viewing angle. Lets us apply a *blurred sky color* as
// specular ambient without integrating anything.
vec3 env_brdf_approx(vec3 f0, float roughness, float n_dot_v) {
    const vec4 c0 = vec4(-1.0, -0.0275, -0.572, 0.022);
    const vec4 c1 = vec4(1.0, 0.0425, 1.04, -0.04);
    vec4 r = roughness * c0 + c1;
    float a004 = min(r.x * r.x, exp2(-9.28 * n_dot_v)) * r.x + r.y;
    vec2 ab = vec2(-1.04, 1.04) * a004 + r.zw;
    return f0 * ab.x + ab.y;
}

// True while shading a reflection ray's hit (direct_light then traces 1 shadow ray).
bool g_reflection_hit = false;
// True only while shading what a *reflection ray of the image* hit (trace_reflection), not
// a GI probe ray's hit: switches on `reflected_highlight_alpha` and the lower roughness
// floor below. The main image and the GI keep their own rules.
bool g_mirror_hit = false;

// Smallest roughness of a surface seen in a reflection (docs/learn/19, "Flickering
// highlights"). It was 0.3 (still is for GI rays), which made the metal pillars (0.25)
// reflect highlights wider and brighter than they are. Not 0: a highlight on a mirror-like
// object is so small that one ray in a thousand finds it (a firefly).
const float MIRROR_HIT_MIN_ROUGHNESS = 0.15;

// GGX alpha of a sphere light's highlight on a surface seen in a reflection: `size` = light
// radius / distance. direct_light's own rule, alpha + size / 2, is a cheap stand-in that
// makes the highlight's *skirt* far too bright close to a lamp (alpha 0.06 -> 0.15 for a
// 10 cm lamp 60 cm away), and a glossy reflection often shows only that skirt. Blurring a
// blur adds *variances* (squared widths), not widths: GGX is about alpha^2 / 2 wide per
// axis (Beckmann's value), a disk of radius size / 2 (the half vector turns half as far as
// the light direction) is size^2 / 16. CPU copy + test: pbr.rs.
float reflected_highlight_alpha(float alpha, float size) {
    return min(sqrt(alpha * alpha + 0.125 * size * size), 1.0);
}

struct Surface {
    vec3 n;           // shading normal (normal mapped)
    vec3 base_color;
    float metallic;
    float roughness;  // perceptual, clamped
};

// Direct light from all lights arriving at `hit` (shading normal s.n, geometric normal
// g), reflected toward `v`: sum of radiance * attenuation * visibility * BRDF * n.l, as
// two sums: diffuse (demodulated: multiply by the albedo to get the light it reflects)
// and specular.
void direct_light(vec3 hit, vec3 g, vec3 v, Surface s, float cone_width, ivec2 pixel,
                  out vec3 diffuse, out vec3 specular) {
    diffuse = vec3(0.0);
    specular = vec3(0.0);
    vec3 f0 = mix(vec3(DIELECTRIC_F0), s.base_color, s.metallic);
    vec3 albedo = s.base_color * (1.0 - s.metallic);
    // Shadow rays start slightly off the surface (see SHADOW_BIAS).
    vec3 origin = hit + g * SHADOW_BIAS;
    uint count = light_info.x;
    // Reflection hits take one shadow ray per light (see shade_reflection_hit): the
    // reflection is already noisy and blurred by the denoiser, extra rays buy nothing.
    uint max_samples = g_reflection_hit ? 1u : clamp(light_info.w, 1u, 8u);
    float alpha = s.roughness * s.roughness;
    for (uint i = 0u; i < count; ++i) {
        Light light = lights[i];
        vec3 to_light;      // unit vector from the surface toward the light (its center)
        float dist;         // meters to the light (FAR for directional lights)
        float attenuation;  // how much of the light's radiance arrives
        float size;         // light radius / distance: its angular size, roughly
        if (light.position.w == KIND_DIRECTIONAL) {
            to_light = -light.direction.xyz;
            dist = FAR;
            attenuation = 1.0;  // parallel rays: no falloff
            size = light.radiance.w;
        } else {
            vec3 d = light.position.xyz - hit;
            float dist2 = dot(d, d);
            float range = light.direction.w;
            // Range culling: beyond `range` the window below is exactly 0, so skip the
            // light before paying for anything else.
            if (dist2 >= range * range) {
                continue;
            }
            dist = sqrt(dist2);
            to_light = d / dist;
            // Inverse square law, clamped at the emitter's radius (and 1 cm).
            float r = max(light.radiance.w, 0.01);
            attenuation = 1.0 / max(dist2, r * r);
            // Range window (Karis 2013, UE4): ~1 near the light, smoothly 0 at `range`.
            float x2 = dist2 / (range * range);
            float window = clamp(1.0 - x2 * x2, 0.0, 1.0);
            attenuation *= window * window;
            if (light.position.w == KIND_SPOT) {
                // Cone: 1 inside the inner angle, 0 outside the outer one.
                float cos_axis = dot(light.direction.xyz, -to_light);
                float cone = clamp((cos_axis - light.params.x) * light.params.y, 0.0, 1.0);
                attenuation *= cone * cone;
            }
            size = light.radiance.w / dist;
        }
        float n_dot_l = dot(s.n, to_light);
        // Only surfaces facing the light can be lit by it (the geometric normal too, or
        // a smooth normal could "see" a light behind its own triangle).
        if (n_dot_l <= 0.0 || dot(g, to_light) <= 0.0 || attenuation <= 0.0) {
            continue;
        }
        // A sphere light, not a point: widen the specular lobe by the light's angular
        // size (in the spirit of Karis 2013's "representative point" normalization), so
        // a smooth surface shows a highlight the size of the bulb instead of a pin
        // prick. D stays normalized, so the reflected energy is unchanged.
        float alpha_light = clamp(alpha + 0.5 * size, 0.0, 1.0);
        if (g_mirror_hit) {
            alpha_light = reflected_highlight_alpha(alpha, size);
        }
        vec3 diffuse_weight, spec;
        brdf_split(s.n, v, to_light, f0, alpha_light, diffuse_weight, spec);
        vec3 incoming = light.radiance.rgb * attenuation * n_dot_l;
        // Everything this light adds here (only to decide how many shadow rays it is worth).
        vec3 contribution = incoming * (diffuse_weight * albedo + spec);
        float visibility = 1.0;
        // Without ray tracing every light shines through walls for now; shadow maps will
        // fill in `visibility` here (docs/learn/32, stage R2).
#ifndef NO_RAY_TRACING
        if (light.params.z != 0.0) {
            // Soft shadows: aim shadow rays at points of the light's disk as seen from
            // here (perpendicular to to_light); the lit fraction is the visibility. One
            // sample per pixel shows the penumbra as noise; more samples (stratified,
            // see shadow_sample) cost one ray each. A light without size casts hard
            // shadows (every sample would be the same ray), and a light that adds next
            // to nothing here does not deserve more than one ray.
            uint n = max_samples;
            if (light.radiance.w <= 0.0 || luminance(contribution) * env_zenith.w < 0.01) {
                n = 1u;
            }
            vec3 t, b;
            orthonormal_basis(to_light, t, b);
            vec2 base = shadow_base_sample(pixel, i);
            uint lit = 0u;
            for (uint k = 0u; k < n; ++k) {
                vec2 disk = square_to_disk(shadow_sample(base, k));
                vec3 dir;
                float t_max;
                if (light.position.w == KIND_DIRECTIONAL) {
                    // A disk of radius tan(angular radius) 1 m away = a cone of directions.
                    dir = normalize(to_light + light.radiance.w * (disk.x * t + disk.y * b));
                    t_max = FAR;
                } else {
                    vec3 target = light.position.xyz + light.radiance.w * (disk.x * t + disk.y * b);
                    vec3 seg = target - origin;
                    t_max = length(seg);
                    dir = seg / t_max;
                    // Stop just short of the light: anything *behind* it must not shadow.
                    t_max = max(t_max - 0.001, 0.0);
                }
                // The sampled direction may dip below the surface at grazing angles.
                if (dot(g, dir) > 0.0 && unoccluded(origin, dir, t_max, cone_width)) {
                    lit += 1u;
                }
            }
            visibility = float(lit) / float(n);
        }
#endif
        diffuse += incoming * diffuse_weight * visibility;
        specular += incoming * spec * visibility;
    }
}

// --- A-SVGF temporal gradients (Schied et al. 2018; docs/learn/14 "Temporal gradients") ---
//
// SVGF's temporal accumulation trusts the history wherever the *surface* is the same as
// last frame (same object, similar depth and normal). When only the *lighting* changes
// (a shadow moves over a static wall: a player walks past a light), the surface tests
// pass, the old lit/unlit value is kept, and the shadow lags behind its caster for
// ~1/alpha frames. A-SVGF measures how much the lighting changed: re-shade a few pixels
// *with the same random numbers as last frame* (so the noise cancels out) and compare
// with last frame's value. Same sample, same light positions on the disk, same surface:
// the only thing that can differ is the lighting itself.
//
// This pass runs *before* the main trace (so `lit_diffuse` still holds last frame's
// noisy lighting), one invocation per 3x3 stratum, at one rotating pixel of it.
// Simplification over the paper's forward projection: we take this frame's surface at
// the chosen pixel and look *back* (motion vector) to the pixel that saw it last frame,
// then shade our surface with *that* pixel's random numbers. Up to a sub-pixel position
// difference it is the same sample. Output: filter_img[2] (PONG) at the stratum's
// coordinates: (|new - old|, max(new, old), valid, 0) in luminance.

// CPU copy and tests: denoise/math.rs `hash_u32`, `gradient_pixel`.
uint hash_u32(uint x) {
    x ^= x >> 16;
    x *= 0x7feb352du;
    x ^= x >> 15;
    x *= 0x846ca68bu;
    x ^= x >> 16;
    return x;
}

ivec2 gradient_pixel(uvec2 stratum, uint frame) {
    uint phase = hash_u32(stratum.x ^ (stratum.y * 0x9e3779b9u));
    uint k = (phase + frame) % 9u;
    return ivec2(stratum * 3u + uvec2(k % 3u, k / 3u));
}

const uint GRADIENT_OUT = 3u;  // filter_img index (PONG, free until the variance pass)

void store_gradient(ivec2 stratum, vec4 value) {
    imageStore(filter_img[GRADIENT_OUT], stratum, value);
}

#ifndef REFERENCE_PUSH
// The gradient sample of this frame's surface at `pixel` (see above).
void gradient_pass(ivec2 stratum, ivec2 pixel, vec3 hit, vec3 g, vec3 v, Surface s,
                   float cone_width, InstanceData idata, int mesh) {
    // Where was this point last frame (same as the motion vector, unjittered)?
    vec4 h = vec4(hit, 1.0);
    vec3 prev_hit = vec3(dot(idata.motion[0], h), dot(idata.motion[1], h),
                         dot(idata.motion[2], h));
    vec4 clip = pc.prev_view_proj * vec4(prev_hit, 1.0);
    if (clip.w <= 1e-6) {
        store_gradient(stratum, vec4(0.0));
        return;
    }
    vec2 prev_pos = (clip.xy / clip.w * 0.5 + 0.5) * vec2(pc.render_size);
    ivec2 pp = ivec2(floor(prev_pos));
    uint prev = 1u - pc.parity;
    // Last frame's pixel must have seen the same object (else: disocclusion, no gradient;
    // the history test of the temporal pass handles that case anyway).
    if (any(lessThan(pp, ivec2(0))) || any(greaterThanEqual(pp, ivec2(pc.render_size)))
        || imageLoad(gb_object[prev], pp).x != uint(mesh) + 1u) {
        store_gradient(stratum, vec4(0.0));
        return;
    }
    float old_l = luminance(imageLoad(lit_diffuse, pp).rgb);
    // Last frame's random numbers, of the pixel that shaded this point last frame.
    g_frame_back = 1u;
    vec3 diffuse, specular;
    direct_light(hit, g, v, s, cone_width, pp, diffuse, specular);
    g_frame_back = 0u;
    float new_l = luminance(diffuse);
    store_gradient(stratum, vec4(abs(new_l - old_l), max(new_l, old_l), 1.0, 0.0));
}
#endif  // !REFERENCE_PUSH

#ifdef RASTER_PRIMARY
// --- Raster primary visibility (docs/learn/18) ---
//
// The raster pass stores per pixel only *which* triangle is visible: (instance id + 1,
// primitive index), 8 bytes ("visibility buffer", Burns & Hunt 2013). Everything else
// (position, barycentrics, UVs, normal, material) is reconstructed here from the scene
// data the ray tracer already reads. Why not store a fat G-buffer from the fragment
// shader instead? It would cost ~40 bytes per pixel of bandwidth for writing and reading
// back, and would duplicate the whole material code in a fragment shader. Reconstructing
// gives *bit-for-bit the same shading inputs* as the ray traced path (same ray, same
// triangle), which is exactly what the RT vs raster equivalence check wants.

// One VkAccelerationStructureInstanceKHR (64 bytes): a 3x4 row-major object-to-world
// matrix, then instanceCustomIndex (24 bits, our mesh index) | mask (8 bits), the SBT
// offset | flags, and the BLAS address.
struct TlasInstance {
    vec4 rows[3];
    uint custom_index_mask;
    uint sbt_offset_flags;
    uvec2 blas_address;
};
layout(buffer_reference, std430, buffer_reference_align = 16) readonly buffer TlasInstances {
    TlasInstance inst[];
};

// Ray / triangle intersection (Möller & Trumbore 1997): solve origin + t dir =
// p0 + b1 (p1 - p0) + b2 (p2 - p0) for (t, b1, b2) with Cramer's rule. Returns
// vec3(t, b1, b2): the same t and barycentrics a ray query would report for that triangle.
// No culling, and no "outside the triangle" rejection: the rasterizer already decided
// the pixel center is covered (a tiny out-of-range b at an edge only extrapolates).
vec3 intersect_triangle(vec3 origin, vec3 dir, vec3 p0, vec3 p1, vec3 p2) {
    vec3 e1 = p1 - p0;
    vec3 e2 = p2 - p0;
    vec3 pv = cross(dir, e2);
    float det = dot(e1, pv);
    if (abs(det) < 1e-20) {
        // Seen exactly edge-on (the rasterizer covered it anyway): its center.
        return vec3(dot(p0 + (e1 + e2) / 3.0 - origin, dir), 1.0 / 3.0, 1.0 / 3.0);
    }
    float inv = 1.0 / det;
    vec3 tv = origin - p0;
    float b1 = dot(tv, pv) * inv;
    vec3 qv = cross(tv, e1);
    float b2 = dot(dir, qv) * inv;
    return vec3(dot(e2, qv) * inv, b1, b2);
}

bool raster_primary(ivec2 pixel, vec3 origin, vec3 dir, out int mesh, out int instance,
                    out int prim, out vec2 bary, out float t, out mat4x3 object_to_world) {
    mesh = 0;
    instance = 0;
    prim = 0;
    bary = vec2(0.0);
    t = 0.0;
    object_to_world = mat4x3(1.0);
    uvec2 vis = imageLoad(gb_visibility, pixel).xy;
    if (vis.x == 0u) {
        return false;  // cleared to 0: no triangle drawn here, the sky
    }
    instance = int(vis.x - 1u);
    prim = int(vis.y);
    TlasInstance ti = TlasInstances(pc.instances_address).inst[instance];
    mesh = int(ti.custom_index_mask & 0xFFFFFFu);
    // Rows -> GLSL's column-major mat4x3 (4 columns of vec3: the 3 axes + translation).
    object_to_world = transpose(mat3x4(ti.rows[0], ti.rows[1], ti.rows[2]));
    MeshInfo info = mesh_infos[mesh];
    uvec3 idx = load_indices(info, prim);
    vec3 p0 = object_to_world * vec4(load_position(info, idx.x), 1.0);
    vec3 p1 = object_to_world * vec4(load_position(info, idx.y), 1.0);
    vec3 p2 = object_to_world * vec4(load_position(info, idx.z), 1.0);
    vec3 hit = intersect_triangle(origin, dir, p0, p1, p2);
    t = hit.x;
    bary = hit.yz;
    return true;
}
#endif

// --- Ray traced reflections (docs/learn/19-rt-reflections.md) ---
//
// The specular ambient above (sky gradient in the mirror direction) knows nothing about
// geometry: a metal sphere indoors reflects the *sky*, and the glossy floor shows no
// walls. For smooth-enough surfaces we instead trace one reflection ray per pixel and
// shade what it hits. One ray estimates an integral over the whole GGX lobe, so the
// result is noisy (more so the wider the lobe, i.e. at mid roughness); the denoiser's
// specular history averages it over frames (docs/learn/14, 19).

// How much of the specular ambient comes from the traced reflection (1) rather than the
// sky-only approximation (0): 1 below `cutoff - REFLECTION_FADE`, falling linearly to 0
// at the cutoff, so there is no visible seam between traced and approximated surfaces.
// CPU copy and tests: pbr.rs `reflection_blend`.
const float REFLECTION_FADE = 0.1;
float reflection_blend(float roughness, float cutoff) {
#ifdef NO_RAY_TRACING
    return 0.0;  // nothing to trace with: the sky approximation everywhere
#else
    if (cutoff <= 0.0) {
        return 0.0;  // reflections off
    }
    return clamp((cutoff - roughness) / REFLECTION_FADE, 0.0, 1.0);
#endif
}

// Sample a GGX microfacet normal from the distribution of *visible* normals (VNDF; Heitz
// 2018, "Sampling the GGX Distribution of Visible Normals"). Everything is in the
// surface's tangent frame (z = normal); `ve` = the view direction there, `alpha` =
// roughness², `u` = two numbers in [0, 1). Why VNDF rather than sampling D(h) directly:
// D(h) happily proposes microfacets that face away from the viewer (wasted samples, or
// huge weights at grazing angles); the VNDF only picks normals the viewer can see, in
// proportion to how much of the pixel they cover, so the weight of every sample is
// F * G2/G1, close to F, and the noise is much lower. CPU copy and tests: pbr.rs
// `sample_ggx_vndf`.
vec3 sample_ggx_vndf(vec3 ve, float alpha, vec2 u) {
    // 1. Stretch the view direction: GGX with roughness alpha is a unit hemisphere
    //    squashed by alpha in x and y; in the stretched space it *is* the hemisphere.
    vec3 vh = normalize(vec3(alpha * ve.x, alpha * ve.y, ve.z));
    // 2. An orthonormal frame around vh.
    float lensq = vh.x * vh.x + vh.y * vh.y;
    vec3 t1 = lensq > 0.0 ? vec3(-vh.y, vh.x, 0.0) * inversesqrt(lensq) : vec3(1.0, 0.0, 0.0);
    vec3 t2 = cross(vh, t1);
    // 3. A point on the projected (visible) half disk: uniform disk, then the half that
    //    the viewer cannot see is folded onto the visible part.
    float r = sqrt(u.x);
    float phi = 2.0 * PI * u.y;
    float p1 = r * cos(phi);
    float p2 = r * sin(phi);
    float s = 0.5 * (1.0 + vh.z);
    p2 = (1.0 - s) * sqrt(max(1.0 - p1 * p1, 0.0)) + s * p2;
    // 4. Lift it onto the hemisphere, and 5. unstretch back to the real microfacet normal.
    vec3 nh = p1 * t1 + p2 * t2 + sqrt(max(1.0 - p1 * p1 - p2 * p2, 0.0)) * vh;
    return normalize(vec3(alpha * nh.x, alpha * nh.y, max(nh.z, 1e-6)));
}

#ifndef NO_RAY_TRACING
// --- Secondary rays (reflections, GI probe rays): closest hit + a simplified material ---

// What a secondary ray hit: enough to rebuild the surface (secondary_surface).
struct SecondaryHit {
    int mesh;
    int instance;
    int prim;
    vec2 bary;
    float t;
    mat4x3 o2w;
    mat3 w2o;
};

// Closest hit along `rdir` from `origin` (alpha-tested geometry is tested like the primary
// ray). `cone_width` / `cone_spread`: the ray cone (meters at the start, radians), for the
// alpha test's texture LOD. False = miss (the sky).
bool trace_secondary(vec3 origin, vec3 rdir, float cone_width, float cone_spread,
                     out SecondaryHit h) {
    h.mesh = 0;
    h.instance = 0;
    h.prim = 0;
    h.bary = vec2(0.0);
    h.t = 0.0;
    h.o2w = mat4x3(1.0);
    h.w2o = mat3(1.0);
    rayQueryEXT q;
    rayQueryInitializeEXT(q, u_tlas, gl_RayFlagsNoneEXT, 0xFF, origin, 0.0, rdir, FAR);
    while (rayQueryProceedEXT(q)) {
        if (rayQueryGetIntersectionTypeEXT(q, false) ==
                gl_RayQueryCandidateIntersectionTriangleEXT &&
            alpha_test(rayQueryGetIntersectionInstanceCustomIndexEXT(q, false),
                       rayQueryGetIntersectionPrimitiveIndexEXT(q, false),
                       rayQueryGetIntersectionBarycentricsEXT(q, false),
                       rayQueryGetIntersectionObjectToWorldEXT(q, false), rdir,
                       cone_width + cone_spread * rayQueryGetIntersectionTEXT(q, false))) {
            rayQueryConfirmIntersectionEXT(q);
        }
    }
    if (rayQueryGetIntersectionTypeEXT(q, true) != gl_RayQueryCommittedIntersectionTriangleEXT) {
        return false;
    }
    h.mesh = rayQueryGetIntersectionInstanceCustomIndexEXT(q, true);
    h.instance = rayQueryGetIntersectionInstanceIdEXT(q, true);
    h.prim = rayQueryGetIntersectionPrimitiveIndexEXT(q, true);
    h.bary = rayQueryGetIntersectionBarycentricsEXT(q, true);
    h.t = rayQueryGetIntersectionTEXT(q, true);
    h.o2w = rayQueryGetIntersectionObjectToWorldEXT(q, true);
    h.w2o = mat3(rayQueryGetIntersectionWorldToObjectEXT(q, true));
    return true;
}

// The surface a secondary ray hit, with a simplified material: base color/emissive
// textures at a coarse LOD, interpolated normal without normal map, metallic/roughness
// factors without their texture (roughness at least 0.3, 0.15 for the image's reflection
// rays: a hit point is seen through a blurry lobe, and a sharp highlight there would only
// add fireflies). `g`: the geometric normal flipped to face the ray's origin; `front`:
// false if the ray hit the triangle's back side (its unflipped normal points along the
// ray: GI probes inside walls see those).
void secondary_surface(SecondaryHit h, vec3 rdir, float cone_width, float cone_spread,
                       out Surface s, out vec3 emissive, out vec3 g, out bool front) {
    MeshInfo info = mesh_infos[h.mesh];
    Material mat = MaterialRef(info.material_address).m;
    InstanceData idata = instance_data[h.instance];
    uvec3 idx = load_indices(info, h.prim);
    vec3 p0 = load_position(info, idx.x);
    vec3 p1 = load_position(info, idx.y);
    vec3 p2 = load_position(info, idx.z);
    Attributes ab = Attributes(info.attribute_address);
    vec3 w = vec3(1.0 - h.bary.x - h.bary.y, h.bary.x, h.bary.y);
    vec3 n_obj = load_normal(ab, idx.x) * w.x + load_normal(ab, idx.y) * w.y
               + load_normal(ab, idx.z) * w.z;
    vec2 uv0, uv1, uv2;
    corner_uvs(info, mat, idx, p0, p1, p2, h.o2w, uv0, uv1, uv2);
    vec2 uv = uv0 * w.x + uv1 * w.y + uv2 * w.z;
    mat3 m = mat3(h.o2w);
    vec3 n = normalize(n_obj * h.w2o);
    vec3 e1 = m * (p1 - p0);
    vec3 e2 = m * (p2 - p0);
    g = normalize(cross(e1, e2));
    // The interpolated vertex normal says which side is "outside" (glTF winding is not
    // reliable for that after a mirroring transform; the normals are).
    front = dot(n, rdir) < 0.0;
    if (dot(g, rdir) > 0.0) {
        g = -g;
    }
    if (dot(n, g) < 0.0) {
        n = -n;
    }
    // Coarse texture LOD: the cone has widened over the path, and the result is blurred
    // anyway (denoiser, probe averaging): a small mip is cheaper and less noisy.
    float lod = cone_lod_base(uv0, uv1, uv2, e1, e2, cone_width + cone_spread * h.t,
                              dot(g, rdir)) + 1.0;
    vec3 factor = mix(mat.base_color.rgb, idata.color_override.rgb, idata.color_override.a);
    vec3 base_color = factor * sample_texture(mat.textures.x, uv, lod).rgb * idata.tint.rgb;
    float metallic = idata.surface_override.y >= 0.0 ? idata.surface_override.y : mat.params.x;
    float roughness = idata.surface_override.x >= 0.0 ? idata.surface_override.x : mat.params.y;
    emissive = mat.emissive.rgb * sample_texture(mat.textures2.x, uv, lod).rgb;
    if (idata.emissive_override.w > 0.5) {
        emissive = idata.emissive_override.rgb;
    }
    s.n = n;
    s.base_color = base_color;
    s.metallic = clamp(metallic, 0.0, 1.0);
    s.roughness = clamp(roughness, g_mirror_hit ? MIRROR_HIT_MIN_ROUGHNESS : 0.3, 1.0);
}

// The radiance a reflection ray brings back: the sky if it misses, else its hit shaded
// with the simplified material of secondary_surface, direct light with one shadow ray per
// light, and the indirect light there (GI probes, or the hemisphere ambient). No second
// reflection bounce: a mirror seen in a mirror shows the rough approximation.
// `cone_width`: the footprint (meters) of the ray cone where the reflection starts;
// `cone_spread`: how fast it widens along the reflected ray (radians).
// `hit_t`: how far the reflected ray went (meters; REFLECTION_MISS_DISTANCE for the sky).
// The denoiser needs it to find where the *reflected* point was last frame (virtual
// motion, docs/learn/19).
// `highlights`: include the lights' highlights on the hit surface. Off by default: seen in a
// glossy metal, a lamp's highlight on another metal is tiny and very bright, so one pixel's
// ray finds it and its neighbors' rays miss it, and that is the noisiest thing in the image
// (docs/learn/19, "Highlights inside reflections").
vec3 trace_reflection(vec3 origin, vec3 rdir, float cone_width, float cone_spread,
                      ivec2 pixel, bool highlights, out float hit_t) {
    hit_t = REFLECTION_MISS_DISTANCE;
    SecondaryHit h;
    if (!trace_secondary(origin, rdir, cone_width, cone_spread, h)) {
        // Miss: the sky (the same blurred-by-nothing sky a mirror shows). This is also the
        // fallback outside the cutoff, so the two agree where they blend.
        return sky_background(rdir) * env_horizon.w;
    }
    hit_t = h.t;
    Surface s;
    vec3 emissive, g;
    bool front;
    g_mirror_hit = true;
    secondary_surface(h, rdir, cone_width, cone_spread, s, emissive, g, front);

    vec3 hit = origin + h.t * rdir;
    vec3 v = -rdir;
    vec3 diffuse = vec3(0.0);
    vec3 specular = vec3(0.0);
    // A pure metal has no diffuse light, so without highlights the lights add nothing to it:
    // skip them all, with their shadow rays.
    if (highlights || s.metallic < 1.0) {
        g_reflection_hit = true;
        direct_light(hit, g, v, s, cone_width + cone_spread * h.t, pixel, diffuse, specular);
        g_reflection_hit = false;
    }
    g_mirror_hit = false;
    if (!highlights) {
        specular = vec3(0.0);
    }
    vec3 albedo = s.base_color * (1.0 - s.metallic);
    float n_dot_v = max(dot(s.n, v), 1e-4);
    vec3 f0 = mix(vec3(DIELECTRIC_F0), s.base_color, s.metallic);
    vec3 spec_weight = env_brdf_approx(f0, s.roughness, n_dot_v);
    // The indirect light around the normal for both lobes (a sky-reflecting metal seen in
    // a reflection indoors would leak blue): GI probes where the volume covers the hit
    // (no sky indoors at all), else the hemisphere ambient.
    vec3 indirect, unused;
    indirect_light(hit, g, v, s.n, s.n, GI_LOOKUP_CHEAP, gi_params.w, indirect, unused);
    vec3 ambient = indirect * (albedo * (1.0 - spec_weight) + spec_weight);
    return diffuse * albedo + specular + ambient + emissive;
}
#endif  // !NO_RAY_TRACING

#ifndef SCENE_SHADING_NO_MAIN
// A probe sphere (debug view) covers this pixel: write it like an emissive surface of its
// own (object id 0xFFFFFFFF, never the same as a mesh's), static (its motion vector is the
// camera's alone), so the denoiser and TAA treat it as an ordinary opaque object.
void write_probe_sphere(ivec2 pixel, vec3 p, float view_depth, vec3 n, vec3 color) {
    imageStore(lit_diffuse, pixel, vec4(0.0));
    imageStore(lit_specular, pixel, vec4(0.0));
    imageStore(refl_weight, pixel, vec4(0.0));
    imageStore(lit_base, pixel, vec4(color, 1.0));
    imageStore(gb_albedo, pixel, vec4(0.0, 0.0, 0.0, 1.0));
    imageStore(gb_depth_normal[pc.parity], pixel, uvec4(encode_depth_normal(view_depth, n), 0u, 0u));
    imageStore(gb_object[pc.parity], pixel, uvec4(0xFFFFFFFFu, 0u, 0u, 0u));
    vec4 clip = pc.prev_view_proj * vec4(p, 1.0);
    vec4 motion = vec4(1e4, 1e4, 0.0, 0.0);
    if (clip.w > 1e-6) {
        vec2 prev_pixel = (clip.xy / clip.w * 0.5 + 0.5) * vec2(pc.render_size);
        motion = vec4(prev_pixel - (vec2(pixel) + 0.5 + pc.jitter), clip.w, 0.0);
    }
    imageStore(gb_motion, pixel, motion);
}

void main() {
    ivec2 pixel = ivec2(gl_GlobalInvocationID.xy);
    // Not imageSize(): the editor shows the scene in a smaller viewport rectangle, and we
    // trace only that many pixels (into the image's top-left corner).
    ivec2 size = ivec2(pc.render_size);
    // Gradient pass: one invocation per 3x3 stratum (dispatched at a third of the size).
    ivec2 stratum = pixel;
    if (pc.gradient_mode != 0u) {
        pixel = gradient_pixel(uvec2(stratum), light_info.y);
        if (pixel.x >= size.x || pixel.y >= size.y) {
            if (stratum.x * 3 < size.x && stratum.y * 3 < size.y) {
                store_gradient(stratum, vec4(0.0));
            }
            return;
        }
    }
    if (pixel.x >= size.x || pixel.y >= size.y) {
        return;
    }

    // Pixel center -> NDC -> camera space -> world space (see docs/learn/03). With TAA
    // `inv_proj` is jittered: this "center" is really at pixel + 0.5 + pc.jitter of the
    // unjittered image (post/math.rs `jittered_projection`).
    vec2 ndc = (vec2(pixel) + 0.5) / vec2(size) * 2.0 - 1.0;
    if (pc.gradient_mode != 0u) {
        // Last frame's sample position of this pixel (TracePushConstants::gradient_offset).
        ndc = (vec2(pixel) + 0.5 + pc.gradient_offset) / vec2(size) * 2.0 - 1.0;
    }
    vec3 origin = (pc.inv_view * vec4(0.0, 0.0, 0.0, 1.0)).xyz;
    vec4 target = pc.inv_proj * vec4(ndc, 1.0, 1.0);
    vec3 dir = normalize((pc.inv_view * vec4(normalize(target.xyz / target.w), 0.0)).xyz);

    // --- Primary visibility: which triangle of which instance does this pixel see? ---
    int mesh = 0;
    int instance = 0;
    int prim = 0;
    vec2 bary = vec2(0.0);
    float t = 0.0;
    mat4x3 object_to_world = mat4x3(1.0);
    mat3 world_to_object = mat3(1.0);
#ifdef RASTER_PRIMARY
    // The raster pass already answered that question (see raster_primary()).
    bool found = raster_primary(pixel, origin, dir, mesh, instance, prim, bary, t,
                                object_to_world);
    // M^-1 of the 3x3 part: what the ray query's WorldToObject matrix holds (the
    // translation column is irrelevant for normals).
    world_to_object = inverse(mat3(object_to_world));
#else
    // No gl_RayFlagsOpaqueEXT: alpha-tested (non-opaque) geometry must come back to us as
    // candidates. Opaque BLAS geometry is still committed by the hardware directly.
    rayQueryEXT query;
    rayQueryInitializeEXT(query, u_tlas, gl_RayFlagsNoneEXT, 0xFF, origin, 0.001, dir, FAR);
    while (rayQueryProceedEXT(query)) {
        if (rayQueryGetIntersectionTypeEXT(query, false) ==
                gl_RayQueryCandidateIntersectionTriangleEXT &&
            alpha_test(rayQueryGetIntersectionInstanceCustomIndexEXT(query, false),
                       rayQueryGetIntersectionPrimitiveIndexEXT(query, false),
                       rayQueryGetIntersectionBarycentricsEXT(query, false),
                       rayQueryGetIntersectionObjectToWorldEXT(query, false), dir,
                       pc.pixel_spread * rayQueryGetIntersectionTEXT(query, false))) {
            rayQueryConfirmIntersectionEXT(query);
        }
    }
    bool found = rayQueryGetIntersectionTypeEXT(query, true) ==
                 gl_RayQueryCommittedIntersectionTriangleEXT;
    if (found) {
        mesh = rayQueryGetIntersectionInstanceCustomIndexEXT(query, true);
        instance = rayQueryGetIntersectionInstanceIdEXT(query, true);
        prim = rayQueryGetIntersectionPrimitiveIndexEXT(query, true);
        bary = rayQueryGetIntersectionBarycentricsEXT(query, true);
        t = rayQueryGetIntersectionTEXT(query, true);
        object_to_world = rayQueryGetIntersectionObjectToWorldEXT(query, true);
        world_to_object = mat3(rayQueryGetIntersectionWorldToObjectEXT(query, true));
    }
#endif

    // Debug: the GI probes as spheres in front of whatever the pixel sees (docs/learn/20).
    if (pc.gradient_mode == 0u && gi_params2.y > 0.0) {
        vec3 sphere_color, sphere_n;
        float ts = gi_probe_spheres(origin, dir, found ? t : FAR, sphere_color, sphere_n);
        if (ts > 0.0) {
            write_probe_sphere(pixel, origin + ts * dir, ts * dot(dir, -pc.inv_view[2].xyz),
                               sphere_n, sphere_color);
            return;
        }
    }

    if (found) {
        // --- Which triangle, of which mesh? (found above) ---
        MeshInfo info = mesh_infos[mesh];
        Material mat = MaterialRef(info.material_address).m;
        InstanceData idata = instance_data[instance];

        // --- Fetch the three vertices through buffer references ---
        uvec3 idx = load_indices(info, prim);
        vec3 p0 = load_position(info, idx.x);
        vec3 p1 = load_position(info, idx.y);
        vec3 p2 = load_position(info, idx.z);
        Attributes ab = Attributes(info.attribute_address);
        // Barycentrics (b1, b2) weight vertices 1 and 2; vertex 0 gets the rest.
        vec3 w = vec3(1.0 - bary.x - bary.y, bary.x, bary.y);
        vec3 n_obj = load_normal(ab, idx.x) * w.x + load_normal(ab, idx.y) * w.y
                   + load_normal(ab, idx.z) * w.z;
        vec4 t_obj = load_tangent(ab, idx.x) * w.x + load_tangent(ab, idx.y) * w.y
                   + load_tangent(ab, idx.z) * w.z;
        vec2 uv0, uv1, uv2;
        corner_uvs(info, mat, idx, p0, p1, p2, object_to_world, uv0, uv1, uv2);
        vec2 uv = uv0 * w.x + uv1 * w.y + uv2 * w.z;

        // --- Object space -> world space ---
        // Normals need the inverse transpose of the object-to-world matrix M (or a
        // non-uniform scale would tilt them): `n * W2O` is exactly that, since W2O = M^-1
        // and a row vector times a matrix multiplies by its transpose. Tangents and edges
        // are *directions along* the surface: they transform with M itself.
        mat3 m = mat3(object_to_world);
        vec3 n = normalize(n_obj * world_to_object);
        vec3 e1 = m * (p1 - p0);
        vec3 e2 = m * (p2 - p0);
        vec3 g = normalize(cross(e1, e2));

        // --- Tangent frame (T along growing u, B along growing v, N) ---
        vec3 tangent;
        vec3 bitangent;
        vec2 d1 = uv1 - uv0;
        vec2 d2 = uv2 - uv0;
        float det = d1.x * d2.y - d2.x * d1.y;
        if (mat.params2.y <= 0.0 && dot(t_obj.xyz, t_obj.xyz) > 1e-8) {
            // From the vertices (file or MikkTSpace): glTF's bitangent convention.
            tangent = normalize(m * t_obj.xyz);
            tangent = normalize(tangent - n * dot(n, tangent));
            bitangent = cross(n, tangent) * (t_obj.w < 0.0 ? -1.0 : 1.0);
        } else if (abs(det) > 1e-12) {
            // Per triangle, from how positions change with the UVs (dP/du, dP/dv):
            // world UVs, or a mesh without tangents.
            vec3 du = (e1 * d2.y - e2 * d1.y) / det;
            vec3 dv = (e2 * d1.x - e1 * d2.x) / det;
            tangent = normalize(du - n * dot(n, du));
            bitangent = cross(n, tangent);
            if (dot(bitangent, dv) < 0.0) {
                bitangent = -bitangent;
            }
        } else {
            orthonormal_basis(n, tangent, bitangent);
        }
        // We see both faces of every triangle (culling is disabled per instance). If we
        // hit a back face, flip the whole frame so it faces the viewer (glTF does the
        // same for double-sided materials).
        if (dot(g, dir) > 0.0) {
            g = -g;
        }
        if (dot(n, g) < 0.0) {
            n = -n;
            tangent = -tangent;
            bitangent = -bitangent;
        }

        // --- Material ---
        float cone_width = pc.pixel_spread * t;
        float lod = cone_lod_base(uv0, uv1, uv2, e1, e2, cone_width, dot(g, dir));
        // Base color: the factor (or the entity's override, blended by its alpha) times
        // the texture (sRGB, decoded to linear by the format) times the player tint.
        vec3 factor = mix(mat.base_color.rgb, idata.color_override.rgb, idata.color_override.a);
        vec3 base_color = factor * sample_texture(mat.textures.x, uv, lod).rgb * idata.tint.rgb;
        // Metallic in blue, roughness in green (glTF's channel assignment).
        vec4 mr = sample_texture(mat.textures.y, uv, lod);
        float metallic = mat.params.x * mr.b;
        float roughness = mat.params.y * mr.g;
        if (idata.surface_override.x >= 0.0) {
            roughness = idata.surface_override.x;
        }
        if (idata.surface_override.y >= 0.0) {
            metallic = idata.surface_override.y;
        }
        // Normal map: tangent-space vector in [0, 1] -> [-1, 1]; scale bends x and y.
        vec3 tn = sample_texture(mat.textures.z, uv, lod).xyz * 2.0 - 1.0;
        tn.xy *= mat.params.z;
        vec3 n_mapped = normalize(tangent * tn.x + bitangent * tn.y + n * max(tn.z, 1e-3));
        vec3 v = -dir;
        // A normal map can tilt the normal away from the viewer at grazing angles, which
        // has no sensible shading: pull it back just in front of the view direction.
        float nv = dot(n_mapped, v);
        if (nv < 0.01) {
            n_mapped = normalize(n_mapped + v * (0.01 - nv));
        }
        float occlusion = mix(1.0, sample_texture(mat.textures.w, uv, lod).r, mat.params.w);
        vec3 emissive = mat.emissive.rgb * sample_texture(mat.textures2.x, uv, lod).rgb;
        if (idata.emissive_override.w > 0.5) {
            emissive = idata.emissive_override.rgb;
        }

        Surface s;
        s.n = n_mapped;
        s.base_color = base_color;
        s.metallic = clamp(metallic, 0.0, 1.0);
        s.roughness = clamp(roughness, MIN_ROUGHNESS, 1.0);

        // --- Lighting ---
        vec3 hit = origin + t * dir;
        if (pc.gradient_mode != 0u) {
            gradient_pass(stratum, pixel, hit, g, v, s, cone_width, idata, mesh);
            return;
        }
        vec3 direct_diffuse, direct_specular;
        direct_light(hit, g, v, s, cone_width, pixel, direct_diffuse, direct_specular);

        // Indirect ("ambient") light, weighted by the split-sum environment BRDF and
        // darkened by the occlusion texture (docs/learn/13):
        // - diffuse: the DDGI probes' irradiance around the normal (docs/learn/20), or,
        //   with GI off / outside the volume, the flat hemisphere light;
        // - specular, where no reflection ray is traced (rough surfaces above the cutoff,
        //   or reflections off): the sky gradient in the mirror direction blurred toward
        //   the hemisphere average as roughness grows, *replaced by the probes'
        //   irradiance along the mirror direction* inside the GI volume. That is a very
        //   blurry reflection of the real surroundings (Lumen reuses its GI cache for
        //   rough reflections the same way), instead of a sky that may not be there
        //   (indoors). Mirrors and glossy surfaces get traced rays (docs/learn/19).
        float n_dot_v = max(dot(s.n, v), 1e-4);
        vec3 f0 = mix(vec3(DIELECTRIC_F0), s.base_color, s.metallic);
        vec3 spec_weight = env_brdf_approx(f0, s.roughness, n_dot_v);
        // Ray traced reflection (docs/learn/19) for smooth surfaces, blended with the sky
        // approximation near the cutoff. The traced part is *noisy* (one ray per pixel),
        // so it goes into lit_specular, which the denoiser accumulates over frames; the
        // noise-free sky part stays in lit_base.
        float blend = reflection_blend(s.roughness, pc.reflection_cutoff);
        vec3 r = reflect(dir, s.n);
        vec3 env = mix(sky_background(r) * env_horizon.w, hemisphere_ambient(r), s.roughness);
        vec3 indirect, gi_along_r;
        // The GI along r is only needed where the approximation is used (blend < 1).
        float gi_weight = indirect_light(hit, g, v, s.n, r,
                                         blend < 1.0 ? GI_LOOKUP_DIR2 : GI_LOOKUP_DIFFUSE,
                                         gi_params.w,
                                         indirect, gi_along_r);
        env = mix(env, gi_along_r, gi_weight);
        vec3 diffuse_ambient = indirect * s.base_color * (1.0 - s.metallic)
                             * (1.0 - spec_weight);

        vec3 reflection = vec3(0.0);
        // 0 = "no traced reflection here": the denoiser then uses the surface's motion.
        float reflection_distance = 0.0;
        // The raw sample for neighbor reuse (refl_sample / refl_weight in gbuffer.glsl).
        vec3 reflection_incoming = vec3(0.0);
        vec3 reflection_weight = vec3(0.0);
        vec3 reflection_dir = vec3(0.0, 0.0, 1.0);
#ifndef NO_RAY_TRACING
        if (blend > 0.0) {
            // Tangent frame around the shading normal; the view direction in it.
            vec3 rt, rb;
            orthonormal_basis(s.n, rt, rb);
            vec3 ve = vec3(dot(v, rt), dot(v, rb), dot(v, s.n));
            // Blue-noise-like random numbers per pixel and frame (the shadow rays' IGN +
            // golden-ratio sequence, at a "light index" no light uses).
            vec2 u = stbn_sample(pixel, 0u);
            // Pulled toward the mirror direction (Stachowiak 2015's "BRDF bias"): u.x is
            // the squared radius on the disk of visible normals, 0 = the mirror direction.
            // Only the lobe's core is sampled; its rare tail directions are what makes a
            // glossy reflection grainy. CPU copy + tests: pbr.rs `biased_vndf_u`.
            u.x *= 1.0 - pc.reflection_bias;
            vec3 h_local = sample_ggx_vndf(ve, s.roughness * s.roughness, u);
            vec3 h = rt * h_local.x + rb * h_local.y + s.n * h_local.z;
            vec3 rdir = reflect(dir, h);
            // A microfacet can reflect below the surface (grazing view, rough surface):
            // fall back to the mirror direction rather than tracing into the floor.
            if (dot(rdir, g) <= 0.0) {
                rdir = reflect(dir, s.n);
            }
            // The cone keeps its footprint at the hit and widens with the pixel spread
            // plus the lobe's width (alpha, in radians roughly): rougher = blurrier
            // texture fetches at the reflected hit.
            vec3 incoming = trace_reflection(hit + g * SHADOW_BIAS, rdir, cone_width,
                                             pc.pixel_spread + s.roughness * s.roughness, pixel,
                                             pc.reflected_highlights != 0u,
                                             reflection_distance);
            // Firefly clamp: one sample hitting the sun's reflection or an emitter can be
            // 1000x its neighbors; the temporal average would smear it for many frames.
            float l = luminance(incoming);
            incoming *= min(1.0, 16.0 / max(l, 1e-4));
            // Same split-sum weight as the sky approximation (pre-integrated F * G over
            // the lobe): the ray only replaces *what* is reflected, not how much.
            reflection = incoming * spec_weight * occlusion * blend;
            reflection_incoming = incoming;
            reflection_weight = spec_weight * occlusion * blend;
            reflection_dir = rdir;
        }
#endif
        // Where does GI enter the denoiser? Into lit_base, the *unfiltered* part (with
        // the albedo already multiplied in). The probes are smooth in space (8 probes,
        // bilinear atlases) and in time (hysteresis): no per-pixel noise to remove. Fed
        // to lit_diffuse it would be blurred again by the a-trous filter (losing
        // normal-map and contact detail) and accumulated again over frames (extra lag on
        // top of the hysteresis), for nothing. docs/learn/20, "Where GI meets the denoiser".
        vec3 ambient = (diffuse_ambient + env * spec_weight * (1.0 - blend)) * occlusion;

        if (gi_params2.x == 1.0) {
            // Debug view "GI irradiance": the indirect diffuse light alone, as a white
            // surface would show it (no textures, no direct light, no specular).
            direct_diffuse = vec3(0.0);
            direct_specular = vec3(0.0);
            reflection = vec3(0.0);
            reflection_distance = 0.0;
            reflection_weight = vec3(0.0);
            ambient = indirect;
            emissive = vec3(0.0);
        }

        // --- Outputs: split lighting + G-buffer (gbuffer.glsl) ---
        imageStore(lit_diffuse, pixel, vec4(direct_diffuse, 1.0));
        // Alpha carries the reflection's hit distance (was an unused 1.0): the temporal
        // pass reprojects specular history through the *mirror image* of the scene.
        imageStore(lit_specular, pixel, vec4(direct_specular + reflection, reflection_distance));
        // The same ray once more, unweighted, for the reflection resolve pass: a pixel's
        // neighbors re-weight it with *their* BRDF (ratio estimator, docs/learn/19).
        // Skipped with reflections off (the resolve pass does not run then, and it only
        // trusts pixels whose lit_specular.a says a ray was traced this frame).
        if (pc.reflection_cutoff > 0.0) {
            vec2 dir_oct = oct_encode(reflection_dir);
            imageStore(refl_sample, pixel, vec4(reflection_incoming, dir_oct.x));
            imageStore(refl_weight, pixel, vec4(reflection_weight, dir_oct.y));
        }
        imageStore(lit_base, pixel, vec4(ambient + emissive, 1.0));
        imageStore(gb_albedo, pixel, vec4(s.base_color * (1.0 - s.metallic), s.roughness));
        // Linear view depth (distance along the camera's forward axis, not along the ray):
        // what a rasterizer's depth buffer linearizes to, and what clip-space w is.
        vec3 forward = -pc.inv_view[2].xyz;
        float view_depth = t * dot(dir, forward);
        imageStore(gb_depth_normal[pc.parity], pixel,
                   uvec4(encode_depth_normal(view_depth, s.n), 0u, 0u));
        imageStore(gb_object[pc.parity], pixel, uvec4(uint(mesh) + 1u, 0u, 0u, 0u));
        // Motion vector: move the point back with its instance's motion matrix (where it
        // was last frame), project it with last frame's camera, subtract where it is now.
        // Both *unjittered* (prev_view_proj has no jitter; the sample is at pixel + 0.5 +
        // jitter): the motion of the scene alone, 0 for a still camera, so the denoiser
        // and the TAA fetch history at exact texel centers (docs/learn/15).
        vec4 h = vec4(hit, 1.0);
        vec3 prev_hit = vec3(dot(idata.motion[0], h), dot(idata.motion[1], h),
                             dot(idata.motion[2], h));
        vec4 clip = pc.prev_view_proj * vec4(prev_hit, 1.0);
        // Behind last frame's camera: no history (a huge motion lands outside the image).
        vec4 motion = vec4(1e4, 1e4, 0.0, 0.0);
        if (clip.w > 1e-6) {
            vec2 prev_pixel = (clip.xy / clip.w * 0.5 + 0.5) * vec2(size);
            motion = vec4(prev_pixel - (vec2(pixel) + 0.5 + pc.jitter), clip.w, 0.0);
        }
        imageStore(gb_motion, pixel, motion);
    } else {
        if (pc.gradient_mode != 0u) {
            store_gradient(stratum, vec4(0.0));  // sky: no lighting to compare
            return;
        }
        // Sky: only the base color; the G-buffer says "nothing here" (depth 0, id 0).
        imageStore(lit_diffuse, pixel, vec4(0.0));
        imageStore(lit_specular, pixel, vec4(0.0));
        imageStore(refl_weight, pixel, vec4(0.0));
        imageStore(lit_base, pixel, vec4(sky(dir), 1.0));
        imageStore(gb_albedo, pixel, vec4(0.0));
        imageStore(gb_depth_normal[pc.parity], pixel, uvec4(0u));
        imageStore(gb_object[pc.parity], pixel, uvec4(0u));
        // Directions at infinity move with the camera's rotation only (w = 0: no
        // translation). Not used by the denoiser; the TAA reprojects the sky with it.
        vec4 clip = pc.prev_view_proj * vec4(dir, 0.0);
        vec4 motion = vec4(1e4, 1e4, 0.0, 0.0);
        if (clip.w > 1e-6) {
            vec2 prev_pixel = (clip.xy / clip.w * 0.5 + 0.5) * vec2(size);
            motion = vec4(prev_pixel - (vec2(pixel) + 0.5 + pc.jitter), 0.0, 0.0);
        }
        imageStore(gb_motion, pixel, motion);
    }
}
#endif  // SCENE_SHADING_NO_MAIN
