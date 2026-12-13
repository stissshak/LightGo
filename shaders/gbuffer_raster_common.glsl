// Push constants of the raster visibility pass (both stages). Must match
// `RasterPush` in raster_pass.rs (152 bytes, one push per draw = per instance).
layout(push_constant) uniform RasterPush {
    mat4 view_proj;          // world -> clip: jittered (TAA) and reversed-Z
    vec4 rows[3];            // the instance's object -> world matrix, row by row
    uvec2 position_address;  // the mesh's vertex streams (scene.rs GpuMeshInfo)
    uvec2 attribute_address;
    uvec2 index_address;
    uvec2 material_address;  // its material (alpha test)
    uint instance_id;        // index in this frame's TLAS instance list
    float lod_bias;          // texture LOD bias (TAA), as in the RT path
} pc;
