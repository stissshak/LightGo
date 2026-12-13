//! Renderer quality settings as an ECS resource, so the editor (View menu), tools
//! (`get_resource` / `set_resource "RenderSettings"`) and the client can change them
//! like any other value. Rendering only: nothing here affects the simulation, and scene
//! files do not save it (it describes the viewer's machine, not the level).
//!
//! The engine does not depend on the renderer: the apps copy these fields into
//! `lg_render::DenoiseSettings` every frame. See `docs/learn/14-denoising.md`.

/// Resource: how the ray traced lighting is denoised, and which debug view is shown.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct RenderSettings {
    /// Denoise the ray traced lighting (soft shadows): a spatiotemporal filter (SVGF)
    /// that makes 1 shadow sample per light look smooth. Off = the raw noisy image.
    pub denoiser: bool,
    /// Spatial filter passes (à-trous wavelet), 0..5; each doubles the blur radius.
    /// 0 = temporal accumulation only.
    #[reflect(range(0, 5))]
    pub atrous_iterations: u32,
    /// Weight of the newest frame in the temporal average (0.02..1): smaller is smoother
    /// but lags more (moving shadows smear); 1 = no history.
    #[reflect(range(0.02, 1.0))]
    pub temporal_alpha: f32,
    /// What the viewport shows: the final image or an intermediate buffer.
    pub debug_view: DebugView,
}

impl Default for RenderSettings {
    fn default() -> Self {
        Self {
            denoiser: true,
            atrous_iterations: 5,
            temporal_alpha: 0.1,
            debug_view: DebugView::Final,
        }
    }
}

/// A debug view of the renderer (same variants as `lg_render::DebugView`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, lg_reflect::Reflect)]
pub enum DebugView {
    /// The normal image.
    #[default]
    Final,
    /// The raw (noisy) lighting, as if the denoiser were off.
    Noisy,
    /// Lighting only, no textures: what the denoiser filters.
    Lighting,
    /// Screen-space motion vectors (grey = still).
    MotionVectors,
    /// Denoiser history length (red = fresh, green = long).
    HistoryLength,
    /// Remaining noise estimate (bright = noisy).
    Variance,
    /// World-space normals.
    Normals,
    /// Linear depth (near = white).
    Depth,
}

impl DebugView {
    /// Every view, in menu order.
    pub const ALL: [Self; 8] = [
        Self::Final,
        Self::Noisy,
        Self::Lighting,
        Self::MotionVectors,
        Self::HistoryLength,
        Self::Variance,
        Self::Normals,
        Self::Depth,
    ];

    /// Menu label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Final => "Final",
            Self::Noisy => "Raw (noisy)",
            Self::Lighting => "Lighting only",
            Self::MotionVectors => "Motion vectors",
            Self::HistoryLength => "History length",
            Self::Variance => "Variance",
            Self::Normals => "Normals",
            Self::Depth => "Depth",
        }
    }

    /// Short lower-case name (the client's `LIGHTGO_DEBUG_VIEW` values; same as
    /// `lg_render::DebugView::name`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Final => "final",
            Self::Noisy => "noisy",
            Self::Lighting => "lighting",
            Self::MotionVectors => "motion",
            Self::HistoryLength => "history",
            Self::Variance => "variance",
            Self::Normals => "normals",
            Self::Depth => "depth",
        }
    }

    /// Inverse of [`DebugView::name`] (case-insensitive).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.name().eq_ignore_ascii_case(name.trim()))
    }
}

#[cfg(test)]
mod tests {
    use lg_ecs::World;
    use lg_reflect::{ReflectWorldExt, Value};

    use super::*;

    #[test]
    fn render_settings_are_reflected_and_validated() {
        let mut world = World::new();
        crate::reflect::register_world_types(&mut world);
        world.insert_resource(RenderSettings::default());
        let registry = world.registry().unwrap().clone();
        let r = registry.resource("RenderSettings").expect("registered");
        assert!(
            !r.saved_in_scenes(),
            "a viewer setting, not part of the level"
        );

        // Tools toggle it by path, enums by variant name.
        r.set_path(&mut world, "denoiser", Value::Bool(false))
            .unwrap();
        r.set_path(&mut world, "debug_view", Value::from("MotionVectors"))
            .unwrap();
        r.set_path(&mut world, "atrous_iterations", Value::Int(2))
            .unwrap();
        let s = *world.resource::<RenderSettings>().unwrap();
        assert!(!s.denoiser);
        assert_eq!(s.debug_view, DebugView::MotionVectors);
        assert_eq!(s.atrous_iterations, 2);
        // Out of range or unknown: rejected with a message.
        assert!(
            r.set_path(&mut world, "atrous_iterations", Value::Int(9))
                .is_err()
        );
        assert!(
            r.set_path(&mut world, "temporal_alpha", Value::Float(0.0))
                .is_err()
        );
        assert!(
            r.set_path(&mut world, "debug_view", Value::from("Sparkles"))
                .is_err()
        );
        // Partial JSON fills the rest from Default.
        let built: RenderSettings = lg_reflect::from_json(r#"{"denoiser": false}"#).unwrap();
        assert_eq!(
            built,
            RenderSettings {
                denoiser: false,
                ..RenderSettings::default()
            }
        );
    }

    #[test]
    fn debug_view_names_round_trip() {
        for v in DebugView::ALL {
            assert_eq!(DebugView::from_name(v.name()), Some(v));
            assert!(!v.label().is_empty());
        }
        assert_eq!(
            DebugView::from_name("HISTORY"),
            Some(DebugView::HistoryLength)
        );
    }
}
