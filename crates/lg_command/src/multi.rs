//! Working on **several entities at once**: the shared core of the editor's multi-select
//! and of the `duplicate` / `transform_entities` commands (so an LLM gets the same
//! operations through MCP as a human gets from Ctrl+D and the gizmo).
//!
//! Three small pieces:
//!
//! 1. **Top-level selection** ([`top_level`]). A prefab instance is expanded into
//!    ordinary entities, and its root *carries* its members (see `crate::prefab`):
//!    moving the root moves them, despawning the root despawns them. So if the selection
//!    holds a root *and* one of its members, an operation must act on the root only;
//!    otherwise the member would be moved twice, or despawned twice (an error the second
//!    time). Every multi-entity operation first reduces the selection to its top level.
//! 2. **Copies as a scene document** ([`export_ids`], [`prepare_copies`]). Duplicate and
//!    copy/paste are the same operation: write the entities as a small scene (plain
//!    entities as values, instances as *records with their overrides*), then import it
//!    with fresh ids and free names. Going through the record is what makes a duplicated
//!    instance keep its overrides (the old editor duplicate re-instantiated the prefab and
//!    dropped them).
//! 3. **Transforming a group around a pivot** ([`GroupDelta`], [`apply_group_delta`]).
//!    The gizmo drags one *virtual* transform (the pivot: the selection's center or the
//!    active entity); each entity then gets the same change *relative to the pivot*.
//!
//! ## The group math
//!
//! A rotation `R` about a pivot `c` moves a point `p` to `c + R (p - c)` and turns the
//! entity's own orientation `q` into `R q`. A translation `t` adds `t` to everything. A
//! scale `s` (per axis, in the pivot's frame `F`) moves `p` to `c + F (s * F⁻¹ (p - c))`:
//! go into the pivot's frame, stretch, come back. Order: scale, rotate, translate (the
//! same order a `Transform` applies to a point).
//!
//! The entity's *own* scale is harder. A `Transform` scales along the entity's local
//! axes, and a non-uniform stretch along *other* axes would need shear, which
//! translation + rotation + scale cannot represent. We take the honest approximation:
//! each local axis of the entity gets the factor of the pivot axis it is most aligned
//! with. Exact for uniform scaling and for entities turned in steps of 90° (most level
//! geometry); an approximation in between, like Blender's "individual origins" without
//! shear.

use std::collections::{BTreeSet, HashSet};

use lg_ecs::{Entity, World};
use lg_math::{Quat, Transform, Vec3};
use lg_reflect::{Reflect, TypeRegistry};

use crate::error::CommandError;
use crate::identity::{find_by_id, id_of, name_of};
use crate::prefab::{self, BOOKKEEPING, PrefabInstance, PrefabMember};
use crate::scene::{Scene, SceneEntity};

/// `base` if free, else `base_2`, `base_3`, ... (an existing `_N` suffix is replaced, so a
/// copy of `crate_2` is `crate_3`, not `crate_2_2`).
#[must_use]
pub fn unique_name(base: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(base) {
        return base.to_owned();
    }
    let stem = match base.rsplit_once('_') {
        Some((stem, n)) if !stem.is_empty() && n.parse::<u32>().is_ok() => stem,
        _ => base,
    };
    (2..)
        .map(|n| format!("{stem}_{n}"))
        .find(|candidate| !taken.contains(candidate))
        .expect("an unused name exists")
}

/// The ids of `ids` that an operation on the whole selection should touch: existing
/// entities, each once, in the given order, without members of an instance whose root is
/// also selected (the root carries them). A member whose root is *not* selected stays:
/// it is edited (or duplicated) as an entity of its own.
#[must_use]
pub fn top_level(world: &World, ids: &[u64]) -> Vec<u64> {
    let present: Vec<(u64, Entity)> = ids
        .iter()
        .filter_map(|id| find_by_id(world, *id).map(|e| (*id, e)))
        .collect();
    let roots: BTreeSet<u64> = present
        .iter()
        .filter(|(_, e)| world.contains::<PrefabInstance>(*e))
        .map(|(id, _)| *id)
        .collect();
    let mut seen = BTreeSet::new();
    present
        .into_iter()
        .filter(|(id, e)| {
            let carried = world
                .get::<PrefabMember>(*e)
                .is_some_and(|m| m.instance != *id && roots.contains(&m.instance));
            !carried && seen.insert(*id)
        })
        .map(|(id, _)| id)
        .collect()
}

