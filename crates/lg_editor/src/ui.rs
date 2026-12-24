//! The editor's window layout and everything the user clicks, built with egui every frame:
//!
//! ```text
//! +--------------------------------------------------------------+
//! | File  Edit  View  Help                          (menu bar)    |
//! | [> Play] [|| Pause] [Stop]  ...            (toolbar, tinted   |
//! |                                              while playing)   |
//! +-----------+--------------------------------+-----------------+
//! | Hierarchy |                                | Inspector       |
//! |  search   |     viewport (ray traced)      |  components     |
//! |  entities |     selection box, gizmo       |  as widgets     |
//! +-----------+--------------------------------+-----------------+
//! | Console | Assets                                (bottom tabs) |
//! +--------------------------------------------------------------+
//! | entities, selection, FPS, MCP endpoint            (status bar) |
//! +--------------------------------------------------------------+
//! ```
//!
//! egui is *immediate mode*: this code runs every frame and both describes the UI and
//! handles its input (`if ui.button("Save").clicked() { save() }`). No widget objects, no
//! callbacks, no "model changed" notifications: the panels read the World directly, so
//! they are always current, whoever changed it. See `docs/learn/11-editor.md`.

use std::time::{Duration, Instant};

use egui::{Color32, Pos2, Stroke};
use lg_command::{Command, EntityRef};
use lg_engine::{
    AntiAliasing, DebugView, GiMode, PrimaryVisibility, QualityPreset, RenderMode, RenderSettings,
};
use lg_math::{Transform, Vec2, Vec3};
use lg_reflect::ReflectWorldExt;

use crate::camera::{FlyCamera, ViewCamera, from_ndc, to_ndc};
use crate::console::{ConsoleState, console_ui};
use crate::doc::Doc;
use crate::gizmo::{self, GizmoState};
use crate::hierarchy::{self, HierarchyAction, HierarchyState};
use crate::inspector::{self, InspectorAction, InspectorState};
use crate::lights;
use crate::picking;
use crate::selection::Selection;
use crate::settings::{self, EditorSettings};
use crate::volumes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BottomTab {
    Console,
    Assets,
    /// The prefab browser (`prefabs/*.prefab.json`).
    Prefabs,
    /// An editor plugin's panel (index into `EditorUi::plugins`).
    Plugin(usize),
}

/// What to do once the user answered the unsaved-changes prompt.
#[derive(Debug, Clone, PartialEq)]
pub enum AfterUnsaved {
    Open(String),
    Quit,
    /// Leave the prefab being edited (back to the scene).
    ClosePrefab,
}

/// A modal dialog.
#[derive(Debug, Clone, PartialEq)]
pub enum Dialog {
    Open {
        path: String,
    },
    SaveAs {
        path: String,
    },
    /// Edit > "Create prefab from selection": where to write the file.
    CreatePrefab {
        path: String,
    },
    /// Unsaved changes: save, discard or cancel, then do `then`.
    Unsaved {
        then: AfterUnsaved,
    },
    /// Edit > "Rename selection": a base name for every selected entity.
    GroupRename {
        base: String,
    },
    Help,
}

/// What the status bar says about the remote endpoint.
#[derive(Debug, Clone, Default)]
pub struct RemoteStatus {
    pub text: String,
    pub ok: bool,
}

/// Per-frame facts from `main.rs` for the UI.
pub struct FrameInfo {
    pub fps: f32,
    pub remote: RemoteStatus,
    /// The camera the viewport shows this frame (fly camera, or the player's in play).
    pub view: ViewCamera,
    /// The play session holds the mouse (FPS controls).
    pub play_captured: bool,
}

/// What the viewport looked like this frame (for `main.rs`: where to render, camera
/// input).
#[derive(Debug, Clone, Copy)]
pub struct ViewportFrame {
    /// Rectangle in points.
    pub rect: egui::Rect,
    /// Primary click inside the viewport this frame (play mode: capture the mouse).
    pub clicked: bool,
}

impl Default for ViewportFrame {
    fn default() -> Self {
        Self {
            rect: egui::Rect::NOTHING,
            clicked: false,
        }
    }
}

/// Requests for `main.rs` (things that need the window or the renderer).
#[derive(Debug, Default)]
pub struct UiRequests {
    pub toggle_play: bool,
    pub toggle_pause: bool,
    pub exit: bool,
    /// Assets > "Import glTF": load this project-relative glTF file as a mesh library
    /// (needs the renderer, so `main.rs` does it).
    pub import_gltf: Option<String>,
    /// File > Open of a scene whose mesh libraries are not loaded: import these, then
    /// open the scene.
    pub open_after_import: Option<(Vec<String>, String)>,
}

pub struct EditorUi {
    /// The selected entities (ordered, the last active), see `selection.rs`.
    pub selection: Selection,
    pub camera: FlyCamera,
    pub hierarchy: HierarchyState,
    pub inspector: InspectorState,
    pub console: ConsoleState,
    pub tab: BottomTab,
    pub dialog: Option<Dialog>,
    /// Transform gizmo: mode (move/rotate/scale), space, the drag in progress.
    pub gizmo: GizmoState,
    /// Persisted preferences (snap steps), see `settings.rs`.
    pub settings: EditorSettings,
    /// The last message for the status bar (errors in red), and when it was shown.
    message: Option<(String, bool, Instant)>,
    pub viewport: ViewportFrame,
    /// Right mouse button held after pressing it in the viewport: fly-camera mode.
    pub flying: bool,
    pub show_hierarchy: bool,
    pub show_inspector: bool,
    pub show_bottom: bool,
    pub show_colliders: bool,
    /// The Environment window (sky, ambient light, exposure) is open.
    pub show_environment: bool,
    /// File > Package game... (`package_dialog.rs`).
    pub package: crate::package_dialog::PackageDialog,
    /// View > Performance: the perf panel (`perf_panel.rs`).
    pub show_performance: bool,
    /// The fly camera jumped this frame (focus, reset): the renderer's denoiser must drop
    /// its history (`FrameParams::reset_history`). Cleared by `take_camera_cut`.
    camera_cut: bool,
    /// Inspector state of the Environment window (separate keys from the entity's).
    environment_state: InspectorState,
    /// The asset browser (Assets tab, `assets.rs`).
    pub assets: crate::assets::AssetBrowser,
    /// Assets tab: the glTF path typed or picked for "Import glTF".
    import_path: String,
    /// glTF files found in the allowed folders (refreshed when the tab opens a picker).
    import_candidates: Vec<String>,
    /// Prefab files found in the allowed folders (refreshed by the Prefabs tab).
    prefab_files: Option<Vec<String>>,
    /// Prefab selected in the Prefabs tab.
    prefab: Option<String>,
    /// The last copied scene JSON (Edit > Paste without the OS clipboard).
    clipboard: Option<String>,
    /// A box selection in progress: where the drag started (screen points).
    box_select: Option<Pos2>,
    /// The fly camera of the scene while a prefab is open (restored on Back).
    prefab_camera: Option<FlyCamera>,
    /// The window's close button was pressed with unsaved changes (lib.rs): ask.
    pub quit_requested: bool,
    /// The game's editor plugins (`plugin.rs`).
    pub plugins: Vec<std::sync::Arc<crate::plugin::PluginSlot>>,
}

impl Default for EditorUi {
    fn default() -> Self {
        Self {
            selection: Selection::default(),
            camera: FlyCamera::default(),
            hierarchy: HierarchyState::default(),
            inspector: InspectorState::default(),
            console: ConsoleState::default(),
            tab: BottomTab::Console,
            dialog: None,
            gizmo: GizmoState::default(),
            settings: EditorSettings::default(),
            message: None,
            viewport: ViewportFrame::default(),
            flying: false,
            show_hierarchy: true,
            show_inspector: true,
            show_bottom: true,
            show_colliders: false,
            show_environment: false,
            package: Default::default(),
            show_performance: false,
            camera_cut: false,
            environment_state: InspectorState::default(),
            assets: crate::assets::AssetBrowser::default(),
            import_path: String::new(),
            import_candidates: Vec::new(),
            prefab_files: None,
            prefab: None,
            clipboard: None,
            box_select: None,
            quit_requested: false,
            prefab_camera: None,
            plugins: Vec::new(),
        }
    }
}

/// Tint of the toolbar while playing (Unity-style "you are in play mode" reminder).
const PLAY_TINT: Color32 = Color32::from_rgb(40, 70, 110);
/// Background of the breadcrumb bar while a prefab is open in isolation.
const PREFAB_TINT: Color32 = Color32::from_rgb(30, 80, 60);
const SELECTION_COLOR: Color32 = Color32::from_rgb(255, 170, 40);

impl EditorUi {
    /// Show a message in the status bar for a few seconds (and log it).
    pub fn message(&mut self, text: impl Into<String>, error: bool) {
        let text = text.into();
        if error {
            log::warn!("{text}");
        } else {
            log::info!("{text}");
        }
        self.message = Some((text, error, Instant::now()));
    }

    /// Select exactly one entity (or nothing).
    pub fn select(&mut self, id: Option<u64>) {
        let mut s = Selection::default();
        s.set_only(id);
        self.set_selection(s);
    }

    /// Select exactly these entities (the last one active).
    pub fn select_many(&mut self, ids: impl IntoIterator<Item = u64>) {
        let mut s = Selection::default();
        s.set(ids);
        self.set_selection(s);
    }

    /// Replace the selection; resets per-entity inspector state if it changed.
    pub fn set_selection(&mut self, s: Selection) {
        if s.ids() != self.selection.ids() {
            self.inspector.clear();
            self.gizmo.drag = None;
            self.hierarchy.scroll_to_selected = true;
        }
        self.selection = s;
    }

    /// The active entity (the one selected last), if any.
    #[must_use]
    pub fn active(&self) -> Option<u64> {
        self.selection.active()
    }

    /// The selection reduced to what group operations act on (instance members whose
    /// root is selected are carried by it), active entity first.
    #[must_use]
    pub fn top_level(&self, doc: &Doc) -> Vec<u64> {
        lg_command::multi::top_level(doc.world(), &self.selection.active_first())
    }

    /// Did the camera jump since the last call (focus, reset camera)?
    pub fn take_camera_cut(&mut self) -> bool {
        std::mem::take(&mut self.camera_cut)
    }

    /// Point the fly camera at entity `id`.
    pub fn focus(&mut self, doc: &Doc, id: u64) {
        self.focus_many(doc, &[id]);
    }

    /// Point the fly camera at the box around all of `ids` (F with a multi-selection).
    pub fn focus_many(&mut self, doc: &Doc, ids: &[u64]) {
        let world = doc.world();
        let mut bounds: Option<(Vec3, Vec3)> = None;
        let mut grow = |lo: Vec3, hi: Vec3| {
            bounds = Some(match bounds {
                Some((a, b)) => (a.min(lo), b.max(hi)),
                None => (lo, hi),
            });
        };
        for id in ids {
            let Some(e) = lg_command::identity::find_by_id(world, *id) else {
                continue;
            };
            match picking::entity_box(world, e, &doc.mesh_bounds) {
                Some(b) => grow(b.min, b.max),
                None => {
                    if let Some(t) = world.get::<Transform>(e) {
                        // A light: frame its reach (half of it: the bright part).
                        let r = lights::focus_radius(world, e).unwrap_or(1.0);
                        grow(
                            t.translation - Vec3::splat(r),
                            t.translation + Vec3::splat(r),
                        );
                    }
                }
            }
        }
        if let Some((lo, hi)) = bounds {
            self.camera_cut = true;
            self.camera.focus((lo + hi) * 0.5, (hi - lo).length() * 0.5);
        }
    }

