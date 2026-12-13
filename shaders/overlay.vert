// 2D overlay (HUD), vertex stage: the engine's first rasterized draw.
//
// Each vertex arrives from the vertex buffer (see `OverlayVertex` in overlay.rs, 32 bytes:
// pixel position, atlas texture coordinate, linear RGBA color). All we do is move the
// position from pixels to *normalized device coordinates* (NDC), the space the rasterizer
// works in: x and y from -1 to +1 across the viewport.
//
// Vulkan's NDC has (-1, -1) at the TOP-left and +y pointing DOWN, exactly like screen
// pixels. So pixel (0, 0) -> NDC (-1, -1) and pixel (w, h) -> NDC (+1, +1), with no flip.
// (OpenGL's NDC has +y up; code ported from OpenGL often flips y here by mistake.)
#version 460

layout(location = 0) in vec2 in_pos;    // pixels, top-left origin
layout(location = 1) in vec2 in_uv;     // atlas coordinates, 0..1
layout(location = 2) in vec4 in_color;  // linear RGBA

// Push constants: a few bytes of data stored right in the command buffer, the cheapest
// way to pass per-draw values. Must match `OverlayPushConstants` in overlay_pass.rs and
// the block in overlay.frag (both stages share one range).
layout(push_constant) uniform PushConstants {
    vec2 screen_size;  // render target size in pixels
    uint encode_srgb;  // 1 if the target is NOT an *_SRGB format (see overlay.frag)
} pc;

// Outputs are interpolated across the triangle and arrive in the fragment shader.
layout(location = 0) out vec2 v_uv;
layout(location = 1) out vec4 v_color;

void main() {
    vec2 ndc = in_pos / pc.screen_size * 2.0 - 1.0;
    // z = 0 (no depth test), w = 1 (no perspective: this is flat 2D).
    gl_Position = vec4(ndc, 0.0, 1.0);
    v_uv = in_uv;
    v_color = in_color;
}
