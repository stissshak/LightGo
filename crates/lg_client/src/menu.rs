//! The pause / settings menu (Escape).
//!
//! Split in three so the logic is testable without a window or a GPU:
//! - [`Menu`] is a small *state machine*: which page is open and which row is selected.
//!   [`Menu::handle`] takes one abstract [`MenuInput`] (Up, Left, Enter, a click at a
//!   pixel, ...) and returns what the client must do ([`MenuAction`]).
//! - [`MenuValues`] is the data the settings page edits (a copy of the graphics options,
//!   volumes, mouse/FOV, the F3 perf overlay mode). The menu changes the copy; the client applies it
//!   (renderer, audio, session) and saves it, so this file never touches the world.
//!   Key bindings are part of that copy: the rules (moving a key, refusing one) are in
//!   `lg_engine::bindings`, this file only asks and shows (docs/learn/33).
//! - [`layout`] places the panel, the rows and each value's `<` / `>` arrows and slider
//!   track in screen pixels. Drawing ([`Menu::draw`]) and mouse hit-testing
//!   ([`Menu::hit_at`]) both read the same [`MenuLayout`]: there is exactly one copy of
//!   every rectangle, so what you see is what you click, at every UI scale.
//!
//! Mouse and keyboard share one selection (the highlighted row): moving the mouse over a
//! row selects it, the arrow keys move it from there. A *click* is press + release over the
//! same thing (like any desktop button: press, slide off, release = cancelled); the `<` /
//! `>` arrows act on press; a slider's track is dragged while the button is held; the wheel
//! over a value row steps it. See `docs/learn/08-overlay-and-hud.md`, "The pause menu and
//! the mouse".
//!
//! Immediate mode like the HUD (`hud.rs`, `docs/learn/08-overlay-and-hud.md`): the menu
//! is drawn from scratch every frame into the same `Overlay`, on top of the HUD.

use lg_audio::Volumes;
use lg_engine::bindings::{ACTIONS, ActionDef, pressed_input};
use lg_engine::{AntiAliasing, Bindings, QualityPreset, RenderSettings};
use lg_math::Vec2;
use lg_render::{Anchor, Color, Overlay, text_size};

use crate::settings::{self, Input, SCALE_STEPS};

/// One menu page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Main,
    Settings,
    /// Key bindings, a sub page of the settings.
    Controls,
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
    /// Opens the key bindings page.
    Controls,
    Back,
}

impl SettingRow {
    pub const ALL: [Self; 11] = [
        Self::Preset,
        Self::Aa,
        Self::RenderScale,
        Self::Sharpen,
        Self::MasterVolume,
        Self::SfxVolume,
        Self::Sensitivity,
        Self::Fov,
        Self::ShowFps,
        Self::Controls,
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
            Self::Controls => "Key bindings...",
            Self::Back => "Back",
        }
    }

    /// The number range of a *slider* row (drawn with a track you can drag), `None` for
    /// lists (preset, AA, render scale steps, perf overlay mode) and buttons. One table for
    /// the keyboard steps, the wheel and dragging.
    #[must_use]
    pub fn slider(self) -> Option<Slider> {
        let s = |lo, hi, step| Some(Slider { lo, hi, step });
        match self {
            Self::Sharpen => s(0.0, 1.0, 0.1),
            Self::MasterVolume | Self::SfxVolume => s(0.0, 1.0, 0.1),
            Self::Sensitivity => s(Input::SENSITIVITY_MIN, Input::SENSITIVITY_MAX, 0.002),
            Self::Fov => s(Input::FOV_MIN, Input::FOV_MAX, 5.0),
            Self::Preset
            | Self::Aa
            | Self::RenderScale
            | Self::ShowFps
            | Self::Controls
            | Self::Back => None,
        }
    }

    /// Does this row have a value (arrows, wheel)? Everything except the buttons.
    #[must_use]
    pub fn has_value(self) -> bool {
        !matches!(self, Self::Controls | Self::Back)
    }
}

/// One row of the key bindings page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlRow {
    /// A category heading: cannot be selected.
    Header(&'static str),
    /// The action with this id.
    Action(&'static str),
    ResetAll,
    Back,
}

/// The rows for a table of actions: a heading wherever the category changes.
#[must_use]
pub fn control_rows(actions: &[ActionDef]) -> Vec<ControlRow> {
    let mut rows = Vec::new();
    let mut category = "";
    for a in actions {
        if a.category != category {
            category = a.category;
            rows.push(ControlRow::Header(category));
        }
        rows.push(ControlRow::Action(a.id));
    }
    rows.extend([ControlRow::ResetAll, ControlRow::Back]);
    rows
}

/// A number setting's range: `lo..=hi`, changed in whole `step`s.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slider {
    pub lo: f32,
    pub hi: f32,
    pub step: f32,
}

impl Slider {
    /// The value at fraction `t` (0 = left end of the track, 1 = right end), snapped to
    /// whole steps. The ends are exact, so dragging fully left always reaches `lo` even
    /// when `lo` is not a multiple of `step`.
    #[must_use]
    pub fn at(self, t: f32) -> f32 {
        if t <= 0.0 {
            return self.lo;
        }
        if t >= 1.0 {
            return self.hi;
        }
        let v = self.lo + t * (self.hi - self.lo);
        ((v / self.step).round() * self.step).clamp(self.lo, self.hi)
    }

    /// Where `v` sits on the track, 0..=1 (the filled part of the bar).
    #[must_use]
    pub fn fraction(self, v: f32) -> f32 {
        ((v - self.lo) / (self.hi - self.lo)).clamp(0.0, 1.0)
    }
}

