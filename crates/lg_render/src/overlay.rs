//! The 2D overlay (HUD, debug text) drawing API: pure CPU, no Vulkan in this file.
//!
//! **Immediate mode**: every frame the caller builds a fresh [`Overlay`] (or clears and
//! refills one it keeps), adding shapes in screen pixels, and passes it to
//! [`crate::Renderer::render_frame`] through [`crate::FrameParams::overlay`]. Nothing is
//! retained between frames: no widget objects, no IDs, no "remove" calls. To stop drawing
//! something, stop adding it. It is the simplest possible UI model and plenty for a HUD.
//!
//! Coordinates: pixels, origin at the **top-left** corner of the window, +x right, +y down
//! (the convention of every 2D API and image format). [`Overlay::anchored`] computes
//! positions relative to corners/edges/center, so a HUD follows the window when it is
//! resized.
//!
//! Everything (rectangles, lines, glyphs) becomes textured triangles ([`OverlayVertex`],
//! six per quad), drawn in the order they were added: later shapes are drawn *over* earlier
//! ones (the painter's algorithm, no depth buffer). `overlay_pass.rs` uploads and draws
//! them. See `docs/learn/08-overlay-and-hud.md`.

use lg_math::Vec2;

use crate::font;

/// An RGBA color as you would pick it in an image editor or write it in CSS: red, green
/// and blue are **sRGB-encoded** (0..1), alpha is opacity (0 = invisible, 1 = opaque).
///
/// The renderer converts to linear light for the GPU (see [`Color::to_linear`] and
/// `docs/learn/08-overlay-and-hud.md`), so an opaque `Color::rgb(0.5, 0.5, 0.5)` shows up
/// on screen as exactly 50% grey (byte 128), the same as `#808080` anywhere else.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const WHITE: Self = Self::rgb(1.0, 1.0, 1.0);
    pub const BLACK: Self = Self::rgb(0.0, 0.0, 0.0);
    pub const RED: Self = Self::rgb(1.0, 0.0, 0.0);
    pub const GREEN: Self = Self::rgb(0.0, 1.0, 0.0);
    pub const YELLOW: Self = Self::rgb(1.0, 1.0, 0.0);
    pub const TRANSPARENT: Self = Self::rgba(0.0, 0.0, 0.0, 0.0);

    /// Opaque sRGB color, components 0..1.
    #[must_use]
    pub const fn rgb(r: f32, g: f32, b: f32) -> Self {
        Self { r, g, b, a: 1.0 }
    }

    /// sRGB color with opacity, components 0..1.
    #[must_use]
    pub const fn rgba(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// From 8-bit values, e.g. `Color::rgba8(0xFF, 0x80, 0x00, 0xFF)` for `#FF8000`.
    #[must_use]
    pub fn rgba8(r: u8, g: u8, b: u8, a: u8) -> Self {
        let f = |v: u8| f32::from(v) / 255.0;
        Self::rgba(f(r), f(g), f(b), f(a))
    }

    /// The same color with opacity `a` (0..1).
    #[must_use]
    pub const fn with_alpha(self, a: f32) -> Self {
        Self { a, ..self }
    }

    /// Linear-light RGBA for the GPU: rgb decoded from sRGB, alpha unchanged (alpha is a
    /// mixing weight, not a brightness, so it has no transfer curve).
    #[must_use]
    pub fn to_linear(self) -> [f32; 4] {
        [
            srgb_to_linear(self.r),
            srgb_to_linear(self.g),
            srgb_to_linear(self.b),
            self.a.clamp(0.0, 1.0),
        ]
    }
}

