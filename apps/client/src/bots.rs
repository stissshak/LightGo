//! Fake players for testing the renderer without networking (`LIGHTGO_DEMO_BOTS=N`).
//!
//! They are **render-only**: no ECS entities, no collision, no simulation. Each frame we
//! compute where they are from the render time and hand the renderer a list of
//! [`DynamicInstance`]s, exactly what the networked client will do later with the
//! interpolated positions of real remote players. That is also why they may use wall-clock
//! time: they are a visual effect, not gameplay (gameplay uses ticks).

use anyhow::Result;
use lg_assets::primitives::{self, PlayerDims};
use lg_math::{Quat, Transform, Vec3, Vec4};
use lg_render::{DynamicInstance, MaterialDesc, MeshHandle, Renderer};

/// Center of the circle the bots walk: 7 m in front of the spawn point (the player spawns
/// at the origin looking down -Z), in an open part of the test level.
const CIRCLE_CENTER: Vec3 = Vec3::new(0.0, 0.0, -7.0);
const CIRCLE_RADIUS: f32 = 3.0;
/// Walking speed along the circle (m/s), a relaxed walk.
const WALK_SPEED: f32 = 2.0;
/// Body tints (linear RGB), one per bot, cycling: red, blue, green, yellow, purple, orange.
const TINTS: [Vec4; 6] = [
    Vec4::new(0.9, 0.12, 0.1, 1.0),
    Vec4::new(0.12, 0.3, 0.95, 1.0),
    Vec4::new(0.15, 0.8, 0.2, 1.0),
    Vec4::new(0.95, 0.85, 0.1, 1.0),
    Vec4::new(0.6, 0.15, 0.85, 1.0),
    Vec4::new(1.0, 0.45, 0.05, 1.0),
];

/// `LIGHTGO_DEMO_BOTS`: how many bots to spawn (`None` or 0: none).
pub fn count_from_env() -> Option<u32> {
    let value = std::env::var("LIGHTGO_DEMO_BOTS").ok()?;
    match value.parse::<u32>() {
        Ok(0) => None,
        Ok(n) => Some(n),
        Err(_) => {
            log::warn!("LIGHTGO_DEMO_BOTS='{value}' is not a number, no bots");
            None
        }
    }
}

pub struct Bots {
    count: u32,
    body: MeshHandle,
    visor: MeshHandle,
    /// Reused every frame, so building the instance list does not allocate.
    instances: Vec<DynamicInstance>,
}

impl Bots {
    /// Register the player model (body + visor) with the renderer.
    pub fn new(renderer: &mut Renderer, count: u32, dims: PlayerDims) -> Result<Self> {
        // Light grey body: the per-bot tint multiplies it, so it shows up as the tint color.
        let body = renderer.add_mesh(
            &primitives::player_model_sized(dims),
            MaterialDesc::from_color(Vec4::new(0.85, 0.85, 0.85, 1.0)),
        )?;
        // Near-black visor: contrasts with every tint, so the face (facing) is obvious.
        let visor = renderer.add_mesh(
            &primitives::player_visor_sized(dims),
            MaterialDesc::from_color(Vec4::new(0.02, 0.02, 0.025, 1.0)),
        )?;
        log::info!("Demo bots: {count} walking in circles in front of the spawn point");
        Ok(Self {
            count,
            body,
            visor,
            instances: Vec::with_capacity(2 * count as usize),
        })
    }

    /// The instances to draw at render time `time` (seconds): two per bot (body, visor),
    /// sharing one transform.
    pub fn instances(&mut self, time: f32) -> &[DynamicInstance] {
        self.instances.clear();
        for i in 0..self.count {
            let transform = bot_pose(i, self.count, time);
            let tint = TINTS[i as usize % TINTS.len()];
            self.instances.push(DynamicInstance {
                mesh: self.body,
                transform,
                color_tint: Some(tint),
            });
            self.instances.push(DynamicInstance {
                mesh: self.visor,
                transform,
                color_tint: None,
            });
        }
        &self.instances
    }
}

/// Where bot `i` of `count` is at `time`: evenly spaced on the circle, walking
/// counter-clockwise (seen from above), facing where it walks.
fn bot_pose(i: u32, count: u32, time: f32) -> Transform {
    let angular_speed = WALK_SPEED / CIRCLE_RADIUS; // rad/s
    let angle = std::f32::consts::TAU * i as f32 / count.max(1) as f32 + angular_speed * time;
    let (sin, cos) = angle.sin_cos();
    let feet = CIRCLE_CENTER + CIRCLE_RADIUS * Vec3::new(cos, 0.0, sin);
    // Velocity = derivative of the position: tangent to the circle.
    let velocity = Vec3::new(-sin, 0.0, cos);
    // The model faces -Z at yaw 0. Rotating -Z by `yaw` around +Y gives
    // (-sin yaw, 0, -cos yaw); solving that = velocity for yaw:
    let yaw = (-velocity.x).atan2(-velocity.z);
    Transform {
        translation: feet,
        rotation: Quat::from_rotation_y(yaw),
        scale: Vec3::ONE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bots_face_the_direction_they_walk() {
        for i in 0..4 {
            for step in 0..20 {
                let t = step as f32 * 0.37;
                let now = bot_pose(i, 4, t);
                let later = bot_pose(i, 4, t + 1e-3);
                let walked = (later.translation - now.translation).normalize();
                let facing = now.rotation * Vec3::NEG_Z;
                assert!(
                    facing.dot(walked) > 0.999,
                    "bot {i} at {t}: {facing} vs {walked}"
                );
                // Feet on the floor, on the circle.
                assert!(now.translation.y.abs() < 1e-6);
                let r = (now.translation - CIRCLE_CENTER).length();
                assert!((r - CIRCLE_RADIUS).abs() < 1e-4);
            }
        }
    }
}