    /// Run a command through the document's history and report errors in the status bar.
    /// Returns the spawned id for spawns.
    pub fn run(&mut self, doc: &mut Doc, cmd: &Command) -> Option<u64> {
        match doc.execute(cmd) {
            Ok(
                lg_command::Response::Spawned { id, .. }
                | lg_command::Response::Instantiated { id, .. },
            ) => Some(id),
            Ok(lg_command::Response::Batch { results }) => results.iter().find_map(|r| match r {
                lg_command::Response::Spawned { id, .. }
                | lg_command::Response::Instantiated { id, .. } => Some(*id),
                _ => None,
            }),
            Ok(_) => None,
            Err(e) => {
                self.message(format!("{}: {e}", cmd.op()), true);
                None
            }
        }
    }

    pub fn undo(&mut self, doc: &mut Doc) {
        if let Err(e) = doc.undo() {
            self.message(e.to_string(), true);
        }
    }

    pub fn redo(&mut self, doc: &mut Doc) {
        if let Err(e) = doc.redo() {
            self.message(e.to_string(), true);
        }
    }

    /// The whole UI for one frame.
    pub fn show(&mut self, ui: &mut egui::Ui, doc: &mut Doc, info: &FrameInfo) -> UiRequests {
        let mut req = UiRequests::default();
        if std::mem::take(&mut self.quit_requested) {
            self.request_quit(doc, &mut req);
        }
        self.shortcuts(ui.ctx(), doc, &mut req);
        self.menu_bar(ui, doc, &mut req);
        self.prefab_bar(ui, doc);
        self.toolbar(ui, doc, &mut req);
        self.status_bar(ui, doc, info);
        self.package.ui(ui.ctx());
        // Panel sizes come from the saved layout (`settings.rs`); what the user drags
        // them to is measured below and saved when the mouse is released.
        let layout = self.settings.layout.clone();
        let mut measured = layout.clone();
        if self.show_bottom {
            let r = egui::Panel::bottom("bottom")
                .resizable(true)
                .default_size(layout.bottom_height)
                .show(ui, |ui| self.bottom_panel(ui, doc, &mut req));
            measured.bottom_height = r.response.rect.height();
        }
        if self.show_hierarchy {
            let r = egui::Panel::left("hierarchy")
                .resizable(true)
                .default_size(layout.hierarchy_width)
                .show(ui, |ui| {
                    ui.heading("Hierarchy");
                    let actions = hierarchy::hierarchy_ui(
                        ui,
                        doc.world(),
                        &self.selection,
                        &mut self.hierarchy,
                    );
                    self.apply_hierarchy(doc, actions);
                });
            measured.hierarchy_width = r.response.rect.width();
        }
        if self.show_inspector {
            let r = egui::Panel::right("inspector")
                .resizable(true)
                .default_size(layout.inspector_width)
                .show(ui, |ui| {
                    ui.heading("Inspector");
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.inspector_panel(ui, doc));
                });
            measured.inspector_width = r.response.rect.width();
        }
        egui::CentralPanel::no_frame().show(ui, |ui| self.viewport_ui(ui, doc, info));
        self.dialogs(ui.ctx(), doc, &mut req);
        self.environment_window(ui.ctx(), doc);
        self.remember_layout(ui.ctx(), measured);
        req
    }

    /// Restore the saved layout's panels and bottom tab (startup).
    pub fn apply_layout(&mut self) {
        let l = &self.settings.layout;
        self.show_hierarchy = l.show_hierarchy;
        self.show_inspector = l.show_inspector;
        self.show_bottom = l.show_bottom;
        self.tab = match l.bottom_tab.as_str() {
            "assets" => BottomTab::Assets,
            "prefabs" => BottomTab::Prefabs,
            "console" => BottomTab::Console,
            name => self
                .plugins
                .iter()
                .position(|p| p.name() == name)
                .map_or(BottomTab::Console, BottomTab::Plugin),
        };
    }

    /// The bottom tab's name in the settings file.
    fn tab_name(&self) -> String {
        match self.tab {
            BottomTab::Console => "console".into(),
            BottomTab::Assets => "assets".into(),
            BottomTab::Prefabs => "prefabs".into(),
            BottomTab::Plugin(i) => self.plugins.get(i).map_or("console".into(), |p| p.name()),
        }
    }

    /// Save the layout when it changed, but not in the middle of dragging a panel edge
    /// (that would write the file every frame of the drag).
    fn remember_layout(&mut self, ctx: &egui::Context, mut measured: settings::Layout) {
        measured.show_hierarchy = self.show_hierarchy;
        measured.show_inspector = self.show_inspector;
        measured.show_bottom = self.show_bottom;
        measured.bottom_tab = self.tab_name();
        // Half-point jitter of the measured sizes is not a change.
        let near = |a: f32, b: f32| (a - b).abs() < 1.0;
        let l = &self.settings.layout;
        let same = near(l.hierarchy_width, measured.hierarchy_width)
            && near(l.inspector_width, measured.inspector_width)
            && near(l.bottom_height, measured.bottom_height)
            && l.show_hierarchy == measured.show_hierarchy
            && l.show_inspector == measured.show_inspector
            && l.show_bottom == measured.show_bottom
            && l.bottom_tab == measured.bottom_tab;
        if !same && !ctx.input(|i| i.pointer.any_down()) {
            self.settings.layout = measured;
            self.settings.save();
        }
    }

    /// A scene was opened or saved: remember it in File > Open recent.
    pub fn remember_recent(&mut self, path: &str) {
        self.settings.push_recent(path);
        self.settings.save();
    }

    /// The "Plugins" menu: a submenu per plugin with menu items.
    fn plugins_menu(&mut self, ui: &mut egui::Ui, doc: &mut Doc) {
        let mut requests = crate::plugin::PluginRequests::default();
        let selection = self.selection.ids().to_vec();
        let target = self.view_target();
        for slot in &self.plugins {
            let mut plugin = slot.lock();
            if !plugin.has_menu() {
                continue;
            }
            let name = plugin.name().to_owned();
            ui.menu_button(name, |ui| {
                let mut cx = crate::plugin::PluginCx::new(doc.world(), &selection, target);
                plugin.menu_ui(ui, &mut cx);
                requests.take_from(&mut cx);
            });
        }
        self.apply_plugin_requests(doc, requests);
    }

    /// A point 5 m in front of the fly camera (where "add here" things go).
    fn view_target(&self) -> Vec3 {
        let t = self.camera.transform();
        t.translation + self.camera.forward() * 5.0
    }

    fn apply_plugin_requests(&mut self, doc: &mut Doc, r: crate::plugin::PluginRequests) {
        for cmd in r.commands {
            if let Err(e) = doc.execute(&cmd) {
                self.message(format!("plugin {}: {e}", cmd.op()), true);
            }
        }
        if let Some(ids) = r.select {
            self.select_many(ids);
        }
        if let Some(id) = r.focus {
            self.focus(doc, id);
        }
        for (text, error) in r.messages {
            self.message(text, error);
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context, doc: &mut Doc, req: &mut UiRequests) {
        // Text fields own the keyboard: Ctrl+Z there undoes typing, not the scene.
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        use egui::{Key, KeyboardShortcut, Modifiers};
        let ctrl = |k| KeyboardShortcut::new(Modifiers::COMMAND, k);
        let ctrl_shift = |k| KeyboardShortcut::new(Modifiers::COMMAND | Modifiers::SHIFT, k);
        let pressed = |s: KeyboardShortcut| ctx.input_mut(|i| i.consume_shortcut(&s));
        // Longer shortcuts first: Ctrl+Shift+Z must not be eaten by Ctrl+Z.
        if pressed(ctrl_shift(Key::Z)) || pressed(ctrl(Key::Y)) {
            self.redo(doc);
        }
        if pressed(ctrl(Key::Z)) {
            self.undo(doc);
        }
        if pressed(ctrl_shift(Key::S)) {
            self.dialog = Some(Dialog::SaveAs {
                path: doc
                    .scene_path
                    .clone()
                    .unwrap_or_else(|| "scenes/untitled.json".into()),
            });
        }
        if pressed(ctrl(Key::S)) {
            self.save(doc);
        }
        if pressed(ctrl(Key::O)) {
            self.dialog = Some(Dialog::Open {
                path: doc.scene_path.clone().unwrap_or_default(),
            });
        }
        if pressed(ctrl(Key::P)) {
            req.toggle_play = true;
        }
        if pressed(ctrl(Key::D)) {
            self.duplicate_selected(doc);
        }
        let key = |k| ctx.input(|i| i.key_pressed(k));
        if key(Key::Delete) {
            self.delete_selected(doc);
        }
        if key(Key::F) && !self.flying && !self.selection.is_empty() {
            let ids = self.selection.ids().to_vec();
            self.focus_many(doc, &ids);
        }
        if pressed(ctrl(Key::A)) {
            let all: Vec<u64> = doc
                .world()
                .query_ref::<&lg_command::EntityId>()
                .map(|id| id.0)
                .collect();
            self.select_many(all);
        }
        // Copy / cut / paste arrive as egui events (egui-winit turns Ctrl+C/X/V into
        // them and reads the OS clipboard for paste).
        let events = ctx.input(|i| i.events.clone());
        for e in events {
            match e {
                egui::Event::Copy => self.copy_selection(ctx, doc, false),
                egui::Event::Cut => self.copy_selection(ctx, doc, true),
                egui::Event::Paste(text) => self.paste(doc, Some(&text)),
                _ => {}
            }
        }
    }

    /// Open scene file `path` (File > Open, Open recent, the asset browser). Returns
    /// `true` if it opened or will open after importing its mesh libraries.
    pub fn open_scene(&mut self, doc: &mut Doc, path: &str, req: &mut UiRequests) -> bool {
        match doc.open(path) {
            Ok(n) => {
                self.message(format!("Opened {path} ({n} entities)"), false);
                self.select(None);
                self.remember_recent(path);
                true
            }
            Err(e) => {
                if let Some(m) = e.downcast_ref::<crate::doc::MissingLibraries>() {
                    // Import them first (needs the renderer), then open again: lib.rs.
                    req.open_after_import = Some((m.libraries.clone(), path.to_owned()));
                    self.remember_recent(path);
                    true
                } else {
                    self.message(format!("Open failed: {e:#}"), true);
                    false
                }
            }
        }
    }

    /// Open `path`, first asking what to do with unsaved changes.
    pub fn request_open(&mut self, doc: &mut Doc, path: &str, req: &mut UiRequests) {
        if doc.dirty {
            self.dialog = Some(Dialog::Unsaved {
                then: AfterUnsaved::Open(path.to_owned()),
            });
        } else {
            self.open_scene(doc, path, req);
        }
    }

    /// File > Quit / the window's close button: ask first if there are unsaved changes.
    pub fn request_quit(&mut self, doc: &Doc, req: &mut UiRequests) {
        if doc.has_unsaved_changes() {
            self.dialog = Some(Dialog::Unsaved {
                then: AfterUnsaved::Quit,
            });
        } else {
            req.exit = true;
        }
    }

    /// Open prefab `path` in isolation (its own world and undo history; see
    /// `Doc::open_prefab`). The camera is kept for the way back and frames the prefab.
    pub fn open_prefab(&mut self, doc: &mut Doc, path: &str) {
        let camera = self.camera;
        match doc.open_prefab(path) {
            Ok(()) => {
                self.prefab_camera = Some(camera);
                self.select(None);
                let ids: Vec<u64> = doc
                    .world()
                    .query_ref::<&lg_command::EntityId>()
                    .map(|id| id.0)
                    .collect();
                self.focus_many(doc, &ids);
                self.message(
                    format!("Editing {path}: Save writes the file, Back returns to the scene"),
                    false,
                );
            }
            Err(e) => self.message(format!("Open prefab: {e:#}"), true),
        }
    }

    /// Save the open prefab (its instances in the scene update). Returns whether saved.
    pub fn save_prefab(&mut self, doc: &mut Doc) -> bool {
        let path = doc.prefab_path().unwrap_or_default().to_owned();
        match doc.save_prefab() {
            Ok(()) => {
                self.message(
                    format!("Saved {path} (instances in the scene updated)"),
                    false,
                );
                self.prefab_files = None;
                true
            }
            Err(e) => {
                self.message(format!("Save prefab failed: {e:#}"), true);
                false
            }
        }
    }

    /// Back to the scene (asks first if the prefab has unsaved changes, unless
    /// `answered`).
    pub fn close_prefab(&mut self, doc: &mut Doc, answered: bool) {
        if doc.dirty && !answered {
            self.dialog = Some(Dialog::Unsaved {
                then: AfterUnsaved::ClosePrefab,
            });
            return;
        }
        match doc.close_prefab(false) {
            Ok(_) => {
                if let Some(camera) = self.prefab_camera.take() {
                    self.camera = camera;
                    self.camera_cut = true;
                }
                self.select(None);
                self.message("Back in the scene", false);
            }
            Err(e) => self.message(format!("{e:#}"), true),
        }
    }

    /// The breadcrumb bar shown while a prefab is open: "Scene > pillar.prefab.json",
    /// with Back and Save.
    fn prefab_bar(&mut self, ui: &mut egui::Ui, doc: &mut Doc) {
        let Some(path) = doc.prefab_path().map(str::to_owned) else {
            return;
        };
        let frame = egui::Frame::side_top_panel(ui.style()).fill(PREFAB_TINT);
        egui::Panel::top("prefab_bar").frame(frame).show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui
                    .button("< Back")
                    .on_hover_text("Return to the scene (asks to save unsaved changes)")
                    .clicked()
                {
                    self.close_prefab(doc, false);
                    return;
                }
                ui.separator();
                let scene = doc
                    .prefab_scene_name()
                    .unwrap_or_else(|| "Scene".to_owned());
                if ui.link(scene).on_hover_text("Back to the scene").clicked() {
                    self.close_prefab(doc, false);
                    return;
                }
                ui.label(">");
                let file = path.rsplit('/').next().unwrap_or(&path).to_owned();
                ui.label(
                    egui::RichText::new(format!("{file}{}", if doc.dirty { " *" } else { "" }))
                        .strong()
                        .color(Color32::WHITE),
                )
                .on_hover_text(&path);
                ui.separator();
                if ui
                    .add_enabled(doc.dirty, egui::Button::new("Save prefab"))
                    .on_hover_text("Write the prefab file (Ctrl+S); every instance updates")
                    .clicked()
                {
                    self.save_prefab(doc);
                }
                ui.label(
                    egui::RichText::new(
                        "Editing the prefab in isolation: only its entities, its own undo history.",
                    )
                    .weak(),
                );
            });
        });
    }

    /// File > Open recent: the last scenes opened or saved (saved in the settings).
    fn recent_menu(&mut self, ui: &mut egui::Ui, doc: &mut Doc, req: &mut UiRequests) {
        if self.settings.recent.is_empty() {
            ui.label(egui::RichText::new("(none yet)").weak());
            return;
        }
        for path in self.settings.recent.clone() {
            if ui.button(&path).clicked() {
                self.request_open(doc, &path, req);
                ui.close();
            }
        }
        ui.separator();
        if ui.button("Clear list").clicked() {
            self.settings.recent.clear();
            self.settings.save();
            ui.close();
        }
    }

    /// Ctrl+S: save to the current file (or ask for one); the prefab while one is open.
    /// Returns whether it saved.
    fn save(&mut self, doc: &mut Doc) -> bool {
        if doc.prefab_path().is_some() {
            return self.save_prefab(doc);
        }
        match doc.scene_path.clone() {
            Some(path) => match doc.save_as(&path) {
                Ok(file) => {
                    self.message(format!("Saved {}", file.display()), false);
                    self.remember_recent(&path);
                    true
                }
                Err(e) => {
                    self.message(format!("Save failed: {e:#}"), true);
                    false
                }
            },
            None => {
                self.dialog = Some(Dialog::SaveAs {
                    path: "scenes/untitled.json".into(),
                });
                false
            }
        }
    }

    /// Ctrl+D: copy the selection 1 m along +X (one undo step; instances keep their
    /// overrides), and select the copies.
    pub fn duplicate_selected(&mut self, doc: &mut Doc) {
        let ids = self.top_level(doc);
        if ids.is_empty() {
            return;
        }
        let cmd = hierarchy::duplicate_command(&ids);
        match doc.execute(&cmd) {
            Ok(lg_command::Response::Duplicated { ids: copies }) => {
                // Active entity first in `ids`: make its copy the active one again.
                let mut order = copies;
                if !order.is_empty() {
                    let first = order.remove(0);
                    order.push(first);
                }
                self.select_many(order);
            }
            Ok(_) => {}
            Err(e) => self.message(format!("duplicate: {e}"), true),
        }
    }

    /// Del: despawn the selection (one undo step).
    pub fn delete_selected(&mut self, doc: &mut Doc) {
        let ids = self.top_level(doc);
        if ids.is_empty() {
            return;
        }
        let commands = ids
            .iter()
            .map(|id| Command::Despawn {
                entity: EntityRef::Id(*id),
            })
            .collect();
        match doc.execute(&Command::Batch { commands }) {
            Ok(_) => self.select(None),
            Err(e) => self.message(format!("delete: {e}"), true),
        }
    }

    /// Ctrl+C / Ctrl+X: the selection as scene JSON on the clipboard (`clipboard.rs`).
    fn copy_selection(&mut self, ctx: &egui::Context, doc: &mut Doc, cut: bool) {
        let ids = self.top_level(doc);
        if ids.is_empty() {
            return;
        }
        let (world, _, _) = doc.split();
        match crate::clipboard::copy_text(world, &ids) {
            Ok(text) => {
                ctx.copy_text(text.clone());
                self.clipboard = Some(text);
                self.message(
                    format!(
                        "{} {} entit(y/ies) (scene JSON on the clipboard)",
                        if cut { "Cut" } else { "Copied" },
                        ids.len()
                    ),
                    false,
                );
                if cut {
                    self.delete_selected(doc);
                }
            }
            Err(e) => self.message(format!("copy: {e}"), true),
        }
    }

    /// Ctrl+V: import clipboard scene JSON (`text`, or the last copy of this editor) as
    /// new entities with free names, one undo step; select them.
    pub fn paste(&mut self, doc: &mut Doc, text: Option<&str>) {
        let Some(text) = text.map(str::to_owned).or_else(|| self.clipboard.clone()) else {
            self.message("Nothing to paste (copy entities with Ctrl+C first)", true);
            return;
        };
        let cmd = match crate::clipboard::paste_command(doc.world(), &text) {
            Ok(c) => c,
            Err(e) => {
                self.message(e, true);
                return;
            }
        };
        match doc.execute(&cmd) {
            Ok(r) => {
                let ids = crate::clipboard::pasted_ids(&r);
                self.message(format!("Pasted {} entit(y/ies)", ids.len()), false);
                self.select_many(ids);
            }
            Err(e) => self.message(format!("paste: {e}"), true),
        }
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui, doc: &mut Doc, req: &mut UiRequests) {
        egui::Panel::top("menu").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                let editing = !doc.is_playing();
                ui.menu_button("File", |ui| {
                    if ui
                        .add_enabled(editing, egui::Button::new("New").shortcut_text(""))
                        .clicked()
                    {
                        match doc.new_scene() {
                            Ok(()) => {
                                self.message("New scene (Undo brings the old one back)", false)
                            }
                            Err(e) => self.message(format!("{e:#}"), true),
                        }
                        self.select(None);
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            editing,
                            egui::Button::new("Open...").shortcut_text("Ctrl+O"),
                        )
                        .clicked()
                    {
                        self.dialog = Some(Dialog::Open {
                            path: doc.scene_path.clone().unwrap_or_default(),
                        });
                        ui.close();
                    }
                    ui.add_enabled_ui(editing, |ui| {
                        ui.menu_button("Open recent", |ui| self.recent_menu(ui, doc, req));
                    });
                    ui.separator();
                    if ui
                        .add_enabled(editing, egui::Button::new("Save").shortcut_text("Ctrl+S"))
                        .clicked()
                    {
                        self.save(doc);
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            editing,
                            egui::Button::new("Save As...").shortcut_text("Ctrl+Shift+S"),
                        )
                        .clicked()
                    {
                        self.dialog = Some(Dialog::SaveAs {
                            path: doc
                                .scene_path
                                .clone()
                                .unwrap_or_else(|| "scenes/untitled.json".into()),
                        });
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Package game...").clicked() {
                        self.package.show_window();
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Quit").clicked() {
                        self.request_quit(doc, req);
                        ui.close();
                    }
                });
                ui.menu_button("Edit", |ui| {
                    let undo_label = doc
                        .history()
                        .undo_labels()
                        .last()
                        .map_or("Undo".to_owned(), |op| format!("Undo {op}"));
                    if ui
                        .add_enabled(
                            doc.history().can_undo(),
                            egui::Button::new(undo_label).shortcut_text("Ctrl+Z"),
                        )
                        .clicked()
                    {
                        self.undo(doc);
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            doc.history().can_redo(),
                            egui::Button::new("Redo").shortcut_text("Ctrl+Y"),
                        )
                        .clicked()
                    {
                        self.redo(doc);
                        ui.close();
                    }
                    ui.separator();
                    let has_sel = !self.selection.is_empty();
                    if ui
                        .add_enabled(
                            has_sel,
                            egui::Button::new("Duplicate").shortcut_text("Ctrl+D"),
                        )
                        .clicked()
                    {
                        self.duplicate_selected(doc);
                        ui.close();
                    }
                    if ui
                        .add_enabled(has_sel, egui::Button::new("Delete").shortcut_text("Del"))
                        .clicked()
                    {
                        self.delete_selected(doc);
                        ui.close();
                    }
                    if ui
                        .add_enabled(has_sel, egui::Button::new("Copy").shortcut_text("Ctrl+C"))
                        .clicked()
                    {
                        self.copy_selection(ui.ctx(), doc, false);
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            self.clipboard.is_some(),
                            egui::Button::new("Paste").shortcut_text("Ctrl+V"),
                        )
                        .clicked()
                    {
                        self.paste(doc, None);
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            self.selection.len() > 1,
                            egui::Button::new("Rename selection…").shortcut_text("F2"),
                        )
                        .clicked()
                    {
                        self.dialog = Some(Dialog::GroupRename {
                            base: String::new(),
                        });
                        ui.close();
                    }
                    if ui.button("Select all").on_hover_text("Ctrl+A").clicked() {
                        let all: Vec<u64> = doc
                            .world()
                            .query_ref::<&lg_command::EntityId>()
                            .map(|id| id.0)
                            .collect();
                        self.select_many(all);
                        ui.close();
                    }
                    ui.separator();
                    // Plain entities and whole instances can go into a prefab; a lone
                    // member of an instance cannot (unpack it, or select its root).
                    let top = self.top_level(doc);
                    let plain = !top.is_empty()
                        && top.iter().all(|id| {
                            lg_command::identity::find_by_id(doc.world(), *id).is_some_and(|e| {
                                doc.world().get::<lg_command::PrefabMember>(e).is_none()
                                    || doc.world().get::<lg_command::PrefabInstance>(e).is_some()
                            })
                        });
                    if ui
                        .add_enabled(
                            plain && !doc.is_playing(),
                            egui::Button::new("Create prefab from selection…"),
                        )
                        .on_hover_text(
                            "Save the selected entities as a prefab file (the active one is \
                             the root; selected instances become nested prefabs) and replace \
                             them by one instance of it (undoable).",
                        )
                        .clicked()
                    {
                        let stem = self
                            .active()
                            .and_then(|id| lg_command::identity::find_by_id(doc.world(), id))
                            .and_then(|e| lg_command::identity::name_of(doc.world(), e))
                            .unwrap_or_else(|| "new".to_owned());
                        self.dialog = Some(Dialog::CreatePrefab {
                            path: format!("prefabs/{stem}.prefab.json"),
                        });
                        ui.close();
                    }
                });
                ui.menu_button("Create", |ui| {
                    for kind in lights::Kind::ALL {
                        if ui
                            .button(kind.label())
                            .on_hover_text("New light where the view meets the ground")
                            .clicked()
                        {
                            self.create_light(doc, kind);
                            ui.close();
                        }
                    }
                    ui.separator();
                    // Gameplay volumes (jump pads, teleporters, plain triggers).
                    for kind in volumes::Kind::CREATABLE {
                        if ui
                            .button(kind.label())
                            .on_hover_text(kind.hover())
                            .clicked()
                        {
                            self.create_volume(doc, kind);
                            ui.close();
                        }
                    }
                    // Item pickups (health, armor, ammo, weapons).
                    ui.menu_button("Pickup", |ui| {
                        for (label, hover, kind, respawn) in volumes::PICKUP_PRESETS {
                            if ui.button(label).on_hover_text(hover).clicked() {
                                self.create_pickup(doc, label, kind, respawn);
                                ui.close();
                            }
                        }
                    });
                    ui.separator();
                    if ui
                        .button("Environment...")
                        .on_hover_text("Sky colors, ambient light, exposure (World settings)")
                        .clicked()
                    {
                        self.show_environment = true;
                        ui.close();
                    }
                });
                ui.menu_button("View", |ui| {
                    ui.checkbox(&mut self.show_hierarchy, "Hierarchy");
                    ui.checkbox(&mut self.show_inspector, "Inspector");
                    ui.checkbox(&mut self.show_bottom, "Console / Assets");
                    ui.checkbox(&mut self.show_colliders, "Show all colliders");
                    ui.checkbox(&mut self.show_performance, "Performance");
                    ui.separator();
                    if ui
                        .add_enabled(
                            !self.selection.is_empty(),
                            egui::Button::new("Focus selection").shortcut_text("F"),
                        )
                        .clicked()
                    {
                        let ids = self.selection.ids().to_vec();
                        self.focus_many(doc, &ids);
                        ui.close();
                    }
                    if ui.button("Reset camera").clicked() {
                        self.camera = FlyCamera::default();
                        self.camera_cut = true;
                        ui.close();
                    }
                    ui.separator();
                    render_settings_menu(ui, doc);
                    ui.separator();
                    ui.menu_button("Snapping", |ui| {
                        if settings::snap_menu(ui, &mut self.settings) {
                            self.settings.save();
                        }
                    });
                });
                if !self.plugins.is_empty() {
                    ui.add_enabled_ui(editing, |ui| {
                        ui.menu_button("Plugins", |ui| self.plugins_menu(ui, doc));
                    });
                }
                ui.menu_button("Help", |ui| {
                    if ui.button("Controls").clicked() {
                        self.dialog = Some(Dialog::Help);
                        ui.close();
                    }
                });
            });
        });
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, doc: &mut Doc, req: &mut UiRequests) {
        let playing = doc.is_playing();
        let mut frame = egui::Frame::side_top_panel(ui.style());
        if playing {
            frame = frame.fill(PLAY_TINT);
        }
        egui::Panel::top("toolbar").frame(frame).show(ui, |ui| {
            ui.horizontal(|ui| {
                if playing {
                    if ui
                        .button("■ Stop")
                        .on_hover_text(
                            "Leave play mode (Ctrl+P): the scene goes back to how it was",
                        )
                        .clicked()
                    {
                        req.toggle_play = true;
                    }
                    let paused = doc.play().is_some_and(|p| p.paused);
                    if ui
                        .selectable_label(paused, "⏸ Pause")
                        .on_hover_text("Freeze the simulation (rendering and tools keep running)")
                        .clicked()
                    {
                        req.toggle_pause = true;
                    }
                    ui.separator();
                    ui.label(
                        egui::RichText::new(
                            "PLAYING: edits made now are discarded on Stop. Click the view to \
                             control the player, Esc releases the mouse.",
                        )
                        .color(Color32::from_rgb(200, 225, 255)),
                    );
                } else {
                    if ui
                        .button("▶ Play")
                        .on_hover_text("Run the game in a copy of this scene (Ctrl+P)")
                        .clicked()
                    {
                        req.toggle_play = true;
                    }
                    ui.separator();
                    self.gizmo.toolbar_ui(ui);
                    ui.separator();
                    // Where a multi-selection rotates / scales around (saved).
                    let before = self.settings.pivot;
                    egui::ComboBox::from_id_salt("pivot")
                        .selected_text(format!("Pivot: {}", self.settings.pivot.label()))
                        .show_ui(ui, |ui| {
                            for p in settings::PivotChoice::ALL {
                                ui.selectable_value(&mut self.settings.pivot, p, p.label());
                            }
                        })
                        .response
                        .on_hover_text(
                            "Several entities selected: rotate / scale around the center of \
                             the selection, the active entity (bold in the hierarchy), or \
                             each entity around itself",
                        );
                    if self.settings.pivot != before {
                        self.settings.save();
                    }
                    ui.separator();
                    ui.label(
                        egui::RichText::new(
                            "Right mouse + WASD/QE to fly, wheel = speed. Click to select, drag \
                             a handle (Ctrl snaps, Esc cancels).",
                        )
                        .weak(),
                    );
                }
            });
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui, doc: &mut Doc, info: &FrameInfo) {
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(format!("{} entities", doc.world().len()));
                ui.separator();
                let sel = match self.selection.len() {
                    0 => "nothing selected".to_owned(),
                    1 => self
                        .active()
                        .and_then(|id| {
                            let w = doc.world();
                            lg_command::identity::find_by_id(w, id).map(|e| {
                                lg_command::identity::name_of(w, e)
                                    .unwrap_or_else(|| format!("#{id}"))
                            })
                        })
                        .unwrap_or_else(|| "nothing selected".into()),
                    n => format!("{n} entities"),
                };
                ui.label(format!("Selected: {sel}"));
                ui.separator();
                ui.label(format!("{:.0} FPS", info.fps));
                ui.separator();
                let color = if info.remote.ok {
                    Color32::from_rgb(120, 200, 120)
                } else {
                    ui.visuals().weak_text_color()
                };
                ui.label(egui::RichText::new(&info.remote.text).color(color));
                if let Some(p) = doc.play() {
                    ui.separator();
                    ui.label(format!(
                        "tick {}{}",
                        p.tick(),
                        if p.paused { " (paused)" } else { "" }
                    ));
                }
                if let Some((text, error, at)) = &self.message
                    && at.elapsed() < Duration::from_secs(6)
                {
                    ui.separator();
                    let color = if *error {
                        Color32::from_rgb(255, 120, 110)
                    } else {
                        ui.visuals().text_color()
                    };
                    ui.label(egui::RichText::new(text).color(color));
                }
            });
        });
    }

    fn bottom_panel(&mut self, ui: &mut egui::Ui, doc: &mut Doc, req: &mut UiRequests) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, BottomTab::Console, "Console");
            ui.selectable_value(&mut self.tab, BottomTab::Assets, "Assets");
            if ui
                .selectable_value(&mut self.tab, BottomTab::Prefabs, "Prefabs")
                .clicked()
            {
                self.prefab_files = None; // re-scan the folders
            }
            // Editor plugins with a panel get a tab each.
            for (i, slot) in self.plugins.iter().enumerate() {
                if slot.lock().has_panel() {
                    ui.selectable_value(&mut self.tab, BottomTab::Plugin(i), slot.name());
                }
            }
        });
        ui.separator();
        match self.tab {
            BottomTab::Console => console_ui(ui, &mut self.console),
            BottomTab::Assets => self.assets_ui(ui, doc, req),
            BottomTab::Prefabs => self.prefabs_ui(ui, doc),
            BottomTab::Plugin(i) => {
                let Some(slot) = self.plugins.get(i).cloned() else {
                    self.tab = BottomTab::Console;
                    return;
                };
                let mut requests = crate::plugin::PluginRequests::default();
                let selection = self.selection.ids().to_vec();
                let target = self.view_target();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let mut cx = crate::plugin::PluginCx::new(doc.world(), &selection, target);
                        slot.lock().panel_ui(ui, &mut cx);
                        requests.take_from(&mut cx);
                    });
                self.apply_plugin_requests(doc, requests);
            }
        }
    }

    /// The Prefabs tab: every `*.prefab.json` in the allowed folders, with how many
    /// instances the scene has. Double-click (or "Place at camera") puts an instance in
    /// front of the camera; drag one into the view to drop it where the cursor points.
    fn prefabs_ui(&mut self, ui: &mut egui::Ui, doc: &mut Doc) {
        let files = self.prefab_files.get_or_insert_with(|| {
            doc.world()
                .resource::<lg_command::PrefabLibrary>()
                .cloned()
                .unwrap_or_else(|| lg_command::PrefabLibrary::new(doc.paths.clone()))
                .list()
        });
        let files = files.clone();
        ui.horizontal(|ui| {
            let can = self.prefab.is_some() && !doc.is_playing();
            if ui
                .add_enabled(can, egui::Button::new("Place at camera"))
                .on_hover_text("New instance in front of the camera, selected (undoable)")
                .clicked()
                && let Some(p) = self.prefab.clone()
            {
                self.place_prefab(doc, &p, None);
            }
            let can_open =
                self.prefab.is_some() && !doc.is_playing() && doc.prefab_path().is_none();
            if ui
                .add_enabled(can_open, egui::Button::new("Open"))
                .on_hover_text("Edit the prefab file in isolation (Back returns to the scene)")
                .clicked()
                && let Some(p) = self.prefab.clone()
            {
                self.open_prefab(doc, &p);
            }
            if ui.button("Refresh").clicked() {
                self.prefab_files = None;
            }
            ui.label(
                egui::RichText::new(
                    "Double-click or drag into the view to place. Edit > Create prefab from \
                     selection makes new ones.",
                )
                .weak(),
            );
        });
        let counts: std::collections::BTreeMap<String, usize> =
            lg_command::prefab::instance_roots(doc.world())
                .into_iter()
                .fold(Default::default(), |mut m, (_, _, p)| {
                    *m.entry(p).or_default() += 1;
                    m
                });
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if files.is_empty() {
                    ui.label(
                        egui::RichText::new(format!(
                            "No *.prefab.json in {}/",
                            doc.paths.allowed().join("/, ")
                        ))
                        .weak(),
                    );
                }
                for p in files {
                    let n = counts.get(&p).copied().unwrap_or(0);
                    let text = format!("{p}   {n} instance(s)");
                    let id = egui::Id::new(("prefab_drag", &p));
                    let selected = self.prefab.as_ref() == Some(&p);
                    // A drag source: dropping it on the viewport places an instance there
                    // (`viewport_ui`). The payload is the prefab path.
                    let r = ui
                        .dnd_drag_source(id, p.clone(), |ui| ui.selectable_label(selected, &text))
                        .inner;
                    if r.clicked() {
                        self.prefab = Some(p.clone());
                    }
                    if r.double_clicked() && !doc.is_playing() {
                        self.place_prefab(doc, &p, None);
                    }
                }
            });
    }

    /// New instance of `prefab` at `at` (or in front of the camera), selected.
    fn place_prefab(&mut self, doc: &mut Doc, prefab: &str, at: Option<Vec3>) {
        let at = at.unwrap_or_else(|| spawn_position(&self.camera, None));
        let cmd = Command::InstantiatePrefab {
            prefab: prefab.to_owned(),
            name: None,
            id: None,
            transform: Some(lg_reflect::Value::from_json(&serde_json::json!({
                "translation": [at.x, at.y, at.z]
            }))),
        };
        if let Some(id) = self.run(doc, &cmd) {
            self.select(Some(id));
        }
    }

    /// Edit > Create prefab from selection: write the selected (plain) entity as a prefab
    /// file and replace it by an instance of it, as one undo step.
    fn create_prefab(&mut self, doc: &mut Doc, path: &str) -> bool {
        // The active entity first: it becomes the prefab's root.
        let ids = self.top_level(doc);
        if ids.is_empty() {
            return false;
        }
        let cmd = Command::CreatePrefabFromEntities {
            entities: ids.iter().map(|id| EntityRef::Id(*id)).collect(),
            path: path.trim().to_owned(),
            name: None,
        };
        match doc.execute(&cmd) {
            Ok(r) => {
                self.message(
                    format!("Created {path}: the selection is now an instance"),
                    false,
                );
                if let lg_command::Response::Instantiated { id, .. } = r {
                    self.select(Some(id));
                }
                self.prefab_files = None;
                true
            }
            Err(e) => {
                self.message(format!("create_prefab_from_entities: {e}"), true);
                false
            }
        }
    }

    /// The meshes the renderer has (level file + mesh libraries), "spawn at camera", and
    /// "Import glTF" to add another file's meshes while running.
    fn assets_ui(&mut self, ui: &mut egui::Ui, doc: &mut Doc, req: &mut UiRequests) {
        ui.horizontal(|ui| {
            let folders: Vec<String> = doc
                .paths
                .allowed()
                .iter()
                .map(|a| format!("{a}/"))
                .collect();
            ui.label("glTF:");
            ui.add(
                egui::TextEdit::singleline(&mut self.import_path)
                    .hint_text("assets/external/DamagedHelmet/glTF-Binary/DamagedHelmet.glb")
                    .desired_width(320.0),
            );
            let combo = egui::ComboBox::from_id_salt("gltf_candidates")
                .selected_text("found…")
                .show_ui(ui, |ui| {
                    for c in &self.import_candidates {
                        if ui.selectable_label(self.import_path == *c, c).clicked() {
                            self.import_path = c.clone();
                        }
                    }
                    if self.import_candidates.is_empty() {
                        ui.label("no .glb/.gltf files in the allowed folders");
                    }
                });
            if combo.response.clicked() {
                self.import_candidates = find_gltf_files(doc.paths.root(), doc.paths.allowed());
            }
            if ui
                .add_enabled(
                    !self.import_path.trim().is_empty(),
                    egui::Button::new("Import glTF…"),
                )
                .on_hover_text(format!(
                    "Load the file's meshes, materials and textures as a mesh library (names \
                     \"<file stem>/<mesh>/<primitive>\"), without restarting. Allowed folders: {}. \
                     The scene remembers it (mesh_libraries) when saved.",
                    folders.join(", ")
                ))
                .clicked()
            {
                req.import_gltf = Some(self.import_path.trim().to_owned());
            }
        });
        ui.separator();
        // The browser (`assets.rs`): files of the asset roots, game first.
        let roots: Vec<(String, std::path::PathBuf)> = {
            let game = lg_core::paths::game_root();
            let engine = lg_core::paths::engine_root();
            vec![("game".into(), game), ("engine".into(), engine)]
        };
        let folders = doc.paths.allowed().to_vec();
        let meshes: Vec<(String, Option<Vec3>)> = doc
            .library
            .names()
            .iter()
            .map(|n| (n.clone(), doc.mesh_bounds.get(n).map(|b| b.max - b.min)))
            .collect();
        let actions = self.assets.ui(ui, &roots, &folders, &meshes);
        for action in actions {
            match action {
                crate::assets::AssetAction::OpenScene(path) => {
                    if doc.prefab_path().is_some() {
                        self.message("Go back to the scene first (a prefab is open)", true);
                    } else {
                        self.request_open(doc, &path, req);
                    }
                }
                crate::assets::AssetAction::OpenPrefab(path) => self.open_prefab(doc, &path),
                crate::assets::AssetAction::Import(path) => req.import_gltf = Some(path),
                crate::assets::AssetAction::SpawnMesh(mesh) => self.spawn_at_camera(doc, &mesh),
                crate::assets::AssetAction::PlaySound(path) => {
                    if let Err(e) = self.assets.play_sound(&path) {
                        self.message(e, true);
                    }
                }
                crate::assets::AssetAction::Message(text, error) => self.message(text, error),
            }
        }
    }

    /// Create > light: a new light above the camera focus point, selected.
    fn create_light(&mut self, doc: &mut Doc, kind: lights::Kind) {
        let ground = spawn_position(&self.camera, None);
        let cmd = lights::create_command(
            kind,
            lights::create_position(kind, ground),
            &hierarchy::taken_names(doc.world()),
        );
        if let Some(id) = self.run(doc, &cmd) {
            self.select(Some(id));
        }
    }

    /// Create > jump pad / teleporter / trigger: resting on the ground where the view
    /// meets it (like a mesh from the Assets tab), selected. One undo step, even for the
    /// teleporter's pad + exit pair (a `batch`).
    fn create_volume(&mut self, doc: &mut Doc, kind: volumes::Kind) {
        let bounds = volumes::local_bounds(kind);
        let position = spawn_position(&self.camera, Some(&bounds));
        let mesh = volumes::cube_mesh(doc.library.names());
        let cmd = volumes::create_command(
            kind,
            position,
            mesh.as_deref(),
            &hierarchy::taken_names(doc.world()),
        );
        if let Some(id) = self.run(doc, &cmd) {
            self.select(Some(id));
        }
    }

    /// Create > Pickup > kind: an item spawner floating above the ground where the view
    /// meets it, selected. One undo step.
    fn create_pickup(
        &mut self,
        doc: &mut Doc,
        label: &str,
        kind: lg_engine::PickupKind,
        respawn_secs: f32,
    ) {
        let ground = spawn_position(&self.camera, None);
        let cmd = volumes::create_pickup_command(
            label,
            kind,
            respawn_secs,
            ground,
            &hierarchy::taken_names(doc.world()),
        );
        if let Some(id) = self.run(doc, &cmd) {
            self.select(Some(id));
        }
    }

    /// Create > Environment...: the `Environment` resource in the same schema-driven
    /// widgets as the inspector. Edits are `set_resource` commands (undoable, shared with
    /// MCP, saved with the scene).
    fn environment_window(&mut self, ctx: &egui::Context, doc: &mut Doc) {
        let mut open = self.show_environment;
        let mut edit = None;
        egui::Window::new("Environment")
            .open(&mut open)
            .resizable(true)
            .default_width(340.0)
            .show(ctx, |ui| {
                edit = inspector::resource_ui(
                    ui,
                    doc.world(),
                    "Environment",
                    &mut self.environment_state,
                );
            });
        self.show_environment = open;
        if let Some((path, value)) = edit {
            let cmd = Command::SetResource {
                resource: "Environment".into(),
                path,
                value,
            };
            // A drag or a color picker sends a value every frame: one undo step per
            // gesture, as in the inspector.
            if let Err(e) = doc.execute_merge(&cmd) {
                self.message(format!("set_resource: {e}"), true);
            }
        }
    }

    fn spawn_at_camera(&mut self, doc: &mut Doc, mesh: &str) {
        let bounds = doc.mesh_bounds.get(mesh).copied();
        let position = spawn_position(&self.camera, bounds.as_ref());
        let cmd = hierarchy::spawn_mesh_command(
            mesh,
            bounds.as_ref(),
            position,
            &hierarchy::taken_names(doc.world()),
        );
        if let Some(id) = self.run(doc, &cmd) {
            self.select(Some(id));
        }
    }

    fn apply_hierarchy(&mut self, doc: &mut Doc, actions: Vec<HierarchyAction>) {
        for a in actions {
            match a {
                HierarchyAction::Click { id, mode } => {
                    let mut s = self.selection.clone();
                    s.click(Some(id), mode, &self.hierarchy.order);
                    self.set_selection(s);
                    // A click in the list must not jump the list.
                    self.hierarchy.scroll_to_selected = false;
                }
                HierarchyAction::ClearSelection => self.select(None),
                HierarchyAction::DuplicateSelection => self.duplicate_selected(doc),
                HierarchyAction::DeleteSelection => self.delete_selected(doc),
                HierarchyAction::RenameSelection => {
                    self.dialog = Some(Dialog::GroupRename {
                        base: String::new(),
                    });
                }
                HierarchyAction::Focus(id) => {
                    self.select(Some(id));
                    self.focus(doc, id);
                }
                HierarchyAction::Command {
                    command,
                    select_result,
                } => {
                    let new = self.run(doc, &command);
                    if select_result && let Some(id) = new {
                        self.select(Some(id));
                    }
                }
            }
        }
    }

    fn inspector_panel(&mut self, ui: &mut egui::Ui, doc: &mut Doc) {
        if self.selection.len() > 1 {
            self.multi_inspector_panel(ui, doc);
            return;
        }
        let Some(id) = self.active() else {
            ui.label(
                egui::RichText::new("Select an entity (click it in the view or the hierarchy).")
                    .weak(),
            );
            return;
        };
        let Some(e) = lg_command::identity::find_by_id(doc.world(), id) else {
            ui.label("The selected entity no longer exists.");
            return;
        };
        let meshes = doc.library.names().to_vec();
        let prefab = inspector::prefab_view(doc.world(), e);
        if let Some(p) = &prefab {
            self.prefab_header(ui, doc, p);
        }
        let actions = inspector::inspector_ui(
            ui,
            doc.world(),
            e,
            id,
            &mut self.inspector,
            &meshes,
            prefab.as_ref(),
        );
        for action in actions {
            let cmd = inspector::action_command(id, &action);
            let result = match &action {
                // Drags (and any value edit) merge into one undo step per gesture; the
                // step is closed when the mouse button is up (`main.rs`).
                InspectorAction::SetField { .. } => doc.execute_merge(&cmd),
                InspectorAction::AddComponent { component } => {
                    doc.execute(&cmd).or_else(|first| {
                        // Not buildable from `{}`: start from the schema's default value.
                        let schema = doc
                            .world()
                            .registry()
                            .and_then(|r| r.get(component).map(|c| c.schema().clone()));
                        match schema {
                            Some(s) => doc.execute(&Command::AddComponent {
                                entity: EntityRef::Id(id),
                                component: component.clone(),
                                value: inspector::default_value(&s),
                            }),
                            None => Err(first),
                        }
                    })
                }
                _ => doc.execute(&cmd),
            };
            if let Err(e) = result {
                self.message(format!("{}: {e}", cmd.op()), true);
            }
        }
        self.plugin_inspector(ui, doc, id, e);
    }

    /// Plugin widgets for the components of entity `id` they asked for.
    fn plugin_inspector(&mut self, ui: &mut egui::Ui, doc: &mut Doc, id: u64, e: lg_ecs::Entity) {
        if self.plugins.is_empty() {
            return;
        }
        let names: Vec<String> = doc
            .world()
            .registry()
            .and_then(|r| r.components_of(doc.world(), e))
            .map(|c| c.into_iter().map(|(n, _)| n).collect::<Vec<String>>())
            .unwrap_or_default();
        let mut requests = crate::plugin::PluginRequests::default();
        let selection = self.selection.ids().to_vec();
        let target = self.view_target();
        for slot in &self.plugins {
            let mut plugin = slot.lock();
            let wanted: Vec<String> = plugin
                .inspector_components()
                .iter()
                .filter(|c| names.iter().any(|n| n == *c))
                .map(|c| (*c).to_owned())
                .collect();
            for component in wanted {
                ui.separator();
                ui.label(
                    egui::RichText::new(format!("{component} · {}", plugin.name()))
                        .strong()
                        .small(),
                );
                let mut cx = crate::plugin::PluginCx::new(doc.world(), &selection, target);
                plugin.inspector_ui(ui, &mut cx, id, &component);
                requests.take_from(&mut cx);
            }
        }
        self.apply_plugin_requests(doc, requests);
    }

    /// The inspector for a multi-selection: shared components, mixed values as "—";
    /// each edit is one `batch` over every selected entity (merged per drag).
    fn multi_inspector_panel(&mut self, ui: &mut egui::Ui, doc: &mut Doc) {
        let world = doc.world();
        let ids: Vec<(u64, lg_ecs::Entity)> = self
            .selection
            .ids()
            .iter()
            .filter_map(|id| lg_command::identity::find_by_id(world, *id).map(|e| (*id, e)))
            .collect();
        let meshes = doc.library.names().to_vec();
        let actions =
            inspector::multi_inspector_ui(ui, doc.world(), &ids, &mut self.inspector, &meshes);
        for action in actions {
            let targets: Vec<u64> = match &action {
                // Adding only where it is missing (the others already have it).
                InspectorAction::AddComponent { component } => ids
                    .iter()
                    .filter(|(_, e)| {
                        doc.world()
                            .registry()
                            .and_then(|r| r.get(component))
                            .is_some_and(|r| !r.contains(doc.world(), *e))
                    })
                    .map(|(id, _)| *id)
                    .collect(),
                _ => ids.iter().map(|(id, _)| *id).collect(),
            };
            let cmd = Command::Batch {
                commands: targets
                    .iter()
                    .map(|id| inspector::action_command(*id, &action))
                    .collect(),
            };
            let result = match &action {
                InspectorAction::SetField { .. } => doc.execute_merge(&cmd),
                _ => doc.execute(&cmd),
            };
            if let Err(e) = result {
                self.message(format!("{}: {e}", cmd.op()), true);
            }
        }
    }

    /// The instance box at the top of the inspector: which prefab, how many overrides,
    /// and the instance commands (all undoable).
    fn prefab_header(&mut self, ui: &mut egui::Ui, doc: &mut Doc, p: &inspector::PrefabView) {
        let root = EntityRef::Id(p.root);
        let mut cmd = None;
        let mut open_prefab = None;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("Prefab instance").strong());
                ui.label(egui::RichText::new(&p.prefab).monospace());
            });
            ui.label(
                egui::RichText::new(match p.total {
                    0 => "Same as the prefab.".to_owned(),
                    n => format!("{n} override(s); overridden fields are marked in blue."),
                })
                .weak(),
            );
            ui.horizontal_wrapped(|ui| {
                if !p.is_root && ui.small_button("Select root").clicked() {
                    self.select(Some(p.root));
                }
                if ui
                    .small_button("Open prefab")
                    .on_hover_text("Edit the prefab file in isolation (Back returns here)")
                    .clicked()
                {
                    open_prefab = Some(p.prefab.clone());
                }
                if ui
                    .add_enabled(p.total > 0, egui::Button::new("Apply to prefab").small())
                    .on_hover_text(
                        "Write this instance's overrides into the prefab file: every other \
                         instance updates (keeping its own overrides)",
                    )
                    .clicked()
                {
                    cmd = Some(Command::ApplyOverridesToPrefab {
                        entity: root.clone(),
                    });
                }
                if ui
                    .add_enabled(p.total > 0, egui::Button::new("Revert all").small())
                    .on_hover_text("Back to the prefab (placement kept)")
                    .clicked()
                {
                    cmd = Some(Command::RevertOverride {
                        entity: root.clone(),
                        component: None,
                        path: String::new(),
                    });
                }
                if ui
                    .small_button("Unpack")
                    .on_hover_text("Turn the instance into plain entities (no link to the file)")
                    .clicked()
                {
                    cmd = Some(Command::UnpackPrefab {
                        entity: root.clone(),
                    });
                }
            });
        });
        if let Some(cmd) = cmd
            && let Err(e) = doc.execute(&cmd)
        {
            self.message(format!("{}: {e}", cmd.op()), true);
        }
        if let Some(path) = open_prefab {
            self.open_prefab(doc, &path);
        }
    }

    /// The 3D view: where the renderer draws, plus selection box, gizmo and picking.
    fn viewport_ui(&mut self, ui: &mut egui::Ui, doc: &mut Doc, info: &FrameInfo) {
        let rect = ui.max_rect();
        let response = ui.allocate_rect(rect, egui::Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        let (min, size) = (vec2_from(rect.min), vec2(rect.size()));
        let to_screen = |ndc: Vec2| -> Pos2 {
            let p = from_ndc(ndc, min, size);
            egui::pos2(p.x, p.y)
        };
        // The camera's aspect ratio from *this* frame's viewport rect. `info.view` was
        // made before the UI ran, from last frame's rect: right after a window resize or
        // a panel drag the two differ, and overlays (gizmo, outlines, picking rays) would
        // be off for one frame. The renderer gets the same fix in lib.rs.
        let mut view = info.view;
        if rect.height() > 0.0 && rect.width() > 0.0 {
            view.aspect = rect.width() / rect.height();
        }

        self.viewport = ViewportFrame {
            rect,
            clicked: response.clicked_by(egui::PointerButton::Primary),
        };
        // Fly mode starts with a right press in the viewport, ends on release.
        let (secondary_pressed, secondary_down) = ui.input(|i| {
            (
                i.pointer.button_pressed(egui::PointerButton::Secondary),
                i.pointer.button_down(egui::PointerButton::Secondary),
            )
        });
        if secondary_pressed && response.hovered() && !info.play_captured {
            self.flying = true;
        }
        if !secondary_down {
            self.flying = false;
        }
        if response.hovered() || self.flying {
            let scroll = ui.input(|i| {
                i.raw
                    .events
                    .iter()
                    .map(|e| match e {
                        egui::Event::MouseWheel { delta, unit, .. } => match unit {
                            egui::MouseWheelUnit::Point => delta.y / 50.0,
                            _ => delta.y,
                        },
                        _ => 0.0,
                    })
                    .sum::<f32>()
            });
            if scroll != 0.0 {
                self.camera.scroll_speed(scroll);
            }
        }
        if info.play_captured {
            return; // The player owns the mouse: no gizmo, no picking.
        }

        let world = doc.world();
        if self.show_colliders {
            for (e, _) in world.query_ref::<(lg_ecs::Entity, &lg_engine::BoxCollider)>() {
                if let Some(b) = picking::entity_box(world, e, &doc.mesh_bounds) {
                    draw_box(
                        &painter,
                        &view,
                        &b,
                        Stroke::new(1.0, Color32::from_white_alpha(70)),
                        to_screen,
                    );
                }
            }
        }

        // Selection: outline boxes (the active entity brighter) and the gizmo.
        let active = self.selection.active();
        let selected_entities: Vec<(u64, lg_ecs::Entity)> = self
            .selection
            .ids()
            .iter()
            .filter_map(|id| lg_command::identity::find_by_id(world, *id).map(|e| (*id, e)))
            .collect();
        let selected =
            active.and_then(|id| selected_entities.iter().find(|(i, _)| *i == id).copied());
        for (id, e) in &selected_entities {
            if let Some(b) = picking::entity_box(world, *e, &doc.mesh_bounds) {
                let (w, c) = if Some(*id) == active {
                    (2.0, SELECTION_COLOR)
                } else {
                    (1.5, SELECTION_COLOR.gamma_multiply(0.7))
                };
                draw_box(&painter, &view, &b, Stroke::new(w, c), to_screen);
            }
            // Lights: the selected ones' range / cone wireframe.
            lights::draw_wireframe(
                &painter,
                &view,
                world,
                *e,
                Stroke::new(1.5, SELECTION_COLOR),
                to_screen,
            );
        }
        // Gameplay volumes: trigger box wireframes, the selected teleporter's link to
        // its exit, and icons (volumes and exit markers have no visible mesh of their
        // own to click).
        volumes::draw_overlays(&painter, &view, world, selected.map(|(_, e)| e), to_screen);
        let volume_icons = volumes::icons(world, &view, |ndc| vec2_from(to_screen(ndc)));
        volumes::draw_icons(
            &painter,
            &volume_icons,
            self.selection.ids(),
            SELECTION_COLOR,
        );
        let light_icons = lights::icons(world, &view, |ndc| vec2_from(to_screen(ndc)));
        lights::draw_icons(
            &painter,
            &light_icons,
            self.selection.ids(),
            SELECTION_COLOR,
        );
        // Editor plugins draw over the scene (their requests run after the loop).
        if !self.plugins.is_empty() {
            let project = |p: Vec3| view.project(p).map(&to_screen);
            let mut requests = crate::plugin::PluginRequests::default();
            let selection = self.selection.ids().to_vec();
            let target = self.view_target();
            for slot in &self.plugins {
                let mut cx = crate::plugin::PluginCx::new(world, &selection, target);
                cx.project = Some(&project);
                slot.lock().viewport_ui(&painter, &mut cx);
                requests.take_from(&mut cx);
            }
            self.apply_plugin_requests(doc, requests);
        }
        let target = self.gizmo_target(doc);
        if !self.flying && !ui.ctx().egui_wants_keyboard_input() {
            self.gizmo.shortcuts(ui.ctx());
        }
        let ray_at = |p: Pos2| view.ray(to_ndc(vec2_from(p), min, size));
        let gizmo_out = self.gizmo.viewport_ui(
            ui,
            &gizmo::ViewportCtx {
                response: &response,
                painter: &painter,
                view: &view,
                to_screen: &to_screen,
                ray_at: &ray_at,
            },
            doc,
            target.as_ref(),
            &self.settings.snap,
        );
        if let Some(e) = gizmo_out.error {
            self.message(e, true);
        }
        if let Some(i) = gizmo_out.info {
            self.message(i, false);
        }
        // Box select: a left drag that did not grab a gizmo handle.
        if self.gizmo.drag.is_none()
            && !gizmo_out.busy
            && response.drag_started_by(egui::PointerButton::Primary)
        {
            self.box_select = ui.input(|i| i.pointer.press_origin());
        }
        if let Some(start) = self.box_select {
            if let Some(now) = response.interact_pointer_pos() {
                let r = egui::Rect::from_two_pos(start, rect.clamp(now));
                painter.rect(
                    r,
                    0.0,
                    Color32::from_rgba_unmultiplied(255, 170, 40, 24),
                    Stroke::new(1.0, SELECTION_COLOR),
                    egui::StrokeKind::Inside,
                );
            }
            if response.drag_stopped() || !ui.input(|i| i.pointer.primary_down()) {
                self.box_select = None;
                if let Some(end) = response.interact_pointer_pos().or(response.hover_pos()) {
                    let world = doc.world();
                    let points = world
                        .query_ref::<(lg_ecs::Entity, &lg_command::EntityId, &Transform)>()
                        .map(|(e, id, t)| {
                            let p = picking::entity_box(world, e, &doc.mesh_bounds)
                                .map_or(t.translation, |b| (b.min + b.max) * 0.5);
                            let screen = view.project(p).map(|ndc| vec2_from(to_screen(ndc)));
                            (id.0, screen)
                        })
                        .collect::<Vec<_>>();
                    let hits = crate::selection::inside_box(
                        points,
                        vec2_from(start),
                        vec2_from(rect.clamp(end)),
                    );
                    let m = ui.input(|i| i.modifiers);
                    let mut s = self.selection.clone();
                    s.boxed(&hits, m.shift || m.command);
                    self.set_selection(s);
                }
            }
        }
        if !gizmo_out.busy
            && self.gizmo.drag.is_none()
            && response.clicked_by(egui::PointerButton::Primary)
        {
            // Click (no drag, not on a handle): pick.
            if let Some(p) = response.interact_pointer_pos() {
                // Light icons are drawn on top of everything, so they are hit first.
                let hit = lights::pick_icon(&light_icons, vec2_from(p), lights::ICON_PICK_RADIUS)
                    .or_else(|| {
                        volumes::pick_icon(&volume_icons, vec2_from(p), volumes::ICON_PICK_RADIUS)
                    })
                    .or_else(|| {
                        let (o, d) = ray_at(p);
                        picking::pick(doc.world(), o, d, &doc.mesh_bounds).map(|(id, _)| id)
                    });
                let mode =
                    crate::selection::ClickMode::from_modifiers(ui.input(|i| i.modifiers), false);
                let mut s = self.selection.clone();
                s.click(hit, mode, &[]);
                self.set_selection(s);
            }
        }

        // A prefab dragged from the Prefabs tab: place it where the cursor points (on what
        // is under it, else on the ground plane).
        if let Some(prefab) = response.dnd_release_payload::<String>()
            && let Some(p) = response.hover_pos()
            && !doc.is_playing()
        {
            let (o, d) = ray_at(p);
            let t = picking::pick(doc.world(), o, d, &doc.mesh_bounds)
                .map(|(_, t)| t)
                .or_else(|| (d.y < -1e-3).then(|| -o.y / d.y))
                .unwrap_or(5.0);
            self.place_prefab(doc, &prefab, Some(o + d * t));
        }

        // Asset browser drops: a loaded mesh lands where the cursor points (fitted
        // BoxCollider), a texture on the entity under the cursor.
        if let Some(drag) = response.dnd_release_payload::<crate::assets::AssetDrag>()
            && let Some(p) = response.hover_pos()
            && !doc.is_playing()
        {
            let (o, d) = ray_at(p);
            let hit = picking::pick(doc.world(), o, d, &doc.mesh_bounds);
            match &*drag {
                crate::assets::AssetDrag::Mesh(mesh) => {
                    let bounds = doc.mesh_bounds.get(mesh).copied();
                    let t = hit
                        .map(|(_, t)| t)
                        .or_else(|| (d.y < -1e-3).then(|| -o.y / d.y))
                        .unwrap_or(5.0);
                    let mut at = o + d * t;
                    // Rest the mesh on the surface (its bottom at the hit point).
                    if let Some(b) = &bounds {
                        at.y -= b.min.y;
                    }
                    let cmd = hierarchy::spawn_mesh_command(
                        mesh,
                        bounds.as_ref(),
                        at,
                        &hierarchy::taken_names(doc.world()),
                    );
                    if let Some(id) = self.run(doc, &cmd) {
                        self.select(Some(id));
                    }
                }
                crate::assets::AssetDrag::Texture(path) => {
                    // Documented limitation (docs/learn/25): `MaterialOverride` has colors
                    // only; per-entity textures need a renderer-side texture slot.
                    let target = hit.map_or("nothing".to_owned(), |(id, _)| format!("#{id}"));
                    self.message(
                        format!(
                            "{path} dropped on {target}: entities cannot take a texture yet \
                             (MaterialOverride has colors only); textures come with glTF \
                             materials"
                        ),
                        true,
                    );
                }
            }
        }

        if doc.world().is_empty() {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Empty scene: spawn something from the Assets tab, or File > Open",
                egui::FontId::proportional(16.0),
                Color32::from_white_alpha(160),
            );
        }
    }

    /// What the gizmo moves this frame: the selection's top-level entities with
    /// Transforms, around the pivot chosen in the toolbar (one entity: itself).
    fn gizmo_target(&self, doc: &Doc) -> Option<gizmo::GizmoTarget> {
        let ids = self.top_level(doc);
        let entities = lg_command::multi::transforms_of(doc.world(), &ids);
        match entities.as_slice() {
            [] => None,
            [(id, t)] => Some(gizmo::GizmoTarget::single(*id, *t)),
            many => {
                // `ids` has the active entity first: its rotation orients the gizmo.
                let active = many[0].1;
                let point = match self.settings.pivot {
                    crate::settings::PivotChoice::Center => {
                        lg_command::multi::bounds_center(many.iter().map(|(_, t)| t.translation))
                    }
                    crate::settings::PivotChoice::Active
                    | crate::settings::PivotChoice::Individual => active.translation,
                };
                Some(gizmo::GizmoTarget {
                    entities: entities.clone(),
                    pivot: Transform {
                        translation: point,
                        rotation: active.rotation,
                        scale: Vec3::ONE,
                    },
                    individual: self.settings.pivot == crate::settings::PivotChoice::Individual,
                })
            }
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context, doc: &mut Doc, req: &mut UiRequests) {
        let Some(dialog) = self.dialog.clone() else {
            return;
        };
        let mut open = true;
        let mut close = false;
        match dialog {
            Dialog::Open { mut path } => {
                egui::Window::new("Open scene")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(true)
                    .default_width(420.0)
                    .show(ctx, |ui| {
                        ui.label(format!(
                            "Scene files in {}/ (the same folders MCP tools may use):",
                            doc.paths.allowed().join("/, ")
                        ));
                        egui::ScrollArea::vertical()
                            .max_height(220.0)
                            .show(ui, |ui| {
                                for f in doc.list_scene_files() {
                                    if ui.selectable_label(path == f, &f).clicked() {
                                        path = f;
                                    }
                                }
                            });
                        ui.text_edit_singleline(&mut path);
                        if doc.dirty {
                            ui.label(
                                egui::RichText::new(
                                    "Unsaved changes are replaced (Undo brings them back).",
                                )
                                .color(Color32::from_rgb(240, 200, 90)),
                            );
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Open").clicked() {
                                close = self.open_scene(doc, &path, req);
                            }
                            if ui.button("Cancel").clicked() {
                                close = true;
                            }
                        });
                    });
                if !close {
                    self.dialog = Some(Dialog::Open { path });
                }
            }
            Dialog::SaveAs { mut path } => {
                egui::Window::new("Save scene as")
                    .open(&mut open)
                    .collapsible(false)
                    .default_width(380.0)
                    .show(ctx, |ui| {
                        ui.label("Project-relative .json path, e.g. scenes/my_level.json:");
                        let r = ui.text_edit_singleline(&mut path);
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        ui.horizontal(|ui| {
                            if ui.button("Save").clicked() || enter {
                                match doc.save_as(&path) {
                                    Ok(file) => {
                                        self.message(format!("Saved {}", file.display()), false);
                                        self.remember_recent(&path);
                                        close = true;
                                    }
                                    Err(e) => self.message(format!("Save failed: {e:#}"), true),
                                }
                            }
                            if ui.button("Cancel").clicked() {
                                close = true;
                            }
                        });
                    });
                if !close {
                    self.dialog = Some(Dialog::SaveAs { path });
                }
            }
            Dialog::CreatePrefab { mut path } => {
                egui::Window::new("Create prefab from selection")
                    .open(&mut open)
                    .collapsible(false)
                    .default_width(380.0)
                    .show(ctx, |ui| {
                        ui.label(
                            "New prefab file (must not exist yet), e.g. prefabs/pillar.prefab.json. \
                             The selected entity becomes its first instance.",
                        );
                        let r = ui.text_edit_singleline(&mut path);
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        ui.horizontal(|ui| {
                            if (ui.button("Create").clicked() || enter) && self.create_prefab(doc, &path) {
                                close = true;
                            }
                            if ui.button("Cancel").clicked() {
                                close = true;
                            }
                        });
                    });
                if !close {
                    self.dialog = Some(Dialog::CreatePrefab { path });
                }
            }
            Dialog::Unsaved { then } => {
                let what = match &then {
                    AfterUnsaved::ClosePrefab => "the prefab",
                    _ => "the scene",
                };
                let mut choice = None;
                egui::Window::new("Unsaved changes")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                    .show(ctx, |ui| {
                        ui.label(format!("Save the changes to {what} first?"));
                        ui.horizontal(|ui| {
                            if ui.button("Save").clicked() {
                                choice = Some(true);
                            }
                            if ui.button("Don't save").clicked() {
                                choice = Some(false);
                            }
                            if ui.button("Cancel").clicked() {
                                close = true;
                            }
                        });
                    });
                match choice {
                    Some(save) => {
                        let saved = if !save {
                            true
                        } else if matches!(then, AfterUnsaved::ClosePrefab) {
                            self.save_prefab(doc)
                        } else {
                            self.save(doc)
                        };
                        // A failed save (or a Save As dialog opened) cancels the action.
                        if saved {
                            close = true;
                            match then {
                                AfterUnsaved::Open(path) => {
                                    // Discarding: the open replaces the scene (undoable).
                                    self.open_scene(doc, &path, req);
                                }
                                AfterUnsaved::Quit => req.exit = true,
                                AfterUnsaved::ClosePrefab => self.close_prefab(doc, true),
                            }
                        }
                    }
                    None if !close => self.dialog = Some(Dialog::Unsaved { then }),
                    None => {}
                }
            }
            Dialog::GroupRename { mut base } => {
                egui::Window::new("Rename selection")
                    .open(&mut open)
                    .collapsible(false)
                    .default_width(340.0)
                    .show(ctx, |ui| {
                        ui.label(format!(
                            "New name for the {} selected entities: base, base_2, base_3, …",
                            self.selection.len()
                        ));
                        let r = ui.text_edit_singleline(&mut base);
                        r.request_focus();
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        ui.horizontal(|ui| {
                            if ui.button("Rename").clicked() || enter {
                                let ids = self.selection.ids().to_vec();
                                if let Some(cmd) =
                                    hierarchy::group_rename_command(doc.world(), &ids, &base)
                                {
                                    self.run(doc, &cmd);
                                }
                                close = true;
                            }
                            if ui.button("Cancel").clicked() {
                                close = true;
                            }
                        });
                    });
                if !close {
                    self.dialog = Some(Dialog::GroupRename { base });
                }
            }
            Dialog::Help => {
                egui::Window::new("Controls")
                    .open(&mut open)
                    .collapsible(false)
                    .show(ctx, |ui| {
                        egui::Grid::new("help").striped(true).show(ui, |ui| {
                            for (k, v) in HELP {
                                ui.label(egui::RichText::new(*k).strong());
                                ui.label(*v);
                                ui.end_row();
                            }
                        });
                    });
            }
        }
        if !open || close {
            self.dialog = None;
        }
    }
}