/// Decode one sRGB-encoded component (0..1, clamped) to linear light: the exact inverse of
/// the curve an `*_SRGB` image format applies when it is written.
///
/// Why: monitors expect sRGB-encoded values, which spend more of the 256 steps on dark
/// tones (where our eyes are sensitive). Shaders, blending and lighting want *linear*
/// values (twice the number = twice the light). An `*_SRGB` swapchain does the
/// linear -> sRGB step in hardware on every write, so we must hand it linear values: a
/// designer's sRGB 0.5 is linear ~0.214, which the hardware turns back into 0.5 (byte 128).
#[must_use]
pub fn srgb_to_linear(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Where on the screen (or inside a box) something is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchor {
    TopLeft,
    Top,
    TopRight,
    Left,
    Center,
    Right,
    BottomLeft,
    Bottom,
    BottomRight,
}

impl Anchor {
    /// Fractions (0, 0.5 or 1) of the free space on each axis: `TopLeft` = (0, 0),
    /// `Center` = (0.5, 0.5), `BottomRight` = (1, 1).
    #[must_use]
    pub fn factors(self) -> Vec2 {
        let (x, y) = match self {
            Self::TopLeft => (0.0, 0.0),
            Self::Top => (0.5, 0.0),
            Self::TopRight => (1.0, 0.0),
            Self::Left => (0.0, 0.5),
            Self::Center => (0.5, 0.5),
            Self::Right => (1.0, 0.5),
            Self::BottomLeft => (0.0, 1.0),
            Self::Bottom => (0.5, 1.0),
            Self::BottomRight => (1.0, 1.0),
        };
        Vec2::new(x, y)
    }

    /// Top-left corner of an item of size `item` placed at this anchor of a `container`
    /// of size `container`, moved *inward* by `margin` pixels (on a centered axis the
    /// margin is ignored). The result is rounded to whole pixels so text stays crisp.
    ///
    /// Example: `Anchor::BottomRight.place(screen, Vec2::new(100.0, 20.0), Vec2::splat(16.0))`
    /// puts a 100x20 box 16 px from the right and bottom edges.
    #[must_use]
    pub fn place(self, container: Vec2, item: Vec2, margin: Vec2) -> Vec2 {
        let f = self.factors();
        // 0 -> +margin (push right/down), 1 -> -margin (push left/up), 0.5 -> 0.
        let inward = (Vec2::ONE - 2.0 * f) * margin;
        ((container - item) * f + inward).round()
    }
}

/// One corner of an overlay triangle, exactly as the vertex shader reads it
/// (`shaders/overlay.vert`, attribute locations 0, 1, 2). 32 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayVertex {
    /// Screen position in pixels (top-left origin).
    pub pos: [f32; 2],
    /// Atlas texture coordinate (0..1).
    pub uv: [f32; 2],
    /// Linear RGBA (already converted from the caller's sRGB [`Color`]).
    pub color: [f32; 4],
}

/// One frame's worth of 2D shapes. See the module docs.
#[derive(Debug, Clone, PartialEq)]
pub struct Overlay {
    size: Vec2,
    vertices: Vec<OverlayVertex>,
}

