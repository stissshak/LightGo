//! Generates `assets/levels/test_level.glb`: a box-only level for testing rendering and
//! (later) movement/collision.
//!
//! Run: `cargo run -p levelgen` (or `cargo run -p levelgen -- out.glb`).
//!
//! Every box is its own glTF *node* that places one shared unit cube (-0.5..0.5) with a
//! translation and a scale. No rotations: that keeps each node's world-space AABB exactly
//! equal to the box, so the server can turn AABBs straight into collision boxes.
//!
//! Units: meters, +Y up (glTF's convention, and ours). The player is ~1.8 m tall and can
//! step up 0.45 m, so the level has 0.3 m stairs (walkable) and a 0.6 m ledge (not).
//!
//! Materials are glTF PBR (metal/rough). Floor, walls, crates and the platform get small
//! procedural texture sets (albedo + normal map + occlusion/roughness, see `textures.rs`)
//! embedded in the file as PNGs, mapped in *world units* (material extra
//! `lightgo_world_uv`, see `lg_assets::MaterialAsset::world_uv_scale`) because every box
//! is the same unit cube scaled per node. The other groups are plain factors chosen to
//! show the range: a polished metal (pillars), glossy and rough plastics.
//!
//! Why write the GLB by hand? A GLB file is tiny: a 12-byte header, a JSON chunk that
//! describes the scene, and a binary chunk with the raw vertex/index arrays. Building
//! that ourselves (with `serde_json` for the JSON) is about as short as using a glTF
//! writing library, and shows exactly what is in the file. See
//! `docs/learn/05-scenes-and-shadows.md`.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde_json::{Value, json};

mod textures;

/// A group of boxes sharing one material (and so one glTF mesh).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    Floor,
    Wall,
    Pillar,
    Stairs,
    Platform,
    Ledge,
    Crate,
    Corridor,
}

impl Group {
    const ALL: [Self; 8] = [
        Self::Floor,
        Self::Wall,
        Self::Pillar,
        Self::Stairs,
        Self::Platform,
        Self::Ledge,
        Self::Crate,
        Self::Corridor,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Floor => "floor",
            Self::Wall => "wall",
            Self::Pillar => "pillar",
            Self::Stairs => "stairs",
            Self::Platform => "platform",
            Self::Ledge => "ledge",
            Self::Crate => "crate",
            Self::Corridor => "corridor",
        }
    }

    /// Base color in *linear* RGB (glTF factors are linear).
    fn color(self) -> [f32; 3] {
        match self {
            Self::Floor => [0.45, 0.45, 0.45],
            Self::Wall => [0.70, 0.62, 0.50],
            Self::Pillar => [0.45, 0.55, 0.80],
            Self::Stairs => [0.80, 0.42, 0.12],
            Self::Platform => [0.75, 0.65, 0.18],
            Self::Ledge => [0.70, 0.12, 0.10],
            Self::Crate => [0.42, 0.26, 0.10],
            Self::Corridor => [0.22, 0.50, 0.25],
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|&g| g == self).unwrap_or(0)
    }

    /// The PBR look: (texture set index into `textures::all()` and its world UV scale in
    /// repeats per meter, metallic, roughness). Textured groups use roughness 1 so the
    /// ORM texture's roughness is used as is (glTF multiplies factor x texture).
    fn surface(self) -> (Option<(usize, f32)>, f32, f32) {
        match self {
            // Tiles of 1 m (4 per texture).
            Self::Floor => (Some((0, 0.25)), 0.0, 1.0),
            // Bricks 0.5 x 0.25 m.
            Self::Wall | Self::Corridor => (Some((1, 0.5)), 0.0, 1.0),
            // Planks 25 cm wide.
            Self::Crate => (Some((2, 1.0)), 0.0, 1.0),
            // Smaller (50 cm) tiles.
            Self::Platform => (Some((0, 0.5)), 0.0, 1.0),
            // Polished metal: base color = the metal's reflectance (F0) color.
            Self::Pillar => (None, 1.0, 0.25),
            Self::Stairs => (None, 0.0, 0.45),
            Self::Ledge => (None, 0.0, 0.7),
        }
    }
}

/// One axis-aligned box, by its min/max corners in meters.
#[derive(Debug, Clone)]
struct BoxSpec {
    name: String,
    group: Group,
    min: [f32; 3],
    max: [f32; 3],
}

