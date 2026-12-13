//! CPU-side bookkeeping of the denoiser's history: when to throw it away (camera cuts,
//! resizes...), last frame's camera, and the previous transform of every instance (for
//! motion vectors).
//!
//! Everything here is plain data (no Vulkan), so it is unit tested.

use std::collections::HashMap;

use lg_math::{Mat4, Vec3};

use super::math::prev_from_current;

/// A camera that moves farther than this (meters) between two rendered frames has *cut*
/// (respawn, teleport, editor "focus", play/stop): the history is about another place.
/// Normal movement is ~0.1 m per frame (7 m/s at 60 FPS); even at 20 FPS and a rocket
/// jump it stays under 1 m.
pub const CAMERA_CUT_DISTANCE: f32 = 2.5;

/// Why the history was thrown away this frame (logged at debug level, and tested).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetReason {
    /// Nothing was rendered before (or since the scene was loaded).
    FirstFrame,
    /// The traced rectangle or the output rectangle changed size (window resize, editor
    /// panels moved, render scale changed).
    Resized,
    /// The app asked for it ([`crate::FrameParams::reset_history`]).
    Requested,
    /// The camera jumped (see [`CAMERA_CUT_DISTANCE`]).
    CameraCut,
    /// The denoiser was just switched on: its history is stale.
    DenoiserEnabled,
    /// Temporal anti-aliasing was just switched on: its history is stale (and the camera
    /// starts jittering).
    TemporalAaEnabled,
}

/// What the history check needs to know about a frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameState {
    /// Size of the traced rectangle in pixels (the render resolution).
    pub size: (u32, u32),
    /// Size of the rectangle shown (the output resolution: window or editor viewport).
    /// The TAA history lives at this size.
    pub output_size: (u32, u32),
    pub camera_position: Vec3,
    pub denoise_enabled: bool,
    /// Temporal anti-aliasing (jitter + history) is on.
    pub temporal_aa: bool,
}

/// Should this frame start a fresh history? `prev` is the last *rendered* frame (`None`
/// at startup or after a scene load).
#[must_use]
pub fn reset_reason(
    prev: Option<&FrameState>,
    cur: &FrameState,
    requested: bool,
) -> Option<ResetReason> {
    let Some(prev) = prev else {
        return Some(ResetReason::FirstFrame);
    };
    if requested {
        Some(ResetReason::Requested)
    } else if prev.size != cur.size || prev.output_size != cur.output_size {
        Some(ResetReason::Resized)
    } else if cur.denoise_enabled && !prev.denoise_enabled {
        Some(ResetReason::DenoiserEnabled)
    } else if cur.temporal_aa && !prev.temporal_aa {
        Some(ResetReason::TemporalAaEnabled)
    } else if prev.camera_position.distance(cur.camera_position) > CAMERA_CUT_DISTANCE
        || !cur.camera_position.is_finite()
    {
        Some(ResetReason::CameraCut)
    } else {
        None
    }
}

/// The history state carried from frame to frame.
#[derive(Debug, Default)]
pub struct History {
    /// Last rendered frame, `None` = no history.
    prev: Option<FrameState>,
    /// Last rendered frame's view-projection matrix.
    prev_view_proj: Mat4,
    /// Which of the two copies of the double-buffered images (G-buffer depth/normal/id,
    /// moments, histories, the TAA history) this frame *writes*; the other one holds last
    /// frame's.
    parity: u32,
}

impl History {
    /// Decide for the frame about to be recorded; returns the reset reason (if any) and
    /// the previous view-projection to use for motion vectors (this frame's own matrix
    /// after a reset: then every static pixel has zero motion, which is harmless since
    /// the history is ignored anyway).
    pub fn begin(
        &self,
        cur: &FrameState,
        view_proj: Mat4,
        requested: bool,
    ) -> (Option<ResetReason>, Mat4) {
        let reason = reset_reason(self.prev.as_ref(), cur, requested);
        let prev_vp = if reason.is_some() {
            view_proj
        } else {
            self.prev_view_proj
        };
        (reason, prev_vp)
    }

