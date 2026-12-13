//! Meshes generated in code: no files, no artists, no GPU.
//!
//! Used for things the engine needs before real art exists, most importantly a stand-in
//! **player model**, so other players are visible while netcode is developed. Living here
//! (and not in `lg_render`) means the server could use the very same shapes, e.g. to build
//! hitboxes that match what clients see, without linking Vulkan.
//!
//! Every shape is built from axis-aligned boxes. Each box gets 24 vertices (4 per face),
//! because a cube corner touches three faces that point in three different directions: one
//! shared vertex could only carry one normal, and the lighting would smear across the edges.

use lg_math::Vec3;

use crate::{Aabb, MeshAsset};

/// Size of the player's collision box, which the model is built to fit.
///
/// The defaults match `lg_engine::MoveConfig::default()` (`stand_height` 1.8 m,
/// `half_width` 0.4 m). `lg_assets` cannot depend on `lg_engine` (the dependency would
/// point the wrong way: assets are below the simulation), so the client passes the real
/// config's values in with [`player_model_sized`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayerDims {
    /// Feet to top of head, meters.
    pub height: f32,
    /// Half the width of the (square) collision box, meters.
    pub half_width: f32,
}

impl Default for PlayerDims {
    fn default() -> Self {
        Self {
            height: 1.8,
            half_width: 0.4,
        }
    }
}

/// The stand-in player model at the default size (see [`player_model_sized`]).
#[must_use]
pub fn player_model() -> MeshAsset {
    player_model_sized(PlayerDims::default())
}

/// A blocky humanoid: two legs, torso, two arms, neck, head, and a "nose" sticking out of
/// the face so you can tell which way it looks.
///
/// Conventions (the same as `lg_engine` players, so a player's `Transform` can be used
/// directly as the model's instance transform):
/// - the **feet are at the origin**, +Y is up, the top of the head is at `dims.height`;
/// - it **faces -Z** (yaw 0 looks toward -Z), +X is its right hand;
/// - everything stays inside the collision box (`|x|, |z| <= half_width`), so what you
///   see is never bigger than what you can hit or bump into.
///
/// The proportions are fractions of the height/width, so a different `MoveConfig` still
/// gets a sensible model. The mesh has no material (`material: None`): the renderer's
/// `add_mesh` takes the material separately. Pair it with [`player_visor`] (a second mesh
/// with its own, darker material) for a clearly visible face.
#[must_use]
pub fn player_model_sized(dims: PlayerDims) -> MeshAsset {
    let h = dims.height;
    let w = dims.half_width;
    let mut mesh = MeshBuilder::default();
    // Legs: 47% of the height, a small gap between them.
    let leg_top = 0.47 * h;
    for side in [-1.0, 1.0] {
        mesh.add_box(
            Vec3::new(side * 0.12 * w, 0.0, -0.3 * w),
            Vec3::new(side * 0.6 * w, leg_top, 0.3 * w),
        );
    }
    // Torso, from the hips to the shoulders.
    let shoulder = 0.80 * h;
    mesh.add_box(
        Vec3::new(-0.72 * w, leg_top, -0.42 * w),
        Vec3::new(0.72 * w, shoulder, 0.42 * w),
    );
    // Arms hanging at the sides, using the remaining width.
    for side in [-1.0, 1.0] {
        mesh.add_box(
            Vec3::new(side * 0.74 * w, 0.44 * h, -0.25 * w),
            Vec3::new(side * 0.98 * w, 0.79 * h, 0.25 * w),
        );
    }
    // Neck and head (the head is the top 15% of the height).
    let head_bottom = 0.84 * h;
    mesh.add_box(
        Vec3::new(-0.15 * w, shoulder, -0.15 * w),
        Vec3::new(0.15 * w, head_bottom, 0.15 * w),
    );
    mesh.add_box(
        Vec3::new(-0.36 * w, head_bottom, -0.38 * w),
        Vec3::new(0.36 * w, h, 0.38 * w),
    );
    // Nose: a small block sticking out of the face toward -Z. Even without the visor
    // (or in silhouette, or in a shadow on the floor) it shows the facing direction.
    let eye = 0.92 * h;
    mesh.add_box(
        Vec3::new(-0.07 * w, eye - 0.06 * h, -0.62 * w),
        Vec3::new(0.07 * w, eye - 0.02 * h, -0.38 * w),
    );
    mesh.finish("player_model")
}