const HELP: &[(&str, &str)] = &[
    (
        "Right mouse (hold)",
        "look around; WASD move, Q/E down/up, Shift faster",
    ),
    ("Mouse wheel", "fly speed"),
    ("Left click", "select (in the view or the hierarchy)"),
    (
        "Ctrl+click / Shift+click",
        "add to / remove from the selection; Shift+click in the hierarchy selects a range",
    ),
    (
        "Left drag in the view",
        "box select (Shift or Ctrl adds to the selection)",
    ),
    ("Ctrl+A", "select everything"),
    (
        "Ctrl+C / Ctrl+X / Ctrl+V",
        "copy / cut / paste entities (scene JSON: works between scenes and editors)",
    ),
    (
        "W / E / R",
        "gizmo: move / rotate / scale (also in the toolbar)",
    ),
    (
        "X",
        "gizmo space: world axes or the entity's own (local) axes",
    ),
    (
        "Drag a handle",
        "arrow: move along it; ring: rotate about its axis; cube: scale along it; center \
         square: scale uniformly",
    ),
    (
        "Ctrl while dragging",
        "snap (steps in View > Snapping: 0.5 m, 15°, 0.1 by default)",
    ),
    ("Esc while dragging", "cancel the drag (no undo entry)"),
    ("F / double-click", "focus the selection"),
    ("F2", "rename the selection (several: base, base_2, ...)"),
    ("Ctrl+D / Del", "duplicate / delete the selection"),
    (
        "Ctrl+Z / Ctrl+Y",
        "undo / redo (also undoes MCP edits: one shared history)",
    ),
    ("Ctrl+S / Ctrl+O", "save / open a scene file"),
    ("Ctrl+P", "play / stop (play edits are discarded on stop)"),
    ("Esc (play)", "release the mouse"),
    (
        "Game keys (play)",
        "the key bindings of the game client (its menu: Settings > Key bindings)",
    ),
];