    /// The frame was submitted: it becomes "the previous frame", and the double-buffered
    /// images swap roles.
    pub fn commit(&mut self, cur: FrameState, view_proj: Mat4) {
        self.prev = Some(cur);
        self.prev_view_proj = view_proj;
        self.parity ^= 1;
    }

    /// Forget everything (scene loaded, images recreated).
    pub fn invalidate(&mut self) {
        self.prev = None;
    }

    /// Index (0/1) of the double-buffered images this frame writes.
    #[must_use]
    pub fn parity(&self) -> u32 {
        self.parity
    }
}

/// Which list an instance key belongs to (level pieces and dynamic objects number their
/// keys independently).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeySpace {
    Level,
    Dynamic,
}

/// Remembers every keyed instance's transform for one frame, so the next frame can tell
/// where each object was: per-object motion vectors.
///
/// Keys are chosen by the app ([`crate::LevelInstance::key`],
/// [`crate::DynamicInstance::key`]): an ECS entity, a player id... Key 0 means "no
/// identity": such an instance is treated as static (identity motion). That is right for
/// the level, and for an unkeyed moving object it only costs history: its pixels
/// reproject onto whatever was there last frame, and the object-id check rejects it.
#[derive(Debug, Default)]
pub struct MotionTracker {
    prev: HashMap<(KeySpace, u64), Mat4>,
    next: HashMap<(KeySpace, u64), Mat4>,
}

impl MotionTracker {
    /// The `prev * current⁻¹` matrix of one instance this frame (see
    /// [`super::math::prev_from_current`]), recording `current` for the next frame.
    /// New keys (no previous transform) are treated as static.
    pub fn motion(&mut self, space: KeySpace, key: u64, current: Mat4) -> Mat4 {
        if key == 0 {
            return Mat4::IDENTITY;
        }
        self.next.insert((space, key), current);
        self.prev
            .get(&(space, key))
            .map_or(Mat4::IDENTITY, |&prev| prev_from_current(prev, current))
    }

    /// The frame was submitted: what was recorded becomes "previous". Keys not seen this
    /// frame are forgotten (despawned objects).
    pub fn commit(&mut self) {
        std::mem::swap(&mut self.prev, &mut self.next);
        self.next.clear();
    }

    /// A frame was abandoned before submission: drop what it recorded.
    pub fn abandon(&mut self) {
        self.next.clear();
    }

    /// Forget all previous transforms (new scene).
    pub fn clear(&mut self) {
        self.prev.clear();
        self.next.clear();
    }
}

