//! The asset browser (bottom tab "Assets"): every file a game is made of, from the asset
//! roots, by folder, with search, a type filter and texture thumbnails.
//!
//! - **Roots**: the game's folder first, then the engine's (`lg_core::paths`; for the
//!   arena both are the repository root, so it is listed once). In each root we list
//!   the folders tools may use (`ScenePaths::allowed`: `assets/`, `scenes/`,
//!   `prefabs/`) plus the game's data files (`weapons.json`, `mode.json` at the root,
//!   or in `games/<name>/`).
//! - **Kinds** come from the file name ([`classify`]): glTF meshes, textures, sounds,
//!   scenes, prefabs, data (weapons / mode JSON).
//! - **Index, not live listing**: the folders are walked once into an [`AssetIndex`] and
//!   searched in memory every frame (cheap: a few hundred entries). The editor re-scans
//!   when hot reload reports a change on disk, or on "Refresh".
//! - **Thumbnails**: textures are decoded once (at most a few per frame, so a folder of
//!   big PNGs does not freeze the editor), shrunk to 64 px and uploaded as small egui
//!   textures, cached by path ([`Thumbnails`]). Meshes get an icon instead of a rendered preview: rendering a
//!   preview would need an offscreen ray-traced pass per mesh in `lg_render`; an icon and
//!   the mesh's size tell enough to pick one, at no cost.
//!
//! Actions: double-click a scene opens it, a prefab opens it in isolation, a sound plays
//! it, a glTF file imports its meshes. Drag a loaded mesh (section "Loaded meshes") into
//! the view to place it with a fitting `BoxCollider`; drag a prefab to place an instance.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// What a file is, by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AssetKind {
    Mesh,
    Texture,
    Sound,
    Scene,
    Prefab,
    /// Game data: weapons / game mode JSON.
    Data,
}

impl AssetKind {
    pub const ALL: [Self; 6] = [
        Self::Mesh,
        Self::Texture,
        Self::Sound,
        Self::Scene,
        Self::Prefab,
        Self::Data,
    ];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Mesh => "Meshes",
            Self::Texture => "Textures",
            Self::Sound => "Sounds",
            Self::Scene => "Scenes",
            Self::Prefab => "Prefabs",
            Self::Data => "Data",
        }
    }

    /// A small text icon (egui's default font has these glyphs).
    #[must_use]
    pub fn icon(self) -> &'static str {
        match self {
            Self::Mesh => "⬛",
            Self::Texture => "🖼",
            Self::Sound => "🔊",
            Self::Scene => "🗺",
            Self::Prefab => "📦",
            Self::Data => "⚙",
        }
    }
}

/// The kind of file `path` is, `None` for files the browser does not show.
#[must_use]
pub fn classify(path: &str) -> Option<AssetKind> {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    if name.ends_with(lg_command::prefab::PREFAB_SUFFIX) {
        return Some(AssetKind::Prefab);
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e)?;
    Some(match ext {
        "glb" | "gltf" => AssetKind::Mesh,
        "png" | "jpg" | "jpeg" | "ktx2" => AssetKind::Texture,
        "wav" | "ogg" | "mp3" | "flac" => AssetKind::Sound,
        "json" if name.starts_with("weapons") || name.starts_with("mode") => AssetKind::Data,
        "json" => AssetKind::Scene,
        _ => return None,
    })
}

/// One file of the index.
#[derive(Debug, Clone, PartialEq)]
pub struct AssetEntry {
    /// Relative to its root, `/` separated (the path tools and scene files use).
    pub path: String,
    pub kind: AssetKind,
    /// Index into [`AssetIndex::roots`].
    pub root: usize,
    pub size_bytes: u64,
}

impl AssetEntry {
    /// The folder part of the path (`""` at the root).
    #[must_use]
    pub fn folder(&self) -> &str {
        self.path.rsplit_once('/').map_or("", |(f, _)| f)
    }