/// A visor across the eyes of [`player_model_sized`] with the same `dims`: a thin slab just
/// in front of the face. Register it as its own mesh with a dark or bright material, and
/// draw it with the same transform as the body.
///
/// Why a separate mesh instead of part of the body? A mesh has exactly one material (one
/// BLAS, one material in the renderer's tables), and the visor should keep its color when
/// the body is tinted per team or per player.
#[must_use]
pub fn player_visor_sized(dims: PlayerDims) -> MeshAsset {
    let h = dims.height;
    let w = dims.half_width;
    let eye = 0.92 * h;
    let mut mesh = MeshBuilder::default();
    // Front of the head is at z = -0.38 w; the visor starts *inside* the head and pokes
    // out 0.04 w in front, so it never leaves a gap and its front face is never coplanar
    // with the head's (coplanar faces would flicker between the two materials).
    mesh.add_box(
        Vec3::new(-0.3 * w, eye - 0.015 * h, -0.42 * w),
        Vec3::new(0.3 * w, eye + 0.035 * h, -0.36 * w),
    );
    mesh.finish("player_visor")
}

/// [`player_visor_sized`] at the default size.
#[must_use]
pub fn player_visor() -> MeshAsset {
    player_visor_sized(PlayerDims::default())
}

/// A unit cube centered on the origin (-0.5..0.5 on every axis).
///
/// The all-purpose effect mesh (milestone 6): scale and rotate it per instance into a
/// rocket (small cube), a tracer (long thin box from the muzzle to the impact) or an
/// explosion flash (a growing cube). One mesh, one BLAS, any number of instances.
#[must_use]
pub fn unit_cube() -> MeshAsset {
    let mut mesh = MeshBuilder::default();
    mesh.add_box(Vec3::splat(-0.5), Vec3::splat(0.5));
    mesh.finish("unit_cube")
}

/// Accumulates boxes into one indexed triangle list.
#[derive(Default)]
struct MeshBuilder {
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
    indices: Vec<u32>,
}

impl MeshBuilder {
    /// Add an axis-aligned box with opposite corners `a` and `b` (in any order): 6 faces,
    /// each 4 vertices with the face normal and 2 counter-clockwise (seen from outside)
    /// triangles.
    fn add_box(&mut self, a: Vec3, b: Vec3) {
        // Sort the corners per axis. Mirrored parts (`side * x`) would otherwise produce
        // an inside-out box: min > max flips every face's winding.
        let (min, max) = (a.min(b), a.max(b));
        // Each face: outward normal, then its 4 corners in counter-clockwise order as seen
        // from outside (i.e. looking against the normal).
        let faces: [(Vec3, [Vec3; 4]); 6] = [
            (
                Vec3::X,
                [
                    Vec3::new(max.x, min.y, max.z),
                    Vec3::new(max.x, min.y, min.z),
                    Vec3::new(max.x, max.y, min.z),
                    Vec3::new(max.x, max.y, max.z),
                ],
            ),
            (
                Vec3::NEG_X,
                [
                    Vec3::new(min.x, min.y, min.z),
                    Vec3::new(min.x, min.y, max.z),
                    Vec3::new(min.x, max.y, max.z),
                    Vec3::new(min.x, max.y, min.z),
                ],
            ),
            (
                Vec3::Y,
                [
                    Vec3::new(min.x, max.y, max.z),
                    Vec3::new(max.x, max.y, max.z),
                    Vec3::new(max.x, max.y, min.z),
                    Vec3::new(min.x, max.y, min.z),
                ],
            ),
            (
                Vec3::NEG_Y,
                [
                    Vec3::new(min.x, min.y, min.z),
                    Vec3::new(max.x, min.y, min.z),
                    Vec3::new(max.x, min.y, max.z),
                    Vec3::new(min.x, min.y, max.z),
                ],
            ),
            (
                Vec3::Z,
                [
                    Vec3::new(min.x, min.y, max.z),
                    Vec3::new(max.x, min.y, max.z),
                    Vec3::new(max.x, max.y, max.z),
                    Vec3::new(min.x, max.y, max.z),
                ],
            ),
            (
                Vec3::NEG_Z,
                [
                    Vec3::new(max.x, min.y, min.z),
                    Vec3::new(min.x, min.y, min.z),
                    Vec3::new(min.x, max.y, min.z),
                    Vec3::new(max.x, max.y, min.z),
                ],
            ),
        ];
        for (normal, corners) in faces {
            // Vertex counts stay tiny (24 per box), far below u32::MAX.
            let base = u32::try_from(self.positions.len()).unwrap_or(u32::MAX);
            self.positions.extend(corners);
            self.normals.extend([normal; 4]);
            // Quad 0-1-2-3 as two triangles sharing the 0-2 diagonal.
            self.indices
                .extend([base, base + 1, base + 2, base, base + 2, base + 3]);
        }
    }