/// The 3x4 rows of an affine matrix, as `GpuInstanceData::motion` stores it.
#[must_use]
pub fn affine_rows(m: Mat4) -> [[f32; 4]; 3] {
    let t = m.transpose();
    [
        t.x_axis.to_array(),
        t.y_axis.to_array(),
        t.z_axis.to_array(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(size: (u32, u32), x: f32) -> FrameState {
        FrameState {
            size,
            output_size: size,
            camera_position: Vec3::new(x, 1.7, 0.0),
            denoise_enabled: true,
            temporal_aa: true,
        }
    }

    #[test]
    fn history_reset_triggers() {
        let a = state((1280, 720), 0.0);
        assert_eq!(reset_reason(None, &a, false), Some(ResetReason::FirstFrame));
        // Walking: keep the history.
        assert_eq!(
            reset_reason(Some(&a), &state((1280, 720), 0.15), false),
            None
        );
        assert_eq!(
            reset_reason(Some(&a), &a, true),
            Some(ResetReason::Requested)
        );
        assert_eq!(
            reset_reason(Some(&a), &state((1279, 720), 0.0), false),
            Some(ResetReason::Resized)
        );
        // Respawn / teleport / editor focus: the camera jumps.
        assert_eq!(
            reset_reason(Some(&a), &state((1280, 720), 30.0), false),
            Some(ResetReason::CameraCut)
        );
        // Switching the denoiser on: its history is from long ago.
        let off = FrameState {
            denoise_enabled: false,
            ..a
        };
        assert_eq!(
            reset_reason(Some(&off), &a, false),
            Some(ResetReason::DenoiserEnabled)
        );
        assert_eq!(reset_reason(Some(&a), &off, false), None);
        // Render scale changed: the traced size changes, the output does not.
        let scaled = FrameState {
            size: (640, 360),
            ..a
        };
        assert_eq!(
            reset_reason(Some(&a), &scaled, false),
            Some(ResetReason::Resized)
        );
        // An output size change that rounds to the same render size (half scale: 1281 and
        // 1280 both trace 640 pixels) still resets: the TAA history is at output size.
        let wider = FrameState {
            output_size: (1281, 720),
            ..a
        };
        assert_eq!(
            reset_reason(Some(&a), &wider, false),
            Some(ResetReason::Resized)
        );
        // TAA switched on: its history is stale; switched off: nothing to reset.
        let no_taa = FrameState {
            temporal_aa: false,
            ..a
        };
        assert_eq!(
            reset_reason(Some(&no_taa), &a, false),
            Some(ResetReason::TemporalAaEnabled)
        );
        assert_eq!(reset_reason(Some(&a), &no_taa, false), None);
    }

    #[test]
    fn history_commits_swap_parity_and_keep_the_camera() {
        let mut h = History::default();
        let vp1 = Mat4::from_scale(Vec3::splat(2.0));
        let s = state((64, 64), 0.0);
        let (reason, prev) = h.begin(&s, vp1, false);
        assert_eq!(reason, Some(ResetReason::FirstFrame));
        assert_eq!(prev, vp1, "after a reset the previous camera is this one");
        assert_eq!(h.parity(), 0);
        h.commit(s, vp1);
        assert_eq!(h.parity(), 1);
        let vp2 = Mat4::from_scale(Vec3::splat(3.0));
        assert_eq!(h.begin(&s, vp2, false), (None, vp1));
        h.invalidate();
        assert_eq!(h.begin(&s, vp2, false).0, Some(ResetReason::FirstFrame));
    }

    #[test]
    fn motion_tracker_follows_keys() {
        let mut t = MotionTracker::default();
        let at = |x: f32| Mat4::from_translation(Vec3::new(x, 0.0, 0.0));
        // First sighting: static.
        assert_eq!(t.motion(KeySpace::Dynamic, 7, at(1.0)), Mat4::IDENTITY);
        t.commit();
        // Moved +1: the motion matrix maps the new position back by -1.
        let m = t.motion(KeySpace::Dynamic, 7, at(2.0));
        assert!(
            m.transform_point3(Vec3::new(2.0, 0.0, 0.0))
                .abs_diff_eq(Vec3::new(1.0, 0.0, 0.0), 1e-6)
        );
        // Same key in the other space is another object.
        assert_eq!(t.motion(KeySpace::Level, 7, at(5.0)), Mat4::IDENTITY);
        // Key 0: never tracked.
        assert_eq!(t.motion(KeySpace::Dynamic, 0, at(9.0)), Mat4::IDENTITY);
        t.commit();
        // Not seen in a frame: forgotten (a respawned object starts static).
        t.commit();
        assert_eq!(t.motion(KeySpace::Dynamic, 7, at(3.0)), Mat4::IDENTITY);
        // An abandoned frame records nothing.
        t.abandon();
        t.commit();
        assert_eq!(t.motion(KeySpace::Dynamic, 7, at(4.0)), Mat4::IDENTITY);
    }

    #[test]
    fn affine_rows_are_row_major() {
        let m = Mat4::from_translation(Vec3::new(1.0, 2.0, 3.0));
        let rows = affine_rows(m);
        assert_eq!(rows[0], [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(rows[1], [0.0, 1.0, 0.0, 2.0]);
        assert_eq!(rows[2], [0.0, 0.0, 1.0, 3.0]);
    }
}
