// egui (editor GUI), fragment stage.
//
// egui works in *gamma* (sRGB-encoded) space with *premultiplied* alpha: its vertex colors
// and texture texels are sRGB bytes whose rgb is already multiplied by alpha. We multiply
// vertex color and texel in that space (as egui's own renderers do), then:
//
// - Swapchain is *_SRGB (the normal case): the hardware encodes our output from linear to
//   sRGB and blends in linear space. So we decode gamma -> linear here, or everything would
//   be encoded twice (washed out). Blending in linear space instead of gamma space makes
//   anti-aliased edges a touch different from egui's reference look; invisible in practice.
// - Swapchain is UNORM (fallback): output the gamma values as they are.
//
// Blending (egui_pass.rs) is premultiplied "over": out = src + dst * (1 - src.a).
#version 460

layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec4 v_color;

layout(set = 0, binding = 0) uniform sampler2D u_texture;

layout(push_constant) uniform PushConstants {
    vec2 screen_size_points;
    uint output_linear;
} pc;

layout(location = 0) out vec4 out_color;

// sRGB transfer curve, decode direction (the inverse of linear_to_srgb in overlay.frag).
vec3 srgb_to_linear(vec3 c) {
    vec3 low = c / 12.92;
    vec3 high = pow((c + 0.055) / 1.055, vec3(2.4));
    return mix(high, low, lessThanEqual(c, vec3(0.04045)));
}

void main() {
    // The texture is R8G8B8A8_UNORM, not _SRGB, so sampling returns the stored gamma
    // values unchanged, which is what egui's math expects.
    vec4 color = v_color * texture(u_texture, v_uv);
    if (pc.output_linear != 0u) {
        color.rgb = srgb_to_linear(color.rgb);
    }
    out_color = color;
}
