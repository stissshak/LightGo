//! File > Package game...: a small window around `lg_package` (the same code as
//! `lightgo package`, docs/learn/26-packaging.md).
//!
//! Packaging compiles the game in release, which takes minutes. The editor must keep
//! drawing frames meanwhile, so the work runs on a background thread
//! (`lg_package::Job::spawn`); every frame this window reads the job's status (current
//! step, the last build lines, warnings) and shows it. When it is done the output folder
//! opens in the system file manager.
//!
//! Kept in its own file with one entry point ([`PackageDialog::ui`]) and one menu item
//! in `ui.rs`, so it stays out of the way of other editor work.

use std::path::PathBuf;

use lg_package::{ArchiveKind, Job, JobState, PackageOptions, TargetOs};

/// The window's state (lives in `EditorUi`).
#[derive(Default)]
pub struct PackageDialog {
    pub open: bool,
    target_windows: bool,
    out: String,
    server: bool,
    archive: bool,
    all_assets: bool,
    job: Option<Job>,
    revealed: bool,
}

impl PackageDialog {
    /// File > Package game...: show the window (output folder defaults to
    /// `<project>/dist`).
    pub fn show_window(&mut self) {
        if self.out.is_empty() {
            self.out = lg_core::paths::game_root()
                .join("dist")
                .to_string_lossy()
                .into_owned();
        }
        self.open = true;
    }

    /// Draw the window if it is open (call once a frame).
    pub fn ui(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }
        let mut open = self.open;
        egui::Window::new("Package game")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(560.0)
            .show(ctx, |ui| self.contents(ui));
        self.open = open;
    }

    fn contents(&mut self, ui: &mut egui::Ui) {
        let running = self.job.as_ref().is_some_and(Job::running);
        ui.add_enabled_ui(!running, |ui| {
            ui.label(format!(
                "Builds {} for players (release, without the editor) and writes a folder \
                 with the executable and the data it uses.",
                lg_game::project::name()
            ));
            ui.horizontal(|ui| {
                ui.label("Target:");
                ui.radio_value(&mut self.target_windows, false, "Linux");
                ui.radio_value(&mut self.target_windows, true, "Windows");
            });
            if self.target_windows != cfg!(windows) {
                ui.small(
                    "Building for another OS needs a cross toolchain; without one this \
                     fails with instructions (CI packages both).",
                );
            }
            ui.horizontal(|ui| {
                ui.label("Output folder:");
                ui.text_edit_singleline(&mut self.out);
            });
            ui.checkbox(
                &mut self.server,
                "Also build the dedicated server (headless)",
            );
            ui.checkbox(&mut self.archive, "Also write an archive (.zip / .tar.gz)");
            ui.checkbox(
                &mut self.all_assets,
                "Ship every data file (not only the referenced ones)",
            );
        });
        ui.horizontal(|ui| {
            if !running && ui.button("Package").clicked() {
                self.start();
            }
            if running
                && ui.button("Cancel").clicked()
                && let Some(j) = &self.job
            {
                j.cancel();
            }
        });
        let Some(st) = self.job.as_ref().map(Job::status) else {
            return;
        };
        ui.separator();
        match &st.state {
            JobState::Running => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("{} ({:.0} s)", st.step, st.seconds));
                });
                // Keep repainting while the job runs, even if the mouse does not move.
                ui.ctx().request_repaint();
            }
            JobState::Done(report) => {
                ui.colored_label(
                    egui::Color32::LIGHT_GREEN,
                    format!(
                        "Done: {} ({} files, {}) in {:.0} s",
                        report.folder.display(),
                        report.files.len(),
                        lg_package::human_bytes(report.bytes),
                        report.seconds
                    ),
                );
                if !self.revealed {
                    self.revealed = true;
                    lg_package::reveal(&report.folder);
                }
                if ui.button("Open folder").clicked() {
                    lg_package::reveal(&report.folder);
                }
            }
            JobState::Failed(e) => {
                ui.colored_label(egui::Color32::LIGHT_RED, format!("Failed: {e}"));
            }
        }
        if !st.warnings.is_empty() {
            ui.collapsing(format!("{} warning(s)", st.warnings.len()), |ui| {
                for w in &st.warnings {
                    ui.label(w);
                }
            });
        }
        egui::ScrollArea::vertical()
            .max_height(220.0)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for line in &st.log {
                    ui.monospace(line);
                }
            });
    }

    fn start(&mut self) {
        let target = if self.target_windows {
            TargetOs::Windows
        } else {
            TargetOs::Linux
        };
        let opts = PackageOptions {
            project: lg_core::paths::game_root(),
            out: Some(PathBuf::from(self.out.trim())),
            target,
            server: self.server,
            all_assets: self.all_assets,
            archive: self.archive.then_some(if self.target_windows {
                ArchiveKind::Zip
            } else {
                ArchiveKind::TarGz
            }),
            ..PackageOptions::default()
        };
        log::info!("Packaging: {opts:?}");
        self.revealed = false;
        self.job = Some(Job::spawn(opts));
    }
}