/// Everything the settings pages edit.
#[derive(Debug, Clone, PartialEq)]
pub struct MenuValues {
    /// The world's `RenderSettings` (only preset/AA/scale/sharpen are edited here).
    pub render: RenderSettings,
    pub volumes: Volumes,
    pub input: Input,
    /// The perf overlay (F3): off, the FPS line, or the detailed panel.
    pub perf_overlay: lg_profile::OverlayMode,
    pub bindings: Bindings,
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
            SettingRow::Controls | SettingRow::Back => String::new(),
        }
    }

    /// The number behind a slider row (see [`SettingRow::slider`]).
    fn number_mut(&mut self, row: SettingRow) -> Option<&mut f32> {
        match row {
            SettingRow::Sharpen => Some(&mut self.render.sharpen),
            SettingRow::MasterVolume => Some(&mut self.volumes.master),
            SettingRow::SfxVolume => Some(&mut self.volumes.sfx),
            SettingRow::Sensitivity => Some(&mut self.input.sensitivity_deg),
            SettingRow::Fov => Some(&mut self.input.fov_deg),
            _ => None,
        }
    }

    /// A slider row's position on its track, 0..=1 (`None` for other rows).
    #[must_use]
    pub fn fraction(&self, row: SettingRow) -> Option<f32> {
        let v = match row {
            SettingRow::Sharpen => self.render.sharpen,
            SettingRow::MasterVolume => self.volumes.master,
            SettingRow::SfxVolume => self.volumes.sfx,
            SettingRow::Sensitivity => self.input.sensitivity_deg,
            SettingRow::Fov => self.input.fov_deg,
            _ => return None,
        };
        Some(row.slider()?.fraction(v))
    }

    /// Set a slider row from a track position `t` (0..=1, mouse drag). Returns whether
    /// anything changed; does nothing for rows that are not sliders.
    pub fn set_fraction(&mut self, row: SettingRow, t: f32) -> bool {
        let (Some(slider), Some(v)) = (row.slider(), self.number_mut(row)) else {
            return false;
        };
        let new = slider.at(t);
        let changed = new != *v;
        *v = new;
        changed
    }

    /// Change `row` one step: `dir` +1 (Right) or -1 (Left). Lists (preset, AA) wrap
    /// around; numbers stop at their ends (clamping: 100% volume + Right stays 100%).
    /// Returns whether anything changed.
    pub fn step(&mut self, row: SettingRow, dir: i32) -> bool {
        let before = self.clone();
        let up = dir > 0;
        if let (Some(sl), Some(v)) = (row.slider(), self.number_mut(row)) {
            *v = add(*v, dir, sl.step, sl.lo, sl.hi);
            return *self != before;
        }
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
            SettingRow::ShowFps => {
                self.perf_overlay = if up {
                    self.perf_overlay.next()
                } else {
                    self.perf_overlay.prev()
                };
            }
            // Sliders were handled above.
            _ => {}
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

/// One abstract input event for the menu. The client turns keys and the mouse into these
/// (`Client::menu_frame`, [`mouse_events`]), so tests can drive the menu without a window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MenuInput {
    Up,
    Down,
    Left,
    Right,
    Enter,
    /// Escape: back one page, or close from the main page.
    Back,
    /// Where the cursor is this frame, in physical pixels (`None`: outside the window).
    /// Only a *change* counts: a mouse resting on a row must not steal the selection back
    /// from the arrow keys every frame. While a slider is being dragged it sets the value.
    Hover(Option<Vec2>),
    /// The left button went down at this pixel.
    Press(Vec2),
    /// The left button came up (at the last [`MenuInput::Hover`] / [`MenuInput::Press`]
    /// position).
    Release,
    /// The wheel turned by this many lines (+ = away from the user = increase) with the
    /// cursor at this pixel.
    Scroll(Vec2, f32),
    /// Backspace: the default key for the selected action (key bindings page).
    Reset,
    /// The input (by name, `lg_engine::bindings::INPUTS`) that was pressed while the menu
    /// waits for one ([`Menu::is_capturing`]).
    Captured(&'static str),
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

/// The part of the menu under a pixel ([`Menu::hit_at`]). Each carries its row index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// The row itself (a button, a label, or Back).
    Row(usize),
    /// The `<` arrow of a value: one step down.
    Dec(usize),
    /// The `>` arrow of a value: one step up.
    Inc(usize),
    /// Between the arrows: a slider's track (drag it) or a list's value (click = next).
    Value(usize),
    /// The "reset" button of a key binding.
    Reset(usize),
}

impl Hit {
    #[must_use]
    pub fn row(self) -> usize {
        match self {
            Self::Row(i) | Self::Dec(i) | Self::Inc(i) | Self::Value(i) | Self::Reset(i) => i,
        }
    }
}

/// The menu's state: open or not, which page, which row is highlighted, and the mouse.
#[derive(Debug, Clone, PartialEq)]
pub struct Menu {
    open: bool,
    page: Page,
    /// The highlighted row, shared by keyboard and mouse.
    selected: usize,
    /// Screen size of the last frame, for mouse hit-testing.
    screen: (u32, u32),
    /// The last cursor position the menu saw (`None`: outside the window).
    cursor: Option<Vec2>,
    /// False right after opening: the first position we hear of is only remembered, not
    /// hovered, so the menu always opens with Resume selected wherever the (just
    /// released) cursor happens to sit.
    cursor_known: bool,
    /// What the left button went down on, while it is held. A button row activates when
    /// released over the same row; a slider track is being dragged.
    pressed: Option<Hit>,
    /// Wheel lines not yet turned into whole steps (touchpads scroll in small fractions).
    scroll_rest: f32,
    /// `LIGHTGO_MENU_HOVER=<row>`: a pretend cursor on that row (screenshots of the hover
    /// look; an automated run cannot move the real mouse).
    demo_hover: Option<usize>,
    /// The key bindings page's rows.
    controls: Vec<ControlRow>,
    /// The first row in view: that page scrolls when the window is too low for it.
    first: usize,
    /// "Press a key" for this action. While it is set, input goes nowhere else.
    capture: Option<&'static str>,
    /// What the last key binding change did, or why it was refused.
    message: String,
}

impl Default for Menu {
    fn default() -> Self {
        Self {
            open: false,
            page: Page::Main,
            selected: 0,
            screen: (1280, 720),
            cursor: None,
            cursor_known: false,
            pressed: None,
            scroll_rest: 0.0,
            demo_hover: None,
            controls: control_rows(ACTIONS),
            first: 0,
            capture: None,
            message: String::new(),
        }
    }
}

impl Menu {
    /// `LIGHTGO_MENU_OPEN=1` opens the main page at start, `=settings` the settings page,
    /// `=controls` the key bindings, `=capture` those waiting for a key (screenshots and
    /// layout work).
    #[must_use]
    pub fn from_env() -> Self {
        let mut menu = Self::default();
        match std::env::var("LIGHTGO_MENU_OPEN").as_deref() {
            Ok("" | "0") | Err(_) => {}
            Ok("settings") => {
                menu.open();
                menu.page = Page::Settings;
            }
            Ok(page @ ("controls" | "capture")) => {
                menu.open();
                menu.open_controls();
                if page == "capture" {
                    menu.start_capture();
                }
            }
            Ok(_) => menu.open(),
        }
        if let Some(row) = std::env::var("LIGHTGO_MENU_HOVER")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
        {
            menu.demo_hover = Some(row);
            // Let the pretend cursor's first position hover right away.
            menu.cursor_known = true;
        }
        menu
    }

    /// The pretend cursor of `LIGHTGO_MENU_HOVER`: on the row's `>` arrow if it has one,
    /// else its center (`None` without the variable or past the last row).
    #[must_use]
    pub fn demo_cursor(&self) -> Option<Vec2> {
        let row = *self.layout(self.screen).rows.get(self.demo_hover?)?;
        Some(row.value.map_or(row.rect, |v| v.inc).center())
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
        self.cursor_known = false;
        self.set_page(Page::Main, 0);
    }

    pub fn close(&mut self) {
        self.open = false;
        self.pressed = None;
        self.capture = None;
    }

    /// Is the menu waiting for a key to bind? Then the client must not use this frame's
    /// keys for anything else (F5 would change the anti-aliasing).
    #[must_use]
    pub fn is_capturing(&self) -> bool {
        self.capture.is_some()
    }

    fn set_page(&mut self, page: Page, selected: usize) {
        self.page = page;
        self.selected = selected;
        // A press on the old page means nothing on the new one.
        self.pressed = None;
        self.scroll_rest = 0.0;
        self.first = 0;
        self.capture = None;
        self.message.clear();
    }

    fn open_controls(&mut self) {
        // Row 0 is a heading.
        self.set_page(Page::Controls, 1);
    }

    /// Remember the screen size (call every frame before mouse input).
    pub fn set_screen(&mut self, size: (u32, u32)) {
        if self.screen != size {
            self.screen = size;
            self.scroll_to_selected();
        }
    }

    /// The current page's layout, with the key bindings page scrolled.
    fn layout(&self, size: (u32, u32)) -> MenuLayout {
        match self.page {
            Page::Controls => layout_rows(self.page, size, self.controls.len(), self.first),
            page => layout(page, size),
        }
    }

    /// Scroll as little as possible to bring the selected row into view.
    fn scroll_to_selected(&mut self) {
        let visible = self.layout(self.screen).rows.len();
        // The first action of a category brings its heading along.
        let top = match self.selected.checked_sub(1).map(|i| self.controls.get(i)) {
            Some(Some(ControlRow::Header(_))) => self.selected - 1,
            _ => self.selected,
        };
        self.first = self
            .first
            .max((self.selected + 1).saturating_sub(visible))
            .min(top)
            .min(self.rows() - visible);
    }

    /// Can row `i` be selected? Everything except headings.
    fn selectable(&self, i: usize) -> bool {
        self.page != Page::Controls || !matches!(self.controls[i], ControlRow::Header(_))
    }

    /// The action of key binding row `i`, if it is one.
    fn action_row(&self, i: usize) -> Option<&'static str> {
        match (self.page, self.controls.get(i)) {
            (Page::Controls, Some(&ControlRow::Action(id))) => Some(id),
            _ => None,
        }
    }

    fn rows(&self) -> usize {
        match self.page {
            Page::Main => MainItem::ALL.len(),
            Page::Settings => SettingRow::ALL.len(),
            Page::Controls => self.controls.len(),
        }
    }

    /// The settings row at index `i` with a value (arrows, wheel), if it is one.
    fn value_row(&self, i: usize) -> Option<SettingRow> {
        (self.page == Page::Settings)
            .then(|| SettingRow::ALL[i])
            .filter(|r| r.has_value())
    }

    /// What is under pixel `p` (physical pixels, like the cursor and the overlay), if
    /// anything. Reads the same [`MenuLayout`] that [`Menu::draw`] draws.
    #[must_use]
    pub fn hit_at(&self, p: Vec2) -> Option<Hit> {
        self.layout(self.screen)
            .hit(p)
            .filter(|h| self.selectable(h.row()))
    }

    /// Run one frame of input: which inputs were pressed (by name) and the mouse.
    pub fn frame(
        &mut self,
        is_pressed: impl Fn(&str) -> bool,
        mouse: MouseFrame,
        values: &mut MenuValues,
    ) -> MenuAction {
        let mut result = MenuAction::None;
        for event in frame_events(self.is_capturing(), is_pressed, mouse) {
            let capturing = self.is_capturing();
            match self.handle(event, values) {
                MenuAction::None => {}
                MenuAction::Changed => result = MenuAction::Changed,
                // Leaving the menu ends this frame's menu input.
                done @ (MenuAction::Resume | MenuAction::Quit) => return done,
            }
            if capturing != self.is_capturing() {
                // "Press a key" began or ended: the rest of this frame's events were made
                // for the other state (the key that was just bound must not also move the
                // selection).
                break;
            }
        }
        result
    }

    /// Run one input event; `values` is edited in place on the settings page.
    pub fn handle(&mut self, input: MenuInput, values: &mut MenuValues) -> MenuAction {
        if !self.open {
            return MenuAction::None;
        }
        if let Some(id) = self.capture {
            return self.handle_capture(id, input, values);
        }
        // The note about the last change stays until the player does the next thing.
        if !matches!(input, MenuInput::Hover(_) | MenuInput::Release) {
            self.message.clear();
        }
        let n = self.rows();
        match input {
            // Wrap around: Up on the first row selects the last one.
            MenuInput::Up => self.move_selection(n - 1),
            MenuInput::Down => self.move_selection(1),
            MenuInput::Left => return self.adjust(values, -1),
            MenuInput::Right => return self.adjust(values, 1),
            MenuInput::Enter => return self.activate(values),
            MenuInput::Back => return self.back(),
            MenuInput::Hover(p) => return self.hover(p, values),
            MenuInput::Press(p) => return self.press(p, values),
            MenuInput::Release => return self.release(values),
            MenuInput::Scroll(p, lines) => return self.scroll(p, lines, values),
            MenuInput::Reset => return self.reset_binding(self.selected, values),
            // Only means something while capturing.
            MenuInput::Captured(_) => {}
        }
        MenuAction::None
    }

    /// Move the selection by `step` rows (wrapping), over headings.
    fn move_selection(&mut self, step: usize) {
        let n = self.rows();
        self.selected = (self.selected + step) % n;
        while !self.selectable(self.selected) {
            self.selected = (self.selected + step) % n;
        }
        if self.page == Page::Controls {
            self.scroll_to_selected();
        }
    }

    /// "Press a key" for the selected action.
    fn start_capture(&mut self) {
        self.message.clear();
        self.capture = self.action_row(self.selected);
    }

    /// Input while waiting for a key for action `id`: only the key itself or Escape do
    /// anything.
    fn handle_capture(
        &mut self,
        id: &'static str,
        input: MenuInput,
        values: &mut MenuValues,
    ) -> MenuAction {
        match input {
            MenuInput::Back => {
                self.capture = None;
                self.message.clear();
                MenuAction::None
            }
            MenuInput::Captured(name) => match values.bindings.assign(id, name) {
                Ok(losers) => {
                    self.capture = None;
                    self.message = moved_message(&values.bindings, &losers);
                    MenuAction::Changed
                }
                // Keep waiting: the player still wants to bind something.
                Err(e) => {
                    self.message = format!("{e}: press another key");
                    MenuAction::None
                }
            },
            // Keep track of the cursor, or it would "move" when the capture ends.
            MenuInput::Hover(p) => {
                self.cursor = p;
                self.cursor_known = true;
                MenuAction::None
            }
            _ => MenuAction::None,
        }
    }

    fn reset_binding(&mut self, row: usize, values: &mut MenuValues) -> MenuAction {
        let Some(id) = self
            .action_row(row)
            .filter(|id| values.bindings.is_changed(id))
        else {
            return MenuAction::None;
        };
        let losers = values.bindings.reset(id);
        self.message = moved_message(&values.bindings, &losers);
        MenuAction::Changed
    }

    fn hover(&mut self, p: Option<Vec2>, values: &mut MenuValues) -> MenuAction {
        let first = !self.cursor_known;
        self.cursor_known = true;
        if p == self.cursor || first {
            self.cursor = p;
            return MenuAction::None;
        }
        self.cursor = p;
        let Some(p) = p else {
            return MenuAction::None;
        };
        if let Some(Hit::Value(i)) = self.pressed
            && self.value_row(i).and_then(SettingRow::slider).is_some()
        {
            // Dragging: the slider follows the cursor even off the row (like any
            // slider, only the x position matters once you hold it).
            return self.drag(i, p, values);
        }
        if let Some(hit) = self.hit_at(p) {
            self.selected = hit.row();
        }
        MenuAction::None
    }

    fn press(&mut self, p: Vec2, values: &mut MenuValues) -> MenuAction {
        self.cursor = Some(p);
        self.cursor_known = true;
        let hit = self.hit_at(p);
        self.pressed = hit;
        let Some(hit) = hit else {
            return MenuAction::None;
        };
        self.selected = hit.row();
        match hit {
            // Arrows act at once (and again on every click: fast stepping).
            Hit::Dec(_) => self.adjust(values, -1),
            Hit::Inc(_) => self.adjust(values, 1),
            Hit::Value(i) if self.value_row(i).and_then(SettingRow::slider).is_some() => {
                self.drag(i, p, values)
            }
            // Buttons and list values act on release, over the same thing.
            Hit::Value(_) | Hit::Row(_) | Hit::Reset(_) => MenuAction::None,
        }
    }

    fn release(&mut self, values: &mut MenuValues) -> MenuAction {
        let Some(pressed) = self.pressed.take() else {
            return MenuAction::None;
        };
        // Released over something else (or outside the window): cancelled.
        if self.cursor.and_then(|p| self.hit_at(p)) != Some(pressed) {
            return MenuAction::None;
        }
        self.selected = pressed.row();
        match (pressed, self.value_row(pressed.row())) {
            // A list's value or label: next entry (like Enter). A slider's label only
            // selects the row: a click on "FOV" should not change the FOV.
            (Hit::Row(_) | Hit::Value(_), Some(row)) if row.slider().is_none() => {
                self.adjust(values, 1)
            }
            (Hit::Row(_), None) => self.activate(values),
            (Hit::Reset(i), _) => self.reset_binding(i, values),
            _ => MenuAction::None,
        }
    }

    /// The wheel on the key bindings page moves the list, not a value.
    fn scroll_list(&mut self, p: Vec2, lines: f32) {
        self.scroll_rest += lines;
        let steps = self.scroll_rest.trunc();
        self.scroll_rest -= steps;
        let last = self.controls.len() - self.layout(self.screen).rows.len();
        // Wheel away from the user (+) = up = towards the first row.
        self.first = (self.first as f32 - steps).clamp(0.0, last as f32) as usize;
        // Another row is under the (unmoved) cursor now.
        if let Some(hit) = self.hit_at(p) {
            self.selected = hit.row();
        }
    }

    fn scroll(&mut self, p: Vec2, lines: f32, values: &mut MenuValues) -> MenuAction {
        if self.page == Page::Controls {
            self.scroll_list(p, lines);
            return MenuAction::None;
        }
        let Some(i) = self.hit_at(p).map(Hit::row) else {
            return MenuAction::None;
        };
        if self.value_row(i).is_none() {
            return MenuAction::None;
        }
        if i != self.selected {
            self.selected = i;
            self.scroll_rest = 0.0;
        }
        self.scroll_rest += lines;
        // Whole lines become steps; the fraction waits for more scrolling.
        let steps = self.scroll_rest.trunc();
        self.scroll_rest -= steps;
        let mut result = MenuAction::None;
        for _ in 0..steps.abs() as i32 {
            if self.adjust(values, steps.signum() as i32) == MenuAction::Changed {
                result = MenuAction::Changed;
            }
        }
        result
    }

    fn drag(&mut self, i: usize, p: Vec2, values: &mut MenuValues) -> MenuAction {
        let l = layout(self.page, self.screen);
        let (Some(row), Some(v)) = (self.value_row(i), l.rows[i].value) else {
            return MenuAction::None;
        };
        self.selected = i;
        if values.set_fraction(row, v.track_fraction(p.x)) {
            MenuAction::Changed
        } else {
            MenuAction::None
        }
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
                    self.set_page(Page::Settings, 0);
                    MenuAction::None
                }
                MainItem::Quit => MenuAction::Quit,
            },
            Page::Settings => match SettingRow::ALL[self.selected] {
                SettingRow::Back => self.back(),
                SettingRow::Controls => {
                    self.open_controls();
                    MenuAction::None
                }
                // Enter on a value steps it forward (cycles lists and the perf overlay mode).
                _ => self.adjust(values, 1),
            },
            Page::Controls => match self.controls[self.selected] {
                ControlRow::Action(_) => {
                    self.start_capture();
                    MenuAction::None
                }
                ControlRow::ResetAll => {
                    values.bindings.reset_all();
                    self.message = "All keys are the defaults again".to_owned();
                    MenuAction::Changed
                }
                ControlRow::Back => self.back(),
                ControlRow::Header(_) => MenuAction::None,
            },
        }
    }

    fn back(&mut self) -> MenuAction {
        match self.page {
            Page::Controls => {
                // Back onto the row we came from.
                let row = SettingRow::ALL
                    .iter()
                    .position(|&r| r == SettingRow::Controls);
                self.set_page(Page::Settings, row.unwrap_or(0));
                MenuAction::None
            }
            Page::Settings => {
                // Back onto "Settings", where we came from.
                self.set_page(Page::Main, 1);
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
        let l = self.layout(size);
        let px = l.ui as f32;
        // What the mouse is over (for the arrows' hover color).
        let hovered = self
            .cursor
            .and_then(|p| l.hit(p))
            .filter(|h| self.selectable(h.row()));
        // Dim the game so the panel reads as "paused" and the text has contrast. The
        // overlay blends in *linear* light (see `Color::to_linear`), where black at alpha
        // 0.45 only darkens by about a quarter on screen; 0.7 looks like "half as bright".
        o.rect(Vec2::ZERO, o.size(), Color::BLACK.with_alpha(0.7));
        // Nearly opaque, for the same reason: at 0.9 the brick texture still shows.
        o.rect(
            l.panel.min,
            l.panel.size,
            Color::rgba(0.07, 0.08, 0.1, 0.97),
        );
        o.rect_outline(l.panel.min, l.panel.size, px, Color::rgb(0.35, 0.4, 0.5));
        let title = match self.page {
            Page::Main => "PAUSED",
            Page::Settings => "SETTINGS",
            Page::Controls => "KEY BINDINGS",
        };
        let ts = text_size(title, l.ui * 2);
        let title_pos = Vec2::new(
            l.panel.min.x + (l.panel.size.x - ts.x) / 2.0,
            l.panel.min.y + 12.0 * px,
        );
        o.text_shadowed(title_pos, title, l.ui * 2, Color::WHITE);

        let text_h = text_size("A", l.ui).y;
        for row_l in &l.rows {
            let i = row_l.index;
            let Rect { min, size } = row_l.rect;
            let selected = i == self.selected;
            if let Some(id) = self.action_row(i)
                && needs_attention(&values.bindings, id)
            {
                // No key, or one shared with another action: a red row.
                o.rect(min, size, Color::rgba(0.8, 0.15, 0.1, 0.4));
            }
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
                    if let Some(v) = row_l.value {
                        let vc = if selected {
                            Color::rgb(1.0, 0.9, 0.5)
                        } else {
                            color
                        };
                        draw_value(o, &l, v, i, hovered, values.fraction(row));
                        let text = values.text(row);
                        let w = text_size(&text, l.ui).x;
                        let x = (v.value.min.x + (v.value.size.x - w) / 2.0).floor();
                        o.text_shadowed(Vec2::new(x, y), &text, l.ui, vc);
                    }
                }
                Page::Controls => {
                    self.draw_control(o, &l, row_l, y, color, hovered, &values.bindings);
                }
            }
        }
        if self.page == Page::Controls {
            let line = fit(&self.status_line(&values.bindings), l.status_chars());
            let x = l.panel.min.x + (l.panel.size.x - text_size(&line, l.ui).x) / 2.0;
            let y = title_pos.y + ts.y + 8.0 * px;
            let color = Color::rgb(1.0, 0.8, 0.4);
            o.text_shadowed(Vec2::new(x.floor(), y), &line, l.ui, color);
            draw_scroll_bar(o, &l, self.controls.len());
        }
        let hint = match self.page {
            Page::Main => "Click, or Up/Down + Enter   Esc: resume",
            Page::Settings => "Click < >, drag or scroll a value (or arrow keys)   Esc: back",
            Page::Controls if self.is_capturing() => "Press a key or a mouse button   Esc: cancel",
            Page::Controls => "Click or Enter: change   Backspace: default   Esc: back",
        };
        let hs = text_size(hint, l.ui);
        let pos = o.anchored(Anchor::Bottom, hs, Vec2::splat(24.0 * px));
        o.text_shadowed(pos, hint, l.ui, Color::rgb(0.7, 0.7, 0.7));
    }

    /// The line under the key bindings title: the last change, or what is wrong with the
    /// selected row.
    fn status_line(&self, bindings: &Bindings) -> String {
        if !self.message.is_empty() {
            return self.message.clone();
        }
        let Some(id) = self
            .action_row(self.selected)
            .filter(|_| !self.is_capturing())
        else {
            return String::new();
        };
        let others = bindings.conflicts(id);
        if !others.is_empty() {
            let labels: Vec<&str> = others.iter().map(|a| a.label).collect();
            format!("Also used by {}", labels.join(", "))
        } else if bindings.inputs_of(id).is_empty() {
            "This action has no key".to_owned()
        } else {
            String::new()
        }
    }

    /// One row of the key bindings page, its text at height `y`.
    #[allow(clippy::too_many_arguments)]
    fn draw_control(
        &self,
        o: &mut Overlay,
        l: &MenuLayout,
        row_l: &RowLayout,
        y: f32,
        color: Color,
        hovered: Option<Hit>,
        bindings: &Bindings,
    ) {
        let px = l.ui as f32;
        let min = row_l.rect.min;
        let at = |x: f32| Vec2::new(min.x + x * px, y);
        let id = match self.controls[row_l.index] {
            ControlRow::Header(name) => {
                o.text_shadowed(at(4.0), name, l.ui, Color::rgb(0.5, 0.75, 1.0));
                return;
            }
            ControlRow::ResetAll => {
                o.text_shadowed(at(10.0), "Reset all to defaults", l.ui, color);
                return;
            }
            ControlRow::Back => {
                o.text_shadowed(at(10.0), "Back", l.ui, color);
                return;
            }
            ControlRow::Action(id) => id,
        };
        let label = bindings.action(id).map_or(id, |a| a.label);
        o.text_shadowed(at(16.0), label, l.ui, color);
        let Some(key) = row_l.key else { return };
        let (text, text_color) = if self.capture == Some(id) {
            ("Press a key...".to_owned(), Color::rgb(1.0, 0.9, 0.5))
        } else if needs_attention(bindings, id) {
            (bindings.label(id), Color::rgb(1.0, 0.65, 0.4))
        } else {
            (bindings.label(id), color)
        };
        let x = key.key.min.x;
        let max_chars = (key.key.size.x / text_size("A", l.ui).x) as usize;
        o.text_shadowed(Vec2::new(x, y), &fit(&text, max_chars), l.ui, text_color);
        if bindings.is_changed(id) {
            let r = key.reset;
            let over = hovered == Some(Hit::Reset(row_l.index));
            if over {
                o.rect(r.min, r.size, Color::rgba(1.0, 1.0, 1.0, 0.15));
            }
            let w = text_size(RESET_LABEL, l.ui).x;
            let pos = Vec2::new((r.min.x + (r.size.x - w) / 2.0).floor(), y);
            let color = if over {
                Color::rgb(1.0, 0.9, 0.5)
            } else {
                Color::rgb(0.6, 0.65, 0.72)
            };
            o.text_shadowed(pos, RESET_LABEL, l.ui, color);
        }
    }
}

