//! glTF PBR materials (the "metallic-roughness" model) as plain data.
//!
//! A glTF material describes a surface with a handful of numbers (*factors*), each of
//! which can be multiplied by a *texture* to vary it across the surface:
//!
//! | parameter | factor | texture (channels) | color space |
//! |---|---|---|---|
//! | base color | RGBA | `baseColorTexture` (RGBA) | **sRGB** |
//! | metallic | 0..1 | `metallicRoughnessTexture` (**B**) | linear |
//! | roughness | 0..1 | `metallicRoughnessTexture` (**G**) | linear |
//! | normal | `scale` | `normalTexture` (RGB = tangent-space vector) | linear |
//! | ambient occlusion | `strength` | `occlusionTexture` (**R**) | linear |
//! | emission | RGB (x `emissive_strength`) | `emissiveTexture` (RGB) | **sRGB** |
//!
//! "Color" textures (base color, emissive) store sRGB-encoded values like any photo,
//! "data" textures store plain numbers. The renderer must create the GPU texture with a
//! matching format so the sampler decodes sRGB to linear for us (see
//! `docs/learn/13-pbr-materials.md`, "sRGB vs linear").
//!
//! Alpha: `OPAQUE` ignores it, `MASK` cuts away texels whose alpha is below
//! `alphaCutoff` (leaves, fences), `BLEND` is real transparency. We have no transparency
//! yet, so `BLEND` is drawn like `MASK` with the default cutoff (documented limitation).

use lg_math::{Vec3, Vec4};

/// A texture used by a material: which image of [`crate::SceneAsset::images`].
///
/// Only `TEXCOORD_0` is supported; a texture on another UV set is dropped at load time
/// (with a warning). glTF samplers (wrap modes, filters) are ignored: every texture
/// repeats and is filtered trilinearly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureRef {
    pub image: usize,
}

/// How a material uses its alpha channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AlphaMode {
    /// Alpha is ignored: fully opaque.
    #[default]
    Opaque,
    /// Alpha-tested: alpha `< alpha_cutoff` is a hole (rays pass through), else opaque.
    Mask,
    /// Real transparency in glTF. Drawn as [`AlphaMode::Mask`] for now.
    Blend,
}

impl AlphaMode {
    /// Does the renderer have to alpha test this material (rays may pass through)?
    #[must_use]
    pub fn is_alpha_tested(self) -> bool {
        matches!(self, Self::Mask | Self::Blend)
    }
}

/// One glTF metal/rough material. Defaults ([`Default`]) are the glTF spec's.
#[derive(Debug, Clone, PartialEq)]
pub struct MaterialAsset {
    pub name: String,
    /// Linear RGBA (glTF stores factors in linear space, not sRGB). Multiplies
    /// `base_color_texture`.
    pub base_color: Vec4,
    pub base_color_texture: Option<TextureRef>,
    /// 0 = dielectric (plastic, wood, stone), 1 = metal. Multiplies the texture's blue
    /// channel.
    pub metallic: f32,
    /// 0 = mirror-smooth, 1 = fully rough. Multiplies the texture's green channel.
    pub roughness: f32,
    pub metallic_roughness_texture: Option<TextureRef>,
    /// Tangent-space normal map.
    pub normal_texture: Option<TextureRef>,
    /// Scales the normal map's X and Y (bumpiness). 1 = as authored.
    pub normal_scale: f32,
    /// Ambient occlusion (red channel): how much indirect light reaches each texel.
    pub occlusion_texture: Option<TextureRef>,
    /// 0 = ignore the occlusion texture, 1 = apply it fully.
    pub occlusion_strength: f32,
    /// Emitted light, linear RGB: `emissiveFactor` times `KHR_materials_emissive_strength`
    /// (so it can exceed 1). Multiplies `emissive_texture`.
    pub emissive: Vec3,
    pub emissive_texture: Option<TextureRef>,
    pub alpha_mode: AlphaMode,
    /// `MASK`: alpha below this is cut away.
    pub alpha_cutoff: f32,
    /// glTF: back faces are visible (no culling). We never cull, so this is informational.
    pub double_sided: bool,
    /// LightGo extension (material `extras`: `{"lightgo_world_uv": scale}`): ignore the
    /// mesh's UVs and map textures in *world units* along the faces of a box, `scale`
    /// texture repeats per meter.
    ///
    /// Why: the box-built test level places one shared unit cube with a non-uniform scale
    /// per node (the floor is that cube scaled 40 x 0.5 x 40). Mesh UVs would stretch one
    /// texture over 40 m; world-space UVs keep the texel density constant however a box is
    /// scaled (in a file or live, in the editor). Real models use their own UVs.
    pub world_uv_scale: Option<f32>,
}

