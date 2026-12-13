//! LightGo assets: load glTF 2.0 files into plain CPU data.
//!
//! **Why no GPU code here?** The same level file feeds two very different consumers:
//! - the client's renderer (`lg_render::Renderer::load_scene`) uploads meshes to the GPU;
//! - the headless dedicated server derives collision from the node bounding boxes, and has
//!   no GPU (or window) at all.
//!
//! So this crate stops at "arrays of numbers in RAM". See `docs/learn/05-scenes-and-shadows.md`
//! for what glTF is and how its pieces (scenes, nodes, meshes, primitives, accessors,
//! buffer views, buffers) fit together.
//!
//! What we keep from a glTF file:
//! - **meshes**: one [`MeshAsset`] per glTF *primitive* (a glTF mesh is a list of
//!   primitives, each with its own material; flattening keeps "one mesh = one material =
//!   one BLAS" simple for the renderer);
//! - **materials**: base color factor only, for now;
//! - **nodes**: one [`SceneNode`] per (node, primitive) of the default scene, with the
//!   node's *world* transform (parents already multiplied in) and world-space AABB.
//!
//! [`primitives`] generates simple meshes in code (the stand-in player model).
//!
//! Ignored for now: textures, UVs, cameras, lights, skins, animations, morph targets.
//!
//! ```no_run
//! let level = lg_assets::load_gltf("assets/levels/test_level.glb")?;
//! for node in &level.nodes {
//!     println!("{}: mesh {}, bounds {:?}", node.name, node.mesh, node.aabb);
//! }
//! # Ok::<(), anyhow::Error>(())
//! ```

pub mod primitives;

use std::path::Path;

use anyhow::{Context, Result, bail};
use lg_math::{Mat4, Vec3, Vec4};

/// An axis-aligned bounding box: the smallest box, aligned with the X/Y/Z axes, that
/// contains something. Cheap to test against (collision broad phase, culling).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Aabb {
    pub min: Vec3,
    pub max: Vec3,
}

impl Aabb {
    /// The "nothing" box: `min` = +inf, `max` = -inf, so growing it by any point gives a
    /// box around exactly that point.
    pub const EMPTY: Self = Self {
        min: Vec3::INFINITY,
        max: Vec3::NEG_INFINITY,
    };

    /// The box around a set of points ([`Aabb::EMPTY`] if there are none).
    #[must_use]
    pub fn from_points(points: impl IntoIterator<Item = Vec3>) -> Self {
        points.into_iter().fold(Self::EMPTY, |aabb, p| Self {
            min: aabb.min.min(p),
            max: aabb.max.max(p),
        })
    }

    /// True if no point was ever added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.min.cmpgt(self.max).any()
    }

    #[must_use]
    pub fn center(&self) -> Vec3 {
        (self.min + self.max) * 0.5
    }

    #[must_use]
    pub fn size(&self) -> Vec3 {
        self.max - self.min
    }

    /// The box around this box after transforming it by `matrix`.
    ///
    /// We transform all 8 corners and take their bounds. With translation + scale only,
    /// this is *exact* (the box stays axis-aligned). With a rotation the result is a
    /// looser box around the rotated one, which is still correct for a broad phase but
    /// too fat for collision. That is why the test level uses no rotations.
    #[must_use]
    pub fn transformed(&self, matrix: &Mat4) -> Self {
        if self.is_empty() {
            return *self;
        }
        let corners = (0..8).map(|i| {
            let pick = |bit: u32, lo: f32, hi: f32| if i & bit == 0 { lo } else { hi };
            matrix.transform_point3(Vec3::new(
                pick(1, self.min.x, self.max.x),
                pick(2, self.min.y, self.max.y),
                pick(4, self.min.z, self.max.z),
            ))
        });
        Self::from_points(corners)
    }
}

/// Triangle geometry of one glTF primitive, in the mesh's local space.
#[derive(Debug, Clone, PartialEq)]
pub struct MeshAsset {
    pub name: String,
    pub positions: Vec<Vec3>,
    /// Same length as `positions`. Generated (flat, per face) when the file has none.
    pub normals: Vec<Vec3>,
    /// Three per triangle, counter-clockwise when seen from the front (glTF convention).
    pub indices: Vec<u32>,
    /// Index into [`SceneAsset::materials`]; `None` = the glTF default material.
    pub material: Option<usize>,
    /// Bounds of `positions`.
    pub local_aabb: Aabb,
}

/// Surface parameters. Only the base color factor for now (no textures).
#[derive(Debug, Clone, PartialEq)]
pub struct MaterialAsset {
    pub name: String,
    /// Linear RGBA (glTF stores factors in linear space, not sRGB).
    pub base_color: Vec4,
}

