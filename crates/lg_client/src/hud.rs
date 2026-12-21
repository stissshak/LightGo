//! The in-game HUD: what to show ([`HudState`]) and how it looks ([`build_overlay`]).
//!
//! Immediate mode (see `lg_render::Overlay`): every frame we describe the whole HUD from
//! scratch out of plain data, and the renderer draws it on top of the ray traced frame.
//! The HUD keeps no state of its own besides the status-line switch and the FPS/status
//! text that [`Hud`] refreshes once per second.
//!
//! Gameplay data (health, ammo, hit marker, kill feed, death screen) comes from the
//! session each frame ([`Session::fill_hud`](crate::session::Session::fill_hud); online
//! that's `lg_game::CombatHud` converted in `net_game.rs`). Offline there are no weapons
//! yet, so it shows the crosshair and the status line; `LIGHTGO_HUD_DEMO=1` fills every field with demo values for
//! screenshots (`LIGHTGO_HUD_DEMO=dead` shows the death screen instead).
//!
//! Layout is in screen pixels, recomputed every frame from the current window size, with
//! an integer UI scale (1 up to 1079 px high, 2 at 1080p, 3 at 1620p, 4 at 4K) so the bitmap
//! font and the 1-pixel outlines stay crisp.

use lg_math::Vec2;
use lg_render::{Anchor, Color, Overlay, text_size};

/// How long the hit marker stays visible after a hit, seconds.
const HIT_MARKER_SECS: f32 = 0.35;
/// Kill feed entries shown at once (the newest ones).
const KILL_FEED_LINES: usize = 5;

/// Everything the HUD shows. Plain data, filled by the game each frame.
#[derive(Debug, Clone, PartialEq)]
pub struct HudState {
    pub health: f32,
    /// 0 = no health data yet: the health bar is hidden.
    pub max_health: f32,
    pub ammo_in_mag: u32,
    pub ammo_reserve: u32,
    /// Armor points; 0 = no armor: the armor line is hidden.
    pub armor: f32,
    pub reloading: bool,
    /// Empty = no weapon: the ammo counter is hidden.
    pub weapon_name: String,
    pub alive: bool,
    /// While dead: seconds until respawn.
    pub respawn_in_secs: f32,
    /// Seconds since we last hit someone, `None` if never (or long ago).
    pub hit_marker_age: Option<f32>,
    /// Kill messages, oldest first; the last [`KILL_FEED_LINES`] are shown.
    pub kill_feed: Vec<String>,
    /// Network status text (e.g. "online 127.0.0.1:27015 | rtt 42 ms") or the mode.
    pub net_status: String,
    pub fps: f32,
    /// Show the FPS / network line (the client hides it: the perf overlay has it).
    pub show_status: bool,
    /// The game mode's one-line state, top center ("Deathmatch  WARMUP  0:07"); empty =
    /// no mode: hidden.
    pub match_line: String,
    /// Scoreboard lines (`lg_game::Scoreboard::lines`), shown while
    /// [`HudState::show_scoreboard`] (Tab held, or the match just ended).
    pub scoreboard: Vec<String>,
    pub show_scoreboard: bool,
}

impl HudState {
    /// What we can show today, without gameplay data: crosshair and status line.
    #[must_use]
    pub fn placeholder(fps: f32, net_status: &str) -> Self {
        Self {
            health: 0.0,
            max_health: 0.0,
            ammo_in_mag: 0,
            ammo_reserve: 0,
            armor: 0.0,
            reloading: false,
            weapon_name: String::new(),
            alive: true,
            respawn_in_secs: 0.0,
            hit_marker_age: None,
            kill_feed: Vec::new(),
            net_status: net_status.to_owned(),
            fps,
            show_status: true,
            match_line: String::new(),
            scoreboard: Vec::new(),
            show_scoreboard: false,
        }
    }

