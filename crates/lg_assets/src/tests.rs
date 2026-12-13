use super::*;

fn approx(a: Vec3, b: Vec3) -> bool {
    (a - b).abs().max_element() < 1e-5
}

#[test]
fn flat_normals_unweld_and_point_out_of_ccw_faces() {
    // A quad in the XZ plane (two triangles sharing an edge), counter-clockwise seen from +Y.
    let positions = [
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(0.0, 0.0, 1.0),
        Vec3::new(1.0, 0.0, 1.0),
        Vec3::new(1.0, 0.0, 0.0),
    ];
    let indices = [0, 1, 2, 0, 2, 3];
    let (pos, nrm, idx) = flat_normals(&positions, &indices);
    assert_eq!(pos.len(), 6, "every triangle gets its own 3 vertices");
    assert_eq!(idx, vec![0, 1, 2, 3, 4, 5]);
    for n in nrm {
        assert!(approx(n, Vec3::Y), "normal {n} should be +Y");
    }
}

#[test]
fn aabb_transform_is_exact_for_translation_and_scale() {
    let unit = Aabb {
        min: Vec3::splat(-0.5),
        max: Vec3::splat(0.5),
    };
    let m = Mat4::from_scale_rotation_translation(
        Vec3::new(4.0, 2.0, 1.0),
        lg_math::Quat::IDENTITY,
        Vec3::new(10.0, 1.0, -3.0),
    );
    let world = unit.transformed(&m);
    assert!(approx(world.min, Vec3::new(8.0, 0.0, -3.5)));
    assert!(approx(world.max, Vec3::new(12.0, 2.0, -2.5)));
    assert!(Aabb::EMPTY.is_empty());
    assert!(!world.is_empty());
}

/// The committed test level (written by `cargo run -p levelgen`) must load and look sane.
#[test]
fn committed_test_level_loads() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/levels/test_level.glb");
    let scene = load_gltf(&path).expect("test level loads");
    assert!(!scene.meshes.is_empty());
    assert!(scene.nodes.len() > 20, "{} nodes", scene.nodes.len());
    for mesh in &scene.meshes {
        assert_eq!(mesh.positions.len(), mesh.normals.len());
        assert!(mesh.material.is_some_and(|m| m < scene.materials.len()));
    }
    for node in &scene.nodes {
        assert!(node.mesh < scene.meshes.len());
        assert!(!node.aabb.is_empty());
    }
    // The floor is 40 x 40 m with its top at y = 0; walls reach 4 m.
    let bounds = scene.bounds();
    assert!(
        bounds.size().x >= 40.0 && bounds.size().z >= 40.0,
        "{bounds:?}"
    );
    assert!((bounds.max.y - 4.0).abs() < 1e-4, "{bounds:?}");
    let floor = scene
        .nodes
        .iter()
        .find(|n| n.name == "floor")
        .expect("floor node");
    assert!(floor.aabb.max.y.abs() < 1e-6);
}

// ---- PBR materials, UVs, tangents, images ---------------------------------------------

/// A GLB file (header + JSON chunk + BIN chunk) from a JSON document and binary data.
fn glb(json: &serde_json::Value, mut bin: Vec<u8>) -> Vec<u8> {
    let mut json = serde_json::to_vec(json).unwrap();
    while !json.len().is_multiple_of(4) {
        json.push(b' ');
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let total = 12 + 8 + json.len() + 8 + bin.len();
    let mut out = Vec::new();
    out.extend(b"glTF");
    out.extend(2u32.to_le_bytes());
    out.extend((total as u32).to_le_bytes());
    out.extend((json.len() as u32).to_le_bytes());
    out.extend(b"JSON");
    out.extend(&json);
    out.extend((bin.len() as u32).to_le_bytes());
    out.extend(b"BIN\0");
    out.extend(&bin);
    out
}

/// A 2 x 1 PNG: one opaque red texel, one half-transparent green one.
fn tiny_png() -> Vec<u8> {
    let img = ::image::RgbaImage::from_raw(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 128]).unwrap();
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, ::image::ImageFormat::Png).unwrap();
    out.into_inner()
}