    #[must_use]
    pub fn file_name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

/// All assets under the roots, sorted by path.
#[derive(Debug, Clone, Default)]
pub struct AssetIndex {
    /// (label, folder): "game", "engine".
    pub roots: Vec<(String, PathBuf)>,
    pub entries: Vec<AssetEntry>,
}

/// How deep folders are walked (guards against link loops).
const MAX_DEPTH: u32 = 8;

impl AssetIndex {
    /// Walk `roots` (label, folder; duplicates by canonical path are skipped): their
    /// `folders` recursively, plus data files at the root and in `games/*/`.
    #[must_use]
    pub fn scan(roots: &[(String, PathBuf)], folders: &[String]) -> Self {
        let mut index = AssetIndex::default();
        let mut seen: Vec<PathBuf> = Vec::new();
        for (label, root) in roots {
            let canonical = root.canonicalize().unwrap_or_else(|_| root.clone());
            if seen.contains(&canonical) {
                continue;
            }
            seen.push(canonical);
            let r = index.roots.len();
            index.roots.push((label.clone(), root.clone()));
            for folder in folders {
                walk(root, &root.join(folder), 0, r, &mut index.entries);
            }
            // Data files: next to the game (template projects) or in games/<name>/ (the
            // engine repository's arena).
            let mut data_dirs = vec![root.clone()];
            if let Ok(games) = std::fs::read_dir(root.join("games")) {
                data_dirs.extend(games.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
            }
            for dir in data_dirs {
                let Ok(files) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for f in files.flatten() {
                    let p = f.path();
                    if p.is_file()
                        && let Some(rel) = relative(root, &p)
                        && classify(&rel) == Some(AssetKind::Data)
                    {
                        index.entries.push(AssetEntry {
                            size_bytes: f.metadata().map_or(0, |m| m.len()),
                            path: rel,
                            kind: AssetKind::Data,
                            root: r,
                        });
                    }
                }
            }
        }
        index
            .entries
            .sort_by(|a, b| (a.root, &a.path).cmp(&(b.root, &b.path)));
        index
            .entries
            .dedup_by(|a, b| a.root == b.root && a.path == b.path);
        index
    }

    /// Entries matching `query` (case-insensitive substring of the path), of kind
    /// `kind` (all if `None`), inside `folder` (with its subfolders; all if `None`).
    #[must_use]
    pub fn filter(
        &self,
        query: &str,
        kind: Option<AssetKind>,
        folder: Option<(usize, &str)>,
    ) -> Vec<&AssetEntry> {
        let q = query.trim().to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|e| kind.is_none_or(|k| e.kind == k))
            .filter(|e| q.is_empty() || e.path.to_ascii_lowercase().contains(&q))
            .filter(|e| {
                folder.is_none_or(|(root, f)| {
                    e.root == root
                        && (f.is_empty() || e.path.starts_with(&format!("{f}/")) || e.path == f)
                })
            })
            .collect()
    }

    /// Every folder that holds an entry (and their parents), per root, sorted: the
    /// folder tree.
    #[must_use]
    pub fn folders(&self) -> Vec<(usize, String)> {
        let mut out: Vec<(usize, String)> = Vec::new();
        for e in &self.entries {
            let mut f = e.folder();
            while !f.is_empty() {
                out.push((e.root, f.to_owned()));
                f = f.rsplit_once('/').map_or("", |(p, _)| p);
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Absolute path of an entry.
    #[must_use]
    pub fn absolute(&self, e: &AssetEntry) -> PathBuf {
        self.roots[e.root].1.join(&e.path)
    }

    /// How many entries of each kind (for the filter buttons).
    #[must_use]
    pub fn counts(&self) -> HashMap<AssetKind, usize> {
        let mut m = HashMap::new();
        for e in &self.entries {
            *m.entry(e.kind).or_insert(0) += 1;
        }
        m
    }
}

fn relative(root: &Path, p: &Path) -> Option<String> {
    p.strip_prefix(root)
        .ok()
        .map(|r| r.to_string_lossy().replace('\\', "/"))
}

fn walk(root: &Path, dir: &Path, depth: u32, r: usize, out: &mut Vec<AssetEntry>) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let hidden = entry.file_name().to_string_lossy().starts_with('.');
        if hidden {
            continue;
        }
        if p.is_dir() {
            walk(root, &p, depth + 1, r, out);
        } else if let Some(rel) = relative(root, &p)
            && let Some(kind) = classify(&rel)
        {
            out.push(AssetEntry {
                size_bytes: entry.metadata().map_or(0, |m| m.len()),
                path: rel,
                kind,
                root: r,
            });
        }
    }
}

/// Thumbnail edge in pixels.
pub const THUMB_PX: u32 = 64;
/// Textures decoded per frame at most: decoding a 4K PNG takes tens of milliseconds, so
/// a folder of them is spread over frames instead of freezing the editor once.
pub const DECODES_PER_FRAME: usize = 2;

/// Texture thumbnails: decoded once, shrunk, uploaded to egui, kept by absolute path.
#[derive(Default)]
pub struct Thumbnails {
    cache: HashMap<PathBuf, Option<egui::TextureHandle>>,
    decoded_this_frame: usize,
}

impl Thumbnails {
    /// Call once per frame (resets the decode budget).
    pub fn begin_frame(&mut self) {
        self.decoded_this_frame = 0;
    }

