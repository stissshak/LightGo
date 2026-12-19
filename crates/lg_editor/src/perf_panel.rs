//! View > Performance: the client's perf overlay as an egui window. Same numbers
//! (`lg_profile::PerfSnapshot`, same text lines), drawn with egui instead of the bitmap
//! font: a frame-time graph, CPU time per editor phase, GPU time per render pass, counts.
//!
//! The editor's phases (`main.rs`): `camera` (fly camera / play session), `ui` (egui: the
//! editor UI itself), `tools` (remote endpoint, events), `scene` (gathering instances and
//! lights) and `render`. See `docs/learn/22-profiling.md`.

use egui::{Color32, Pos2, Rect, Sense, Stroke, Vec2};
use lg_profile::PerfSnapshot;

/// Frame time of 60 / 30 FPS (ms): guide lines and bar colors, like the client overlay.
const MS_60: f32 = 1000.0 / 60.0;
const MS_30: f32 = 1000.0 / 30.0;

/// The Performance window (if `open`); closing it clears `open`.
pub fn performance_window(ctx: &egui::Context, open: &mut bool, snap: &PerfSnapshot) {
    egui::Window::new("Performance")
        .open(open)
        .default_width(460.0)
        // Over the viewport, right of the hierarchy panel.
        .default_pos([240.0, 64.0])
        .resizable(true)
        .show(ctx, |ui| {
            for (i, line) in snap.stat_lines().iter().enumerate() {
                let text = egui::RichText::new(line).monospace();
                ui.label(if i == 0 { text.strong() } else { text });
            }
            graph(ui, snap);
            for line in snap.detail_lines() {
                // No wrapping: the columns of numbers line up like in the client overlay.
                ui.add(egui::Label::new(egui::RichText::new(line).monospace()).extend());
            }
            ui.weak(
                "Frame time of each frame (newest right); lines at 60 and 30 FPS. \
                 GPU times lag ~2 frames (timestamp queries).",
            );
        });
}

/// One bar per frame, green / yellow / red by frame time, scaled to at least 33 ms.
fn graph(ui: &mut egui::Ui, snap: &PerfSnapshot) {
    let width = ui.available_width().max(120.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 70.0), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, Color32::from_black_alpha(120));
    let top_ms = (snap.graph.iter().copied().fold(0.0f32, f32::max) * 1.1).max(MS_30);
    let y_of = |ms: f32| rect.bottom() - rect.height() * (ms / top_ms).clamp(0.0, 1.0);
    let n = snap.graph_capacity.max(1) as f32;
    let bar_w = rect.width() / n;
    // Right-aligned: the window fills up from the right.
    let x0 = rect.right() - snap.graph.len() as f32 * bar_w;
    for (i, &ms) in snap.graph.iter().enumerate() {
        let x = x0 + i as f32 * bar_w;
        let color = if ms <= MS_60 * 1.05 {
            Color32::from_rgb(77, 217, 89)
        } else if ms <= MS_30 * 1.05 {
            Color32::from_rgb(242, 204, 51)
        } else {
            Color32::from_rgb(242, 77, 64)
        };
        painter.rect_filled(
            Rect::from_min_max(Pos2::new(x, y_of(ms)), Pos2::new(x + bar_w, rect.bottom())),
            0.0,
            color,
        );
    }
    for (ms, label) in [(MS_60, "60 FPS"), (MS_30, "30 FPS")] {
        let y = y_of(ms);
        painter.hline(
            rect.x_range(),
            y,
            Stroke::new(1.0, Color32::from_white_alpha(90)),
        );
        painter.text(
            Pos2::new(rect.left() + 4.0, y - 2.0),
            egui::Align2::LEFT_BOTTOM,
            label,
            egui::FontId::monospace(10.0),
            Color32::from_white_alpha(200),
        );
    }
}
