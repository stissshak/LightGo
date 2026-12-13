//! The Console tab: the engine's log, read from `lg_core`'s in-memory ring buffer (the
//! same lines the MCP `get_logs` tool returns), with a level filter and a text filter.
//!
//! The buffer is global and thread-safe; querying it copies lines out. We re-query only
//! when something changed (a new line arrived or a filter was edited), not every frame.

use lg_core::log_capture::{self, Level, LogLine, LogQuery};

pub struct ConsoleState {
    min_level: Level,
    contains: String,
    /// Lines with `seq` below this are hidden ("Clear").
    cleared_before: u64,
    auto_scroll: bool,
    lines: Vec<LogLine>,
    /// `next_seq` and filters at the last query.
    seen: Option<(u64, Level, String, u64)>,
}

impl Default for ConsoleState {
    fn default() -> Self {
        Self {
            min_level: Level::Info,
            contains: String::new(),
            cleared_before: 0,
            auto_scroll: true,
            lines: Vec::new(),
            seen: None,
        }
    }
}

impl ConsoleState {
    fn refresh(&mut self) {
        let next = log_capture::next_seq();
        let key = (
            next,
            self.min_level,
            self.contains.clone(),
            self.cleared_before,
        );
        if self.seen.as_ref() == Some(&key) {
            return;
        }
        self.lines = log_capture::tail(&LogQuery {
            min_level: self.min_level,
            target: None,
            contains: (!self.contains.is_empty()).then(|| self.contains.clone()),
            after: self.cleared_before.checked_sub(1),
            lines: 500,
        });
        self.seen = Some(key);
    }
}

fn level_color(level: Level, ui: &egui::Ui) -> egui::Color32 {
    match level {
        Level::Error => egui::Color32::from_rgb(255, 110, 100),
        Level::Warn => egui::Color32::from_rgb(240, 200, 90),
        Level::Info => ui.visuals().text_color(),
        Level::Debug | Level::Trace => ui.visuals().weak_text_color(),
    }
}

pub fn console_ui(ui: &mut egui::Ui, state: &mut ConsoleState) {
    ui.horizontal(|ui| {
        egui::ComboBox::from_id_salt("console_level")
            .selected_text(format!("{} and above", state.min_level))
            .show_ui(ui, |ui| {
                for l in [
                    Level::Error,
                    Level::Warn,
                    Level::Info,
                    Level::Debug,
                    Level::Trace,
                ] {
                    ui.selectable_value(&mut state.min_level, l, l.as_str());
                }
            });
        ui.add(
            egui::TextEdit::singleline(&mut state.contains)
                .hint_text("filter text")
                .desired_width(180.0),
        );
        if ui.button("Clear").clicked() {
            state.cleared_before = log_capture::next_seq();
        }
        ui.checkbox(&mut state.auto_scroll, "Auto-scroll");
    });
    state.refresh();
    let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .stick_to_bottom(state.auto_scroll)
        .show_rows(ui, row_height, state.lines.len(), |ui, range| {
            for line in &state.lines[range] {
                let target = line.target.rsplit("::").next().unwrap_or(&line.target);
                let text = egui::RichText::new(format!(
                    "{:5} {target}: {}",
                    line.level.as_str(),
                    line.message
                ))
                .monospace()
                .color(level_color(line.level, ui));
                ui.label(text);
            }
        });
}