    /// Forget everything (files changed on disk).
    pub fn clear(&mut self) {
        self.cache.clear();
    }

    /// The thumbnail of image file `path`: `None` if it cannot be decoded, or is not
    /// decoded yet (the frame's budget is spent; it will be next frame).
    pub fn get(&mut self, ctx: &egui::Context, path: &Path) -> Option<egui::TextureHandle> {
        if let Some(t) = self.cache.get(path) {
            return t.clone();
        }
        if self.decoded_this_frame >= DECODES_PER_FRAME {
            ctx.request_repaint();
            return None;
        }
        self.decoded_this_frame += 1;
        let tex = thumbnail_image(path).map(|img| {
            ctx.load_texture(
                format!("thumb:{}", path.display()),
                img,
                egui::TextureOptions::LINEAR,
            )
        });
        if tex.is_none() {
            log::debug!("no thumbnail for {}", path.display());
        }
        self.cache.insert(path.to_owned(), tex.clone());
        tex
    }
}

/// Decode `path` and shrink it to fit [`THUMB_PX`] (aspect kept).
#[must_use]
pub fn thumbnail_image(path: &Path) -> Option<egui::ColorImage> {
    let img = image::open(path).ok()?;
    let small = img.thumbnail(THUMB_PX, THUMB_PX).to_rgba8();
    let size = [small.width() as usize, small.height() as usize];
    Some(egui::ColorImage::from_rgba_unmultiplied(
        size,
        small.as_raw(),
    ))
}

/// What is dragged out of the asset browser (egui drag-and-drop payload).
#[derive(Debug, Clone, PartialEq)]
pub enum AssetDrag {
    /// A loaded mesh (library name): drop in the view to place it.
    Mesh(String),
    /// A texture file (project-relative): drop on an entity.
    Texture(String),
}

/// What the user asked for in the browser (carried out by `ui.rs`, which has the doc).
#[derive(Debug, Clone, PartialEq)]
pub enum AssetAction {
    OpenScene(String),
    OpenPrefab(String),
    /// Import a glTF file's meshes (needs the renderer: `UiRequests::import_gltf`).
    Import(String),
    /// Spawn a loaded mesh in front of the camera.
    SpawnMesh(String),
    /// Play a sound file (absolute path).
    PlaySound(PathBuf),
    Message(String, bool),
}

/// The browser's state (kept by `EditorUi`).
#[derive(Default)]
pub struct AssetBrowser {
    pub index: Option<AssetIndex>,
    pub query: String,
    pub kind: Option<AssetKind>,
    /// Folder shown (root index, folder); `None` = everything.
    pub folder: Option<(usize, String)>,
    /// Show the renderer's loaded meshes instead of files.
    pub loaded_meshes: bool,
    pub selected: Option<String>,
    pub thumbs: Thumbnails,
    /// Sound preview output, opened on the first preview.
    pub audio: Option<lg_audio::Audio>,
}

impl AssetBrowser {
    /// Files changed on disk (hot reload): scan again next time the tab is drawn.
    pub fn invalidate(&mut self) {
        self.index = None;
        self.thumbs.clear();
    }