    fn finish(self, name: &str) -> MeshAsset {
        MeshAsset {
            name: name.to_owned(),
            local_aabb: Aabb::from_points(self.positions.iter().copied()),
            positions: self.positions,
            normals: self.normals,
            indices: self.indices,
            material: None,
            // No UVs: code-made meshes are untextured (the renderer fills in defaults).
            ..MeshAsset::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Winding and normals agree on every triangle: (b - a) x (c - a) points along the
    /// stored normal. Ray tracing does not cull here, but the shader's geometric normal
    /// comes from this cross product, so a flipped triangle would shade wrongly.
    fn assert_ccw_outward(mesh: &MeshAsset) {
        assert_eq!(mesh.positions.len(), mesh.normals.len());
        assert!(mesh.indices.len().is_multiple_of(3));
        for tri in mesh.indices.chunks_exact(3) {
            let [a, b, c] = [0, 1, 2].map(|k| mesh.positions[tri[k] as usize]);
            let face = (b - a).cross(c - a).normalize();
            for &i in tri {
                let n = mesh.normals[i as usize];
                assert!(
                    face.dot(n) > 0.999,
                    "triangle {tri:?} winds against its normal {n}"
                );
            }
        }
    }

    #[test]
    fn box_faces_wind_counter_clockwise_outward() {
        let mut b = MeshBuilder::default();
        // Corners deliberately given in "wrong" order on x: add_box must sort them.
        b.add_box(Vec3::new(1.0, 0.0, -2.0), Vec3::new(-1.0, 3.0, 2.0));
        let mesh = b.finish("box");
        assert_eq!(mesh.positions.len(), 24);
        assert_eq!(mesh.indices.len(), 36);
        assert_ccw_outward(&mesh);
        // Outward: each face's normal points away from the box center.
        let center = mesh.local_aabb.center();
        for (p, n) in mesh.positions.iter().zip(&mesh.normals) {
            assert!((*p - center).dot(*n) > 0.0);
        }
    }

    #[test]
    fn unit_cube_is_unit() {
        let c = unit_cube();
        assert_ccw_outward(&c);
        assert_eq!(c.local_aabb.min, Vec3::splat(-0.5));
        assert_eq!(c.local_aabb.max, Vec3::splat(0.5));
    }

    #[test]
    fn player_model_fits_the_collision_box_and_faces_minus_z() {
        let dims = PlayerDims::default();
        let body = player_model();
        let visor = player_visor();
        for mesh in [&body, &visor] {
            assert_ccw_outward(mesh);
            let aabb = mesh.local_aabb;
            assert!(aabb.min.y >= 0.0 && aabb.max.y <= dims.height + 1e-5);
            for axis in [aabb.min.x, aabb.max.x, aabb.min.z, aabb.max.z] {
                assert!(axis.abs() <= dims.half_width + 1e-5, "{aabb:?}");
            }
        }
        // Feet on the ground, head at full height.
        assert!(body.local_aabb.min.y.abs() < 1e-6);
        assert!((body.local_aabb.max.y - dims.height).abs() < 1e-5);
        // Facing -Z: the nose and visor stick out further toward -Z than anything does
        // toward +Z.
        assert!(-body.local_aabb.min.z > body.local_aabb.max.z);
        assert!(visor.local_aabb.max.z < 0.0);
    }

    #[test]
    fn player_model_scales_with_dims() {
        let tall = player_model_sized(PlayerDims {
            height: 2.0,
            half_width: 0.5,
        });
        assert!((tall.local_aabb.max.y - 2.0).abs() < 1e-5);
        assert!(tall.local_aabb.max.x <= 0.5 + 1e-5);
    }
}