const RESET_LABEL: &str = "reset";

/// Should the player look at this action: no key, or a key that does two things?
fn needs_attention(bindings: &Bindings, id: &str) -> bool {
    bindings.inputs_of(id).is_empty() || !bindings.conflicts(id).is_empty()
}

/// What to tell the player when a key moved away from the actions `losers`.
fn moved_message(bindings: &Bindings, losers: &[&str]) -> String {
    let label = |id: &&str| bindings.action(id).map_or("", |a| a.label);
    match losers {
        [] => String::new(),
        [one] if bindings.inputs_of(one).is_empty() => {
            format!("Taken from {}, which has no key now", label(one))
        }
        many => {
            let labels: Vec<&str> = many.iter().map(label).collect();
            format!("Taken from {}", labels.join(", "))
        }
    }
}

/// `text` cut to `max` characters, ending in `..` if it was longer.
fn fit(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let short: String = text.chars().take(max.saturating_sub(2)).collect();
    short + ".."
}

/// A thin bar at the right edge of the panel that shows which part of the list is in view.
/// Nothing when all of it is.
fn draw_scroll_bar(o: &mut Overlay, l: &MenuLayout, total: usize) {
    let (Some(first), Some(last)) = (l.rows.first(), l.rows.last()) else {
        return;
    };
    if l.rows.len() >= total {
        return;
    }
    let px = l.ui as f32;
    let top = first.rect.min.y;
    let height = last.rect.min.y + last.rect.size.y - top;
    let x = l.panel.min.x + l.panel.size.x - 5.0 * px;
    let row = height / total as f32;
    let track = Vec2::new(3.0 * px, height);
    o.rect(Vec2::new(x, top), track, Color::rgba(1.0, 1.0, 1.0, 0.1));
    o.rect(
        Vec2::new(x, top + row * first.index as f32),
        Vec2::new(3.0 * px, row * l.rows.len() as f32),
        Color::rgba(0.6, 0.7, 0.9, 0.8),
    );
}

