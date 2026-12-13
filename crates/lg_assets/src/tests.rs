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
