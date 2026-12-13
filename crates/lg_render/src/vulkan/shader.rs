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

/// SPIR-V of `shaders/rt_triangle.comp`.
pub const RT_TRIANGLE_COMP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/rt_triangle.comp.spv"));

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
    use super::RT_TRIANGLE_COMP;

    #[test]
    fn embedded_shader_is_spirv() {
        let words = ash::util::read_spv(&mut std::io::Cursor::new(RT_TRIANGLE_COMP)).unwrap();
        assert_eq!(words[0], 0x0723_0203, "SPIR-V magic number");
    }
}