fn boxed(name: impl Into<String>, group: Group, min: [f32; 3], max: [f32; 3]) -> BoxSpec {
    BoxSpec {
        name: name.into(),
        group,
        min,
        max,
    }
}

/// The level content. The playable area is x, z in -20..20; the floor's top is y = 0.
/// The origin is kept clear so a player can spawn there.
fn level() -> Vec<BoxSpec> {
    use Group::*;
    let mut boxes = vec![
        // 40 x 40 m floor, 0.5 m thick, top surface at y = 0.
        boxed("floor", Floor, [-20.0, -0.5, -20.0], [20.0, 0.0, 20.0]),
        // Outer walls: 4 m high, 0.5 m thick, standing on the floor's edge.
        boxed("wall_north", Wall, [-20.0, 0.0, -20.0], [20.0, 4.0, -19.5]),
        boxed("wall_south", Wall, [-20.0, 0.0, 19.5], [20.0, 4.0, 20.0]),
        boxed("wall_west", Wall, [-20.0, 0.0, -19.5], [-19.5, 4.0, 19.5]),
        boxed("wall_east", Wall, [19.5, 0.0, -19.5], [20.0, 4.0, 19.5]),
        // Walk-up platform, 1.5 m high, reached by the stairs below.
        boxed("platform", Platform, [6.5, 0.0, -16.0], [11.0, 1.5, -11.0]),
        // Too tall to step onto (0.6 m > 0.45 m max step): needs a jump.
        boxed("ledge", Ledge, [-11.0, 0.0, -15.0], [-7.0, 0.6, -12.0]),
        // Crates of different sizes, one stacked on another.
        boxed("crate_a", Crate, [-2.0, 0.0, 8.0], [-1.0, 1.0, 9.0]),
        boxed("crate_b", Crate, [-0.8, 0.0, 8.2], [0.0, 0.8, 9.0]),
        boxed("crate_c", Crate, [-1.8, 1.0, 8.2], [-1.2, 1.6, 8.8]),
        boxed("crate_d", Crate, [3.0, 0.0, 5.0], [4.2, 1.2, 6.2]),
        boxed("crate_e", Crate, [-15.0, 0.0, 12.0], [-13.5, 1.5, 13.5]),
        // A long corridor: two 3 m walls 2 m apart, 16 m long, partly roofed (so its
        // inside is in shadow, a good shadow-ray test).
        boxed(
            "corridor_wall_w",
            Corridor,
            [12.0, 0.0, -2.0],
            [12.3, 3.0, 14.0],
        ),
        boxed(
            "corridor_wall_e",
            Corridor,
            [14.3, 0.0, -2.0],
            [14.6, 3.0, 14.0],
        ),
        boxed(
            "corridor_roof",
            Corridor,
            [12.0, 3.0, 3.0],
            [14.6, 3.2, 9.0],
        ),
    ];
    // Pillars: 0.8 x 4 x 0.8 m.
    for (i, (x, z)) in [(-12.0, -4.0), (-12.0, 4.0), (-6.0, -4.0), (-6.0, 4.0)]
        .into_iter()
        .enumerate()
    {
        boxes.push(boxed(
            format!("pillar_{i}"),
            Pillar,
            [x - 0.4, 0.0, z - 0.4],
            [x + 0.4, 4.0, z + 0.4],
        ));
    }
    // Staircase: 5 solid steps of 0.3 m rise and 0.5 m depth, from x = 4 up to the
    // platform's edge at x = 6.5 (top step = 1.5 m = platform height).
    for i in 1..=5u8 {
        let x0 = 4.0 + f32::from(i - 1) * 0.5;
        boxes.push(boxed(
            format!("step_{i}"),
            Stairs,
            [x0, 0.0, -15.0],
            [x0 + 0.5, 0.3 * f32::from(i), -12.0],
        ));
    }
    boxes
}

/// A unit cube centered on the origin: 24 vertices (4 per face, so each face can have its
/// own flat normal) and 36 indices (2 triangles per face).
struct Cube {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    /// 0..1 over each face (v grows "down" the face, glTF's top-left UV origin).
    uvs: Vec<[f32; 2]>,
    /// Direction of growing u, w = handedness (bitangent = cross(N, T) * w = growing v).
    tangents: Vec<[f32; 4]>,
    indices: Vec<u32>,
}

