//! The pause / settings menu (Escape).
//!
//! Split in three so the logic is testable without a window or a GPU:
//! - [`Menu`] is a small *state machine*: which page is open and which row is selected.
//!   [`Menu::handle`] takes one abstract [`MenuInput`] (Up, Left, Enter, a click at a
//!   pixel, ...) and returns what the client must do ([`MenuAction`]).
//! - [`MenuValues`] is the data the settings page edits (a copy of the graphics options,
//!   volumes, mouse/FOV, the F3 perf overlay mode). The menu changes the copy; the client applies it
//!   (renderer, audio, session) and saves it, so this file never touches the world.
//! - [`layout`] places the panel and rows in screen pixels. Drawing ([`Menu::draw`]) and
//!   mouse hit-testing ([`Menu::row_at`]) both use it, so what you see is what you click.
//!
//! Immediate mode like the HUD (`hud.rs`, `docs/learn/08-overlay-and-hud.md`): the menu
//! is drawn from scratch every frame into the same `Overlay`, on top of the HUD.

use lg_audio::Volumes;
use lg_engine::{AntiAliasing, QualityPreset, RenderSettings};
use lg_math::Vec2;
use lg_render::{Anchor, Color, Overlay, text_size};

use crate::settings::{self, Input, SCALE_STEPS};

/// One menu page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Main,
    Settings,
}

/// The main page's rows, top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainItem {
    Resume,
    Settings,
    Quit,
}

impl MainItem {
    pub const ALL: [Self; 3] = [Self::Resume, Self::Settings, Self::Quit];

    fn label(self) -> &'static str {
        match self {
            Self::Resume => "Resume",
            Self::Settings => "Settings",
            Self::Quit => "Quit",
        }
    }
}

/// The settings page's rows, top to bottom (the last one goes back).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingRow {
    Preset,
    Aa,
    RenderScale,
    Sharpen,
    MasterVolume,
    SfxVolume,
    Sensitivity,
    Fov,
    ShowFps,
    Back,
}

impl SettingRow {
    pub const ALL: [Self; 10] = [
        Self::Preset,
        Self::Aa,
        Self::RenderScale,
        Self::Sharpen,
        Self::MasterVolume,
        Self::SfxVolume,
        Self::Sensitivity,
        Self::Fov,
        Self::ShowFps,
        Self::Back,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Preset => "Quality preset",
            Self::Aa => "Anti-aliasing",
            Self::RenderScale => "Render scale",
            Self::Sharpen => "Sharpen",
            Self::MasterVolume => "Master volume",
            Self::SfxVolume => "SFX volume",
            Self::Sensitivity => "Mouse sensitivity",
            Self::Fov => "FOV (vertical)",
            // Off / FPS / Detailed (`lg_profile::OverlayMode`); was the Show FPS toggle.
            Self::ShowFps => "Perf overlay (F3)",
            Self::Back => "Back",
        }
    }
}

/// Everything the settings page edits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MenuValues {
    /// The world's `RenderSettings` (only preset/AA/scale/sharpen are edited here).
    pub render: RenderSettings,
    pub volumes: Volumes,
    pub input: Input,
    /// The perf overlay (F3): off, the FPS line, or the detailed panel.
    pub perf_overlay: lg_profile::OverlayMode,
}

impl MenuValues {
    /// The value column's text for `row`, e.g. `TAA` or `67%`.
    #[must_use]
    pub fn text(&self, row: SettingRow) -> String {
        let percent = |v: f32| format!("{:.0}%", v * 100.0);
        match row {
            SettingRow::Preset => self
                .render
                .preset()
                .map_or("Custom", QualityPreset::label)
                .to_owned(),
            SettingRow::Aa => self.render.aa.label().to_owned(),
            SettingRow::RenderScale => percent(self.render.render_scale),
            SettingRow::Sharpen if self.render.sharpen <= 0.0 => "Off".to_owned(),
            SettingRow::Sharpen => format!("{:.1}", self.render.sharpen),
            SettingRow::MasterVolume => percent(self.volumes.master),
            SettingRow::SfxVolume => percent(self.volumes.sfx),
            SettingRow::Sensitivity => format!("{:.3}", self.input.sensitivity_deg),
            SettingRow::Fov => format!("{:.0}", self.input.fov_deg),
            SettingRow::ShowFps => self.perf_overlay.label().to_owned(),
            SettingRow::Back => String::new(),
        }
    }