    /// Every field filled with plausible values, for screenshots and layout work. `time`
    /// (seconds) animates the hit marker; `dead` shows the death screen.
    #[must_use]
    pub fn demo(time: f32, fps: f32, net_status: &str, dead: bool) -> Self {
        Self {
            health: if dead { 0.0 } else { 72.0 },
            max_health: 100.0,
            ammo_in_mag: 23,
            ammo_reserve: 90,
            armor: 50.0,
            reloading: false,
            weapon_name: "Rifle".to_owned(),
            alive: !dead,
            respawn_in_secs: 2.4,
            // A hit every second: the marker fades over HIT_MARKER_SECS, then disappears.
            hit_marker_age: Some(time.rem_euclid(1.0) * 0.4),
            kill_feed: [
                "Bot1 killed Bot2",
                "Bot3 killed Bot4",
                "You killed Bot1",
                "Bot2 killed You",
                "You killed Bot3",
                "Bot4 killed Bot2",
            ]
            .map(str::to_owned)
            .to_vec(),
            net_status: net_status.to_owned(),
            fps,
            show_status: true,
            match_line: "Deathmatch  #1  PLAYING  4:32  (to 20)".to_owned(),
            scoreboard: Vec::new(),
            show_scoreboard: false,
        }
    }
}

/// The HUD's runtime bits owned by the client: demo mode, the status-line switch and the
/// once-per-second stats.
#[derive(Debug, Clone, PartialEq)]
pub struct Hud {
    /// `LIGHTGO_HUD_DEMO`: `None` = real data, `Some(dead)` = demo values.
    demo: Option<bool>,
    show_status: bool,
    fps: f32,
    net_status: String,
}

impl Hud {
    /// Read `LIGHTGO_HUD_DEMO` (`1` = demo values, `dead` = demo death screen).
    #[must_use]
    pub fn from_env() -> Self {
        let demo = match std::env::var("LIGHTGO_HUD_DEMO").as_deref() {
            Ok("" | "0") | Err(_) => None,
            Ok("dead") => Some(true),
            Ok(_) => Some(false),
        };
        Self {
            demo,
            show_status: true,
            fps: 0.0,
            net_status: String::new(),
        }
    }

    /// Show/hide the HUD's own FPS + status line. The client keeps it hidden: the perf
    /// overlay (`perf.rs`, F3) draws that line now, with frame time and 1% low.
    pub fn set_status_shown(&mut self, shown: bool) {
        self.show_status = shown;
    }

    /// New FPS and status text (call about once per second).
    pub fn set_stats(&mut self, fps: f32, net_status: String) {
        self.fps = fps;
        self.net_status = net_status;
    }

    /// This frame's HUD for a `size` (width, height) pixel screen. `fill` adds the
    /// game's data (not used in demo mode).
    #[must_use]
    pub fn overlay(
        &self,
        time: f32,
        size: (u32, u32),
        fill: impl FnOnce(&mut HudState),
    ) -> Overlay {
        let mut state = match self.demo {
            Some(dead) => HudState::demo(time, self.fps, &self.net_status, dead),
            None => {
                let mut s = HudState::placeholder(self.fps, &self.net_status);
                fill(&mut s);
                s
            }
        };
        state.show_status = self.show_status;
        build_overlay(&state, size)
    }
}

/// Integer UI scale for a screen `height` pixels tall: 1 below 1080p, 2 from 1080p, 3
/// from 1620p, 4 at 4K. Integer, so font pixels and outlines map to whole screen pixels.
fn ui_scale(height: u32) -> u32 {
    (height / 540).max(1)
}

/// Build the whole HUD for `hud` on a `size` (width, height) pixel screen.
#[must_use]
pub fn build_overlay(hud: &HudState, size: (u32, u32)) -> Overlay {
    let mut o = Overlay::new(size.0, size.1);
    let ui = ui_scale(size.1);
    let px = ui as f32; // one "UI pixel" in screen pixels
    let margin = Vec2::splat(16.0 * px);

    if hud.alive {
        crosshair(&mut o, px);
        if let Some(age) = hud.hit_marker_age.filter(|&a| a < HIT_MARKER_SECS) {
            hit_marker(&mut o, px, 1.0 - age / HIT_MARKER_SECS);
        }
    } else {
        death_screen(&mut o, ui, hud.respawn_in_secs);
    }
    if hud.max_health > 0.0 {
        health(&mut o, ui, margin, hud.health, hud.max_health);
        if hud.armor > 0.0 {
            armor(&mut o, ui, margin, hud.armor);
        }
    }
    if !hud.weapon_name.is_empty() {
        ammo(&mut o, ui, margin, hud);
    }
    kill_feed(&mut o, ui, margin, &hud.kill_feed);
    if !hud.match_line.is_empty() {
        let size = text_size(&hud.match_line, ui);
        // Below the perf overlay's two lines (F3), which start at the top left.
        let pos = o.anchored(Anchor::Top, size, Vec2::new(0.0, 40.0 * px));
        panel(&mut o, pos, size, px);
        o.text_shadowed(pos, &hud.match_line, ui, Color::rgb(0.9, 0.9, 0.9));
    }
    if hud.show_scoreboard && !hud.scoreboard.is_empty() {
        scoreboard(&mut o, ui, &hud.scoreboard);
    }
    if hud.show_status {
        // 0 = not measured yet (the first second).
        let fps = if hud.fps > 0.0 {
            format!("{:.0}", hud.fps)
        } else {
            "--".to_owned()
        };
        let line = format!("{fps} FPS | {}", hud.net_status);
        let pos = o.anchored(Anchor::TopLeft, text_size(&line, ui), Vec2::splat(8.0 * px));
        panel(&mut o, pos, text_size(&line, ui), px);
        o.text_shadowed(pos, &line, ui, Color::rgb(0.85, 0.85, 0.85));
    }
    o
}