/// The entities `ids` (reduced with [`top_level`]) as a scene document without
/// resources: plain entities with their component values, prefab instance roots as
/// instance records *with their overrides* (`prefab::collapse`), members of unselected
/// instances as plain entities (their link to the instance is dropped: a lone member
/// has no prefab to belong to). What copy/paste puts on the clipboard and what
/// `duplicate` imports again.
///
/// # Errors
/// An instance whose prefab file cannot be read.
pub fn export_ids(
    world: &mut World,
    reg: &TypeRegistry,
    ids: &[u64],
) -> Result<Scene, CommandError> {
    let mut entities = Vec::new();
    let mut roots = Vec::new();
    for id in top_level(world, ids) {
        let Some(e) = find_by_id(world, id) else {
            continue;
        };
        if world.contains::<PrefabInstance>(e) {
            roots.push(e);
            continue;
        }
        let mut components: lg_reflect::Map = reg
            .components_of(world, e)
            .unwrap_or_default()
            .into_iter()
            .collect();
        for b in BOOKKEEPING {
            components.remove(b);
        }
        entities.push(SceneEntity {
            id,
            name: name_of(world, e),
            components,
        });
    }
    let instances = prefab::with_library(world, |w, lib| {
        roots
            .iter()
            .map(|root| prefab::collapse(w, reg, lib, *root))
            .collect::<Result<Vec<_>, _>>()
    })?;
    let mut scene = Scene::new(entities);
    scene.instances = instances;
    Ok(scene)
}

/// Make `scene` ready to be imported *next to* what is already in `world`: every name
/// made unique (against the world and the other copies), every placement moved by
/// `offset`. Ids are left alone; import with `keep_ids: false` for fresh ones.
pub fn prepare_copies(world: &World, scene: &mut Scene, offset: Vec3) {
    let mut taken: HashSet<String> = crate::identity::all_names(world).into_iter().collect();
    for e in &mut scene.entities {
        if let Some(n) = &e.name {
            let fresh = unique_name(n, &taken);
            taken.insert(fresh.clone());
            e.name = Some(fresh);
        }
        if offset != Vec3::ZERO {
            if let Some(t) = e.components.get_mut("Transform") {
                if let Ok(mut tr) = Transform::from_value(t) {
                    tr.translation += offset;
                    *t = tr.to_value();
                }
            }
        }
    }
    for r in &mut scene.instances {
        // Instance names: members are named `<instance>/<member>`, so a free instance
        // name gives free member names too.
        let base = r
            .name
            .clone()
            .unwrap_or_else(|| prefab::prefab_stem(&r.prefab));
        let fresh = unique_name(&base, &taken);
        taken.insert(fresh.clone());
        r.name = Some(fresh);
        if offset != Vec3::ZERO {
            if let Ok(mut tr) = Transform::from_value(&r.transform) {
                tr.translation += offset;
                r.transform = tr.to_value();
            }
        }
    }
}

/// Ids of `top` entities among the results of an import: plain spawns and instance
/// roots, not the members (whose ids are derived, at or above
/// `prefab::DERIVED_ID_START`).
#[must_use]
pub fn top_level_spawned(results: &[crate::Response]) -> Vec<u64> {
    results
        .iter()
        .filter_map(|r| match r {
            crate::Response::Spawned { id, .. } if *id < prefab::DERIVED_ID_START => Some(*id),
            _ => None,
        })
        .collect()
}

// ---- transforming a group --------------------------------------------------------------

/// Where a group transform turns and scales around (`transform_entities`' `pivot`).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum Pivot {
    Mode(PivotMode),
    /// A world point `[x, y, z]`.
    Point([f32; 3]),
}

impl Default for Pivot {
    fn default() -> Self {
        Pivot::Mode(PivotMode::Center)
    }
}

/// The named pivots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PivotMode {
    /// The center of the box around every entity's position (the gizmo's default).
    #[default]
    Center,
    /// The first entity's position (the editor's "active entity").
    First,
    /// Every entity around its own position (rotate/scale in place).
    Individual,
}

/// One change applied to a whole group, relative to its pivot (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroupDelta {
    pub translate: Vec3,
    pub rotate: Quat,
    /// Scale factors along the axes of `frame`.
    pub scale: Vec3,
    /// The pivot's orientation: the axes `scale` stretches along.
    pub frame: Quat,
}

impl Default for GroupDelta {
    fn default() -> Self {
        Self {
            translate: Vec3::ZERO,
            rotate: Quat::IDENTITY,
            scale: Vec3::ONE,
            frame: Quat::IDENTITY,
        }
    }
}

impl GroupDelta {
    /// The change that turns the pivot transform `start` into `now` (a gizmo drag of the
    /// pivot): translation difference, rotation difference, scale ratio in `start`'s
    /// frame.
    #[must_use]
    pub fn between(start: &Transform, now: &Transform) -> Self {
        let ratio = |a: f32, b: f32| if a.abs() > 1e-9 { b / a } else { 1.0 };
        Self {
            translate: now.translation - start.translation,
            rotate: (now.rotation * start.rotation.inverse()).normalize(),
            scale: Vec3::new(
                ratio(start.scale.x, now.scale.x),
                ratio(start.scale.y, now.scale.y),
                ratio(start.scale.z, now.scale.z),
            ),
            frame: start.rotation,
        }
    }
}