    /// Change `row` one step: `dir` +1 (Right) or -1 (Left). Lists (preset, AA) wrap
    /// around; numbers stop at their ends (clamping: 100% volume + Right stays 100%).
    /// Returns whether anything changed.
    pub fn step(&mut self, row: SettingRow, dir: i32) -> bool {
        let before = *self;
        let up = dir > 0;
        match row {
            SettingRow::Preset => {
                let next = match self.render.preset() {
                    Some(p) if up => settings::next_of(&QualityPreset::ALL, p),
                    Some(p) => settings::prev_of(&QualityPreset::ALL, p),
                    // A custom mix has no neighbours: start from the default preset.
                    None => QualityPreset::DEFAULT,
                };
                self.render.apply_preset(next);
            }
            SettingRow::Aa => {
                self.render.aa = if up {
                    settings::next_of(&AntiAliasing::ALL, self.render.aa)
                } else {
                    settings::prev_of(&AntiAliasing::ALL, self.render.aa)
                };
            }
            SettingRow::RenderScale => {
                self.render.render_scale = scale_step(self.render.render_scale, up);
            }
            SettingRow::Sharpen => {
                self.render.sharpen = add(self.render.sharpen, dir, 0.1, 0.0, 1.0)
            }
            SettingRow::MasterVolume => {
                self.volumes.master = add(self.volumes.master, dir, 0.1, 0.0, 1.0);
            }
            SettingRow::SfxVolume => self.volumes.sfx = add(self.volumes.sfx, dir, 0.1, 0.0, 1.0),
            SettingRow::Sensitivity => {
                self.input.sensitivity_deg = add(
                    self.input.sensitivity_deg,
                    dir,
                    0.002,
                    Input::SENSITIVITY_MIN,
                    Input::SENSITIVITY_MAX,
                );
            }
            SettingRow::Fov => {
                self.input.fov_deg =
                    add(self.input.fov_deg, dir, 5.0, Input::FOV_MIN, Input::FOV_MAX);
            }
            SettingRow::ShowFps => {
                self.perf_overlay = if up {
                    self.perf_overlay.next()
                } else {
                    self.perf_overlay.prev()
                };
            }
            SettingRow::Back => {}
        }
        *self != before
    }
}

/// `v + dir * step`, snapped to whole steps (so 0.1 + 0.1 + 0.1 shows as 0.3, not
/// 0.30000001) and clamped into `lo..=hi`.
fn add(v: f32, dir: i32, step: f32, lo: f32, hi: f32) -> f32 {
    let x = ((v / step).round() + dir.signum() as f32) * step;
    x.clamp(lo, hi)
}

/// The next larger (`up`) or smaller entry of [`SCALE_STEPS`], staying at the ends. A
/// custom scale (from `LIGHTGO_RENDER_SCALE` or a tool) moves to its nearest neighbour.
fn scale_step(current: f32, up: bool) -> f32 {
    const EPS: f32 = 1e-3;
    let mut steps = SCALE_STEPS;
    steps.sort_by(f32::total_cmp);
    if up {
        steps.into_iter().find(|&s| s > current + EPS)
    } else {
        steps.into_iter().rev().find(|&s| s < current - EPS)
    }
    .unwrap_or(current)
}

