// Raster primary visibility, vertex stage (RenderSettings.primary = Raster;
// docs/learn/18-hybrid-rendering.md).
//
// "Vertex pulling": no vertex buffers or input attributes. The pipeline draws
// `index_count` vertices without an index buffer, and each invocation fetches its own
// index, position and UV through the very buffer addresses the ray tracer uses
// (scene.rs `GpuMeshInfo`). So the raster path needs no second copy of the geometry and
// no vertex-format plumbing; and gl_VertexIndex / 3 is exactly the primitive index the
// BLAS and the shading pass use for that triangle. (We pass it as a `flat` output rather
// than reading gl_PrimitiveID in the fragment shader: that built-in needs the
// geometryShader device feature in Vulkan.)
#version 460
#extension GL_EXT_buffer_reference : require
#extension GL_EXT_buffer_reference_uvec2 : require

#include "gbuffer_raster_common.glsl"

layout(buffer_reference, std430, buffer_reference_align = 4) readonly buffer Positions {
    float p[];
};
layout(buffer_reference, std430, buffer_reference_align = 4) readonly buffer Attributes {
    float a[];
};
layout(buffer_reference, std430, buffer_reference_align = 4) readonly buffer Indices {
    uint i[];
};

layout(location = 0) out vec2 v_uv;
// flat: no interpolation, the value of the triangle's provoking (first) vertex, which
// for a non-indexed triangle list is vertex 3k: k = the triangle index.
layout(location = 1) flat out uint v_triangle;

void main() {
    uint index = Indices(pc.index_address).i[gl_VertexIndex];
    Positions pb = Positions(pc.position_address);
    vec4 p = vec4(pb.p[3 * index + 0], pb.p[3 * index + 1], pb.p[3 * index + 2], 1.0);
    // Object -> world with the instance's 3x4 matrix (its rows), then world -> clip with
    // the *jittered*, reversed-Z view-projection (see raster_pass.rs).
    vec3 world = vec3(dot(pc.rows[0], p), dot(pc.rows[1], p), dot(pc.rows[2], p));
    gl_Position = pc.view_proj * vec4(world, 1.0);
    Attributes ab = Attributes(pc.attribute_address);
    v_uv = vec2(ab.a[9 * index + 3], ab.a[9 * index + 4]);
    v_triangle = uint(gl_VertexIndex) / 3u;
}