/// One triangle (positions, normals, UVs, no tangents) and four materials exercising
/// every slot, plus an embedded PNG.
fn pbr_test_file() -> Vec<u8> {
    let f = |v: &[f32]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
    let mut bin = Vec::new();
    bin.extend(f(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, -1.0])); // 0..36 positions
    bin.extend(f(&[0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0])); // 36..72 normals
    bin.extend(f(&[0.0, 0.0, 1.0, 0.0, 0.0, 1.0])); // 72..96 uvs
    let png = tiny_png();
    let png_len = png.len();
    bin.extend(png); // 96..
    let json = serde_json::json!({
        "asset": {"version": "2.0"},
        "extensionsUsed": ["KHR_materials_emissive_strength"],
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0, "name": "tri"}],
        "meshes": [{"name": "tri", "primitives": [
            {"attributes": {"POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2}, "material": 0},
            {"attributes": {"POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2}, "material": 1}
        ]}],
        "materials": [
            {
                "name": "full",
                "pbrMetallicRoughness": {
                    "baseColorFactor": [0.5, 0.25, 1.0, 1.0],
                    "baseColorTexture": {"index": 0},
                    "metallicFactor": 0.75,
                    "roughnessFactor": 0.3,
                    "metallicRoughnessTexture": {"index": 0}
                },
                "normalTexture": {"index": 0, "scale": 0.5},
                "occlusionTexture": {"index": 0, "strength": 0.25},
                "emissiveTexture": {"index": 0},
                "emissiveFactor": [1.0, 0.5, 0.0],
                "extensions": {"KHR_materials_emissive_strength": {"emissiveStrength": 4.0}}
            },
            {"name": "masked", "alphaMode": "MASK", "alphaCutoff": 0.3, "doubleSided": true,
             "extras": {"lightgo_world_uv": 0.5}},
            {"name": "blend", "alphaMode": "BLEND"},
            {"name": "other_uv_set", "pbrMetallicRoughness": {"baseColorTexture": {"index": 0, "texCoord": 1}}}
        ],
        "textures": [{"source": 0}],
        "images": [{"bufferView": 3, "mimeType": "image/png", "name": "checker"}],
        "buffers": [{"byteLength": 96 + png_len}],
        "bufferViews": [
            {"buffer": 0, "byteOffset": 0, "byteLength": 36},
            {"buffer": 0, "byteOffset": 36, "byteLength": 36},
            {"buffer": 0, "byteOffset": 72, "byteLength": 24},
            {"buffer": 0, "byteOffset": 96, "byteLength": png_len}
        ],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
             "min": [0.0, 0.0, -1.0], "max": [1.0, 0.0, 0.0]},
            {"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC3"},
            {"bufferView": 2, "componentType": 5126, "count": 3, "type": "VEC2"}
        ]
    });
    glb(&json, bin)
}

