// Raster primary visibility, fragment stage (docs/learn/18). Writes *which* triangle is
// visible (instance id + 1, primitive id) into the visibility buffer; the depth test
// (reversed-Z, GREATER) keeps the nearest. Alpha-tested (MASK) materials discard the
// fragments whose base color alpha is below the cutoff, like the ray tracer's any-hit
// style candidate test.
#version 460
#extension GL_EXT_buffer_reference : require
#extension GL_EXT_buffer_reference_uvec2 : require
// Indexing an unsized texture array needs the descriptor-indexing extension (the index is
// uniform across the draw here, so no nonuniformEXT qualifier is needed).
#extension GL_EXT_nonuniform_qualifier : require

#include "gbuffer_raster_common.glsl"

// The bindless texture array (textures.rs), bound as set 0 here.
layout(set = 0, binding = 0) uniform sampler u_sampler;
layout(set = 0, binding = 1) uniform texture2D u_textures[];

// The fields of scene_shading.glsl's Material this stage needs (same layout).
struct Material {
    vec4 base_color;
    vec4 emissive;
    vec4 params;
    vec4 params2;  // x: alpha cutoff (0 = opaque), y: world UV scale
    uvec4 textures;
    uvec4 textures2;
};
layout(buffer_reference, std430, buffer_reference_align = 16) readonly buffer MaterialRef {
    Material m;
};

layout(location = 0) in vec2 v_uv;
layout(location = 1) flat in uint v_triangle;
layout(location = 0) out uvec2 out_visibility;

void main() {
    Material mat = MaterialRef(pc.material_address).m;
    // World-UV materials (params2.y > 0) are box levels: never alpha tested in practice.
    if (mat.params2.x > 0.0 && mat.params2.y <= 0.0) {
        // texture() with a bias: here the hardware picks the mip level from the screen
        // space derivatives of v_uv across the 2x2 pixel quad (what the ray tracer
        // approximates with ray cones). The slot is the same for the whole draw.
        float alpha = mat.base_color.a
                    * texture(sampler2D(u_textures[mat.textures.x], u_sampler), v_uv,
                              pc.lod_bias).a;
        if (alpha < mat.params2.x) {
            discard;
        }
    }
    out_visibility = uvec2(pc.instance_id + 1u, v_triangle);
}