/// The `<` / `>` arrows of row `i` and, for a slider, its track with the filled part
/// (`fraction`, 0..=1). The value text goes on top (drawn by the caller).
fn draw_value(
    o: &mut Overlay,
    l: &MenuLayout,
    v: ValueLayout,
    i: usize,
    hovered: Option<Hit>,
    fraction: Option<f32>,
) {
    let px = l.ui as f32;
    let text_h = text_size("A", l.ui).y;
    for (rect, glyph, hit) in [(v.dec, "<", Hit::Dec(i)), (v.inc, ">", Hit::Inc(i))] {
        let over = hovered == Some(hit);
        if over {
            o.rect(rect.min, rect.size, Color::rgba(1.0, 1.0, 1.0, 0.15));
        }
        let gs = text_size(glyph, l.ui);
        let pos = (rect.min + (rect.size - Vec2::new(gs.x, text_h)) / 2.0).floor();
        let color = if over {
            Color::rgb(1.0, 0.9, 0.5)
        } else {
            Color::rgb(0.6, 0.65, 0.72)
        };
        o.text_shadowed(pos, glyph, l.ui, color);
    }
    if let Some(t) = fraction {
        let track = v.value;
        o.rect(track.min, track.size, Color::rgba(0.0, 0.0, 0.0, 0.45));
        let fill = Vec2::new((track.size.x * t).round(), track.size.y);
        let color = if hovered == Some(Hit::Value(i)) {
            Color::rgba(0.4, 0.62, 0.95, 0.75)
        } else {
            Color::rgba(0.3, 0.5, 0.85, 0.6)
        };
        o.rect(track.min, fill, color);
        o.rect_outline(track.min, track.size, px, Color::rgba(0.5, 0.55, 0.65, 0.6));
    }
}

/// An axis-aligned rectangle in screen pixels: top-left `min`, `size`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub min: Vec2,
    pub size: Vec2,
}

impl Rect {
    /// Is `p` inside? Half-open (`min <= p < min + size`), so two rectangles that touch
    /// never both claim the pixel on their shared edge.
    #[must_use]
    pub fn contains(self, p: Vec2) -> bool {
        p.x >= self.min.x
            && p.y >= self.min.y
            && p.x < self.min.x + self.size.x
            && p.y < self.min.y + self.size.y
    }

    #[must_use]
    pub fn center(self) -> Vec2 {
        self.min + self.size / 2.0
    }
}