impl Overlay {
    /// An empty overlay for a screen of `width` x `height` pixels (use
    /// [`crate::Renderer::surface_size`]). The size is only used by the layout helpers.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            size: Vec2::new(width as f32, height as f32),
            vertices: Vec::new(),
        }
    }

    /// Remove every shape and set a new screen size, keeping the allocation (for callers
    /// that reuse one `Overlay` across frames).
    pub fn clear(&mut self, width: u32, height: u32) {
        self.size = Vec2::new(width as f32, height as f32);
        self.vertices.clear();
    }

    /// The screen size given to [`Overlay::new`].
    #[must_use]
    pub fn size(&self) -> Vec2 {
        self.size
    }

    /// The screen center, rounded to whole pixels.
    #[must_use]
    pub fn center(&self) -> Vec2 {
        (self.size * 0.5).round()
    }

    /// Top-left corner for an item of size `item` at `anchor` of the screen, `margin` px
    /// inward (see [`Anchor::place`]).
    #[must_use]
    pub fn anchored(&self, anchor: Anchor, item: Vec2, margin: Vec2) -> Vec2 {
        anchor.place(self.size, item, margin)
    }

    /// The triangles built so far (6 vertices per quad), in drawing order.
    #[must_use]
    pub fn vertices(&self) -> &[OverlayVertex] {
        &self.vertices
    }

    /// True if nothing was added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.vertices.is_empty()
    }

    /// A filled axis-aligned rectangle with top-left corner `min` and size `size`.
    pub fn rect(&mut self, min: Vec2, size: Vec2, color: Color) {
        if size.x <= 0.0 || size.y <= 0.0 || color.a <= 0.0 {
            return;
        }
        let uv = font::solid_uv();
        let max = min + size;
        self.quad(
            [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)],
            [uv; 4],
            color,
        );
    }

    /// The outline of a rectangle: four bars of `thickness` px drawn *inside* the box
    /// `min..min + size` (so an outline and a fill of the same box line up exactly).
    pub fn rect_outline(&mut self, min: Vec2, size: Vec2, thickness: f32, color: Color) {
        let t = thickness.min(size.x * 0.5).min(size.y * 0.5);
        if t <= 0.0 {
            return;
        }
        // Top and bottom span the full width; left and right fill the gap between them,
        // so corners are not drawn twice (which would show with a transparent color).
        self.rect(min, Vec2::new(size.x, t), color);
        self.rect(
            Vec2::new(min.x, min.y + size.y - t),
            Vec2::new(size.x, t),
            color,
        );
        let side = Vec2::new(t, size.y - 2.0 * t);
        self.rect(Vec2::new(min.x, min.y + t), side, color);
        self.rect(Vec2::new(min.x + size.x - t, min.y + t), side, color);
    }

    /// A straight line from `a` to `b`, `thickness` px wide, with square (butt) ends at
    /// exactly `a` and `b`. Diagonal lines are not anti-aliased (edges are stair-stepped).
    pub fn line(&mut self, a: Vec2, b: Vec2, thickness: f32, color: Color) {
        let dir = (b - a).normalize_or_zero();
        if dir == Vec2::ZERO || thickness <= 0.0 || color.a <= 0.0 {
            return;
        }
        // The perpendicular of (x, y) is (-y, x); half the thickness on each side.
        let n = dir.perp() * (thickness * 0.5);
        let uv = font::solid_uv();
        self.quad([a + n, b + n, b - n, a - n], [uv; 4], color);
    }

    /// Draw `text` with its top-left corner at `pos`, each font pixel `scale` x `scale`
    /// screen pixels (`scale` 0 is treated as 1). `'\n'` starts a new line. Characters
    /// outside printable ASCII (32-126) are drawn as `?`. Returns the text's size (same
    /// as [`text_size`]).
    ///
    /// `pos` is rounded to whole pixels: glyph texels then line up exactly with screen
    /// pixels, which is what keeps nearest-filtered bitmap text sharp.
    pub fn text(&mut self, pos: Vec2, text: &str, scale: u32, color: Color) -> Vec2 {
        let scale = scale.max(1);
        let size = text_size(text, scale);
        if color.a <= 0.0 {
            return size;
        }
        let glyph = (font::GLYPH_SIZE * scale) as f32;
        let line_step = (font::LINE_HEIGHT * scale) as f32;
        let origin = pos.round();
        for (line_index, line) in text.split('\n').enumerate() {
            let y = origin.y + line_index as f32 * line_step;
            for (i, ch) in line.chars().enumerate() {
                if ch == ' ' {
                    continue; // blank glyph: skip the 6 vertices
                }
                let min = Vec2::new(origin.x + i as f32 * glyph, y);
                let max = min + Vec2::splat(glyph);
                let (uv0, uv1) = font::cell_uv(font::glyph_cell(ch));
                self.quad(
                    [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)],
                    [uv0, [uv1[0], uv0[1]], uv1, [uv0[0], uv1[1]]],
                    color,
                );
            }
        }
        size
    }

    /// [`Overlay::text`] with a 1-font-pixel dark shadow behind it (down-right), so it
    /// stays readable over bright and dark backgrounds alike.
    pub fn text_shadowed(&mut self, pos: Vec2, text: &str, scale: u32, color: Color) -> Vec2 {
        let offset = Vec2::splat(scale.max(1) as f32);
        self.text(
            pos + offset,
            text,
            scale,
            Color::BLACK.with_alpha(color.a * 0.8),
        );
        self.text(pos, text, scale, color)
    }

    /// Draw `text` (shadowed) at `anchor` of the screen, `margin` px inward. Returns its
    /// top-left corner.
    pub fn text_anchored(
        &mut self,
        anchor: Anchor,
        margin: Vec2,
        text: &str,
        scale: u32,
        color: Color,
    ) -> Vec2 {
        let pos = self.anchored(anchor, text_size(text, scale), margin);
        self.text_shadowed(pos, text, scale, color);
        pos
    }

    /// Two triangles (0, 1, 2) and (0, 2, 3) covering the quad with corners `p` (in
    /// order around the quad) and texture coordinates `uv`.
    fn quad(&mut self, p: [Vec2; 4], uv: [[f32; 2]; 4], color: Color) {
        let color = color.to_linear();
        for i in [0, 1, 2, 0, 2, 3] {
            self.vertices.push(OverlayVertex {
                pos: p[i].to_array(),
                uv: uv[i],
                color,
            });
        }
    }
}