/// One placed mesh: "draw `mesh` at `transform`".
#[derive(Debug, Clone, PartialEq)]
pub struct SceneNode {
    pub name: String,
    /// Index into [`SceneAsset::meshes`].
    pub mesh: usize,
    /// Local -> world matrix (all parent nodes already applied).
    pub transform: Mat4,
    /// World-space bounds of the mesh placed by `transform` (see [`Aabb::transformed`]).
    pub aabb: Aabb,
}

/// Everything we load from one glTF file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SceneAsset {
    pub meshes: Vec<MeshAsset>,
    pub materials: Vec<MaterialAsset>,
    pub nodes: Vec<SceneNode>,
}

impl SceneAsset {
    /// Bounds of the whole scene (union of all node AABBs).
    #[must_use]
    pub fn bounds(&self) -> Aabb {
        Aabb::from_points(self.nodes.iter().flat_map(|n| [n.aabb.min, n.aabb.max]))
    }
}

/// Load a `.gltf` (JSON + external `.bin` files) or `.glb` (single binary file).
///
/// # Errors
/// Fails if the file cannot be read, is not valid glTF, references missing buffers, or
/// contains malformed triangle data.
pub fn load_gltf(path: impl AsRef<Path>) -> Result<SceneAsset> {
    let path = path.as_ref();
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    load_gltf_from_slice(&bytes, path.parent())
        .with_context(|| format!("failed to load glTF {}", path.display()))
}