/// The center of the axis-aligned box around `points` (zero for none). The box center,
/// not the average: adding a third crate next to two does not drag the pivot towards
/// the pair, it stays in the middle of what you see.
#[must_use]
pub fn bounds_center(points: impl IntoIterator<Item = Vec3>) -> Vec3 {
    let mut it = points.into_iter();
    let Some(first) = it.next() else {
        return Vec3::ZERO;
    };
    let (lo, hi) = it.fold((first, first), |(lo, hi), p| (lo.min(p), hi.max(p)));
    (lo + hi) * 0.5
}

/// `start` after the group change `d` around `pivot` (see the module docs).
#[must_use]
pub fn apply_group_delta(start: &Transform, pivot: Vec3, d: &GroupDelta) -> Transform {
    let rel = start.translation - pivot;
    let stretched = d.frame * (d.scale * (d.frame.inverse() * rel));
    let translation = pivot + d.rotate * stretched + d.translate;
    // Each local axis takes the factor of the pivot axis it is most aligned with.
    let to_frame = d.frame.inverse() * start.rotation;
    let factor_of = |local: Vec3| {
        let a = (to_frame * local).abs();
        if a.x >= a.y && a.x >= a.z {
            d.scale.x
        } else if a.y >= a.z {
            d.scale.y
        } else {
            d.scale.z
        }
    };
    let scale = start.scale * Vec3::new(factor_of(Vec3::X), factor_of(Vec3::Y), factor_of(Vec3::Z));
    Transform {
        translation,
        rotation: (d.rotate * start.rotation).normalize(),
        scale,
    }
}

/// The pivot point of `starts` for `pivot` (`None` for [`PivotMode::Individual`]: each
/// entity is its own pivot).
#[must_use]
pub fn pivot_point(starts: &[Transform], pivot: Pivot) -> Option<Vec3> {
    match pivot {
        Pivot::Point(p) => Some(Vec3::from(p)),
        Pivot::Mode(PivotMode::Center) => Some(bounds_center(starts.iter().map(|t| t.translation))),
        Pivot::Mode(PivotMode::First) => Some(starts.first().map_or(Vec3::ZERO, |t| t.translation)),
        Pivot::Mode(PivotMode::Individual) => None,
    }
}

/// Every transform of `starts` after the change `d` around `pivot`.
#[must_use]
pub fn transform_group(starts: &[Transform], pivot: Pivot, d: &GroupDelta) -> Vec<Transform> {
    let p = pivot_point(starts, pivot);
    starts
        .iter()
        .map(|t| apply_group_delta(t, p.unwrap_or(t.translation), d))
        .collect()
}

/// The entity's id and Transform, for the group operations.
#[must_use]
pub fn transforms_of(world: &World, ids: &[u64]) -> Vec<(u64, Transform)> {
    ids.iter()
        .filter_map(|id| {
            let e = find_by_id(world, *id)?;
            world.get::<Transform>(e).map(|t| (*id, *t))
        })
        .collect()
}