/// Where "spawn at camera" puts a new entity: on the ground (y = 0) where the view
/// direction meets it, if that is within 30 m, resting on its bottom; otherwise 5 m in
/// front of the camera.
#[must_use]
pub fn spawn_position(cam: &FlyCamera, bounds: Option<&lg_engine::Aabb>) -> Vec3 {
    let fwd = cam.forward();
    let bottom = bounds.map_or(0.0, |b| b.min.y);
    if fwd.y < -0.05 {
        let t = -cam.position.y / fwd.y;
        if (0.0..30.0).contains(&t) {
            let p = cam.position + fwd * t;
            return Vec3::new(p.x, -bottom, p.z);
        }
    }
    cam.position + fwd * 5.0
}

fn vec2(v: egui::Vec2) -> Vec2 {
    Vec2::new(v.x, v.y)
}

fn vec2_from(p: Pos2) -> Vec2 {
    Vec2::new(p.x, p.y)
}

/// The 12 edges of a world box, projected (and near-clipped) onto the viewport.
fn draw_box(
    painter: &egui::Painter,
    view: &ViewCamera,
    b: &lg_engine::Aabb,
    stroke: Stroke,
    to_screen: impl Fn(Vec2) -> Pos2,
) {
    let corner = |i: u32| {
        Vec3::new(
            if i & 1 == 0 { b.min.x } else { b.max.x },
            if i & 2 == 0 { b.min.y } else { b.max.y },
            if i & 4 == 0 { b.min.z } else { b.max.z },
        )
    };
    // Edges connect corners that differ in exactly one bit.
    for i in 0..8u32 {
        for bit in [1, 2, 4] {
            if i & bit == 0
                && let Some((a, c)) = view.project_segment(corner(i), corner(i | bit))
            {
                painter.line_segment([to_screen(a), to_screen(c)], stroke);
            }
        }
    }
}