/// Like [`load_gltf`], from bytes already in memory. `base_dir` is where external buffer
/// files (`"uri": "level.bin"`) are looked up; `None` allows only embedded (GLB) data.
///
/// # Errors
/// See [`load_gltf`].
pub fn load_gltf_from_slice(bytes: &[u8], base_dir: Option<&Path>) -> Result<SceneAsset> {
    let gltf::Gltf { document, blob } = gltf::Gltf::from_slice(bytes).context("invalid glTF")?;
    let buffers = load_buffers(&document, blob, base_dir)?;

    // --- Materials ---
    let materials = document
        .materials()
        .map(|m| MaterialAsset {
            name: m.name().map_or_else(
                || format!("material {}", m.index().unwrap_or(0)),
                str::to_owned,
            ),
            base_color: Vec4::from_array(m.pbr_metallic_roughness().base_color_factor()),
        })
        .collect();

    // --- Meshes: flatten primitives ---
    // `mesh_map[gltf_mesh][primitive]` = our mesh index, or None if skipped.
    let mut meshes = Vec::new();
    let mut mesh_map: Vec<Vec<Option<usize>>> = Vec::new();
    for mesh in document.meshes() {
        let mesh_name = mesh
            .name()
            .map_or_else(|| format!("mesh {}", mesh.index()), str::to_owned);
        let mut prims = Vec::new();
        for prim in mesh.primitives() {
            let name = format!("{mesh_name}/{}", prim.index());
            if prim.mode() != gltf::mesh::Mode::Triangles {
                // Lines/points are editor helpers at best; nothing to ray trace.
                log::warn!(
                    "glTF primitive '{name}': mode {:?} is not supported, skipped",
                    prim.mode()
                );
                prims.push(None);
                continue;
            }
            let asset = read_primitive(&prim, &buffers, name)?;
            prims.push(Some(meshes.len()));
            meshes.push(asset);
        }
        mesh_map.push(prims);
    }

    // --- Nodes: walk the scene graph, accumulating parent transforms ---
    let scene = document
        .default_scene()
        .or_else(|| document.scenes().next())
        .context("glTF file has no scene")?;
    let mut nodes = Vec::new();
    // Explicit stack instead of recursion: (node, parent's world matrix).
    let mut stack: Vec<(gltf::Node<'_>, Mat4)> =
        scene.nodes().map(|n| (n, Mat4::IDENTITY)).collect();
    while let Some((node, parent)) = stack.pop() {
        // glTF gives either a matrix or TRS; `matrix()` returns the matrix either way,
        // column-major, which is also glam's layout.
        let world = parent * Mat4::from_cols_array_2d(&node.transform().matrix());
        if let Some(mesh) = node.mesh() {
            for &ours in mesh_map[mesh.index()].iter().flatten() {
                let m: &MeshAsset = &meshes[ours];
                nodes.push(SceneNode {
                    name: node
                        .name()
                        .map_or_else(|| format!("node {}", node.index()), str::to_owned),
                    mesh: ours,
                    transform: world,
                    aabb: m.local_aabb.transformed(&world),
                });
            }
        }
        stack.extend(node.children().map(|c| (c, world)));
    }
    // The stack visits nodes in reverse; restore file order so results are predictable.
    nodes.reverse();

    Ok(SceneAsset {
        meshes,
        materials,
        nodes,
    })
}

/// Resolve every glTF buffer to bytes: the GLB binary chunk, or an external file.
fn load_buffers(
    document: &gltf::Document,
    mut blob: Option<Vec<u8>>,
    base_dir: Option<&Path>,
) -> Result<Vec<Vec<u8>>> {
    document
        .buffers()
        .map(|buffer| {
            let data = match buffer.source() {
                // GLB: the buffer *is* the file's binary chunk (only buffer 0 may be).
                gltf::buffer::Source::Bin => blob.take().context("GLB has no binary chunk")?,
                gltf::buffer::Source::Uri(uri) => {
                    if uri.starts_with("data:") {
                        bail!("embedded base64 buffers (data: URIs) are not supported; use .glb");
                    }
                    let dir = base_dir.context("external glTF buffer but no base directory")?;
                    let path = dir.join(uri);
                    std::fs::read(&path)
                        .with_context(|| format!("cannot read glTF buffer {}", path.display()))?
                }
            };
            anyhow::ensure!(
                data.len() >= buffer.length(),
                "glTF buffer {} is {} bytes, file says {}",
                buffer.index(),
                data.len(),
                buffer.length()
            );
            Ok(data)
        })
        .collect()
}

fn read_primitive(
    prim: &gltf::Primitive<'_>,
    buffers: &[Vec<u8>],
    name: String,
) -> Result<MeshAsset> {
    // The reader follows accessor -> buffer view -> buffer and decodes the typed values.
    let reader = prim.reader(|b| buffers.get(b.index()).map(Vec::as_slice));
    let positions: Vec<Vec3> = reader
        .read_positions()
        .with_context(|| format!("primitive '{name}' has no POSITION"))?
        .map(Vec3::from_array)
        .collect();
    let vertex_count = u32::try_from(positions.len())?;
    // No index buffer means "vertices 0, 1, 2 form a triangle, then 3, 4, 5...".
    let indices: Vec<u32> = match reader.read_indices() {
        Some(indices) => indices.into_u32().collect(),
        None => (0..vertex_count).collect(),
    };
    anyhow::ensure!(
        indices.len().is_multiple_of(3) && !indices.is_empty(),
        "primitive '{name}': {} indices is not a whole number of triangles",
        indices.len()
    );
    if let Some(bad) = indices.iter().find(|&&i| i >= vertex_count) {
        bail!("primitive '{name}': index {bad} out of range ({vertex_count} vertices)");
    }

    let (positions, normals, indices) = match reader.read_normals() {
        Some(normals) => {
            let normals: Vec<Vec3> = normals.map(Vec3::from_array).collect();
            anyhow::ensure!(
                normals.len() == positions.len(),
                "primitive '{name}': NORMAL count differs from POSITION count"
            );
            (positions, normals, indices)
        }
        None => flat_normals(&positions, &indices),
    };

    Ok(MeshAsset {
        name,
        local_aabb: Aabb::from_points(positions.iter().copied()),
        positions,
        normals,
        indices,
        material: prim.material().index(),
    })
}

/// Generate per-face ("flat") normals for an indexed triangle list.
///
/// A vertex shared by several faces would need several normals, so we *unweld* the mesh:
/// every triangle gets three vertices of its own, all with the face normal. The spec says
/// exactly this: "When normals are not specified, client implementations MUST calculate
/// flat normals".
#[must_use]
pub fn flat_normals(positions: &[Vec3], indices: &[u32]) -> (Vec<Vec3>, Vec<Vec3>, Vec<u32>) {
    let mut out_pos = Vec::with_capacity(indices.len());
    let mut out_nrm = Vec::with_capacity(indices.len());
    for tri in indices.chunks_exact(3) {
        let [a, b, c] = [0, 1, 2].map(|k| positions[tri[k] as usize]);
        // Counter-clockwise winding: (b - a) x (c - a) points out of the front face.
        // `normalize_or_zero`: degenerate (zero-area) triangles get a zero normal rather
        // than NaN.
        let n = (b - a).cross(c - a).normalize_or_zero();
        out_pos.extend([a, b, c]);
        out_nrm.extend([n, n, n]);
    }
    let out_idx = (0..u32::try_from(out_pos.len()).unwrap_or(u32::MAX)).collect();
    (out_pos, out_nrm, out_idx)
}

#[cfg(test)]
mod tests;