/// A settings row's value column: `<`, the value (or slider track), `>`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ValueLayout {
    pub dec: Rect,
    pub inc: Rect,
    /// Between the arrows: where the value text is drawn, and a slider's track.
    pub value: Rect,
}

impl ValueLayout {
    /// Track position (0..=1) of screen x `x`, clamped: dragging past an end holds the
    /// slider at that end.
    #[must_use]
    pub fn track_fraction(&self, x: f32) -> f32 {
        ((x - self.value.min.x) / self.value.size.x).clamp(0.0, 1.0)
    }
}

/// A key binding row's right side: the bound keys, then the reset button.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyLayout {
    pub key: Rect,
    pub reset: Rect,
}

/// One row: its full rectangle, plus the value column on value rows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RowLayout {
    /// Which row of the page this is (not the position on screen: the page may be
    /// scrolled).
    pub index: usize,
    pub rect: Rect,
    pub value: Option<ValueLayout>,
    /// On the key bindings page (headings and buttons have it too, unused).
    pub key: Option<KeyLayout>,
}

/// Where everything goes on a `size` screen, in physical pixels. The only source of
/// rectangles for both drawing and hit-testing.
#[derive(Debug, Clone, PartialEq)]
pub struct MenuLayout {
    /// Integer UI scale (same rule as the HUD: crisp bitmap font). Every size below is a
    /// multiple of it, so the menu grows with the screen and the hit areas grow with it.
    pub ui: u32,
    pub panel: Rect,
    /// The rows in view, top to bottom.
    pub rows: Vec<RowLayout>,
}

impl MenuLayout {
    /// What is under `p`: an arrow or value area first (they lie inside their row), then
    /// the row.
    #[must_use]
    pub fn hit(&self, p: Vec2) -> Option<Hit> {
        self.rows.iter().find_map(|row| {
            let i = row.index;
            if !row.rect.contains(p) {
                return None;
            }
            Some(match (row.value, row.key) {
                (Some(v), _) if v.dec.contains(p) => Hit::Dec(i),
                (Some(v), _) if v.inc.contains(p) => Hit::Inc(i),
                (Some(v), _) if v.value.contains(p) => Hit::Value(i),
                (_, Some(k)) if k.reset.contains(p) => Hit::Reset(i),
                _ => Hit::Row(i),
            })
        })
    }

    /// How many characters fit into the panel's status line.
    fn status_chars(&self) -> usize {
        ((self.panel.size.x - 16.0 * self.ui as f32) / text_size("A", self.ui).x) as usize
    }
}

/// Lay out `page` centered on a `size` (width, height) screen (the key bindings page
/// unscrolled, with the engine's actions).
#[must_use]
pub fn layout(page: Page, size: (u32, u32)) -> MenuLayout {
    let n = match page {
        Page::Main => MainItem::ALL.len(),
        Page::Settings => SettingRow::ALL.len(),
        Page::Controls => control_rows(ACTIONS).len(),
    };
    layout_rows(page, size, n, 0)
}

/// Lay out a `page` of `n` rows. The key bindings page shows only the rows that fit,
/// starting at row `first` (or earlier, so that the panel is always full).
fn layout_rows(page: Page, size: (u32, u32), n: usize, first: usize) -> MenuLayout {
    let ui = (size.1 / 540).max(1);
    let px = ui as f32;
    let controls = page == Page::Controls;
    let width = match page {
        Page::Main => 200.0,
        Page::Settings => 340.0,
        Page::Controls => 440.0,
    } * px;
    let text_h = text_size("A", ui).y;
    // The longest page: slightly lower rows show all of it at 1080p.
    let row_h = text_h + if controls { 9.0 } else { 10.0 } * px;
    let mut header = text_size("A", ui * 2).y + 24.0 * px;
    if controls {
        header += text_h + 6.0 * px; // the status line
    }
    let pad = 8.0 * px;
    let visible = if controls {
        // Room for the hint line at the bottom of the screen, and as much at the top.
        let room = size.1 as f32 - 2.0 * (text_h + 30.0 * px) - header - pad;
        ((room / row_h).max(1.0) as usize).min(n)
    } else {
        n
    };
    let first = first.min(n - visible);
    let panel_size = Vec2::new(width, header + visible as f32 * row_h + pad);
    let screen = Vec2::new(size.0 as f32, size.1 as f32);
    // Whole pixels, so 1-px outlines don't blur across two pixel rows.
    let panel_min = ((screen - panel_size) / 2.0).max(Vec2::ZERO).floor();
    // The value column: the right half of the panel, minus the padding.
    let value_x = panel_min.x + width * 0.5;
    let value_w = width * 0.5 - pad;
    // Square arrow buttons, as tall as the row: a comfortable click target.
    let arrow = row_h;
    let rows = (first..first + visible)
        .map(|i| {
            let line = (i - first) as f32;
            let rect = Rect {
                min: Vec2::new(panel_min.x + pad, panel_min.y + header + line * row_h),
                size: Vec2::new(width - 2.0 * pad, row_h),
            };
            let has_value = page == Page::Settings && SettingRow::ALL[i].has_value();
            let value = has_value.then(|| {
                let y = rect.min.y;
                let inset = 3.0 * px;
                ValueLayout {
                    dec: Rect {
                        min: Vec2::new(value_x, y),
                        size: Vec2::new(arrow, row_h),
                    },
                    inc: Rect {
                        min: Vec2::new(value_x + value_w - arrow, y),
                        size: Vec2::new(arrow, row_h),
                    },
                    value: Rect {
                        min: Vec2::new(value_x + arrow, y + inset),
                        size: Vec2::new(value_w - 2.0 * arrow, row_h - 2.0 * inset),
                    },
                }
            });
            let key = controls.then(|| {
                let reset_w = 52.0 * px;
                let right = rect.min.x + rect.size.x;
                let x = panel_min.x + width * 0.38;
                KeyLayout {
                    key: Rect {
                        min: Vec2::new(x, rect.min.y),
                        size: Vec2::new(right - reset_w - x, row_h),
                    },
                    reset: Rect {
                        min: Vec2::new(right - reset_w, rect.min.y),
                        size: Vec2::new(reset_w, row_h),
                    },
                }
            });
            RowLayout {
                index: i,
                rect,
                value,
                key,
            }
        })
        .collect();
    MenuLayout {
        ui,
        panel: Rect {
            min: panel_min,
            size: panel_size,
        },
        rows,
    }
}

/// One frame of the mouse as the menu needs it (plain data, built from
/// `lg_platform::InputState` by the client).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MouseFrame {
    /// Cursor position in physical pixels, `None` outside the window.
    pub cursor: Option<Vec2>,
    pub left_pressed: bool,
    pub left_released: bool,
    /// Wheel lines, + = away from the user.
    pub scroll: f32,
}

/// This frame's mouse as menu events, in the order they must run: move first (so a press
/// lands where the cursor is now), then press before release (a click faster than one
/// frame shows both edges), then the wheel.
#[must_use]
pub fn mouse_events(m: MouseFrame) -> Vec<MenuInput> {
    let mut events = vec![MenuInput::Hover(m.cursor)];
    if let Some(p) = m.cursor {
        if m.left_pressed {
            events.push(MenuInput::Press(p));
        }
        if m.scroll != 0.0 {
            events.push(MenuInput::Scroll(p, m.scroll));
        }
    }
    if m.left_released {
        events.push(MenuInput::Release);
    }
    events
}

/// The keys that work the menu. They are fixed, whatever the player binds: the menu is
/// where a bad binding gets repaired. (W/A/S/D and Space are game keys as well; menu and
/// game never read keys at the same time.)
const MENU_KEYS: [(&str, MenuInput); 13] = [
    ("ArrowUp", MenuInput::Up),
    ("KeyW", MenuInput::Up),
    ("ArrowDown", MenuInput::Down),
    ("KeyS", MenuInput::Down),
    ("ArrowLeft", MenuInput::Left),
    ("KeyA", MenuInput::Left),
    ("ArrowRight", MenuInput::Right),
    ("KeyD", MenuInput::Right),
    ("Enter", MenuInput::Enter),
    ("NumpadEnter", MenuInput::Enter),
    ("Space", MenuInput::Enter),
    ("Escape", MenuInput::Back),
    ("Backspace", MenuInput::Reset),
];