fn unit_cube() -> Cube {
    // (normal, u, v) with u x v = normal, so corners listed (-u-v, +u-v, +u+v, -u+v) are
    // counter-clockwise seen from outside: glTF's front-face winding.
    let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
        ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
        ([0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, -1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]),
    ];
    let mut cube = Cube {
        positions: Vec::new(),
        normals: Vec::new(),
        uvs: Vec::new(),
        tangents: Vec::new(),
        indices: Vec::new(),
    };
    let cross = |a: [f32; 3], b: [f32; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    for (n, u, v) in faces {
        let base = u32::try_from(cube.positions.len()).unwrap_or(0);
        // Texture u follows the face's u axis, texture v runs *against* its v axis (image
        // rows grow downward). So the bitangent (growing texture v) is -v, and the glTF
        // handedness w makes cross(n, u) * w equal to it.
        let minus_v = v.map(|c| -c);
        let w = if dot(cross(n, u), minus_v) >= 0.0 {
            1.0
        } else {
            -1.0
        };
        for (su, sv) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            cube.positions.push(std::array::from_fn(|k| {
                0.5 * (n[k] + su * u[k] + sv * v[k])
            }));
            cube.normals.push(n);
            cube.uvs.push([0.5 * (su + 1.0), 0.5 * (1.0 - sv)]);
            cube.tangents.push([u[0], u[1], u[2], w]);
        }
        cube.indices.extend([0, 1, 2, 0, 2, 3].map(|i| base + i));
    }
    cube
}

