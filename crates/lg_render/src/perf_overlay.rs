//! The perf overlay (F3 in the client): `lg_profile`'s numbers drawn with the 2D
//! [`Overlay`]. Pure CPU, like `overlay.rs`; the data comes from
//! [`lg_profile::PerfMonitor::snapshot`].
//!
//! Two forms ([`OverlayMode`]):
//! - **FPS**: one line in the top-left corner (`144 FPS  6.9 ms  1% low 98 | offline`).
//! - **Detailed**: a panel with the headline numbers, a **frame-time graph** of the last
//!   ~240 frames, CPU time per main-loop phase, GPU time per render pass, counts and
//!   resolutions.
//!
//! **Reading the graph.** One bar per frame, newest on the right, height = frame time.
//! Two guide lines mark 16.7 ms (60 FPS) and 33.3 ms (30 FPS). Bars are green up to
//! 16.7 ms, yellow up to 33.3 ms, red above. A flat graph is smooth play even at a lower
//! FPS; isolated tall bars are hitches (stutter) that an FPS counter averages away. The
//! vertical scale grows with the slowest frames (at least to 33.3 ms) so a spike is never
//! cut off.

use lg_math::Vec2;
use lg_profile::{OverlayMode, PerfSnapshot};

use crate::overlay::{Color, Overlay, text_size};

/// Frame time of 60 FPS and 30 FPS (ms): the graph's guide lines and color thresholds.
const MS_60: f32 = 1000.0 / 60.0;
const MS_30: f32 = 1000.0 / 30.0;

/// Text color of the panel.
const TEXT: Color = Color::rgb(0.9, 0.9, 0.9);
/// Headline color.
const HEAD: Color = Color::rgb(1.0, 1.0, 1.0);

/// Draw `snap` in `mode` with its top-left corner at `at` (pixels), font scale `scale`
/// (an integer, like the HUD: 1 below 1080p, 2 at 1080p). `extra` is appended to the FPS
/// line (the network status). Returns the panel's size (zero for [`OverlayMode::Off`]).
pub fn draw_perf_overlay(
    o: &mut Overlay,
    snap: &PerfSnapshot,
    mode: OverlayMode,
    at: Vec2,
    scale: u32,
    extra: &str,
) -> Vec2 {
    let scale = scale.max(1);
    let px = scale as f32;
    match mode {
        OverlayMode::Off => Vec2::ZERO,
        OverlayMode::Fps => {
            // `fps | a | b | c`, wrapped at the ` | ` separators to fit the screen.
            let max_w = (o.size().x - 2.0 * at.x).max(1.0);
            let mut text = snap.fps_line();
            let mut line_w = text_size(&text, scale).x;
            for part in extra.split(" | ").filter(|p| !p.trim().is_empty()) {
                let w = text_size(&format!(" | {part}"), scale).x;
                if line_w + w > max_w {
                    text.push('\n');
                    text.push_str(part);
                    line_w = text_size(part, scale).x;
                } else {
                    text.push_str(" | ");
                    text.push_str(part);
                    line_w += w;
                }
            }
            let size = text_size(&text, scale);
            panel(o, at, size, px);
            o.text_shadowed(at, &text, scale, TEXT);
            size
        }
        OverlayMode::Detailed => detailed(o, snap, at, scale),
    }
}

/// The detailed panel: headline lines, graph, the rest of the lines.
fn detailed(o: &mut Overlay, snap: &PerfSnapshot, at: Vec2, scale: u32) -> Vec2 {
    let px = scale as f32;
    let head = snap.stat_lines();
    let rest = snap.detail_lines();
    let line_h = text_size("X", scale).y + 2.0 * px;
    // One graph column per sample, `scale` pixels wide, so the graph is as crisp as the
    // font. 240 samples at scale 2 = 480 px.
    let graph_w = snap.graph_capacity.max(1) as f32 * px;
    let graph_h = 48.0 * px;
    let text_w = head
        .iter()
        .chain(&rest)
        .map(|l| text_size(l, scale).x)
        .fold(0.0, f32::max);
    // The guide-line labels sit right of the graph.
    let width = text_w.max(graph_w + 2.0 * px + text_size("60 FPS", scale).x);
    let gap = 4.0 * px;
    let height = line_h * (head.len() + rest.len()) as f32 + graph_h + 2.0 * gap;
    panel(o, at, Vec2::new(width, height), px);

    let mut y = at.y;
    for (i, line) in head.iter().enumerate() {
        let color = if i == 0 { HEAD } else { TEXT };
        o.text_shadowed(Vec2::new(at.x, y), line, scale, color);
        y += line_h;
    }
    y += gap;
    graph(
        o,
        snap,
        Vec2::new(at.x, y),
        Vec2::new(graph_w, graph_h),
        scale,
    );
    y += graph_h + gap;
    for line in &rest {
        o.text_shadowed(Vec2::new(at.x, y), line, scale, TEXT);
        y += line_h;
    }
    Vec2::new(width, height)
}

/// The vertical scale of the graph (ms at the top): at least 33.3 ms, else the slowest
/// frame shown plus 10%, so the tallest bar never leaves the box.
#[must_use]
pub fn graph_scale_ms(samples: &[f32]) -> f32 {
    let max = samples.iter().copied().fold(0.0, f32::max);
    (max * 1.1).max(MS_30)
}