    /// Play a sound file once (preview).
    pub fn play_sound(&mut self, path: &Path) -> Result<(), String> {
        let audio = self.audio.get_or_insert_with(lg_audio::Audio::new);
        let sound = audio
            .load(path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        audio.play_2d(sound, 1.0);
        Ok(())
    }

    /// The browser UI. `meshes` = the renderer's loaded meshes with their sizes.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        roots: &[(String, PathBuf)],
        folders: &[String],
        meshes: &[(String, Option<lg_math::Vec3>)],
    ) -> Vec<AssetAction> {
        let mut actions = Vec::new();
        let index = self
            .index
            .get_or_insert_with(|| AssetIndex::scan(roots, folders))
            .clone();
        self.thumbs.begin_frame();
        let counts = index.counts();
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("search…")
                    .desired_width(160.0),
            );
            ui.selectable_value(&mut self.kind, None, "All");
            for k in AssetKind::ALL {
                let n = counts.get(&k).copied().unwrap_or(0);
                ui.selectable_value(&mut self.kind, Some(k), format!("{} {}", k.label(), n));
            }
            if ui
                .button("Refresh")
                .on_hover_text("Scan the folders again")
                .clicked()
            {
                self.invalidate();
            }
        });
        ui.separator();
        egui::Panel::left("asset_folders")
            .resizable(true)
            .default_size(180.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("asset_folder_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.folder_tree(ui, &index));
            });
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("asset_grid_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if self.loaded_meshes {
                        self.mesh_list(ui, meshes, &mut actions);
                    } else {
                        self.file_grid(ui, &index, &mut actions);
                    }
                });
        });
        actions
    }

    fn folder_tree(&mut self, ui: &mut egui::Ui, index: &AssetIndex) {
        if ui
            .selectable_label(self.folder.is_none() && !self.loaded_meshes, "All files")
            .clicked()
        {
            self.folder = None;
            self.loaded_meshes = false;
        }
        if ui
            .selectable_label(self.loaded_meshes, "⬛ Loaded meshes")
            .on_hover_text("Meshes the renderer has (from the level and imported glTF files): drag one into the view")
            .clicked()
        {
            self.loaded_meshes = true;
        }
        ui.separator();
        let folders = index.folders();
        for (r, (label, _)) in index.roots.iter().enumerate() {
            ui.label(egui::RichText::new(format!("{label} root")).weak().small());
            for (root, f) in folders.iter().filter(|(root, _)| *root == r) {
                let depth = f.matches('/').count();
                let name = f.rsplit('/').next().unwrap_or(f);
                let sel = !self.loaded_meshes
                    && self
                        .folder
                        .as_ref()
                        .is_some_and(|(fr, ff)| fr == root && ff == f);
                ui.horizontal(|ui| {
                    ui.add_space(depth as f32 * 12.0);
                    if ui.selectable_label(sel, format!("📁 {name}")).clicked() {
                        self.folder = Some((*root, f.clone()));
                        self.loaded_meshes = false;
                    }
                });
            }
        }
    }

    fn file_grid(&mut self, ui: &mut egui::Ui, index: &AssetIndex, actions: &mut Vec<AssetAction>) {
        let folder = self.folder.as_ref().map(|(r, f)| (*r, f.as_str()));
        let shown = index.filter(&self.query, self.kind, folder);
        if shown.is_empty() {
            ui.label(egui::RichText::new("No matching files.").weak());
            return;
        }
        let tile = egui::vec2(96.0, 96.0);
        // Rows of as many tiles as fit (computed, not `horizontal_wrapped`: drag sources
        // draw into child UIs, which do not wrap).
        let gap = 6.0;
        let per_row = ((ui.available_width() + gap) / (tile.x + gap))
            .floor()
            .max(1.0) as usize;
        for row in shown.chunks(per_row) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(gap, gap);
                for &e in row {
                    let abs = index.absolute(e);
                    let selected = self.selected.as_deref() == Some(e.path.as_str());
                    let thumb = (e.kind == AssetKind::Texture)
                        .then(|| self.thumbs.get(ui.ctx(), &abs))
                        .flatten();
                    let id = egui::Id::new(("asset", e.root, &e.path));
                    let draw = |ui: &mut egui::Ui| {
                        let (rect, r) = ui.allocate_exact_size(tile, egui::Sense::click());
                        let visuals = ui.style().interact_selectable(&r, selected);
                        ui.painter().rect_filled(rect, 4.0, visuals.bg_fill);
                        let icon_rect = egui::Rect::from_center_size(
                            rect.center_top() + egui::vec2(0.0, 36.0),
                            egui::vec2(56.0, 56.0),
                        );
                        match &thumb {
                            Some(t) => {
                                let size = t.size_vec2();
                                let scale = (56.0 / size.x.max(size.y)).min(1.0);
                                let r =
                                    egui::Rect::from_center_size(icon_rect.center(), size * scale);
                                ui.painter().image(
                                    t.id(),
                                    r,
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    egui::Color32::WHITE,
                                );
                            }
                            None => {
                                ui.painter().text(
                                    icon_rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    e.kind.icon(),
                                    egui::FontId::proportional(30.0),
                                    visuals.text_color(),
                                );
                            }
                        }
                        let name = e.file_name();
                        let short: String = if name.chars().count() > 14 {
                            name.chars().take(13).collect::<String>() + "…"
                        } else {
                            name.to_owned()
                        };
                        ui.painter().text(
                            rect.center_bottom() - egui::vec2(0.0, 10.0),
                            egui::Align2::CENTER_CENTER,
                            short,
                            egui::FontId::proportional(11.0),
                            visuals.text_color(),
                        );
                        r
                    };
                    // Textures and prefabs can be dragged (onto an entity / into the view).
                    let r = match e.kind {
                        AssetKind::Texture => {
                            ui.dnd_drag_source(id, AssetDrag::Texture(e.path.clone()), draw)
                                .inner
                        }
                        AssetKind::Prefab => ui.dnd_drag_source(id, e.path.clone(), draw).inner,
                        _ => draw(ui),
                    };
                    let r = r.on_hover_text(format!(
                        "{} ({}, {})\n{}",
                        e.path,
                        index.roots[e.root].0,
                        human_size(e.size_bytes),
                        hint(e.kind)
                    ));
                    if r.clicked() {
                        self.selected = Some(e.path.clone());
                    }
                    if r.double_clicked() {
                        actions.push(match e.kind {
                            AssetKind::Scene => AssetAction::OpenScene(e.path.clone()),
                            AssetKind::Prefab => AssetAction::OpenPrefab(e.path.clone()),
                            AssetKind::Mesh => AssetAction::Import(e.path.clone()),
                            AssetKind::Sound => AssetAction::PlaySound(abs.clone()),
                            AssetKind::Texture | AssetKind::Data => {
                                AssetAction::Message(format!("{}: {}", e.path, hint(e.kind)), false)
                            }
                        });
                    }
                }
            });
        }
    }

    fn mesh_list(
        &mut self,
        ui: &mut egui::Ui,
        meshes: &[(String, Option<lg_math::Vec3>)],
        actions: &mut Vec<AssetAction>,
    ) {
        let q = self.query.trim().to_ascii_lowercase();
        for (name, size) in meshes {
            if !q.is_empty() && !name.to_ascii_lowercase().contains(&q) {
                continue;
            }
            let text = match size {
                Some(s) => format!("⬛ {name}   {:.2} x {:.2} x {:.2} m", s.x, s.y, s.z),
                None => format!("⬛ {name}"),
            };
            let id = egui::Id::new(("mesh_drag", name));
            let selected = self.selected.as_deref() == Some(name.as_str());
            let r = ui
                .dnd_drag_source(id, AssetDrag::Mesh(name.clone()), |ui| {
                    ui.selectable_label(selected, &text)
                })
                .inner
                .on_hover_text(
                    "Drag into the view to place it, double-click: in front of the camera",
                );
            if r.clicked() {
                self.selected = Some(name.clone());
            }
            if r.double_clicked() {
                actions.push(AssetAction::SpawnMesh(name.clone()));
            }
        }
    }
}

