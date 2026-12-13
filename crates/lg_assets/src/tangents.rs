//! Tangents for normal mapping.
//!
//! A normal map stores, per texel, a direction *relative to the surface*: X along the
//! direction in which the texture's `u` grows, Y along growing `v`, Z straight out of the
//! surface. To use it the shader needs those two surface directions at every point: the
//! **tangent** (u) and **bitangent** (v), which together with the normal form the
//! "tangent space" (TBN) basis. glTF stores the tangent per vertex (`TANGENT`, a vec4)
//! and derives the bitangent as `cross(normal, tangent.xyz) * tangent.w`; `w = ±1` says
//! whether the UV layout is mirrored there.
//!
//! When a file has no tangents, the spec asks for the **MikkTSpace** algorithm (Morten
//! Mikkelsen, 2008): the de-facto standard that baking tools (Blender, Substance,
//! xNormal...) use when they *create* normal maps. Any other tangent construction gives
//! slightly different bases, and the map then shows seams and wrong shading, because it
//! was baked against MikkTSpace's. We use the `mikktspace` crate (a Rust port of the
//! reference implementation).

use lg_math::{Vec2, Vec3, Vec4};

use crate::MeshAsset;

/// Generate MikkTSpace tangents for `mesh` (which must have UVs; normals are always
/// present). Falls back to [`fallback_tangents`] if the algorithm gives up (degenerate
/// input).
///
/// MikkTSpace works per *triangle corner*: two triangles sharing a vertex can get
/// different tangents there (at a UV seam or a mirrored island). So we first unweld the
/// mesh (one vertex per corner), run the algorithm, then weld corners whose position,
/// normal, UV and tangent are bit-identical again, so a smooth mesh keeps sharing its
/// vertices (and memory).
pub fn generate_mikktspace(mesh: &mut MeshAsset) {
    if mesh.uvs.len() != mesh.positions.len() {
        mesh.tangents = fallback_tangents(&mesh.normals);
        return;
    }
    let mut corners = Corners {
        positions: Vec::with_capacity(mesh.indices.len()),
        normals: Vec::with_capacity(mesh.indices.len()),
        uvs: Vec::with_capacity(mesh.indices.len()),
        tangents: vec![Vec4::ZERO; mesh.indices.len()],
    };
    for &i in &mesh.indices {
        let i = i as usize;
        corners.positions.push(mesh.positions[i]);
        corners.normals.push(mesh.normals[i]);
        corners.uvs.push(mesh.uvs[i]);
    }
    if !mikktspace::generate_tangents(&mut corners) {
        log::warn!(
            "mesh '{}': MikkTSpace tangent generation failed, using a fallback basis",
            mesh.name
        );
        mesh.tangents = fallback_tangents(&mesh.normals);
        return;
    }
    weld(mesh, corners);
}

/// Some tangent perpendicular to each normal (no UVs to follow). Enough for meshes that
/// are not normal mapped: the shader then never bends the normal, whatever the basis.
#[must_use]
pub fn fallback_tangents(normals: &[Vec3]) -> Vec<Vec4> {
    normals
        .iter()
        .map(|n| n.any_orthonormal_vector().extend(1.0))
        .collect()
}

/// The unwelded mesh MikkTSpace reads (and writes tangents into): corner `3 * face + k`.
struct Corners {
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
    uvs: Vec<Vec2>,
    tangents: Vec<Vec4>,
}

impl mikktspace::Geometry for Corners {
    fn num_faces(&self) -> usize {
        self.positions.len() / 3
    }
    fn num_vertices_of_face(&self, _face: usize) -> usize {
        3
    }
    fn position(&self, face: usize, vert: usize) -> [f32; 3] {
        self.positions[face * 3 + vert].to_array()
    }
    fn normal(&self, face: usize, vert: usize) -> [f32; 3] {
        self.normals[face * 3 + vert].to_array()
    }
    fn tex_coord(&self, face: usize, vert: usize) -> [f32; 2] {
        self.uvs[face * 3 + vert].to_array()
    }
    fn set_tangent_encoded(&mut self, tangent: [f32; 4], face: usize, vert: usize) {
        // Encoded = (tangent.xyz, sign) with bitangent = sign * cross(N, T): exactly the
        // glTF convention.
        self.tangents[face * 3 + vert] = Vec4::from_array(tangent);
    }
}