/// Build the complete GLB file in memory.
fn build_glb(boxes: &[BoxSpec]) -> Result<Vec<u8>> {
    let cube = unit_cube();
    let sets = textures::all()?;

    // --- Binary chunk: vertex attributes, indices, then the PNG images, each piece
    // starting on a 4-byte boundary. Every piece becomes one buffer view.
    let mut bin: Vec<u8> = Vec::new();
    let mut views: Vec<Value> = Vec::new();
    const ARRAY_BUFFER: u32 = 34962; // "vertex data" hint
    const ELEMENT_ARRAY_BUFFER: u32 = 34963; // "index data" hint
    let mut push_view = |bin: &mut Vec<u8>, bytes: &[u8], target: Option<u32>| -> usize {
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let mut view = json!({ "buffer": 0, "byteOffset": bin.len(), "byteLength": bytes.len() });
        if let Some(t) = target {
            view["target"] = json!(t);
        }
        bin.extend_from_slice(bytes);
        views.push(view);
        views.len() - 1
    };
    let floats = |v: &[f32]| -> Vec<u8> { v.iter().flat_map(|f| f.to_le_bytes()).collect() };
    let pos_view = push_view(
        &mut bin,
        &floats(cube.positions.as_flattened()),
        Some(ARRAY_BUFFER),
    );
    let nrm_view = push_view(
        &mut bin,
        &floats(cube.normals.as_flattened()),
        Some(ARRAY_BUFFER),
    );
    let uv_view = push_view(
        &mut bin,
        &floats(cube.uvs.as_flattened()),
        Some(ARRAY_BUFFER),
    );
    let tan_view = push_view(
        &mut bin,
        &floats(cube.tangents.as_flattened()),
        Some(ARRAY_BUFFER),
    );
    let idx_bytes: Vec<u8> = cube.indices.iter().flat_map(|i| i.to_le_bytes()).collect();
    let idx_view = push_view(&mut bin, &idx_bytes, Some(ELEMENT_ARRAY_BUFFER));
    // Images: 3 per set (albedo, normal, ORM). Image views have no `target` (they are
    // not vertex or index data).
    let mut images: Vec<Value> = Vec::new();
    for set in &sets {
        for (kind, png) in [
            ("albedo", &set.albedo_png),
            ("normal", &set.normal_png),
            ("orm", &set.orm_png),
        ] {
            let view = push_view(&mut bin, png, None);
            images.push(json!({
                "name": format!("{}_{kind}", set.name),
                "bufferView": view,
                "mimeType": "image/png"
            }));
        }
    }
    // One texture per image, all with the one sampler: repeat + trilinear.
    let textures: Vec<Value> = (0..images.len())
        .map(|i| json!({ "source": i, "sampler": 0 }))
        .collect();

    // --- JSON chunk ---
    // Accessors 0..4 = positions/normals/uvs/tangents/indices, shared by every mesh: the
    // meshes differ only in their material. (glTF puts materials on primitives, not on
    // nodes.)
    const FLOAT: u32 = 5126;
    const UNSIGNED_INT: u32 = 5125;
    let meshes: Vec<Value> = Group::ALL
        .iter()
        .map(|g| {
            json!({
                "name": format!("{}_cube", g.name()),
                "primitives": [{
                    "attributes": { "POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2, "TANGENT": 3 },
                    "indices": 4,
                    "material": g.index(),
                    "mode": 4 // TRIANGLES
                }]
            })
        })
        .collect();
    let materials: Vec<Value> = Group::ALL
        .iter()
        .map(|g| {
            let [r, gr, b] = g.color();
            let (textured, metallic, roughness) = g.surface();
            let mut m = json!({
                "name": g.name(),
                "pbrMetallicRoughness": {
                    "baseColorFactor": [r, gr, b, 1.0],
                    "metallicFactor": metallic,
                    "roughnessFactor": roughness
                }
            });
            if let Some((set, scale)) = textured {
                let (albedo, normal, orm) = (3 * set, 3 * set + 1, 3 * set + 2);
                m["pbrMetallicRoughness"]["baseColorTexture"] = json!({ "index": albedo });
                m["pbrMetallicRoughness"]["metallicRoughnessTexture"] = json!({ "index": orm });
                m["normalTexture"] = json!({ "index": normal, "scale": 1.0 });
                m["occlusionTexture"] = json!({ "index": orm, "strength": 1.0 });
                m["extras"] = json!({ "lightgo_world_uv": scale });
            }
            m
        })
        .collect();
    let nodes: Vec<Value> = boxes
        .iter()
        .map(|b| {
            let center: [f32; 3] = std::array::from_fn(|k| 0.5 * (b.min[k] + b.max[k]));
            let size: [f32; 3] = std::array::from_fn(|k| b.max[k] - b.min[k]);
            json!({
                "name": b.name,
                "mesh": b.group.index(),
                "translation": center,
                "scale": size
            })
        })
        .collect();
    let root = json!({
        "asset": { "version": "2.0", "generator": "LightGo levelgen" },
        "scene": 0,
        "scenes": [{ "name": "test_level", "nodes": (0..boxes.len()).collect::<Vec<_>>() }],
        "nodes": nodes,
        "meshes": meshes,
        "materials": materials,
        "textures": textures,
        "images": images,
        // 10497 = REPEAT; 9729 = LINEAR (magnify); 9987 = LINEAR_MIPMAP_LINEAR (minify).
        "samplers": [{ "wrapS": 10497, "wrapT": 10497, "magFilter": 9729, "minFilter": 9987 }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": views,
        "accessors": [
            // POSITION accessors must carry min/max (the spec requires it).
            { "bufferView": pos_view, "componentType": FLOAT, "count": cube.positions.len(), "type": "VEC3",
              "min": [-0.5, -0.5, -0.5], "max": [0.5, 0.5, 0.5] },
            { "bufferView": nrm_view, "componentType": FLOAT, "count": cube.normals.len(), "type": "VEC3" },
            { "bufferView": uv_view, "componentType": FLOAT, "count": cube.uvs.len(), "type": "VEC2" },
            { "bufferView": tan_view, "componentType": FLOAT, "count": cube.tangents.len(), "type": "VEC4" },
            { "bufferView": idx_view, "componentType": UNSIGNED_INT, "count": cube.indices.len(), "type": "SCALAR" }
        ]
    });
    // Sort object keys before writing. The workspace enables serde_json's `preserve_order`
    // (so tools see fields in declaration order); sorting here keeps the generated file
    // byte-identical to the committed one no matter how the `json!` literals above are
    // ordered, so `committed_level_is_up_to_date` only fails on real content changes.
    let mut json_bytes = serde_json::to_vec(&sort_keys(root))?;

    // --- GLB container ---
    // Chunks must be 4-byte aligned: pad JSON with spaces (still valid JSON), BIN with 0.
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let u32_le = |n: usize| -> Result<[u8; 4]> { Ok(u32::try_from(n)?.to_le_bytes()) };
    let mut glb = Vec::with_capacity(total);
    glb.extend(b"glTF"); // magic
    glb.extend(2u32.to_le_bytes()); // container version
    glb.extend(u32_le(total)?);
    glb.extend(u32_le(json_bytes.len())?);
    glb.extend(b"JSON");
    glb.extend(&json_bytes);
    glb.extend(u32_le(bin.len())?);
    glb.extend(b"BIN\0");
    glb.extend(&bin);
    Ok(glb)
}

fn main() -> Result<()> {
    let out = std::env::args_os().nth(1).map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/levels/test_level.glb"),
        PathBuf::from,
    );
    let boxes = level();
    let glb = build_glb(&boxes)?;
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&out, &glb).with_context(|| format!("cannot write {}", out.display()))?;
    println!(
        "Wrote {} ({} boxes, {} bytes)",
        out.display(),
        boxes.len(),
        glb.len()
    );
    Ok(())
}