/// Size in pixels of `text` at integer `scale` (0 is treated as 1), as drawn by
/// [`Overlay::text`]: use it to right-align or center text before drawing it.
#[must_use]
pub fn text_size(text: &str, scale: u32) -> Vec2 {
    let (w, h) = font::text_size(text, scale.max(1));
    Vec2::new(w as f32, h as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_decoding() {
        assert_eq!(srgb_to_linear(0.0), 0.0);
        assert_eq!(srgb_to_linear(1.0), 1.0);
        assert!((srgb_to_linear(0.5) - 0.214_04).abs() < 1e-4);
        // Linear segment near black.
        assert!((srgb_to_linear(0.04) - 0.04 / 12.92).abs() < 1e-7);
        // Out-of-range input is clamped.
        assert_eq!(srgb_to_linear(-1.0), 0.0);
        assert_eq!(srgb_to_linear(2.0), 1.0);
        // Round trip through the encoder the hardware applies: every 8-bit value survives.
        for byte in 0..=255_u8 {
            let linear = srgb_to_linear(f32::from(byte) / 255.0);
            let encoded = if linear <= 0.003_130_8 {
                linear * 12.92
            } else {
                1.055 * linear.powf(1.0 / 2.4) - 0.055
            };
            assert_eq!((encoded * 255.0).round() as u8, byte);
        }
    }

    #[test]
    fn color_to_linear_keeps_alpha() {
        let c = Color::rgba8(255, 128, 0, 128).to_linear();
        assert_eq!(c[0], 1.0);
        assert!((c[1] - 0.2158).abs() < 1e-3);
        assert_eq!(c[2], 0.0);
        assert!(
            (c[3] - 128.0 / 255.0).abs() < 1e-6,
            "alpha is not gamma-decoded"
        );
        assert_eq!(Color::WHITE.with_alpha(0.25).a, 0.25);
    }

    #[test]
    fn anchors_place_items() {
        let screen = Vec2::new(800.0, 600.0);
        let item = Vec2::new(100.0, 20.0);
        let m = Vec2::new(10.0, 5.0);
        assert_eq!(Anchor::TopLeft.place(screen, item, m), Vec2::new(10.0, 5.0));
        assert_eq!(
            Anchor::BottomRight.place(screen, item, m),
            Vec2::new(690.0, 575.0)
        );
        // Centered axes ignore the margin.
        assert_eq!(
            Anchor::Center.place(screen, item, m),
            Vec2::new(350.0, 290.0)
        );
        assert_eq!(Anchor::Top.place(screen, item, m), Vec2::new(350.0, 5.0));
        assert_eq!(Anchor::Left.place(screen, item, m), Vec2::new(10.0, 290.0));
        // Rounded to whole pixels (odd sizes would otherwise land on .5).
        assert_eq!(
            Anchor::Center.place(Vec2::new(801.0, 601.0), Vec2::new(10.0, 10.0), m),
            Vec2::new(396.0, 296.0)
        );
    }

    #[test]
    fn rect_makes_two_triangles() {
        let mut o = Overlay::new(800, 600);
        assert!(o.is_empty());
        o.rect(Vec2::new(10.0, 20.0), Vec2::new(30.0, 40.0), Color::RED);
        let v = o.vertices();
        assert_eq!(v.len(), 6);
        let pos: Vec<[f32; 2]> = v.iter().map(|v| v.pos).collect();
        assert_eq!(
            pos,
            [
                [10.0, 20.0],
                [40.0, 20.0],
                [40.0, 60.0],
                [10.0, 20.0],
                [40.0, 60.0],
                [10.0, 60.0]
            ]
        );
        // Solid shapes sample the solid atlas cell; colors are converted to linear.
        assert!(v.iter().all(|v| v.uv == font::solid_uv()));
        assert!(v.iter().all(|v| v.color == [1.0, 0.0, 0.0, 1.0]));
        // Degenerate or invisible shapes add nothing.
        o.rect(Vec2::ZERO, Vec2::new(0.0, 5.0), Color::RED);
        o.rect(Vec2::ZERO, Vec2::splat(5.0), Color::TRANSPARENT);
        o.line(Vec2::ONE, Vec2::ONE, 2.0, Color::RED);
        assert_eq!(o.vertices().len(), 6);
        o.clear(100, 100);
        assert!(o.is_empty());
        assert_eq!(o.size(), Vec2::new(100.0, 100.0));
    }

    #[test]
    fn outline_is_four_bars_inside_the_box() {
        let mut o = Overlay::new(800, 600);
        o.rect_outline(Vec2::new(0.0, 0.0), Vec2::new(10.0, 6.0), 2.0, Color::WHITE);
        assert_eq!(o.vertices().len(), 4 * 6);
        for v in o.vertices() {
            assert!((0.0..=10.0).contains(&v.pos[0]) && (0.0..=6.0).contains(&v.pos[1]));
        }
        // Total covered area: 2 bars 10x2 + 2 bars 2x2 = 48 = box minus the 6x2 hole.
        let area: f32 = o
            .vertices()
            .chunks(6)
            .map(|q| (q[2].pos[0] - q[0].pos[0]) * (q[2].pos[1] - q[0].pos[1]))
            .sum();
        assert_eq!(area, 48.0);
    }

    #[test]
    fn line_has_thickness() {
        let mut o = Overlay::new(800, 600);
        o.line(
            Vec2::new(0.0, 10.0),
            Vec2::new(20.0, 10.0),
            4.0,
            Color::WHITE,
        );
        let ys: Vec<f32> = o.vertices().iter().map(|v| v.pos[1]).collect();
        assert!(ys.iter().all(|&y| y == 8.0 || y == 12.0));
        let xs: Vec<f32> = o.vertices().iter().map(|v| v.pos[0]).collect();
        assert!(xs.iter().all(|&x| x == 0.0 || x == 20.0));
    }

    #[test]
    fn text_vertices() {
        let mut o = Overlay::new(800, 600);
        // Space is skipped; 2 visible glyphs at scale 2.
        let size = o.text(Vec2::new(10.4, 20.6), "A B", 2, Color::WHITE);
        assert_eq!(size, Vec2::new(48.0, 16.0));
        assert_eq!(o.vertices().len(), 2 * 6);
        // First glyph: rounded origin (10, 21), 16x16 quad with the 'A' cell's corners.
        let first = &o.vertices()[..6];
        assert_eq!(first[0].pos, [10.0, 21.0]);
        assert_eq!(first[2].pos, [26.0, 37.0]);
        let (uv0, uv1) = font::cell_uv(font::glyph_cell('A'));
        assert_eq!(first[0].uv, uv0);
        assert_eq!(first[2].uv, uv1);
        // 'B' is two advances to the right (after the space).
        assert_eq!(o.vertices()[6].pos, [10.0 + 2.0 * 16.0, 21.0]);
        // Second line starts LINE_HEIGHT * scale lower.
        let mut o = Overlay::new(800, 600);
        o.text(Vec2::ZERO, "a\nb", 1, Color::WHITE);
        assert_eq!(o.vertices()[6].pos, [0.0, 10.0]);
    }

    #[test]
    fn anchored_text_and_shadow() {
        let mut o = Overlay::new(800, 600);
        let pos = o.text_anchored(
            Anchor::BottomRight,
            Vec2::splat(10.0),
            "30 / 90",
            2,
            Color::WHITE,
        );
        // 7 characters x 16 px = 112 wide, 16 high.
        assert_eq!(pos, Vec2::new(800.0 - 10.0 - 112.0, 600.0 - 10.0 - 16.0));
        // 5 visible glyphs, each drawn twice (shadow first, then the text).
        assert_eq!(o.vertices().len(), 2 * 5 * 6);
        assert_eq!(o.vertices()[0].color[..3], [0.0, 0.0, 0.0]);
        assert_eq!(o.vertices()[30].color, [1.0; 4]);
    }
}