/// Bar color for a frame of `ms`: green (60 FPS or better), yellow (30-60), red (< 30).
/// 5% of slack: with vsync on a 60 Hz screen frame times jitter around 16.7 ms (the
/// timer reads when our loop wakes up, not when the display flipped), and those frames
/// are on time.
#[must_use]
pub fn bar_color(ms: f32) -> Color {
    if ms <= MS_60 * 1.05 {
        Color::rgb(0.3, 0.85, 0.35)
    } else if ms <= MS_30 * 1.05 {
        Color::rgb(0.95, 0.8, 0.2)
    } else {
        Color::rgb(0.95, 0.3, 0.25)
    }
}

/// Frame-time bars in the box at `min` of `size`, newest on the right.
fn graph(o: &mut Overlay, snap: &PerfSnapshot, min: Vec2, size: Vec2, scale: u32) {
    let px = scale as f32;
    o.rect(min, size, Color::BLACK.with_alpha(0.35));
    let top_ms = graph_scale_ms(&snap.graph);
    let y_of = |ms: f32| min.y + size.y * (1.0 - (ms / top_ms).clamp(0.0, 1.0));
    // Right-aligned: while the window fills up, bars grow in from the right.
    let start = size.x - snap.graph.len() as f32 * px;
    for (i, &ms) in snap.graph.iter().enumerate() {
        let x = min.x + start + i as f32 * px;
        let top = y_of(ms).min(min.y + size.y - px); // at least one pixel tall
        o.rect(
            Vec2::new(x, top),
            Vec2::new(px, min.y + size.y - top),
            bar_color(ms),
        );
    }
    // Guide lines on top of the bars, labeled just right of the box (off the bars).
    for (ms, label) in [(MS_60, "60 FPS"), (MS_30, "30 FPS")] {
        let y = y_of(ms).round();
        o.rect(
            Vec2::new(min.x, y),
            Vec2::new(size.x, px),
            Color::WHITE.with_alpha(0.35),
        );
        let label_size = text_size(label, scale);
        o.text(
            Vec2::new(min.x + size.x + 2.0 * px, y - label_size.y / 2.0),
            label,
            scale,
            Color::WHITE.with_alpha(0.8),
        );
    }
}

/// Translucent box behind the panel, padded by 4 UI pixels (same look as the HUD's).
fn panel(o: &mut Overlay, pos: Vec2, size: Vec2, px: f32) {
    let pad = Vec2::splat(4.0 * px);
    o.rect(pos - pad, size + 2.0 * pad, Color::BLACK.with_alpha(0.55));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> PerfSnapshot {
        let graph: Vec<f32> = (0..240).map(|i| 5.0 + (i % 40) as f32).collect();
        PerfSnapshot {
            summary: lg_profile::summarize(&mut graph.clone()),
            graph,
            graph_capacity: 240,
            cpu: vec![
                ("input", 0.1),
                ("sim", 0.5),
                ("render", 3.0),
                ("other", 1.0),
            ],
            gpu: vec![("trace", 3.0), ("atrous", 0.6), ("taa", 0.2)],
            gpu_total_ms: 3.8,
            ..PerfSnapshot::default()
        }
    }

    #[test]
    fn off_draws_nothing() {
        let mut o = Overlay::new(1920, 1080);
        let size = draw_perf_overlay(&mut o, &snapshot(), OverlayMode::Off, Vec2::ZERO, 2, "");
        assert_eq!(size, Vec2::ZERO);
        assert!(o.is_empty());
    }

    #[test]
    fn fps_is_one_line_and_detailed_is_a_bigger_panel() {
        let snap = snapshot();
        let mut o = Overlay::new(1920, 1080);
        let at = Vec2::splat(16.0);
        let fps = draw_perf_overlay(&mut o, &snap, OverlayMode::Fps, at, 2, "offline");
        assert_eq!(fps.y, text_size("X", 2).y, "one line");
        let mut d = Overlay::new(1920, 1080);
        let det = draw_perf_overlay(&mut d, &snap, OverlayMode::Detailed, at, 2, "");
        assert!(det.y > 8.0 * fps.y && det.x >= 480.0, "{det:?}");
        // A long status line wraps at its separators instead of leaving the screen.
        let long = ["part of a long status"; 12].join(" | ");
        let mut w = Overlay::new(640, 360);
        let wrapped = draw_perf_overlay(&mut w, &snap, OverlayMode::Fps, at, 1, &long);
        assert!(wrapped.x <= 640.0 - 32.0, "{wrapped:?}");
        assert!(wrapped.y > text_size("X", 1).y, "several lines");
        // Everything stays on a 1080p screen.
        for v in d.vertices() {
            assert!(v.pos[0] >= 0.0 && v.pos[0] <= 1920.0, "{:?}", v.pos);
            assert!(v.pos[1] >= 0.0 && v.pos[1] <= 1080.0, "{:?}", v.pos);
        }
    }

    #[test]
    fn graph_scale_and_colors() {
        assert_eq!(graph_scale_ms(&[]), MS_30);
        assert_eq!(graph_scale_ms(&[5.0, 10.0]), MS_30);
        assert!((graph_scale_ms(&[100.0]) - 110.0).abs() < 1e-4);
        assert_eq!(bar_color(10.0), Color::rgb(0.3, 0.85, 0.35));
        assert_eq!(bar_color(17.0), Color::rgb(0.3, 0.85, 0.35), "vsync jitter");
        assert_eq!(bar_color(20.0), Color::rgb(0.95, 0.8, 0.2));
        assert_eq!(bar_color(50.0), Color::rgb(0.95, 0.3, 0.25));
    }
}