/// The top-right label saying which renderer is on screen (docs/learn/27): `REFERENCE
/// 128 spp` (with the cap, if any) in reference mode, plus `DIFFUSE INDIRECT` in the GI
/// view; `REAL-TIME DIFFUSE INDIRECT (DDGI)` for the real-time GI view; `None` (no label)
/// for the normal real-time image. `reference`: the renderer's sample count, `None` when
/// the reference mode is off.
#[must_use]
pub fn render_mode_text(reference: Option<u32>, max_samples: u32, gi_view: bool) -> Option<String> {
    match (reference, gi_view) {
        (Some(spp), _) => {
            let cap = if max_samples > 0 {
                format!(" / {max_samples}")
            } else {
                String::new()
            };
            let gi = if gi_view { " | DIFFUSE INDIRECT" } else { "" };
            Some(format!("REFERENCE {spp}{cap} spp{gi}"))
        }
        (None, true) => Some("REAL-TIME | DIFFUSE INDIRECT (DDGI)".to_owned()),
        (None, false) => None,
    }
}

/// Draw [`render_mode_text`] in the top-right corner of a `size` screen, below the perf
/// overlay's status line (which may run the whole width).
pub fn render_mode_label(o: &mut Overlay, size: (u32, u32), text: &str) {
    let ui = ui_scale(size.1);
    let px = ui as f32;
    let text_px = text_size(text, ui);
    let pos = o.anchored(Anchor::TopRight, text_px, Vec2::new(8.0 * px, 40.0 * px));
    panel(o, pos, text_px, px);
    o.text_shadowed(pos, text, ui, Color::rgb(1.0, 0.85, 0.3));
}

/// Translucent dark box behind `size` at `pos`, padded by 4 UI pixels, so text reads over
/// any background.
fn panel(o: &mut Overlay, pos: Vec2, size: Vec2, px: f32) {
    let pad = Vec2::splat(4.0 * px);
    o.rect(pos - pad, size + 2.0 * pad, Color::BLACK.with_alpha(0.45));
}

/// Four bars around the screen center with a gap in the middle, each with a dark outline
/// so it stays visible on white walls and dark corners alike.
fn crosshair(o: &mut Overlay, px: f32) {
    let c = o.center();
    let gap = 4.0 * px;
    let len = 8.0 * px;
    let t = 2.0 * px; // thickness; even, so a bar centered on `c` covers whole pixels
    let bars = [
        (Vec2::new(c.x + gap, c.y - t / 2.0), Vec2::new(len, t)), // right
        (Vec2::new(c.x - gap - len, c.y - t / 2.0), Vec2::new(len, t)), // left
        (Vec2::new(c.x - t / 2.0, c.y + gap), Vec2::new(t, len)), // down
        (Vec2::new(c.x - t / 2.0, c.y - gap - len), Vec2::new(t, len)), // up
    ];
    // Outlines first (painter's order: later shapes cover earlier ones).
    for (min, size) in bars {
        o.rect(
            min - Vec2::splat(px),
            size + Vec2::splat(2.0 * px),
            Color::BLACK.with_alpha(0.7),
        );
    }
    for (min, size) in bars {
        o.rect(min, size, Color::WHITE);
    }
}

