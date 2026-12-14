//! Drawing players: the stand-in player model (body + visor) as renderer dynamic instances,
//! and a stable color per player id.
//!
//! Shared by the render-only demo bots (`bots.rs`) and real remote players in network mode
//! (`net_game.rs`): both just produce a feet position + yaw per player each frame.

use anyhow::Result;
use lg_assets::primitives::{self, PlayerDims};
use lg_math::{Transform, Vec4};
use lg_render::{DynamicInstance, MaterialDesc, MeshHandle, Renderer};

/// The two meshes of the player model, registered with the renderer once.
#[derive(Debug, Clone, Copy)]
pub struct PlayerMeshes {
    body: MeshHandle,
    visor: MeshHandle,
}

impl PlayerMeshes {
    /// Register the model, sized like the simulation's players so a drawn player is exactly
    /// as big as the collision box it really has.
    pub fn new(renderer: &mut Renderer) -> Result<Self> {
        let cfg = lg_game::move_config();
        let dims = PlayerDims {
            height: cfg.stand_height,
            half_width: cfg.half_width,
        };
        // Light grey body: a per-player tint multiplies it, so it shows up as the tint color.
        let body = renderer.add_mesh(
            &primitives::player_model_sized(dims),
            MaterialDesc::from_color(Vec4::new(0.85, 0.85, 0.85, 1.0)),
        )?;
        // Near-black visor: contrasts with every tint, so the facing direction is obvious.
        let visor = renderer.add_mesh(
            &primitives::player_visor_sized(dims),
            MaterialDesc::from_color(Vec4::new(0.02, 0.02, 0.025, 1.0)),
        )?;
        Ok(Self { body, visor })
    }

    /// Append the two instances (body, visor) of one player at `transform` (feet + yaw).
    /// `id` identifies the player across frames (any number unique among the players
    /// drawn): the renderer keys the instances by it to compute motion vectors, so the
    /// denoiser follows the moving body instead of smearing it.
    pub fn push(&self, out: &mut Vec<DynamicInstance>, transform: Transform, tint: Vec4, id: u64) {
        // Two keys per player (body, visor); never 0 (0 = "no identity").
        let key = (id + 1) << 1;
        out.push(DynamicInstance {
            color_tint: Some(tint),
            key,
            ..DynamicInstance::new(self.body, transform)
        });
        out.push(DynamicInstance {
            key: key | 1,
            ..DynamicInstance::new(self.visor, transform)
        });
    }
}

/// A stable, distinct body color for network player `id` (linear RGB).
///
/// Hues step by the golden ratio (0.618... of a turn per id): consecutive ids land far apart
/// on the color wheel and no two of the first 16 are close, without a hand-made table. The
/// same id always gets the same color on every client.
#[must_use]
pub fn player_tint(id: u32) -> Vec4 {
    const GOLDEN: f32 = 0.618_034;
    let hue = (0.02 + id as f32 * GOLDEN).fract();
    let (r, g, b) = hsv_to_rgb(hue, 0.85, 0.9);
    Vec4::new(r, g, b, 1.0)
}

/// HSV (all 0..1) to RGB, the standard hexagon formula.
fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (f32, f32, f32) {
    let sector = h * 6.0;
    let i = sector.floor();
    let f = sector - i;
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    match i as i32 % 6 {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tints_are_stable_and_distinct() {
        assert_eq!(player_tint(3), player_tint(3));
        for a in 0..16 {
            for b in a + 1..16 {
                let d = (player_tint(a) - player_tint(b)).length();
                assert!(d > 0.1, "players {a} and {b} look alike ({d})");
            }
        }
    }
}
