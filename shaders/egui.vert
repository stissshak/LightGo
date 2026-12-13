// egui (editor GUI), vertex stage. See crates/lg_render/src/egui_pass.rs and
// docs/learn/11-editor.md.
//
// Like overlay.vert, but positions arrive in *points* (logical pixels) rather than
// physical pixels: egui lays out in points so text has the same physical size on a 100%
// and a 200% display. Dividing by the screen size in points gives the same NDC either way.
#version 460

layout(location = 0) in vec2 in_pos;    // points, top-left origin
layout(location = 1) in vec2 in_uv;     // texture coordinates, 0..1
layout(location = 2) in vec4 in_color;  // R8G8B8A8_UNORM: premultiplied sRGB ("gamma") color

// Must match `EguiPushConstants` in egui_pass.rs and the block in egui.frag.
layout(push_constant) uniform PushConstants {
    vec2 screen_size_points;
    uint output_linear;  // 1 if the target is *_SRGB (see egui.frag)
} pc;

layout(location = 0) out vec2 v_uv;
layout(location = 1) out vec4 v_color;

void main() {
    vec2 ndc = in_pos / pc.screen_size_points * 2.0 - 1.0;
    gl_Position = vec4(ndc, 0.0, 1.0);
    v_uv = in_uv;
    v_color = in_color;
}
