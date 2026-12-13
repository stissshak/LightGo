// 2D overlay (HUD), fragment stage: runs once per covered pixel and returns its color.
//
// The font atlas is a one-channel (R8) texture: 1.0 where a glyph has ink, 0.0 elsewhere,
// plus one fully inked cell that rectangles and lines sample. Its value multiplies the
// vertex color's alpha, so text and solid shapes go through the same code.
//
// The pipeline's *blend state* (overlay_pass.rs) then mixes our output with what is
// already in the swapchain image (the ray traced frame, earlier overlay shapes):
//     result = src.rgb * src.a + dst.rgb * (1 - src.a)
#version 460

layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec4 v_color;  // linear RGBA

// Combined image sampler: the atlas image plus *how* to read it (nearest filtering, so
// font pixels stay sharp squares; see the sampler in overlay_pass.rs).
layout(set = 0, binding = 0) uniform sampler2D u_atlas;

layout(push_constant) uniform PushConstants {
    vec2 screen_size;
    uint encode_srgb;
} pc;

layout(location = 0) out vec4 out_color;

// Linear -> sRGB transfer curve (the inverse of srgb_to_linear in overlay.rs).
vec3 linear_to_srgb(vec3 c) {
    c = clamp(c, 0.0, 1.0);
    vec3 low = c * 12.92;
    vec3 high = 1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055;
    return mix(high, low, lessThanEqual(c, vec3(0.0031308)));
}

void main() {
    float coverage = texture(u_atlas, v_uv).r;
    vec4 color = vec4(v_color.rgb, v_color.a * coverage);
    // Normally the swapchain is *_SRGB: the hardware encodes our linear output (and blends
    // in linear space) by itself. Only if we had to fall back to a UNORM swapchain must we
    // encode here, or every color would come out too dark.
    if (pc.encode_srgb != 0u) {
        color.rgb = linear_to_srgb(color.rgb);
    }
    out_color = color;
}