/// An X around the crosshair, `opacity` 1 (just hit) fading to 0.
fn hit_marker(o: &mut Overlay, px: f32, opacity: f32) {
    let c = o.center();
    let (inner, outer) = (7.0 * px, 14.0 * px);
    for (sx, sy) in [(1.0, 1.0), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
        let dir = Vec2::new(sx, sy) * std::f32::consts::FRAC_1_SQRT_2;
        let (a, b) = (c + dir * inner, c + dir * outer);
        o.line(a, b, 4.0 * px, Color::BLACK.with_alpha(0.6 * opacity));
        o.line(a, b, 2.0 * px, Color::WHITE.with_alpha(opacity));
    }
}

/// Health bar and number, bottom-left.
fn health(o: &mut Overlay, ui: u32, margin: Vec2, health: f32, max: f32) {
    let px = ui as f32;
    let frac = (health / max).clamp(0.0, 1.0);
    let bar = Vec2::new(200.0 * px, 14.0 * px);
    let number = format!("{:.0}", health.max(0.0).ceil());
    let number_size = text_size(&number, 3 * ui);
    let label_size = text_size("HP", ui);
    // Row: [HP][bar] [number], bottom-aligned at the margin.
    let row = Vec2::new(
        label_size.x + 8.0 * px + bar.x + 12.0 * px + number_size.x,
        number_size.y,
    );
    let pos = o.anchored(Anchor::BottomLeft, row, margin);
    panel(o, pos, row, px);

    let bar_pos = Vec2::new(
        pos.x + label_size.x + 8.0 * px,
        pos.y + (row.y - bar.y) / 2.0,
    );
    o.text_shadowed(
        Vec2::new(pos.x, pos.y + (row.y - label_size.y) / 2.0),
        "HP",
        ui,
        Color::rgb(0.8, 0.8, 0.8),
    );
    // Green when healthy, through yellow, to red when low.
    let color = if frac > 0.5 {
        Color::rgb(2.0 * (1.0 - frac), 0.85, 0.2)
    } else {
        Color::rgb(0.95, 1.7 * frac, 0.15)
    };
    o.rect(bar_pos, bar, Color::BLACK.with_alpha(0.5));
    o.rect(bar_pos, Vec2::new((bar.x * frac).round(), bar.y), color);
    o.rect_outline(bar_pos, bar, px, Color::WHITE.with_alpha(0.8));
    o.text_shadowed(
        Vec2::new(bar_pos.x + bar.x + 12.0 * px, pos.y),
        &number,
        3 * ui,
        Color::WHITE,
    );
}

/// Armor number, bottom-left just above the health bar (blue, like the armor pickups).
fn armor(o: &mut Overlay, ui: u32, margin: Vec2, armor: f32) {
    let px = ui as f32;
    let number = format!("{:.0}", armor.max(0.0));
    let number_size = text_size(&number, 2 * ui);
    let label_size = text_size("AR", ui);
    let row = Vec2::new(label_size.x + 8.0 * px + number_size.x, number_size.y);
    // Above the health row (3x text height plus a gap).
    let health_row = text_size("0", 3 * ui).y;
    let pos = o.anchored(
        Anchor::BottomLeft,
        row,
        margin + Vec2::new(0.0, health_row + 10.0 * px),
    );
    panel(o, pos, row, px);
    o.text_shadowed(
        Vec2::new(pos.x, pos.y + (row.y - label_size.y) / 2.0),
        "AR",
        ui,
        Color::rgb(0.8, 0.8, 0.8),
    );
    o.text_shadowed(
        Vec2::new(pos.x + label_size.x + 8.0 * px, pos.y),
        &number,
        2 * ui,
        Color::rgb(0.45, 0.65, 1.0),
    );
}

/// Magazine / reserve ammo and weapon name, bottom-right.
fn ammo(o: &mut Overlay, ui: u32, margin: Vec2, hud: &HudState) {
    let px = ui as f32;
    let count = format!("{} / {}", hud.ammo_in_mag, hud.ammo_reserve);
    let count_size = text_size(&count, 3 * ui);
    let pos = o.anchored(Anchor::BottomRight, count_size, margin);
    let label = if hud.reloading {
        format!("{}  RELOADING", hud.weapon_name)
    } else {
        hud.weapon_name.clone()
    };
    let label_size = text_size(&label, ui);
    let label_pos = Vec2::new(
        pos.x + count_size.x - label_size.x,
        pos.y - label_size.y - 6.0 * px,
    );
    let all_min = Vec2::new(pos.x.min(label_pos.x), label_pos.y);
    panel(o, all_min, pos + count_size - all_min, px);
    let low = hud.ammo_in_mag <= 5;
    let color = if low {
        Color::rgb(1.0, 0.35, 0.25)
    } else {
        Color::WHITE
    };
    o.text_shadowed(pos, &count, 3 * ui, color);
    let label_color = if hud.reloading {
        Color::YELLOW
    } else {
        Color::rgb(0.8, 0.8, 0.8)
    };
    o.text_shadowed(label_pos, &label, ui, label_color);
}