impl Default for MaterialAsset {
    /// The glTF spec defaults: white, fully metallic, fully rough, no textures, opaque.
    fn default() -> Self {
        Self {
            name: String::new(),
            base_color: Vec4::ONE,
            base_color_texture: None,
            metallic: 1.0,
            roughness: 1.0,
            metallic_roughness_texture: None,
            normal_texture: None,
            normal_scale: 1.0,
            occlusion_texture: None,
            occlusion_strength: 1.0,
            emissive: Vec3::ZERO,
            emissive_texture: None,
            alpha_mode: AlphaMode::Opaque,
            alpha_cutoff: 0.5,
            double_sided: false,
            world_uv_scale: None,
        }
    }
}

impl MaterialAsset {
    /// A plain, rough, non-metallic material of one color (code-made meshes, tests).
    #[must_use]
    pub fn from_color(name: impl Into<String>, base_color: Vec4) -> Self {
        Self {
            name: name.into(),
            base_color,
            metallic: 0.0,
            roughness: 0.8,
            ..Self::default()
        }
    }

    /// Every texture slot that is in use (to remap image indices).
    pub fn textures_mut(&mut self) -> impl Iterator<Item = &mut TextureRef> {
        [
            &mut self.base_color_texture,
            &mut self.metallic_roughness_texture,
            &mut self.normal_texture,
            &mut self.occlusion_texture,
            &mut self.emissive_texture,
        ]
        .into_iter()
        .flatten()
    }
}

/// Convert one glTF material.
pub(crate) fn read(m: &gltf::Material<'_>) -> MaterialAsset {
    let name = m.name().map_or_else(
        || format!("material {}", m.index().unwrap_or(0)),
        str::to_owned,
    );
    // A texture on another UV set than 0: drop it (we only load TEXCOORD_0) rather than
    // sample it with the wrong coordinates.
    let tex = |info: Option<(gltf::Texture<'_>, u32)>, slot: &str| -> Option<TextureRef> {
        let (texture, set) = info?;
        if set != 0 {
            log::warn!(
                "material '{name}': {slot} uses TEXCOORD_{set}, only TEXCOORD_0 is \
                 supported; texture ignored"
            );
            return None;
        }
        Some(TextureRef {
            image: texture.source().index(),
        })
    };
    let pbr = m.pbr_metallic_roughness();
    let normal = m.normal_texture();
    let occlusion = m.occlusion_texture();
    let alpha_mode = match m.alpha_mode() {
        gltf::material::AlphaMode::Opaque => AlphaMode::Opaque,
        gltf::material::AlphaMode::Mask => AlphaMode::Mask,
        gltf::material::AlphaMode::Blend => {
            log::warn!("material '{name}': alphaMode BLEND is not supported yet, drawn as MASK");
            AlphaMode::Blend
        }
    };
    MaterialAsset {
        base_color: Vec4::from_array(pbr.base_color_factor()),
        base_color_texture: tex(
            pbr.base_color_texture()
                .map(|t| (t.texture(), t.tex_coord())),
            "baseColorTexture",
        ),
        metallic: pbr.metallic_factor(),
        roughness: pbr.roughness_factor(),
        metallic_roughness_texture: tex(
            pbr.metallic_roughness_texture()
                .map(|t| (t.texture(), t.tex_coord())),
            "metallicRoughnessTexture",
        ),
        normal_scale: normal
            .as_ref()
            .map_or(1.0, gltf::material::NormalTexture::scale),
        normal_texture: tex(
            normal.as_ref().map(|t| (t.texture(), t.tex_coord())),
            "normalTexture",
        ),
        occlusion_strength: occlusion
            .as_ref()
            .map_or(1.0, gltf::material::OcclusionTexture::strength),
        occlusion_texture: tex(
            occlusion.as_ref().map(|t| (t.texture(), t.tex_coord())),
            "occlusionTexture",
        ),
        emissive: Vec3::from_array(m.emissive_factor()) * m.emissive_strength().unwrap_or(1.0),
        emissive_texture: tex(
            m.emissive_texture().map(|t| (t.texture(), t.tex_coord())),
            "emissiveTexture",
        ),
        alpha_mode,
        // The spec default cutoff is 0.5 (also used for BLEND drawn as MASK).
        alpha_cutoff: m.alpha_cutoff().unwrap_or(0.5),
        double_sided: m.double_sided(),
        world_uv_scale: world_uv_scale(m.extras()),
        name,
    }
}

/// `extras.lightgo_world_uv` (a positive number), if present.
fn world_uv_scale(extras: &gltf::json::Extras) -> Option<f32> {
    let raw = extras.as_ref()?;
    let value: serde_json::Value = serde_json::from_str(raw.get()).ok()?;
    let scale = value.get("lightgo_world_uv")?.as_f64()? as f32;
    (scale.is_finite() && scale > 0.0).then_some(scale)
}