/// One abstract input event for the menu (keys and mouse are turned into these by the
/// client, so tests can drive the menu without a window).
// `Hover`/`Click` are only built by tests until `lg_platform` reports the cursor position.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MenuInput {
    Up,
    Down,
    Left,
    Right,
    Enter,
    /// Escape: back one page, or close from the main page.
    Back,
    /// The mouse is over this pixel: select the row under it.
    Hover(Vec2),
    /// A left click at this pixel (on the left half of a value: decrease).
    Click(Vec2),
}

/// What the client must do after [`Menu::handle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    None,
    /// The menu closed: capture the mouse again, resume play.
    Resume,
    /// Exit the game (the Quit item: Escape no longer quits on its own).
    Quit,
    /// A value in [`MenuValues`] changed: apply it live and save.
    Changed,
}

/// The menu's state: open or not, which page, which row is highlighted.
#[derive(Debug, Clone, PartialEq)]
pub struct Menu {
    open: bool,
    page: Page,
    selected: usize,
    /// Screen size of the last frame, for mouse hit-testing.
    screen: (u32, u32),
}

impl Default for Menu {
    fn default() -> Self {
        Self {
            open: false,
            page: Page::Main,
            selected: 0,
            screen: (1280, 720),
        }
    }
}

impl Menu {
    /// `LIGHTGO_MENU_OPEN=1` opens the main page at start, `=settings` the settings page
    /// (screenshots and layout work).
    #[must_use]
    pub fn from_env() -> Self {
        let mut menu = Self::default();
        match std::env::var("LIGHTGO_MENU_OPEN").as_deref() {
            Ok("" | "0") | Err(_) => {}
            Ok("settings") => {
                menu.open();
                menu.page = Page::Settings;
            }
            Ok(_) => menu.open(),
        }
        menu
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn page(&self) -> Page {
        self.page
    }

    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// Open on the main page with Resume selected.
    pub fn open(&mut self) {
        self.open = true;
        self.page = Page::Main;
        self.selected = 0;
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    /// Remember the screen size (call every frame before mouse input).
    pub fn set_screen(&mut self, size: (u32, u32)) {
        self.screen = size;
    }

    fn rows(&self) -> usize {
        match self.page {
            Page::Main => MainItem::ALL.len(),
            Page::Settings => SettingRow::ALL.len(),
        }
    }

    /// The row index under pixel `p`, if any.
    #[must_use]
    pub fn row_at(&self, p: Vec2) -> Option<usize> {
        layout(self.page, self.screen)
            .rows
            .iter()
            .position(|&(min, size)| {
                p.x >= min.x && p.y >= min.y && p.x < min.x + size.x && p.y < min.y + size.y
            })
    }

    /// Run one input event; `values` is edited in place on the settings page.
    pub fn handle(&mut self, input: MenuInput, values: &mut MenuValues) -> MenuAction {
        if !self.open {
            return MenuAction::None;
        }
        let n = self.rows();
        match input {
            // Wrap around: Up on the first row selects the last one.
            MenuInput::Up => self.selected = (self.selected + n - 1) % n,
            MenuInput::Down => self.selected = (self.selected + 1) % n,
            MenuInput::Left => return self.adjust(values, -1),
            MenuInput::Right => return self.adjust(values, 1),
            MenuInput::Enter => return self.activate(values),
            MenuInput::Back => return self.back(),
            MenuInput::Hover(p) => {
                if let Some(i) = self.row_at(p) {
                    self.selected = i;
                }
            }
            MenuInput::Click(p) => {
                let Some(i) = self.row_at(p) else {
                    return MenuAction::None;
                };
                self.selected = i;
                if self.page == Page::Settings && SettingRow::ALL[i] != SettingRow::Back {
                    // Left half of the value column = "<", right half = ">".
                    let l = layout(self.page, self.screen);
                    let mid = l.value_x + l.value_w / 2.0;
                    return self.adjust(values, if p.x < mid { -1 } else { 1 });
                }
                return self.activate(values);
            }
        }
        MenuAction::None
    }

    fn adjust(&mut self, values: &mut MenuValues, dir: i32) -> MenuAction {
        if self.page != Page::Settings {
            return MenuAction::None;
        }
        if values.step(SettingRow::ALL[self.selected], dir) {
            MenuAction::Changed
        } else {
            MenuAction::None
        }
    }

    fn activate(&mut self, values: &mut MenuValues) -> MenuAction {
        match self.page {
            Page::Main => match MainItem::ALL[self.selected] {
                MainItem::Resume => {
                    self.close();
                    MenuAction::Resume
                }
                MainItem::Settings => {
                    self.page = Page::Settings;
                    self.selected = 0;
                    MenuAction::None
                }
                MainItem::Quit => MenuAction::Quit,
            },
            Page::Settings => match SettingRow::ALL[self.selected] {
                SettingRow::Back => self.back(),
                // Enter on a value steps it forward (cycles lists and the perf overlay mode).
                _ => self.adjust(values, 1),
            },
        }
    }

    fn back(&mut self) -> MenuAction {
        match self.page {
            Page::Settings => {
                self.page = Page::Main;
                self.selected = 1; // back onto "Settings", where we came from
                MenuAction::None
            }
            Page::Main => {
                self.close();
                MenuAction::Resume
            }
        }
    }

    /// Draw the open menu on top of `o` (nothing when closed).
    pub fn draw(&self, o: &mut Overlay, values: &MenuValues) {
        if !self.open {
            return;
        }
        let size = (o.size().x as u32, o.size().y as u32);
        let l = layout(self.page, size);
        let px = l.ui as f32;
        // Dim the game so the panel reads as "paused" and the text has contrast. The
        // overlay blends in *linear* light (see `Color::to_linear`), where black at alpha
        // 0.45 only darkens by about a quarter on screen; 0.7 looks like "half as bright".
        o.rect(Vec2::ZERO, o.size(), Color::BLACK.with_alpha(0.7));
        // Nearly opaque, for the same reason: at 0.9 the brick texture still shows.
        o.rect(
            l.panel_min,
            l.panel_size,
            Color::rgba(0.07, 0.08, 0.1, 0.97),
        );
        o.rect_outline(l.panel_min, l.panel_size, px, Color::rgb(0.35, 0.4, 0.5));
        let title = match self.page {
            Page::Main => "PAUSED",
            Page::Settings => "SETTINGS",
        };
        let ts = text_size(title, l.ui * 2);
        let title_pos = Vec2::new(
            l.panel_min.x + (l.panel_size.x - ts.x) / 2.0,
            l.panel_min.y + 12.0 * px,
        );
        o.text_shadowed(title_pos, title, l.ui * 2, Color::WHITE);

        let text_h = text_size("A", l.ui).y;
        for (i, &(min, size)) in l.rows.iter().enumerate() {
            let selected = i == self.selected;
            if selected {
                o.rect(min, size, Color::rgba(0.25, 0.45, 0.8, 0.55));
                o.rect(min, Vec2::new(3.0 * px, size.y), Color::rgb(0.5, 0.75, 1.0));
            }
            let y = min.y + (size.y - text_h) / 2.0;
            let color = if selected {
                Color::WHITE
            } else {
                Color::rgb(0.8, 0.82, 0.86)
            };
            match self.page {
                Page::Main => {
                    let label = MainItem::ALL[i].label();
                    let w = text_size(label, l.ui).x;
                    o.text_shadowed(Vec2::new(min.x + (size.x - w) / 2.0, y), label, l.ui, color);
                }
                Page::Settings => {
                    let row = SettingRow::ALL[i];
                    o.text_shadowed(Vec2::new(min.x + 10.0 * px, y), row.label(), l.ui, color);
                    if row != SettingRow::Back {
                        let value = format!("<  {}  >", values.text(row));
                        let w = text_size(&value, l.ui).x;
                        let x = l.value_x + (l.value_w - w) / 2.0;
                        let vc = if selected {
                            Color::rgb(1.0, 0.9, 0.5)
                        } else {
                            color
                        };
                        o.text_shadowed(Vec2::new(x, y), &value, l.ui, vc);
                    }
                }
            }
        }
        let hint = match self.page {
            Page::Main => "Up/Down + Enter   Esc: resume",
            Page::Settings => "Up/Down: row   Left/Right: change   Esc: back",
        };
        let hs = text_size(hint, l.ui);
        let pos = o.anchored(Anchor::Bottom, hs, Vec2::splat(24.0 * px));
        o.text_shadowed(pos, hint, l.ui, Color::rgb(0.7, 0.7, 0.7));
    }
}

/// Where everything goes on a `size` screen, in pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct MenuLayout {
    /// Integer UI scale (same rule as the HUD: crisp bitmap font).
    pub ui: u32,
    pub panel_min: Vec2,
    pub panel_size: Vec2,
    /// Each row's clickable rectangle (min, size).
    pub rows: Vec<(Vec2, Vec2)>,
    /// The value column (settings page): left edge and width.
    pub value_x: f32,
    pub value_w: f32,
}

/// Lay out `page` centered on a `size` (width, height) screen.
#[must_use]
pub fn layout(page: Page, size: (u32, u32)) -> MenuLayout {
    let ui = (size.1 / 540).max(1);
    let px = ui as f32;
    let n = match page {
        Page::Main => MainItem::ALL.len(),
        Page::Settings => SettingRow::ALL.len(),
    };
    let width = match page {
        Page::Main => 200.0,
        Page::Settings => 340.0,
    } * px;
    let row_h = text_size("A", ui).y + 10.0 * px;
    let header = text_size("A", ui * 2).y + 24.0 * px;
    let pad = 8.0 * px;
    let panel_size = Vec2::new(width, header + n as f32 * row_h + pad);
    let screen = Vec2::new(size.0 as f32, size.1 as f32);
    // Whole pixels, so 1-px outlines don't blur across two pixel rows.
    let panel_min = ((screen - panel_size) / 2.0).max(Vec2::ZERO).floor();
    let rows = (0..n)
        .map(|i| {
            (
                Vec2::new(panel_min.x + pad, panel_min.y + header + i as f32 * row_h),
                Vec2::new(width - 2.0 * pad, row_h),
            )
        })
        .collect();
    MenuLayout {
        ui,
        panel_min,
        panel_size,
        rows,
        value_x: panel_min.x + width * 0.5,
        value_w: width * 0.5 - pad,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values() -> MenuValues {
        MenuValues {
            render: RenderSettings::from_preset(QualityPreset::DEFAULT),
            volumes: Volumes::default(),
            input: Input::default(),
            perf_overlay: lg_profile::OverlayMode::Fps,
        }
    }

    fn opened() -> Menu {
        let mut m = Menu::default();
        m.open();
        m
    }

    #[test]
    fn closed_menu_ignores_input() {
        let mut m = Menu::default();
        let mut v = values();
        assert_eq!(m.handle(MenuInput::Enter, &mut v), MenuAction::None);
        assert!(!m.is_open());
    }

    #[test]
    fn main_page_navigation_and_actions() {
        let mut m = opened();
        let mut v = values();
        assert_eq!(m.selected(), 0);
        // Up from the top wraps to Quit.
        m.handle(MenuInput::Up, &mut v);
        assert_eq!(MainItem::ALL[m.selected()], MainItem::Quit);
        assert_eq!(m.handle(MenuInput::Enter, &mut v), MenuAction::Quit);
        m.handle(MenuInput::Down, &mut v); // wraps to Resume
        assert_eq!(m.handle(MenuInput::Enter, &mut v), MenuAction::Resume);
        assert!(!m.is_open());
        // Left/Right do nothing on the main page.
        let mut m = opened();
        assert_eq!(m.handle(MenuInput::Right, &mut v), MenuAction::None);
        assert_eq!(v, values());
    }

    #[test]
    fn escape_goes_back_then_closes_never_quits() {
        let mut m = opened();
        let mut v = values();
        m.handle(MenuInput::Down, &mut v);
        m.handle(MenuInput::Enter, &mut v);
        assert_eq!(m.page(), Page::Settings);
        assert_eq!(m.handle(MenuInput::Back, &mut v), MenuAction::None);
        assert_eq!(m.page(), Page::Main);
        assert_eq!(MainItem::ALL[m.selected()], MainItem::Settings);
        assert_eq!(m.handle(MenuInput::Back, &mut v), MenuAction::Resume);
        assert!(!m.is_open());
        // The Back row on the settings page does the same as Escape.
        let mut m = opened();
        m.handle(MenuInput::Down, &mut v);
        m.handle(MenuInput::Enter, &mut v);
        m.handle(MenuInput::Up, &mut v); // wraps to Back
        assert_eq!(SettingRow::ALL[m.selected()], SettingRow::Back);
        m.handle(MenuInput::Enter, &mut v);
        assert_eq!(m.page(), Page::Main);
    }

    #[test]
    fn values_cycle_and_clamp() {
        let mut v = values();
        // Lists wrap: AA Right from TAA goes to Off, Left from Off to TAA.
        v.render.aa = AntiAliasing::Taa;
        assert!(v.step(SettingRow::Aa, 1));
        assert_eq!(v.render.aa, AntiAliasing::Off);
        assert!(v.step(SettingRow::Aa, -1));
        assert_eq!(v.render.aa, AntiAliasing::Taa);
        // Presets: a custom mix shows "Custom" and steps to the default preset.
        v.render.sharpen = 0.33;
        assert_eq!(v.text(SettingRow::Preset), "Custom");
        assert!(v.step(SettingRow::Preset, 1));
        assert_eq!(v.render.preset(), Some(QualityPreset::DEFAULT));
        assert!(v.step(SettingRow::Preset, 1));
        assert_eq!(v.render.preset(), Some(QualityPreset::Performance));
        assert!(v.step(SettingRow::Preset, -1));
        assert_eq!(v.render.preset(), Some(QualityPreset::DEFAULT));
        // Numbers clamp at their ends and report "no change".
        v.volumes.master = 0.95;
        assert!(v.step(SettingRow::MasterVolume, 1));
        assert_eq!(v.volumes.master, 1.0);
        assert!(!v.step(SettingRow::MasterVolume, 1));
        assert_eq!(v.text(SettingRow::MasterVolume), "100%");
        v.volumes.sfx = 0.0;
        assert!(!v.step(SettingRow::SfxVolume, -1));
        v.render.render_scale = 1.0;
        assert!(!v.step(SettingRow::RenderScale, 1));
        assert!(v.step(SettingRow::RenderScale, -1));
        assert_eq!(v.render.render_scale, 0.83);
        v.render.render_scale = 0.5;
        assert!(!v.step(SettingRow::RenderScale, -1));
        v.input.fov_deg = Input::FOV_MAX;
        assert!(!v.step(SettingRow::Fov, 1));
        assert!(v.step(SettingRow::Fov, -1));
        assert_eq!(v.input.fov_deg, Input::FOV_MAX - 5.0);
        v.input.sensitivity_deg = Input::SENSITIVITY_MIN;
        assert!(!v.step(SettingRow::Sensitivity, -1));
        v.render.sharpen = 0.0;
        assert_eq!(v.text(SettingRow::Sharpen), "Off");
        assert!(v.step(SettingRow::Sharpen, 1));
        assert_eq!(v.text(SettingRow::Sharpen), "0.1");
        // The perf overlay row cycles Off / FPS / Detailed both ways.
        assert_eq!(v.text(SettingRow::ShowFps), "FPS");
        assert!(v.step(SettingRow::ShowFps, 1));
        assert_eq!(v.perf_overlay, lg_profile::OverlayMode::Detailed);
        assert_eq!(v.text(SettingRow::ShowFps), "Detailed");
        assert!(v.step(SettingRow::ShowFps, 1));
        assert_eq!(v.perf_overlay, lg_profile::OverlayMode::Off);
        assert!(v.step(SettingRow::ShowFps, -1));
        assert_eq!(v.perf_overlay, lg_profile::OverlayMode::Detailed);
    }

    #[test]
    fn keyboard_left_right_on_settings_rows() {
        let mut m = opened();
        let mut v = values();
        m.handle(MenuInput::Down, &mut v);
        m.handle(MenuInput::Enter, &mut v);
        // Row 1 is anti-aliasing.
        m.handle(MenuInput::Down, &mut v);
        let before = v.render.aa;
        assert_eq!(m.handle(MenuInput::Right, &mut v), MenuAction::Changed);
        assert_ne!(v.render.aa, before);
        assert_eq!(m.handle(MenuInput::Left, &mut v), MenuAction::Changed);
        assert_eq!(v.render.aa, before);
    }

    #[test]
    fn mouse_hover_and_click_use_the_drawn_layout() {
        let mut m = opened();
        m.set_screen((1920, 1080));
        let mut v = values();
        let l = layout(Page::Main, (1920, 1080));
        let center = |(min, size): (Vec2, Vec2)| min + size / 2.0;
        m.handle(MenuInput::Hover(center(l.rows[2])), &mut v);
        assert_eq!(MainItem::ALL[m.selected()], MainItem::Quit);
        // Outside the panel: selection stays, clicks do nothing.
        m.handle(MenuInput::Hover(Vec2::ZERO), &mut v);
        assert_eq!(m.selected(), 2);
        assert_eq!(
            m.handle(MenuInput::Click(Vec2::ZERO), &mut v),
            MenuAction::None
        );
        // Click Settings, then the left / right half of the FOV value.
        m.handle(MenuInput::Click(center(l.rows[1])), &mut v);
        assert_eq!(m.page(), Page::Settings);
        let l = layout(Page::Settings, (1920, 1080));
        let fov = SettingRow::ALL
            .iter()
            .position(|&r| r == SettingRow::Fov)
            .unwrap();
        let (min, size) = l.rows[fov];
        let y = min.y + size.y / 2.0;
        let start = v.input.fov_deg;
        let right = Vec2::new(l.value_x + l.value_w * 0.9, y);
        assert_eq!(
            m.handle(MenuInput::Click(right), &mut v),
            MenuAction::Changed
        );
        assert_eq!(v.input.fov_deg, start + 5.0);
        let left = Vec2::new(l.value_x + l.value_w * 0.1, y);
        m.handle(MenuInput::Click(left), &mut v);
        m.handle(MenuInput::Click(left), &mut v);
        assert_eq!(v.input.fov_deg, start - 5.0);
    }

    #[test]
    fn layout_fits_small_and_large_screens() {
        for size in [(960, 540), (1280, 720), (1920, 1080), (3840, 2160)] {
            for page in [Page::Main, Page::Settings] {
                let l = layout(page, size);
                let max = l.panel_min + l.panel_size;
                assert!(
                    max.x <= size.0 as f32 && max.y <= size.1 as f32,
                    "{size:?} {page:?}"
                );
                // Rows don't overlap.
                for w in l.rows.windows(2) {
                    assert!(w[0].0.y + w[0].1.y <= w[1].0.y + 0.01);
                }
            }
        }
    }

    #[test]
    fn draws_only_when_open() {
        let mut o = Overlay::new(1280, 720);
        let mut m = Menu::default();
        m.draw(&mut o, &values());
        assert!(o.is_empty());
        m.open();
        m.draw(&mut o, &values());
        assert!(!o.is_empty());
    }
}