/// The newest kill messages, top-right, newest at the bottom.
fn kill_feed(o: &mut Overlay, ui: u32, margin: Vec2, feed: &[String]) {
    let px = ui as f32;
    let start = feed.len().saturating_sub(KILL_FEED_LINES);
    // 8 px glyphs + 4 px panel padding above and below + 2 px gap: panels never overlap
    // (overlapping translucent panels would visibly double-darken).
    let line_step = 18.0 * px;
    for (i, line) in feed[start..].iter().enumerate() {
        let size = text_size(line, ui);
        let mut pos = o.anchored(Anchor::TopRight, size, margin);
        pos.y += i as f32 * line_step;
        panel(o, pos, size, px);
        // Lines mentioning the local player stand out.
        let color = if line.contains("You") {
            Color::rgb(1.0, 0.85, 0.3)
        } else {
            Color::WHITE
        };
        o.text_shadowed(pos, line, ui, color);
    }
}

/// The scoreboard (Tab): one panel in the middle of the screen, header line in yellow,
/// our own row (marked `*` by `lg_game::Scoreboard::lines`) highlighted.
fn scoreboard(o: &mut Overlay, ui: u32, lines: &[String]) {
    let px = ui as f32;
    let scale = 2 * ui;
    let line_step = 12.0 * 2.0 * px;
    let width = lines
        .iter()
        .map(|l| text_size(l, scale).x)
        .fold(0.0, f32::max);
    let size = Vec2::new(width, line_step * lines.len() as f32 - 4.0 * 2.0 * px);
    let pos = o.anchored(Anchor::Center, size, Vec2::ZERO);
    let pad = Vec2::splat(8.0 * px);
    o.rect(pos - pad, size + 2.0 * pad, Color::BLACK.with_alpha(0.6));
    for (i, line) in lines.iter().enumerate() {
        let color = if i == 0 {
            Color::rgb(1.0, 0.85, 0.3)
        } else if line.contains('*') {
            Color::rgb(0.5, 1.0, 0.6)
        } else {
            Color::WHITE
        };
        let at = Vec2::new(pos.x, pos.y + i as f32 * line_step).round();
        o.text_shadowed(at, line, scale, color);
    }
}