/// Project-relative `.glb`/`.gltf` files under the `allowed` folders of `root` (a few
/// levels deep, sorted), for the Assets tab's import picker.
pub fn find_gltf_files(root: &std::path::Path, allowed: &[String]) -> Vec<String> {
    fn walk(dir: &std::path::Path, root: &std::path::Path, depth: u32, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if depth < 5 {
                    walk(&path, root, depth + 1, out);
                }
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("glb") || e.eq_ignore_ascii_case("gltf"))
                && let Ok(rel) = path.strip_prefix(root)
            {
                // Forward slashes on every OS: the same string works in scene files.
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    for folder in allowed {
        walk(&root.join(folder), root, 0, &mut out);
    }
    out.sort();
    out
}

/// View > denoiser toggle, debug views and anti-aliasing: the `RenderSettings` resource
/// (see `docs/learn/14-denoising.md` and `15-anti-aliasing-and-upscaling.md`). A viewer
/// setting, not an edit of the level: set directly (no undo), in the active world (the
/// play copy while playing) *and* the edit world, so it survives Stop. Tools change the
/// same resource with `set_resource`.
fn render_settings_menu(ui: &mut egui::Ui, doc: &mut Doc) {
    let current = doc
        .world()
        .resource::<RenderSettings>()
        .copied()
        .unwrap_or_default();
    let mut s = current;
    let mut reference = s.render_mode == RenderMode::Reference;
    if ui
        .checkbox(&mut reference, "Reference path tracer")
        .on_hover_text(
            "Ground truth at this camera: a progressive path tracer (same scene, \
             materials, lights, exposure). Converges while nothing moves; any change \
             restarts it. Compare with the real-time image (docs/learn/27)",
        )
        .changed()
    {
        s.render_mode = if reference {
            RenderMode::Reference
        } else {
            RenderMode::RealTime
        };
    }
    ui.menu_button("Reference settings", |ui| reference_menu(ui, &mut s));
    ui.checkbox(&mut s.denoiser, "Denoiser")
        .on_hover_text("Filter the ray traced lighting (soft shadows) over time and space");
    ui.menu_button("Debug view", |ui| {
        for view in DebugView::ALL {
            ui.radio_value(&mut s.debug_view, view, view.label());
        }
    });
    ui.menu_button("Anti-aliasing", |ui| anti_aliasing_menu(ui, &mut s));
    ui.menu_button("Global illumination", |ui| gi_menu(ui, &mut s));
    if s != current {
        doc.edit_world_mut().insert_resource(s);
        let (world, _, _) = doc.split();
        world.insert_resource(s);
    }
}

/// View > Reference settings (docs/learn/27): bounces, sample cap, and the "diffuse
/// indirect only" view shared with the real-time GI irradiance debug view.
fn reference_menu(ui: &mut egui::Ui, s: &mut RenderSettings) {
    ui.add(egui::Slider::new(&mut s.reference_max_depth, 1..=64).text("Max bounces"))
        .on_hover_text("1 = direct light only; Russian roulette ends most paths earlier");
    ui.add(
        egui::Slider::new(&mut s.reference_max_samples, 0..=65536)
            .logarithmic(true)
            .text("Sample cap (0 = none)"),
    )
    .on_hover_text("Stop path tracing after this many samples per pixel");
    let mut gi_only = s.debug_view == DebugView::GiIrradiance;
    if ui
        .checkbox(&mut gi_only, "Diffuse indirect only")
        .on_hover_text(
            "GI alone, as white surfaces: the path traced diffuse indirect light in \
             reference mode, the DDGI probes (Debug view > GI irradiance) in real time",
        )
        .changed()
    {
        s.debug_view = if gi_only {
            DebugView::GiIrradiance
        } else {
            DebugView::Final
        };
    }
}

/// View > Global illumination (docs/learn/20): DDGI on/off, rays per probe, probe
/// display. The volume itself is an entity (Create > GI Volume; without one the level
/// gets an automatic volume around everything).
fn gi_menu(ui: &mut egui::Ui, s: &mut RenderSettings) {
    for mode in GiMode::ALL {
        ui.radio_value(&mut s.gi, mode, mode.label());
    }
    ui.separator();
    ui.add_enabled(
        s.gi == GiMode::Ddgi,
        egui::Slider::new(&mut s.gi_rays_per_probe, 16..=256).text("Rays per probe"),
    )
    .on_hover_text(
        "Rays each probe traces per update (the volume's own value may be lower). More = \
         less flicker in the bounce light, more GPU time",
    );
    ui.add_enabled(
        s.gi == GiMode::Ddgi,
        egui::Checkbox::new(&mut s.gi_probes, "Show probes"),
    )
    .on_hover_text("Draw every probe as a small sphere showing the light it stores");
    ui.label(egui::RichText::new("Debug view > GI irradiance shows the bounce light alone").weak());
}

/// View > Anti-aliasing: presets, mode, render scale, sharpening.
fn anti_aliasing_menu(ui: &mut egui::Ui, s: &mut RenderSettings) {
    ui.label(egui::RichText::new("Preset").weak());
    let current = s.preset();
    for p in QualityPreset::ALL {
        if ui.radio(current == Some(p), p.label()).clicked() {
            s.apply_preset(p);
        }
    }
    ui.separator();
    ui.label(egui::RichText::new("Mode").weak());
    for aa in AntiAliasing::ALL {
        ui.radio_value(&mut s.aa, aa, aa.label());
    }
    ui.separator();
    // Not anti-aliasing, but the same "how the frame is rendered" family (docs/learn/18).
    ui.label(egui::RichText::new("Primary visibility").weak())
        .on_hover_text(
            "How each pixel's visible surface is found: a primary ray, or the hybrid \
             renderer's raster pass (shadows stay ray traced). Same image, different cost.",
        );
    for p in PrimaryVisibility::ALL {
        ui.radio_value(&mut s.primary, p, p.label());
    }
    ui.separator();
    // Ray traced reflections (docs/learn/19).
    ui.checkbox(&mut s.reflections, "Ray traced reflections")
        .on_hover_text(
            "Smooth surfaces trace one reflection ray per pixel: metals and glossy floors \
             reflect the level instead of only the sky",
        );
    ui.add_enabled(
        s.reflections,
        egui::Slider::new(&mut s.reflection_cutoff, 0.05..=1.0)
            .text("Reflection roughness cutoff")
            .fixed_decimals(2),
    )
    .on_hover_text("Surfaces rougher than this keep the cheap sky-only reflection");
    ui.add_enabled(
        s.reflections,
        egui::Slider::new(&mut s.reflection_reuse, 0..=16).text("Reflection ray reuse"),
    )
    .on_hover_text(
        "Each pixel also uses this many neighbors' reflection rays (weighted by its own \
         BRDF): much less grain on mid-rough metals, also while moving. 0 = off",
    );
    ui.add_enabled(
        s.reflections,
        egui::Slider::new(&mut s.reflection_bias, 0.0..=0.95)
            .text("Reflection sample bias")
            .fixed_decimals(2),
    )
    .on_hover_text(
        "Pulls reflection rays toward the mirror direction: much less grain and boiling \
         on mid-rough metals, slightly sharper reflections. 0 = the exact lobe",
    );
    ui.add_enabled(
        s.reflections,
        egui::Checkbox::new(&mut s.reflected_highlights, "Highlights inside reflections"),
    )
    .on_hover_text(
        "Lamps also shine on the metal seen in a reflection. Closer to the reference, but \
         noisy: such a highlight is tiny and very bright, so only few rays find it",
    );
    ui.separator();
    ui.add(
        egui::Slider::new(&mut s.render_scale, 0.5..=1.0)
            .text("Render scale")
            .fixed_decimals(2),
    )
    .on_hover_text(
        "Fraction of the viewport (per side) that is ray traced; TAA upscales (TAAU), \
         the other modes use a bicubic filter",
    );
    ui.add(
        egui::Slider::new(&mut s.sharpen, 0.0..=1.0)
            .text("Sharpen (CAS)")
            .fixed_decimals(2),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_position_on_the_ground_in_front() {
        let cam = FlyCamera::default(); // above the ground, looking down 28 degrees
        let b = lg_engine::Aabb::new(Vec3::new(-0.5, -0.5, -0.5), Vec3::splat(0.5));
        let p = spawn_position(&cam, Some(&b));
        assert!((p.y - 0.5).abs() < 1e-5, "rests on the ground: {p}");
        assert!(p.z < cam.position.z, "in front of the camera");
        let level = FlyCamera {
            pitch: 0.0,
            ..FlyCamera::default()
        };
        let p = spawn_position(&level, None);
        assert!((p - (level.position + Vec3::NEG_Z * 5.0)).length() < 1e-4);
    }
}