#[test]
fn pbr_material_factors_texture_slots_and_alpha() {
    let scene = load_gltf_from_slice(&pbr_test_file(), None).unwrap();
    let [full, masked, blend, other_uv] = &scene.materials[..] else {
        panic!("{} materials", scene.materials.len());
    };
    let slot = Some(TextureRef { image: 0 });
    assert_eq!(full.base_color, Vec4::new(0.5, 0.25, 1.0, 1.0));
    assert_eq!(full.base_color_texture, slot);
    assert_eq!((full.metallic, full.roughness), (0.75, 0.3));
    assert_eq!(full.metallic_roughness_texture, slot);
    assert_eq!((full.normal_texture, full.normal_scale), (slot, 0.5));
    assert_eq!(
        (full.occlusion_texture, full.occlusion_strength),
        (slot, 0.25)
    );
    // emissiveFactor x KHR_materials_emissive_strength.
    assert_eq!(full.emissive, Vec3::new(4.0, 2.0, 0.0));
    assert_eq!(full.emissive_texture, slot);
    assert_eq!(full.alpha_mode, AlphaMode::Opaque);
    assert_eq!(full.world_uv_scale, None);

    assert_eq!(masked.alpha_mode, AlphaMode::Mask);
    assert!(masked.alpha_mode.is_alpha_tested());
    assert_eq!(masked.alpha_cutoff, 0.3);
    assert!(masked.double_sided);
    assert_eq!(masked.world_uv_scale, Some(0.5));
    // glTF defaults where the file says nothing: white, metallic 1, roughness 1.
    assert_eq!(masked.base_color, Vec4::ONE);
    assert_eq!((masked.metallic, masked.roughness), (1.0, 1.0));
    assert_eq!(masked.base_color_texture, None);
    // BLEND is kept as such (the renderer alpha tests it like MASK, default cutoff).
    assert_eq!(blend.alpha_mode, AlphaMode::Blend);
    assert!(blend.alpha_mode.is_alpha_tested());
    assert_eq!(blend.alpha_cutoff, 0.5);
    // A texture on TEXCOORD_1 is dropped (we only load TEXCOORD_0).
    assert_eq!(other_uv.base_color_texture, None);

    // The image stays encoded: the bytes of the PNG, untouched.
    assert_eq!(scene.images.len(), 1);
    assert_eq!(scene.images[0].name, "checker");
    match &scene.images[0].source {
        ImageSource::Embedded { bytes, mime_type } => {
            assert_eq!(bytes, &tiny_png());
            assert_eq!(mime_type, "image/png");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn uvs_load_and_normal_mapped_meshes_get_tangents() {
    let scene = load_gltf_from_slice(&pbr_test_file(), None).unwrap();
    let (normal_mapped, plain) = (&scene.meshes[0], &scene.meshes[1]);
    assert_eq!(
        normal_mapped.uvs,
        vec![Vec2::ZERO, Vec2::new(1.0, 0.0), Vec2::new(0.0, 1.0)]
    );
    // u grows along +X, v along -Z (third vertex): MikkTSpace tangent = +X, and the glTF
    // bitangent cross(N, T) * w points to -Z.
    assert_eq!(normal_mapped.tangents.len(), normal_mapped.positions.len());
    for (t, n) in normal_mapped.tangents.iter().zip(&normal_mapped.normals) {
        assert!(approx(t.truncate(), Vec3::X), "{t}");
        assert!(approx(n.cross(t.truncate()) * t.w, Vec3::NEG_Z));
    }
    // No normal map: no tangents generated (the renderer fills in a default).
    assert!(plain.tangents.is_empty());
    assert_eq!(plain.uvs.len(), 3);
}

#[cfg(feature = "decode")]
#[test]
fn embedded_png_decodes_to_rgba8() {
    let scene = load_gltf_from_slice(&pbr_test_file(), None).unwrap();
    let img = scene.images[0].decode().unwrap();
    assert_eq!((img.width, img.height), (2, 1));
    assert_eq!(img.rgba8, vec![255, 0, 0, 255, 0, 255, 0, 128]);
    let missing = ImageAsset {
        name: "gone".into(),
        source: ImageSource::File("/nonexistent/x.png".into()),
    };
    assert!(missing.decode().is_err());
}

#[test]
fn append_library_prefixes_names_and_shifts_indices() {
    let mut base = load_gltf_from_slice(&pbr_test_file(), None).unwrap();
    let lib = base.clone();
    let range = base.append_library(lib, "helmet");
    assert_eq!(range, 2..4);
    assert_eq!(base.meshes[2].name, "helmet/tri/0");
    assert_eq!(
        base.meshes[3].material,
        Some(5),
        "material 1 of the library"
    );
    assert_eq!(base.materials.len(), 8);
    assert_eq!(base.images.len(), 2);
    assert_eq!(
        base.materials[4].base_color_texture,
        Some(TextureRef { image: 1 })
    );
    assert_eq!(base.nodes.len(), 2, "library nodes are not appended");
}