/// Dimmed screen with "You died" and the respawn countdown in the middle.
fn death_screen(o: &mut Overlay, ui: u32, respawn_in: f32) {
    let px = ui as f32;
    o.rect(Vec2::ZERO, o.size(), Color::rgba(0.25, 0.0, 0.0, 0.35));
    let title = "You died";
    let title_size = text_size(title, 5 * ui);
    let line = format!("Respawn in {:.0}", respawn_in.max(0.0).ceil());
    let line_size = text_size(&line, 2 * ui);
    let gap = 12.0 * px;
    let block = Vec2::new(
        title_size.x.max(line_size.x),
        title_size.y + gap + line_size.y,
    );
    let top = o.anchored(Anchor::Center, block, Vec2::ZERO);
    let title_pos = Vec2::new((o.size().x - title_size.x) / 2.0, top.y).round();
    let line_pos = Vec2::new((o.size().x - line_size.x) / 2.0, top.y + title_size.y + gap).round();
    o.text_shadowed(title_pos, title, 5 * ui, Color::rgb(0.95, 0.2, 0.2));
    o.text_shadowed(line_pos, &line, 2 * ui, Color::WHITE);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All vertex positions of an overlay.
    fn positions(o: &Overlay) -> Vec<Vec2> {
        o.vertices().iter().map(|v| Vec2::from(v.pos)).collect()
    }

    #[test]
    fn render_mode_labels() {
        assert_eq!(render_mode_text(None, 0, false), None);
        assert_eq!(
            render_mode_text(Some(37), 0, false).as_deref(),
            Some("REFERENCE 37 spp")
        );
        assert_eq!(
            render_mode_text(Some(64), 1024, true).as_deref(),
            Some("REFERENCE 64 / 1024 spp | DIFFUSE INDIRECT")
        );
        assert!(render_mode_text(None, 0, true).unwrap().contains("DDGI"));
    }

    #[test]
    fn ui_scale_steps() {
        assert_eq!(ui_scale(720), 1);
        assert_eq!(ui_scale(1079), 1);
        assert_eq!(ui_scale(1080), 2);
        assert_eq!(ui_scale(1440), 2);
        assert_eq!(ui_scale(2160), 4);
    }

    #[test]
    fn placeholder_draws_crosshair_and_status_only() {
        let hud = HudState::placeholder(60.0, "offline");
        let o = build_overlay(&hud, (1280, 720));
        assert!(!o.is_empty());
        // Crosshair: 4 outlines + 4 bars = 8 quads, symmetric around the center (640, 360).
        let crosshair: Vec<Vec2> = positions(&o)[..8 * 6].to_vec();
        let (min, max) = crosshair
            .iter()
            .fold((Vec2::MAX, Vec2::MIN), |(lo, hi), &p| {
                (lo.min(p), hi.max(p))
            });
        assert_eq!((min + max) / 2.0, Vec2::new(640.0, 360.0));
        // Nothing in the bottom half besides the crosshair (no health/ammo without data).
        assert!(positions(&o).iter().all(|p| p.y < 400.0));
        // F3 off: only the crosshair is left.
        let hidden = build_overlay(
            &HudState {
                show_status: false,
                ..hud
            },
            (1280, 720),
        );
        assert_eq!(hidden.vertices().len(), 8 * 6);
    }

    #[test]
    fn demo_hud_stays_on_screen() {
        for dead in [false, true] {
            for size in [(1280, 720), (960, 540), (1920, 1080)] {
                let hud = HudState::demo(0.1, 144.0, "online 127.0.0.1:27015", dead);
                let o = build_overlay(&hud, size);
                let screen = Vec2::new(size.0 as f32, size.1 as f32);
                for p in positions(&o) {
                    assert!(
                        p.cmpge(Vec2::ZERO).all() && p.cmple(screen).all(),
                        "{p} off a {size:?} screen (dead: {dead})"
                    );
                }
            }
        }
    }

    #[test]
    fn hit_marker_fades_out() {
        let mut hud = HudState::placeholder(60.0, "");
        hud.show_status = false;
        let base = build_overlay(&hud, (1280, 720)).vertices().len();
        hud.hit_marker_age = Some(0.0);
        let fresh = build_overlay(&hud, (1280, 720));
        // 4 strokes, each an outline line + a white line.
        assert_eq!(fresh.vertices().len(), base + 8 * 6);
        assert_eq!(fresh.vertices().last().unwrap().color[3], 1.0);
        hud.hit_marker_age = Some(HIT_MARKER_SECS / 2.0);
        let half = build_overlay(&hud, (1280, 720));
        assert!((half.vertices().last().unwrap().color[3] - 0.5).abs() < 1e-6);
        hud.hit_marker_age = Some(HIT_MARKER_SECS);
        assert_eq!(build_overlay(&hud, (1280, 720)).vertices().len(), base);
    }

    #[test]
    fn dead_hides_crosshair_and_shows_last_five_kills() {
        let mut hud = HudState::demo(0.0, 60.0, "", true);
        hud.show_status = false;
        hud.hit_marker_age = Some(0.0);
        let o = build_overlay(&hud, (1280, 720));
        // First quad: the full-screen death tint.
        let first: Vec<Vec2> = positions(&o)[..6].to_vec();
        assert!(first.contains(&Vec2::ZERO) && first.contains(&Vec2::new(1280.0, 720.0)));
        // The crosshair's right bar starts at center + (gap, -thickness / 2) when alive,
        // and is gone when dead.
        let right_bar = Vec2::new(644.0, 359.0);
        assert!(!positions(&o).contains(&right_bar));
        let alive = build_overlay(
            &HudState {
                alive: true,
                ..hud.clone()
            },
            (1280, 720),
        );
        assert!(positions(&alive).contains(&right_bar));
        // Kill feed: 6 messages, the oldest one is not drawn. Each line has a panel and
        // shadowed text; just check that the first message's text width is never used.
        let six = HudState::demo(0.0, 60.0, "", false);
        let mut five = six.clone();
        five.kill_feed.remove(0);
        assert_eq!(
            build_overlay(&six, (1280, 720)).vertices().len(),
            build_overlay(&five, (1280, 720)).vertices().len()
        );
    }
}