/// `id_of` for many entities (handy for tests and the editor).
#[must_use]
pub fn ids_of(world: &World, entities: &[Entity]) -> Vec<u64> {
    entities.iter().filter_map(|e| id_of(world, *e)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: Vec3, b: Vec3) -> bool {
        (a - b).length() < 1e-4
    }

    #[test]
    fn unique_names_replace_a_numeric_suffix() {
        let taken: HashSet<String> = ["crate", "crate_2", "wall_7"].map(String::from).into();
        assert_eq!(unique_name("door", &taken), "door");
        assert_eq!(unique_name("crate", &taken), "crate_3");
        assert_eq!(unique_name("crate_2", &taken), "crate_3");
        assert_eq!(unique_name("wall_7", &taken), "wall_2");
    }

    #[test]
    fn translate_moves_every_entity_by_the_same_amount() {
        let starts = [
            Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
            Transform::from_translation(Vec3::new(-3.0, 2.0, 5.0)),
        ];
        let d = GroupDelta {
            translate: Vec3::new(0.0, 1.0, -2.0),
            ..GroupDelta::default()
        };
        let out = transform_group(&starts, Pivot::default(), &d);
        assert!(approx(out[0].translation, Vec3::new(1.0, 1.0, -2.0)));
        assert!(approx(out[1].translation, Vec3::new(-3.0, 3.0, 3.0)));
    }

    /// Two crates 2 m either side of the center, turned 90 degrees about +Y: they swap
    /// sides around the pivot and turn themselves too.
    #[test]
    fn rotation_turns_positions_and_orientations_around_the_pivot() {
        let starts = [
            Transform::from_translation(Vec3::new(2.0, 0.0, 0.0)),
            Transform::from_translation(Vec3::new(-2.0, 0.0, 0.0)),
        ];
        let q = Quat::from_axis_angle(Vec3::Y, std::f32::consts::FRAC_PI_2);
        let d = GroupDelta {
            rotate: q,
            ..GroupDelta::default()
        };
        let out = transform_group(&starts, Pivot::default(), &d);
        // +X turned 90 degrees about +Y (right-handed) points to -Z.
        assert!(
            approx(out[0].translation, Vec3::new(0.0, 0.0, -2.0)),
            "{}",
            out[0].translation
        );
        assert!(approx(out[1].translation, Vec3::new(0.0, 0.0, 2.0)));
        assert!(out[0].rotation.angle_between(q) < 1e-4);
        // Around the first entity instead: it stays put, the other swings around it.
        let first = transform_group(&starts, Pivot::Mode(PivotMode::First), &d);
        assert!(approx(first[0].translation, starts[0].translation));
        assert!(approx(first[1].translation, Vec3::new(2.0, 0.0, 4.0)));
        // Individual: nobody moves, everybody turns.
        let each = transform_group(&starts, Pivot::Mode(PivotMode::Individual), &d);
        assert!(approx(each[1].translation, starts[1].translation));
        assert!(each[1].rotation.angle_between(q) < 1e-4);
    }

    #[test]
    fn scale_spreads_positions_and_scales_aligned_axes() {
        // The second entity is turned 90 degrees about Y: its local X is the world Z.
        let turned = Quat::from_axis_angle(Vec3::Y, std::f32::consts::FRAC_PI_2);
        let starts = [
            Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
            Transform {
                translation: Vec3::new(-1.0, 0.0, 0.0),
                rotation: turned,
                scale: Vec3::new(1.0, 1.0, 3.0),
            },
        ];
        let d = GroupDelta {
            scale: Vec3::new(2.0, 1.0, 1.0),
            ..GroupDelta::default()
        };
        let out = transform_group(&starts, Pivot::Mode(PivotMode::Center), &d);
        assert!(approx(out[0].translation, Vec3::new(2.0, 0.0, 0.0)));
        assert!(approx(out[1].translation, Vec3::new(-2.0, 0.0, 0.0)));
        assert!(approx(out[0].scale, Vec3::new(2.0, 1.0, 1.0)));
        // World X stretched: that is the turned entity's local Z.
        assert!(
            approx(out[1].scale, Vec3::new(1.0, 1.0, 6.0)),
            "{}",
            out[1].scale
        );
    }

    /// The delta between two pivot transforms, applied to the pivot itself, gives the
    /// second one back (the gizmo relies on it: the single-entity case is the group of
    /// one around its own origin).
    #[test]
    fn delta_between_pivots_round_trips() {
        let a = Transform {
            translation: Vec3::new(1.0, 2.0, 3.0),
            rotation: Quat::from_axis_angle(Vec3::Y, 0.4),
            scale: Vec3::ONE,
        };
        let b = Transform {
            translation: Vec3::new(-1.0, 0.5, 3.0),
            rotation: Quat::from_axis_angle(Vec3::new(1.0, 1.0, 0.0).normalize(), 1.1),
            scale: Vec3::new(2.0, 1.0, 0.5),
        };
        let d = GroupDelta::between(&a, &b);
        let got = apply_group_delta(&a, a.translation, &d);
        assert!(approx(got.translation, b.translation));
        assert!(got.rotation.angle_between(b.rotation) < 1e-4);
        assert!(approx(got.scale, b.scale), "{}", got.scale);
    }

    #[test]
    fn bounds_center_is_the_box_center() {
        let c = bounds_center([
            Vec3::ZERO,
            Vec3::new(2.0, 0.0, 0.0),
            Vec3::new(1.9, 0.0, 0.0),
        ]);
        assert!(approx(c, Vec3::new(1.0, 0.0, 0.0)));
        assert_eq!(bounds_center([]), Vec3::ZERO);
    }

    #[test]
    fn pivot_json_shapes() {
        let p: Pivot = serde_json::from_str("\"center\"").unwrap();
        assert_eq!(p, Pivot::Mode(PivotMode::Center));
        let p: Pivot = serde_json::from_str("[1, 2, 3]").unwrap();
        assert_eq!(p, Pivot::Point([1.0, 2.0, 3.0]));
        assert!(serde_json::from_str::<Pivot>("\"middle\"").is_err());
    }
}
