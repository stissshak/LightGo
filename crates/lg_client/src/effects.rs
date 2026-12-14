//! Drawing weapon effects: tracers, rockets and explosions, all as instances of one unit
//! cube (`lg_assets::primitives::unit_cube`) with a per-kind color.
//!
//! Why boxes? They're what we have (no particle system yet), they are ray traced like
//! everything else (rockets cast shadows!), and one mesh serves every effect: the
//! instance transform stretches it into a 1.5 cm thick line or a growing flash.

use anyhow::Result;
use lg_assets::primitives;
use lg_math::Vec4;
use lg_render::{DynamicInstance, MaterialDesc, MeshHandle, Renderer};

use crate::session::{EffectKind, EffectView};

#[derive(Debug, Clone, Copy)]
pub struct EffectMeshes {
    cube: MeshHandle,
}

impl EffectMeshes {
    pub fn new(renderer: &mut Renderer) -> Result<Self> {
        // White base: the per-instance tint gives each effect its color.
        let cube = renderer.add_mesh(
            &primitives::unit_cube(),
            MaterialDesc::from_color(Vec4::new(1.0, 1.0, 1.0, 1.0)),
        )?;
        Ok(Self { cube })
    }

    pub fn push(&self, out: &mut Vec<DynamicInstance>, effect: &EffectView) {
        let tint = match effect.kind {
            EffectKind::Tracer => Vec4::new(1.0, 0.85, 0.3, 1.0),
            EffectKind::Rocket => Vec4::new(0.9, 0.25, 0.1, 1.0),
            EffectKind::Explosion => Vec4::new(1.0, 0.55, 0.1, 1.0),
        };
        // A zero scale would make a degenerate instance: skip it.
        if effect.transform.scale.min_element() <= 0.0 || !effect.transform.scale.is_finite() {
            return;
        }
        // Unkeyed (key 0): effects have no stable id across frames (rockets are not
        // numbered on the wire). The renderer then treats them as static; their pixels
        // simply restart the denoiser's history while they move (no smearing).
        out.push(DynamicInstance {
            color_tint: Some(tint),
            ..DynamicInstance::new(self.cube, effect.transform)
        });
    }
}