/// Recursively sort every object's keys (alphabetically), giving a canonical JSON form.
fn sort_keys(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k, sort_keys(v)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sort_keys).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_math::Vec3;

    /// Generate the level and load it back with the real loader: every node's AABB must be
    /// exactly the box we asked for.
    #[test]
    fn generated_level_round_trips_through_lg_assets() {
        let boxes = level();
        let glb = build_glb(&boxes).unwrap();
        let scene = lg_assets::load_gltf_from_slice(&glb, None).unwrap();
        assert_eq!(scene.nodes.len(), boxes.len());
        assert_eq!(scene.materials.len(), Group::ALL.len());
        for (node, spec) in scene.nodes.iter().zip(&boxes) {
            assert_eq!(node.name, spec.name);
            let min = Vec3::from_array(spec.min);
            let max = Vec3::from_array(spec.max);
            assert!(
                (node.aabb.min - min).abs().max_element() < 1e-5
                    && (node.aabb.max - max).abs().max_element() < 1e-5,
                "{}: {:?} vs {min} {max}",
                spec.name,
                node.aabb
            );
            let mesh = &scene.meshes[node.mesh];
            assert_eq!(mesh.material, Some(spec.group.index()));
        }
    }

    #[test]
    fn cube_normals_match_winding() {
        let cube = unit_cube();
        for tri in cube.indices.chunks_exact(3) {
            let [a, b, c] = [0, 1, 2].map(|k| Vec3::from_array(cube.positions[tri[k] as usize]));
            let face = (b - a).cross(c - a).normalize();
            let n = Vec3::from_array(cube.normals[tri[0] as usize]);
            assert!(face.dot(n) > 0.999, "winding disagrees with normal {n}");
        }
    }

    /// Each face's tangent frame agrees with its UVs: the tangent points where u grows,
    /// the glTF bitangent cross(N, T) * w where v grows.
    #[test]
    fn cube_tangents_follow_the_uvs() {
        let cube = unit_cube();
        for face in 0..6 {
            let k = 4 * face;
            let p = |i: usize| Vec3::from_array(cube.positions[k + i]);
            let uv = |i: usize| cube.uvs[k + i];
            // Corner 0 -> 1 moves +u only, corner 1 -> 2 moves +v or -v only.
            assert!(uv(1)[0] > uv(0)[0] && uv(1)[1] == uv(0)[1]);
            let du = p(1) - p(0);
            let dv = (p(2) - p(1)) * (uv(2)[1] - uv(1)[1]).signum();
            let t = cube.tangents[k];
            let tangent = Vec3::new(t[0], t[1], t[2]);
            let n = Vec3::from_array(cube.normals[k]);
            assert!(tangent.dot(du.normalize()) > 0.999);
            assert!((n.cross(tangent) * t[3]).dot(dv.normalize()) > 0.999);
        }
    }

    /// Textures make the file bigger, but it must stay small enough to commit.
    #[test]
    fn level_file_stays_small() {
        let glb = build_glb(&level()).unwrap();
        assert!(glb.len() < 1_500_000, "{} bytes", glb.len());
        let scene = lg_assets::load_gltf_from_slice(&glb, None).unwrap();
        assert_eq!(scene.images.len(), 9);
        let floor = &scene.materials[Group::Floor.index()];
        assert_eq!(floor.world_uv_scale, Some(0.25));
        assert!(floor.normal_texture.is_some() && floor.occlusion_texture.is_some());
        let pillar = &scene.materials[Group::Pillar.index()];
        assert_eq!((pillar.metallic, pillar.base_color_texture), (1.0, None));
        for mesh in &scene.meshes {
            assert_eq!(mesh.uvs.len(), 24);
            assert_eq!(mesh.tangents.len(), 24);
        }
    }

    /// The committed .glb must be what this generator produces (re-run levelgen if not).
    #[test]
    fn committed_level_is_up_to_date() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/levels/test_level.glb");
        let committed = std::fs::read(path).unwrap();
        assert!(
            committed == build_glb(&level()).unwrap(),
            "assets/levels/test_level.glb is stale: run `cargo run -p levelgen`"
        );
    }
}