/// What double-click / drag does, per kind (tooltips).
fn hint(kind: AssetKind) -> &'static str {
    match kind {
        AssetKind::Mesh => "double-click: import its meshes (then see Loaded meshes)",
        AssetKind::Texture => {
            "drag onto an entity: no per-entity texture slot yet (MaterialOverride has \
             colors only); textures come with glTF materials"
        }
        AssetKind::Sound => "double-click: play",
        AssetKind::Scene => "double-click: open",
        AssetKind::Prefab => "double-click: edit in isolation; drag into the view: place",
        AssetKind::Data => "game data (weapons / mode): edit the file, hot reload applies it",
    }
}

fn human_size(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / f64::from(1 << 20)),
        b if b >= 1 << 10 => format!("{:.1} KB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_classified_by_name() {
        assert_eq!(classify("assets/levels/a.glb"), Some(AssetKind::Mesh));
        assert_eq!(classify("assets/x/Model.GLTF"), Some(AssetKind::Mesh));
        assert_eq!(classify("assets/t/brick.png"), Some(AssetKind::Texture));
        assert_eq!(classify("assets/sounds/jump.wav"), Some(AssetKind::Sound));
        assert_eq!(
            classify("prefabs/pillar.prefab.json"),
            Some(AssetKind::Prefab)
        );
        assert_eq!(classify("scenes/arena_demo.json"), Some(AssetKind::Scene));
        assert_eq!(classify("games/arena/weapons.json"), Some(AssetKind::Data));
        assert_eq!(classify("mode.json"), Some(AssetKind::Data));
        assert_eq!(classify("assets/LICENSES.md"), None);
        assert_eq!(classify("no_extension"), None);
    }

    /// A small fake project: scan, then search / filter / folder tree.
    #[test]
    fn scan_and_filter_a_project() {
        let root = std::env::temp_dir().join(format!("lg_editor_assets_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (f, body) in [
            ("assets/levels/test.glb", "x"),
            ("assets/textures/brick.png", "x"),
            ("assets/textures/stone/rough.png", "x"),
            ("assets/sounds/jump.wav", "x"),
            ("assets/notes.txt", "x"),
            ("assets/.hidden/secret.png", "x"),
            ("scenes/main.json", "{}"),
            ("prefabs/pillar.prefab.json", "{}"),
            ("weapons.json", "{}"),
            ("games/arena/mode.json", "{}"),
            ("src/main.rs", "x"),
        ] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        let folders: Vec<String> = ["assets", "scenes", "prefabs"].map(String::from).to_vec();
        // The same folder twice (game root = engine root): listed once.
        let roots = vec![
            ("game".to_owned(), root.clone()),
            ("engine".to_owned(), root.clone()),
        ];
        let index = AssetIndex::scan(&roots, &folders);
        assert_eq!(index.roots.len(), 1);
        let paths: Vec<&str> = index.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "assets/levels/test.glb",
                "assets/sounds/jump.wav",
                "assets/textures/brick.png",
                "assets/textures/stone/rough.png",
                "games/arena/mode.json",
                "prefabs/pillar.prefab.json",
                "scenes/main.json",
                "weapons.json",
            ],
            "no hidden folders, no unknown files, no source code"
        );
        let names = |v: Vec<&AssetEntry>| {
            v.iter()
                .map(|e| e.file_name().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(index.filter("BRI", None, None)), ["brick.png"]);
        assert_eq!(
            names(index.filter("", Some(AssetKind::Texture), None)),
            ["brick.png", "rough.png"]
        );
        assert_eq!(
            names(index.filter("", None, Some((0, "assets/textures")))),
            ["brick.png", "rough.png"],
            "a folder includes its subfolders"
        );
        assert_eq!(
            names(index.filter("", Some(AssetKind::Data), None)).len(),
            2
        );
        assert!(
            index
                .folders()
                .contains(&(0, "assets/textures/stone".to_owned()))
        );
        assert_eq!(index.counts()[&AssetKind::Texture], 2);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn thumbnails_are_small() {
        let dir = std::env::temp_dir().join(format!("lg_editor_thumb_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("big.png");
        image::RgbaImage::from_pixel(256, 128, image::Rgba([200, 10, 10, 255]))
            .save(&p)
            .unwrap();
        let t = thumbnail_image(&p).unwrap();
        assert_eq!(t.size, [64, 32], "fits 64 px, aspect kept");
        assert!(thumbnail_image(&dir.join("missing.png")).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