/// One frame of keys and mouse as menu events, keys first. `is_pressed`: did the input with
/// this name go down in this frame?
///
/// While `capturing`, the pressed input is the *only* event besides the cursor position: a
/// captured `S` must not also move the selection, a captured click must not press a row.
fn frame_events(
    capturing: bool,
    is_pressed: impl Fn(&str) -> bool,
    mouse: MouseFrame,
) -> Vec<MenuInput> {
    if capturing {
        let mut events = vec![MenuInput::Hover(mouse.cursor)];
        events.extend(pressed_input(is_pressed).map(|i| match i.name {
            "Escape" => MenuInput::Back,
            name => MenuInput::Captured(name),
        }));
        return events;
    }
    let keys = MENU_KEYS.into_iter().filter(|(name, _)| is_pressed(name));
    keys.map(|(_, event)| event)
        .chain(mouse_events(mouse))
        .collect()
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
            bindings: Bindings::default(),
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

    const HD: (u32, u32) = (1920, 1080);

    /// An open menu on a 1080p screen whose cursor the menu has already seen once (the
    /// first position after opening only counts as "known", see `Menu::cursor_known`).
    fn opened_hd() -> Menu {
        let mut m = opened();
        m.set_screen(HD);
        m.handle(MenuInput::Hover(None), &mut values());
        m
    }

    fn row_of(r: SettingRow) -> usize {
        SettingRow::ALL.iter().position(|&x| x == r).unwrap()
    }

    /// Open the settings page with a mouse click on "Settings".
    fn settings_hd(v: &mut MenuValues) -> Menu {
        let mut m = opened_hd();
        let p = layout(Page::Main, HD).rows[1].rect.center();
        m.handle(MenuInput::Press(p), v);
        m.handle(MenuInput::Release, v);
        assert_eq!(m.page(), Page::Settings);
        m
    }

    fn value(l: &MenuLayout, r: SettingRow) -> ValueLayout {
        l.rows[row_of(r)].value.unwrap()
    }

    #[test]
    fn hit_testing_uses_the_drawn_layout() {
        let l = layout(Page::Settings, HD);
        // Every rectangle of the layout maps back to itself.
        for (i, row) in l.rows.iter().enumerate() {
            match row.value {
                Some(v) => {
                    assert_eq!(l.hit(v.dec.center()), Some(Hit::Dec(i)));
                    assert_eq!(l.hit(v.inc.center()), Some(Hit::Inc(i)));
                    assert_eq!(l.hit(v.value.center()), Some(Hit::Value(i)));
                    // The label side of the row is the row.
                    let label = row.rect.min + Vec2::new(4.0, row.rect.size.y / 2.0);
                    assert_eq!(l.hit(label), Some(Hit::Row(i)));
                    // The arrows sit inside the row and do not overlap the value.
                    assert!(v.dec.min.x + v.dec.size.x <= v.value.min.x);
                    assert!(v.value.min.x + v.value.size.x <= v.inc.min.x);
                }
                None => assert_eq!(l.hit(row.rect.center()), Some(Hit::Row(i))),
            }
        }
        // Outside the panel, and the half-open edges: the pixel just past a row's
        // bottom belongs to the next row, not to both.
        assert_eq!(l.hit(Vec2::ZERO), None);
        let r0 = l.rows[0].rect;
        let edge = Vec2::new(r0.min.x + 2.0, r0.min.y + r0.size.y);
        assert_eq!(l.hit(edge).map(Hit::row), Some(1));
        // Only the settings page has value columns; Back has none.
        assert!(l.rows[row_of(SettingRow::Back)].value.is_none());
        assert!(
            layout(Page::Main, HD)
                .rows
                .iter()
                .all(|r| r.value.is_none())
        );
    }

    #[test]
    fn layout_follows_the_ui_scale() {
        // 1080p is UI scale 2, 4K is 4: twice the size, same relative places, so the
        // cursor hits the same thing at the same relative position.
        let a = layout(Page::Settings, (1920, 1080));
        let b = layout(Page::Settings, (3840, 2160));
        assert_eq!((a.ui, b.ui), (2, 4));
        assert_eq!(b.panel.size, a.panel.size * 2.0);
        let (va, vb) = (value(&a, SettingRow::Fov), value(&b, SettingRow::Fov));
        assert_eq!(vb.inc.size, va.inc.size * 2.0);
        assert_eq!(vb.value.size, va.value.size * 2.0);
        for (l, v) in [(&a, va), (&b, vb)] {
            assert_eq!(
                l.hit(v.inc.center()),
                Some(Hit::Inc(row_of(SettingRow::Fov)))
            );
        }
        // A point that is on the arrow at 4K but would be at the 1080p position is not.
        let small = layout(Page::Settings, (960, 540));
        assert_eq!(small.ui, 1);
        assert_ne!(
            b.hit(value(&small, SettingRow::Fov).inc.center()),
            Some(Hit::Inc(row_of(SettingRow::Fov)))
        );
    }

    #[test]
    fn hover_selects_only_when_the_cursor_moves() {
        let mut m = opened();
        m.set_screen(HD);
        let mut v = values();
        let l = layout(Page::Main, HD);
        let quit = l.rows[2].rect.center();
        // The first position after opening is only remembered: Resume stays selected.
        m.handle(MenuInput::Hover(Some(quit)), &mut v);
        assert_eq!(m.selected(), 0);
        let settings = l.rows[1].rect.center();
        m.handle(MenuInput::Hover(Some(settings)), &mut v);
        assert_eq!(MainItem::ALL[m.selected()], MainItem::Settings);
        // Keyboard moves the shared selection; the resting mouse does not take it back.
        m.handle(MenuInput::Down, &mut v);
        m.handle(MenuInput::Hover(Some(settings)), &mut v);
        assert_eq!(MainItem::ALL[m.selected()], MainItem::Quit);
        // Moving off the panel (or out of the window) keeps the selection.
        m.handle(MenuInput::Hover(Some(Vec2::ZERO)), &mut v);
        m.handle(MenuInput::Hover(None), &mut v);
        assert_eq!(MainItem::ALL[m.selected()], MainItem::Quit);
        // Reopening forgets the cursor again.
        m.close();
        m.open();
        m.handle(MenuInput::Hover(Some(quit)), &mut v);
        assert_eq!(m.selected(), 0);
    }

    #[test]
    fn click_is_press_and_release_on_the_same_row() {
        let mut m = opened_hd();
        let mut v = values();
        let l = layout(Page::Main, HD);
        let (resume, quit) = (l.rows[0].rect.center(), l.rows[2].rect.center());
        // Press on Quit selects it but does nothing yet.
        assert_eq!(m.handle(MenuInput::Press(quit), &mut v), MenuAction::None);
        assert_eq!(MainItem::ALL[m.selected()], MainItem::Quit);
        // Slide off to Resume and release: cancelled (no quit, no resume).
        m.handle(MenuInput::Hover(Some(resume)), &mut v);
        assert_eq!(m.handle(MenuInput::Release, &mut v), MenuAction::None);
        assert!(m.is_open());
        // A release with no press before it (the press was outside) does nothing.
        assert_eq!(m.handle(MenuInput::Release, &mut v), MenuAction::None);
        assert_eq!(
            m.handle(MenuInput::Press(Vec2::ZERO), &mut v),
            MenuAction::None
        );
        assert_eq!(m.handle(MenuInput::Release, &mut v), MenuAction::None);
        // A real click on Resume closes the menu.
        m.handle(MenuInput::Press(resume), &mut v);
        assert_eq!(m.handle(MenuInput::Release, &mut v), MenuAction::Resume);
        assert!(!m.is_open());
        // ... and one on Quit quits.
        let mut m = opened_hd();
        m.handle(MenuInput::Press(quit), &mut v);
        assert_eq!(m.handle(MenuInput::Release, &mut v), MenuAction::Quit);
    }

    #[test]
    fn arrows_step_values_and_lists_toggle_on_click() {
        let mut v = values();
        let mut m = settings_hd(&mut v);
        let l = layout(Page::Settings, HD);
        // `<` / `>` act on press; each click is one step.
        let fov = value(&l, SettingRow::Fov);
        let start = v.input.fov_deg;
        assert_eq!(
            m.handle(MenuInput::Press(fov.inc.center()), &mut v),
            MenuAction::Changed
        );
        m.handle(MenuInput::Release, &mut v);
        assert_eq!(v.input.fov_deg, start + 5.0);
        assert_eq!(SettingRow::ALL[m.selected()], SettingRow::Fov);
        for _ in 0..2 {
            m.handle(MenuInput::Press(fov.dec.center()), &mut v);
            m.handle(MenuInput::Release, &mut v);
        }
        assert_eq!(v.input.fov_deg, start - 5.0);
        // A list's value (the perf overlay mode, F3) cycles on click, like Enter.
        let perf = value(&l, SettingRow::ShowFps);
        m.handle(MenuInput::Press(perf.value.center()), &mut v);
        assert_eq!(
            v.perf_overlay,
            lg_profile::OverlayMode::Fps,
            "acts on release"
        );
        assert_eq!(m.handle(MenuInput::Release, &mut v), MenuAction::Changed);
        assert_eq!(v.perf_overlay, lg_profile::OverlayMode::Detailed);
        m.handle(MenuInput::Press(perf.dec.center()), &mut v);
        assert_eq!(v.perf_overlay, lg_profile::OverlayMode::Fps);
        m.handle(MenuInput::Release, &mut v);
        // Preset via its arrows.
        let preset = value(&l, SettingRow::Preset);
        m.handle(MenuInput::Press(preset.inc.center()), &mut v);
        m.handle(MenuInput::Release, &mut v);
        assert_ne!(v.render.preset(), Some(QualityPreset::DEFAULT));
        // A slider's label only selects: a click on "FOV" leaves the FOV alone.
        let before = v.clone();
        let label = l.rows[row_of(SettingRow::Fov)].rect.min + Vec2::new(10.0, 10.0);
        m.handle(MenuInput::Press(label), &mut v);
        assert_eq!(m.handle(MenuInput::Release, &mut v), MenuAction::None);
        assert_eq!(v, before);
        // Back goes back to the main page, onto "Settings".
        let back = l.rows[row_of(SettingRow::Back)].rect.center();
        m.handle(MenuInput::Press(back), &mut v);
        m.handle(MenuInput::Release, &mut v);
        assert_eq!(m.page(), Page::Main);
        assert_eq!(MainItem::ALL[m.selected()], MainItem::Settings);
    }

    #[test]
    fn dragging_a_slider_sets_its_value() {
        let mut v = values();
        let mut m = settings_hd(&mut v);
        let l = layout(Page::Settings, HD);
        let vol = value(&l, SettingRow::MasterVolume).value;
        let at = |t: f32| Vec2::new(vol.min.x + vol.size.x * t, vol.center().y);
        // Press on the track jumps there.
        assert_eq!(
            m.handle(MenuInput::Press(at(0.3)), &mut v),
            MenuAction::Changed
        );
        assert!((v.volumes.master - 0.3).abs() < 1e-6);
        // Moving while held drags, also off the row (only x counts) and past the end.
        m.handle(MenuInput::Hover(Some(at(0.71) + Vec2::Y * 200.0)), &mut v);
        assert!((v.volumes.master - 0.7).abs() < 1e-6);
        m.handle(MenuInput::Hover(Some(at(-0.5))), &mut v);
        assert_eq!(v.volumes.master, 0.0);
        m.handle(MenuInput::Hover(Some(at(1.5))), &mut v);
        assert_eq!(v.volumes.master, 1.0);
        // Released: moving no longer changes it, only hovers.
        m.handle(MenuInput::Release, &mut v);
        m.handle(MenuInput::Hover(Some(at(0.2))), &mut v);
        assert_eq!(v.volumes.master, 1.0);
        // Sensitivity: the ends are exact even off the step grid.
        let sens = value(&l, SettingRow::Sensitivity).value;
        m.handle(MenuInput::Press(sens.min), &mut v);
        assert_eq!(v.input.sensitivity_deg, Input::SENSITIVITY_MIN);
        m.handle(MenuInput::Release, &mut v);
        // List rows have no track: a press there does not drag.
        let aa = value(&l, SettingRow::Aa).value;
        let before = v.render.aa;
        m.handle(MenuInput::Press(aa.min), &mut v);
        m.handle(MenuInput::Hover(Some(aa.min + Vec2::X * 30.0)), &mut v);
        assert_eq!(v.render.aa, before);
    }

    #[test]
    fn wheel_steps_the_value_under_the_cursor() {
        let mut v = values();
        let mut m = settings_hd(&mut v);
        let l = layout(Page::Settings, HD);
        let fov_row = l.rows[row_of(SettingRow::Fov)].rect.center();
        let start = v.input.fov_deg;
        assert_eq!(
            m.handle(MenuInput::Scroll(fov_row, 1.0), &mut v),
            MenuAction::Changed
        );
        assert_eq!(SettingRow::ALL[m.selected()], SettingRow::Fov);
        assert_eq!(v.input.fov_deg, start + 5.0);
        m.handle(MenuInput::Scroll(fov_row, -2.0), &mut v);
        assert_eq!(v.input.fov_deg, start - 5.0);
        // Touchpad fractions add up to whole steps.
        assert_eq!(
            m.handle(MenuInput::Scroll(fov_row, 0.6), &mut v),
            MenuAction::None
        );
        m.handle(MenuInput::Scroll(fov_row, 0.6), &mut v);
        assert_eq!(v.input.fov_deg, start);
        // Over the perf overlay row it cycles the mode; over Back or outside: nothing.
        let perf = l.rows[row_of(SettingRow::ShowFps)].rect.center();
        m.handle(MenuInput::Scroll(perf, 1.0), &mut v);
        assert_eq!(v.perf_overlay, lg_profile::OverlayMode::Detailed);
        let before = v.clone();
        let back = l.rows[row_of(SettingRow::Back)].rect.center();
        m.handle(MenuInput::Scroll(back, 1.0), &mut v);
        m.handle(MenuInput::Scroll(Vec2::ZERO, 1.0), &mut v);
        assert_eq!(v, before);
    }

    #[test]
    fn mouse_frame_becomes_ordered_events() {
        let p = Vec2::new(10.0, 20.0);
        let all = MouseFrame {
            cursor: Some(p),
            left_pressed: true,
            left_released: true,
            scroll: 1.0,
        };
        assert_eq!(
            mouse_events(all),
            vec![
                MenuInput::Hover(Some(p)),
                MenuInput::Press(p),
                MenuInput::Scroll(p, 1.0),
                MenuInput::Release,
            ]
        );
        // Outside the window there is nothing to press or scroll, but a release still
        // ends a drag.
        let outside = MouseFrame {
            cursor: None,
            ..all
        };
        assert_eq!(
            mouse_events(outside),
            vec![MenuInput::Hover(None), MenuInput::Release]
        );
    }

    /// A frame in which exactly the inputs `keys` were pressed, the cursor at `cursor`.
    fn frame(m: &mut Menu, v: &mut MenuValues, keys: &[&str], cursor: Option<Vec2>) -> MenuAction {
        let mouse = MouseFrame {
            cursor,
            left_pressed: keys.contains(&"MouseLeft"),
            ..MouseFrame::default()
        };
        m.frame(|n| keys.contains(&n), mouse, v)
    }

    fn key(m: &mut Menu, v: &mut MenuValues, name: &str) -> MenuAction {
        frame(m, v, &[name], None)
    }

    /// The left button comes up.
    fn release(m: &mut Menu, v: &mut MenuValues, cursor: Vec2) -> MenuAction {
        let mouse = MouseFrame {
            cursor: Some(cursor),
            left_released: true,
            ..MouseFrame::default()
        };
        m.frame(|_| false, mouse, v)
    }

    /// The key bindings page, opened with the keyboard.
    fn controls_hd(v: &mut MenuValues) -> Menu {
        let mut m = opened_hd();
        for name in ["ArrowDown", "Enter", "ArrowUp", "ArrowUp", "Enter"] {
            assert_eq!(key(&mut m, v, name), MenuAction::None);
        }
        assert_eq!(m.page(), Page::Controls);
        m
    }

    fn select(m: &mut Menu, v: &mut MenuValues, id: &str) {
        let row = control_row(m, id);
        while m.selected() != row {
            key(m, v, "ArrowDown");
        }
    }

    fn control_row(m: &Menu, id: &str) -> usize {
        let mut rows = m.controls.iter();
        rows.position(|r| matches!(r, ControlRow::Action(a) if *a == id))
            .unwrap()
    }

    #[test]
    fn key_bindings_page_navigation() {
        let mut v = values();
        let mut m = controls_hd(&mut v);
        // Headings are skipped, in both directions; Up from the first action wraps to Back.
        assert_eq!(m.action_row(m.selected()), Some("forward"));
        key(&mut m, &mut v, "ArrowUp");
        assert_eq!(m.controls[m.selected()], ControlRow::Back);
        key(&mut m, &mut v, "ArrowDown");
        assert_eq!(m.action_row(m.selected()), Some("forward"));
        for _ in 0..6 {
            key(&mut m, &mut v, "KeyS");
        }
        assert_eq!(m.action_row(m.selected()), Some("fire"));
        // Every action of the engine has a row, under three headings.
        let count = |f: fn(&ControlRow) -> bool| m.controls.iter().filter(|r| f(r)).count();
        assert_eq!(count(|r| matches!(r, ControlRow::Action(_))), ACTIONS.len());
        assert_eq!(count(|r| matches!(r, ControlRow::Header(_))), 3);
        // Escape: back to the row we came from.
        key(&mut m, &mut v, "Escape");
        assert_eq!(m.page(), Page::Settings);
        assert_eq!(SettingRow::ALL[m.selected()], SettingRow::Controls);
        assert_eq!(v, values());
    }

    #[test]
    fn capture_binds_the_key_and_nothing_else() {
        let mut v = values();
        let mut m = controls_hd(&mut v);
        select(&mut m, &mut v, "reload");
        let row = m.selected();
        key(&mut m, &mut v, "Enter");
        assert!(m.is_capturing());
        // S is "down" in the menu. Captured, it must not move the selection; `back` had it.
        assert_eq!(key(&mut m, &mut v, "KeyS"), MenuAction::Changed);
        assert!(!m.is_capturing());
        assert_eq!(m.selected(), row);
        assert_eq!(v.bindings.label("reload"), "S");
        assert_eq!(v.bindings.label("back"), "Not bound");
        assert_eq!(
            m.status_line(&v.bindings),
            "Taken from Back, which has no key now"
        );
        // Space started this capture, and is what gets bound in the next frame.
        key(&mut m, &mut v, "Space");
        assert!(
            m.is_capturing(),
            "the key that starts a capture is not captured"
        );
        key(&mut m, &mut v, "Space");
        assert_eq!(v.bindings.label("reload"), "Space");
        assert!(!m.is_capturing(), "and it does not start the next capture");
        // Escape cancels and stays on the page, also together with another key.
        let before = v.clone();
        key(&mut m, &mut v, "Enter");
        assert_eq!(
            frame(&mut m, &mut v, &["KeyG", "Escape"], None),
            MenuAction::None
        );
        assert!(!m.is_capturing() && m.page() == Page::Controls && v == before);
        // Closing the menu ends a capture.
        key(&mut m, &mut v, "Enter");
        m.close();
        assert!(!m.is_capturing());
    }

    #[test]
    fn capture_refuses_fixed_keys_with_a_message() {
        let mut v = values();
        let mut m = controls_hd(&mut v);
        key(&mut m, &mut v, "Enter");
        for (name, says) in [
            ("Tab", "Tab shows the scoreboard"),
            ("F9", "F9 is reserved"),
            ("ArrowDown", "Down is a menu key"),
        ] {
            assert_eq!(key(&mut m, &mut v, name), MenuAction::None);
            assert!(m.is_capturing(), "{name}: still waiting for a good key");
            assert_eq!(
                m.status_line(&v.bindings),
                format!("{says}: press another key")
            );
        }
        assert_eq!(m.action_row(m.selected()), Some("forward"), "not moved");
        assert_eq!(v, values());
        key(&mut m, &mut v, "KeyT");
        assert_eq!(v.bindings.label("forward"), "T");
    }

    #[test]
    fn mouse_starts_a_capture_and_can_be_captured() {
        let mut v = values();
        let mut m = controls_hd(&mut v);
        let at = |m: &Menu, id: &str| {
            let l = m.layout(HD);
            let row = control_row(m, id);
            *l.rows.iter().find(|r| r.index == row).unwrap()
        };
        let jump = at(&m, "jump").rect.center();
        // Click the row (press, release): waiting.
        frame(&mut m, &mut v, &["MouseLeft"], Some(jump));
        assert!(!m.is_capturing());
        release(&mut m, &mut v, jump);
        assert!(m.is_capturing());
        // The next click, on top of another row, is the binding: that row stays untouched,
        // also when the button comes up over it.
        let reload = at(&m, "reload").rect.center();
        assert_eq!(
            frame(&mut m, &mut v, &["MouseLeft"], Some(reload)),
            MenuAction::Changed
        );
        assert_eq!(release(&mut m, &mut v, reload), MenuAction::None);
        assert!(!m.is_capturing());
        assert_eq!(m.action_row(m.selected()), Some("jump"));
        assert_eq!(v.bindings.label("jump"), "Left Mouse");
        assert_eq!(v.bindings.label("fire"), "Not bound");
        // "reset" of fire: it gets its button back from jump.
        let reset = at(&m, "fire").key.unwrap().reset.center();
        frame(&mut m, &mut v, &["MouseLeft"], Some(reset));
        assert_eq!(release(&mut m, &mut v, reset), MenuAction::Changed);
        assert_eq!(v.bindings.label("fire"), "Left Mouse");
        assert_eq!(v.bindings.label("jump"), "Not bound");
        // On an unchanged action it does nothing; a heading does nothing either.
        let l = m.layout(HD);
        assert_eq!(m.hit_at(l.rows[0].rect.center()), None);
        let reset = at(&m, "crouch").key.unwrap().reset.center();
        frame(&mut m, &mut v, &["MouseLeft"], Some(reset));
        assert_eq!(release(&mut m, &mut v, reset), MenuAction::None);
    }

    #[test]
    fn reset_one_with_backspace_and_all_with_the_button() {
        let mut v = values();
        let mut m = controls_hd(&mut v);
        assert_eq!(key(&mut m, &mut v, "Backspace"), MenuAction::None);
        v.bindings.assign("forward", "KeyF").unwrap();
        v.bindings.assign("jump", "KeyJ").unwrap();
        assert_eq!(key(&mut m, &mut v, "Backspace"), MenuAction::Changed);
        assert_eq!(v.bindings.label("forward"), "W");
        assert_eq!(v.bindings.label("jump"), "J");
        // Up twice: Back, then "Reset all".
        key(&mut m, &mut v, "ArrowUp");
        key(&mut m, &mut v, "ArrowUp");
        assert_eq!(key(&mut m, &mut v, "Enter"), MenuAction::Changed);
        assert_eq!(v, values());
        // Backspace means nothing on the other pages.
        let mut m = settings_hd(&mut v);
        assert_eq!(key(&mut m, &mut v, "Backspace"), MenuAction::None);
    }

    /// A window too low for the list: it scrolls with the keys and the wheel, and drawing
    /// and clicking keep using the same rows.
    #[test]
    fn long_page_scrolls_in_a_low_window() {
        let size = (960, 300);
        let mut v = values();
        let mut m = controls_hd(&mut v);
        m.set_screen(size);
        let total = m.controls.len();
        let shown = m.layout(size).rows.len();
        assert!(shown < total && shown > 3, "{shown} of {total}");
        for _ in 0..2 * total {
            key(&mut m, &mut v, "ArrowDown");
            let l = m.layout(size);
            assert!(l.rows.iter().any(|r| r.index == m.selected()));
            assert!(l.panel.min.y + l.panel.size.y <= size.1 as f32);
        }
        // Back at the first action, its heading is in view, too.
        while m.action_row(m.selected()) != Some("forward") {
            key(&mut m, &mut v, "ArrowDown");
        }
        assert_eq!(m.first, 0);
        // The wheel moves the list under the cursor and selects what is there now.
        let cursor = m.layout(size).rows[2].rect.center();
        m.handle(MenuInput::Scroll(cursor, -3.0), &mut v);
        assert_eq!((m.first, m.selected()), (3, 5));
        m.handle(MenuInput::Scroll(cursor, -500.0), &mut v);
        assert_eq!(m.first, total - shown);
        m.handle(MenuInput::Scroll(cursor, 500.0), &mut v);
        assert_eq!(m.first, 0);
        assert_eq!(v, values(), "scrolling changes no binding");
        // A higher window shows everything again.
        m.set_screen(HD);
        assert_eq!(m.layout(HD).rows.len(), total);
    }

    #[test]
    fn key_binding_texts_fit() {
        let mut v = values();
        let m = controls_hd(&mut v);
        let l = m.layout(HD);
        let char_w = text_size("A", l.ui).x;
        let longest = ACTIONS.iter().map(|a| a.label.len()).max().unwrap();
        let k = l.rows[1].key.unwrap();
        assert!(l.rows[1].rect.min.x + 32.0 + longest as f32 * char_w <= k.key.min.x);
        assert!(RESET_LABEL.len() as f32 * char_w <= k.reset.size.x);
        for i in lg_engine::bindings::INPUTS {
            assert!(i.label.len() as f32 * char_w <= k.key.size.x, "{}", i.label);
            let mut b = Bindings::default();
            let message = match b.assign("jump", i.name) {
                Ok(losers) => moved_message(&b, &losers),
                Err(e) => format!("{e}: press another key"),
            };
            assert!(message.len() <= l.status_chars(), "{message}");
        }
        assert_eq!(fit("Left Ctrl, Right Shift", 10), "Left Ctr..");
        assert_eq!(fit("C", 10), "C");
    }

    #[test]
    fn unbound_and_shared_keys_are_marked() {
        let section = r#"{"bindings": {"reload": ["KeyW"], "jump": []}}"#;
        let b = Bindings::from_settings_text(section);
        assert!(needs_attention(&b, "reload") && needs_attention(&b, "forward"));
        assert!(needs_attention(&b, "jump") && !needs_attention(&b, "fire"));
        let mut v = values();
        let mut m = controls_hd(&mut v);
        v.bindings = b;
        assert_eq!(m.status_line(&v.bindings), "Also used by Reload");
        select(&mut m, &mut v, "jump");
        assert_eq!(m.status_line(&v.bindings), "This action has no key");
    }

    /// `Client::frame`'s use of `HeldInputs`: what closed the menu does not reach the game.
    #[test]
    fn closing_the_menu_does_not_jump_or_shoot() {
        use lg_engine::HeldInputs;
        // The menu's action, the inputs still down in that frame.
        let closings: [(&[&str], &[&str]); 3] = [
            (&["Space"], &["Space"]),                // Space on Resume
            (&["Escape"], &["Escape", "MouseLeft"]), // Escape while the button is down
            (&["Enter"], &["Enter", "KeyW", "Space"]),
        ];
        for (pressed, down) in closings {
            let mut v = values();
            let mut m = opened_hd();
            assert_eq!(frame(&mut m, &mut v, pressed, None), MenuAction::Resume);
            let mut held = HeldInputs::default();
            held.ignore_held(|n| down.contains(&n));
            let play = |held: &HeldInputs| {
                v.bindings
                    .frame_input(Vec2::ZERO, |n| down.contains(&n) && !held.is_ignored(n))
            };
            held.update(|n| down.contains(&n), |_| false);
            assert_eq!(play(&held), lg_engine::FrameInput::default());
            held.update(|_| false, |_| false);
            assert_ne!(
                play(&held),
                lg_engine::FrameInput::default(),
                "a new press works"
            );
        }
    }

    #[test]
    fn layout_fits_small_and_large_screens() {
        for size in [(960, 540), (1280, 720), (1920, 1080), (3840, 2160)] {
            for page in [Page::Main, Page::Settings, Page::Controls] {
                let l = layout(page, size);
                let max = l.panel.min + l.panel.size;
                assert!(
                    max.x <= size.0 as f32 && max.y <= size.1 as f32,
                    "{size:?} {page:?}"
                );
                // Rows don't overlap, and the longest values fit between the arrows.
                for w in l.rows.windows(2) {
                    assert!(w[0].rect.min.y + w[0].rect.size.y <= w[1].rect.min.y + 0.01);
                }
                for v in l.rows.iter().filter_map(|r| r.value) {
                    assert!(text_size("Performance", l.ui).x <= v.value.size.x);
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