/// Replace `mesh`'s vertices by the welded `corners`.
fn weld(mesh: &mut MeshAsset, corners: Corners) {
    use std::collections::HashMap;
    // Key: the raw bits of all 12 floats. Bit-exact equality is what we want: corners
    // copied from the same vertex with the same tangent compare equal, anything else
    // (even -0.0 vs 0.0) simply stays a separate vertex, which is always correct.
    let mut index_of: HashMap<[u32; 12], u32> = HashMap::new();
    let mut out = MeshAsset {
        name: std::mem::take(&mut mesh.name),
        material: mesh.material,
        local_aabb: mesh.local_aabb,
        ..MeshAsset::default()
    };
    for k in 0..corners.positions.len() {
        let (p, n, uv, t) = (
            corners.positions[k],
            corners.normals[k],
            corners.uvs[k],
            corners.tangents[k],
        );
        let mut key = [0u32; 12];
        for (slot, f) in key.iter_mut().zip(
            p.to_array()
                .into_iter()
                .chain(n.to_array())
                .chain(uv.to_array())
                .chain(t.to_array()),
        ) {
            *slot = f.to_bits();
        }
        let index = *index_of.entry(key).or_insert_with(|| {
            out.positions.push(p);
            out.normals.push(n);
            out.uvs.push(uv);
            out.tangents.push(t);
            u32::try_from(out.positions.len() - 1).unwrap_or(u32::MAX)
        });
        out.indices.push(index);
    }
    *mesh = out;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Aabb;

    /// A unit quad in the XZ plane facing +Y, u along +X and v along +Z, as two triangles
    /// sharing two vertices.
    fn quad() -> MeshAsset {
        let positions = vec![
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(0.0, 0.0, 1.0),
            Vec3::new(1.0, 0.0, 1.0),
            Vec3::new(1.0, 0.0, 0.0),
        ];
        MeshAsset {
            name: "quad".into(),
            local_aabb: Aabb::from_points(positions.iter().copied()),
            uvs: positions.iter().map(|p| Vec2::new(p.x, p.z)).collect(),
            normals: vec![Vec3::Y; 4],
            positions,
            // Counter-clockwise seen from +Y.
            indices: vec![0, 1, 2, 0, 2, 3],
            ..MeshAsset::default()
        }
    }

    #[test]
    fn mikktspace_tangent_follows_u_and_bitangent_follows_v() {
        let mut mesh = quad();
        generate_mikktspace(&mut mesh);
        // Welded back to the 4 shared vertices.
        assert_eq!(mesh.positions.len(), 4);
        assert_eq!(mesh.indices.len(), 6);
        assert_eq!(mesh.tangents.len(), 4);
        for (t, n) in mesh.tangents.iter().zip(&mesh.normals) {
            let tangent = t.truncate();
            assert!((tangent - Vec3::X).length() < 1e-4, "tangent {t}");
            assert!(tangent.dot(*n).abs() < 1e-4, "perpendicular to the normal");
            // glTF: bitangent = cross(N, T) * w must point along growing v (+Z).
            let bitangent = n.cross(tangent) * t.w;
            assert!(
                (bitangent - Vec3::Z).length() < 1e-4,
                "bitangent {bitangent}"
            );
        }
    }

    #[test]
    fn mirrored_uvs_flip_the_handedness() {
        let mut plain = quad();
        generate_mikktspace(&mut plain);
        let mut mesh = quad();
        for uv in &mut mesh.uvs {
            uv.y = -uv.y; // v now grows toward -Z: the UV layout is mirrored
        }
        generate_mikktspace(&mut mesh);
        for (t, n) in mesh.tangents.iter().zip(&mesh.normals) {
            assert_eq!(t.w, -plain.tangents[0].w, "handedness flips");
            let bitangent = n.cross(t.truncate()) * t.w;
            assert!(
                (bitangent + Vec3::Z).length() < 1e-4,
                "bitangent {bitangent}"
            );
        }
    }

    #[test]
    fn fallback_is_perpendicular_and_unit() {
        for n in [Vec3::X, Vec3::Y, Vec3::new(0.3, -0.5, 0.8).normalize()] {
            let t = fallback_tangents(&[n])[0];
            assert!(t.truncate().dot(n).abs() < 1e-5);
            assert!((t.truncate().length() - 1.0).abs() < 1e-5);
        }
    }
}
