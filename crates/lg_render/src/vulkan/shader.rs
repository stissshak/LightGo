//! SPIR-V shaders embedded in the binary, and `VkShaderModule` creation.
//!
//! `build.rs` compiles `shaders/*.comp` (etc.) to SPIR-V in `OUT_DIR`; `include_bytes!`
//! embeds the result here. SPIR-V is a stream of 32-bit words, but `include_bytes!` only
//! guarantees 1-byte alignment, so we must copy into a `Vec<u32>` (via
//! [`ash::util::read_spv`], which also checks the length and byte order) before handing it
//! to Vulkan, which requires 4-byte-aligned code.

use std::io::Cursor;

use anyhow::{Context, Result};
use ash::vk;

/// SPIR-V of `shaders/rt_scene.comp`.
pub const RT_SCENE_COMP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/rt_scene.comp.spv"));
/// SPIR-V of `shaders/hybrid_shade.comp` (the raster path's shading pass).
pub const HYBRID_SHADE_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/hybrid_shade.comp.spv"));
/// SPIR-V of `shaders/reference_pt.comp` (the reference path tracer, `reference/`).
pub const REFERENCE_PT_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/reference_pt.comp.spv"));
/// SPIR-V of the DDGI passes (`shaders/gi_*.comp`, see `gi/mod.rs`).
pub const GI_TRACE_COMP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/gi_trace.comp.spv"));
pub const GI_UPDATE_IRRADIANCE_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/gi_update_irradiance.comp.spv"));
pub const GI_UPDATE_DISTANCE_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/gi_update_distance.comp.spv"));
pub const GI_PROBE_STATE_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/gi_probe_state.comp.spv"));
/// SPIR-V of the raster visibility pass (`shaders/gbuffer_raster.*`, `raster_pass.rs`).
pub const GBUFFER_RASTER_VERT: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/gbuffer_raster.vert.spv"));
pub const GBUFFER_RASTER_FRAG: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/gbuffer_raster.frag.spv"));
/// SPIR-V of the denoiser passes (`shaders/denoise_*.comp`, see `denoise/pass.rs`).
pub const DENOISE_TEMPORAL_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/denoise_temporal.comp.spv"));
pub const DENOISE_VARIANCE_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/denoise_variance.comp.spv"));
pub const DENOISE_ATROUS_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/denoise_atrous.comp.spv"));
pub const DENOISE_GRADIENT_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/denoise_gradient.comp.spv"));
/// The reflection resolve pass (neighbor ray reuse, docs/learn/19).
pub const DENOISE_REFLECT_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/denoise_reflect.comp.spv"));
pub const DENOISE_COMPOSITE_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/denoise_composite.comp.spv"));
/// Auto exposure: the histogram -> exposure step (docs/learn/30, `exposure/pass.rs`).
pub const EXPOSURE_ADAPT_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/exposure_adapt.comp.spv"));
/// SPIR-V of the anti-aliasing / upscaling / sharpening passes (`shaders/post_*.comp`,
/// see `post/pass.rs`).
pub const POST_TAA_COMP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/post_taa.comp.spv"));
pub const POST_FXAA_COMP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/post_fxaa.comp.spv"));
pub const POST_SMAA_EDGES_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/post_smaa_edges.comp.spv"));
pub const POST_SMAA_WEIGHTS_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/post_smaa_weights.comp.spv"));
pub const POST_SMAA_BLEND_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/post_smaa_blend.comp.spv"));
pub const POST_UPSCALE_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/post_upscale.comp.spv"));
pub const POST_CAS_COMP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/post_cas.comp.spv"));
/// SPIR-V of `shaders/overlay.vert` (2D overlay, vertex stage).
pub const OVERLAY_VERT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay.vert.spv"));
/// SPIR-V of `shaders/overlay.frag` (2D overlay, fragment stage).
pub const OVERLAY_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay.frag.spv"));
/// SPIR-V of `shaders/egui.vert` (editor GUI, vertex stage; feature `egui`).
#[cfg(feature = "egui")]
pub const EGUI_VERT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/egui.vert.spv"));
/// SPIR-V of `shaders/egui.frag` (editor GUI, fragment stage; feature `egui`).
#[cfg(feature = "egui")]
pub const EGUI_FRAG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/egui.frag.spv"));

/// Create a shader module from SPIR-V bytes. The module can be destroyed as soon as the
/// pipelines using it are created.
pub fn create_module(device: &ash::Device, spirv: &[u8], name: &str) -> Result<vk::ShaderModule> {
    let words = ash::util::read_spv(&mut Cursor::new(spirv))
        .with_context(|| format!("shader '{name}' is not valid SPIR-V"))?;
    let info = vk::ShaderModuleCreateInfo::default().code(&words);
    // SAFETY: `words` is aligned, complete SPIR-V produced by glslc for Vulkan 1.3.
    unsafe { device.create_shader_module(&info, None) }
        .with_context(|| format!("vkCreateShaderModule failed for '{name}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_shaders_are_spirv() {
        for spirv in [
            RT_SCENE_COMP,
            HYBRID_SHADE_COMP,
            GBUFFER_RASTER_VERT,
            GBUFFER_RASTER_FRAG,
            OVERLAY_VERT,
            OVERLAY_FRAG,
            DENOISE_TEMPORAL_COMP,
            DENOISE_VARIANCE_COMP,
            DENOISE_ATROUS_COMP,
            DENOISE_COMPOSITE_COMP,
            DENOISE_GRADIENT_COMP,
            DENOISE_REFLECT_COMP,
            POST_TAA_COMP,
            POST_FXAA_COMP,
            POST_SMAA_EDGES_COMP,
            POST_SMAA_WEIGHTS_COMP,
            POST_SMAA_BLEND_COMP,
            POST_UPSCALE_COMP,
            POST_CAS_COMP,
        ] {
            let words = ash::util::read_spv(&mut std::io::Cursor::new(spirv)).unwrap();
            assert_eq!(words[0], 0x0723_0203, "SPIR-V magic number");
        }
    }
}
