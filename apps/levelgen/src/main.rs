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
//! Why write the GLB by hand? A GLB file is tiny: a 12-byte header, a JSON chunk that
//! describes the scene, and a binary chunk with the raw vertex/index arrays. Building
//! that ourselves (with `serde_json` for the JSON) is about as short as using a glTF
//! writing library, and shows exactly what is in the file. See
//! `docs/learn/05-scenes-and-shadows.md`.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde_json::{Value, json};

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
            Self::Pillar => [0.20, 0.30, 0.60],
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
fn unit_cube() -> (Vec<[f32; 3]>, Vec<[f32; 3]>, Vec<u32>) {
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
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut indices = Vec::new();
    for (n, u, v) in faces {
        let base = u32::try_from(positions.len()).unwrap_or(0);
        for (su, sv) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            positions.push(std::array::from_fn(|k| {
                0.5 * (n[k] + su * u[k] + sv * v[k])
            }));
            normals.push(n);
        }
        indices.extend([0, 1, 2, 0, 2, 3].map(|i| base + i));
    }
    (positions, normals, indices)
}

/// Build the complete GLB file in memory.
fn build_glb(boxes: &[BoxSpec]) -> Result<Vec<u8>> {
    let (positions, normals, indices) = unit_cube();

    // --- Binary chunk: positions, then normals, then indices (all 4-byte aligned) ---
    let mut bin: Vec<u8> = Vec::new();
    let pos_offset = bin.len();
    bin.extend(positions.iter().flatten().flat_map(|f| f.to_le_bytes()));
    let nrm_offset = bin.len();
    bin.extend(normals.iter().flatten().flat_map(|f| f.to_le_bytes()));
    let idx_offset = bin.len();
    bin.extend(indices.iter().flat_map(|i| i.to_le_bytes()));
    let pos_len = nrm_offset - pos_offset;
    let nrm_len = idx_offset - nrm_offset;
    let idx_len = bin.len() - idx_offset;

    // --- JSON chunk ---
    // Accessor 0/1/2 = positions/normals/indices, shared by every mesh: the meshes differ
    // only in their material. (glTF puts materials on primitives, not on nodes.)
    const FLOAT: u32 = 5126;
    const UNSIGNED_INT: u32 = 5125;
    const ARRAY_BUFFER: u32 = 34962; // "vertex data" hint
    const ELEMENT_ARRAY_BUFFER: u32 = 34963; // "index data" hint
    let meshes: Vec<Value> = Group::ALL
        .iter()
        .map(|g| {
            json!({
                "name": format!("{}_cube", g.name()),
                "primitives": [{
                    "attributes": { "POSITION": 0, "NORMAL": 1 },
                    "indices": 2,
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
            json!({
                "name": g.name(),
                "pbrMetallicRoughness": {
                    "baseColorFactor": [r, gr, b, 1.0],
                    "metallicFactor": 0.0,
                    "roughnessFactor": 0.9
                }
            })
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
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": [
            { "buffer": 0, "byteOffset": pos_offset, "byteLength": pos_len, "target": ARRAY_BUFFER },
            { "buffer": 0, "byteOffset": nrm_offset, "byteLength": nrm_len, "target": ARRAY_BUFFER },
            { "buffer": 0, "byteOffset": idx_offset, "byteLength": idx_len, "target": ELEMENT_ARRAY_BUFFER }
        ],
        "accessors": [
            // POSITION accessors must carry min/max (the spec requires it).
            { "bufferView": 0, "componentType": FLOAT, "count": positions.len(), "type": "VEC3",
              "min": [-0.5, -0.5, -0.5], "max": [0.5, 0.5, 0.5] },
            { "bufferView": 1, "componentType": FLOAT, "count": normals.len(), "type": "VEC3" },
            { "bufferView": 2, "componentType": UNSIGNED_INT, "count": indices.len(), "type": "SCALAR" }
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
        let (pos, nrm, idx) = unit_cube();
        for tri in idx.chunks_exact(3) {
            let [a, b, c] = [0, 1, 2].map(|k| Vec3::from_array(pos[tri[k] as usize]));
            let face = (b - a).cross(c - a).normalize();
            let n = Vec3::from_array(nrm[tri[0] as usize]);
            assert!(face.dot(n) > 0.999, "winding disagrees with normal {n}");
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
