//! The CPU side of drawing egui: texture bookkeeping, vertex conversion and clip
//! rectangles. Plain logic with no Vulkan, so it can be unit tested; `egui_pass.rs` does
//! the GPU work.
//!
//! ## egui's textures
//!
//! egui draws everything (text, icons, images) as textured triangles. It manages its
//! textures itself and tells the renderer what changed each frame in a
//! [`egui::TexturesDelta`]:
//!
//! - `set`: create a texture, or replace it whole (`pos: None`), or overwrite a
//!   *rectangle* of an existing one (`pos: Some([x, y])`). The font atlas grows this way:
//!   when a new glyph is needed (a new character, a new size) egui rasterizes just it and
//!   sends a small patch, instead of re-sending the whole atlas.
//! - `free`: textures that will not be used any more, after this frame.
//!
//! Sets must be applied *before* drawing the frame, frees *after*. A freed (or wholly
//! replaced) texture may still be read by a frame the GPU has not finished, so it is not
//! destroyed right away but *retired* into the current frame slot's list and destroyed
//! the next time that slot comes around, after its fence wait proved the GPU is done
//! ([`RetireQueue`]).

use std::collections::HashMap;

/// One step for the GPU side, derived from a [`egui::TexturesDelta`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextureOp {
    /// Create a new `width x height` texture (retiring an old one with that id) and fill
    /// all of it.
    Create {
        id: egui::TextureId,
        width: u32,
        height: u32,
        sampler: SamplerKey,
    },
    /// Overwrite the rectangle at `(x, y)` of the existing texture.
    Update {
        id: egui::TextureId,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    /// Retire the texture (after this frame).
    Free { id: egui::TextureId },
}

/// The sampler state a texture asks for. Few distinct combinations exist, so the GPU side
/// creates one `VkSampler` per key and shares it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SamplerKey {
    /// Linear (true) or nearest (false) when magnified.
    pub mag_linear: bool,
    /// Linear (true) or nearest (false) when minified.
    pub min_linear: bool,
    pub wrap: Wrap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Wrap {
    Clamp,
    Repeat,
    Mirror,
}

impl From<egui::TextureOptions> for SamplerKey {
    fn from(o: egui::TextureOptions) -> Self {
        Self {
            mag_linear: o.magnification == egui::TextureFilter::Linear,
            min_linear: o.minification == egui::TextureFilter::Linear,
            wrap: match o.wrap_mode {
                egui::TextureWrapMode::ClampToEdge => Wrap::Clamp,
                egui::TextureWrapMode::Repeat => Wrap::Repeat,
                egui::TextureWrapMode::MirroredRepeat => Wrap::Mirror,
            },
        }
    }
}

/// Turn a texture delta into GPU steps, given the size of each texture that exists now
/// (`known`). Patches of unknown textures or patches that do not fit are skipped with a
/// warning: egui never sends them, and skipping beats a GPU fault.
///
/// Returns the steps in order: every `set` (so the frame can draw with them), then every
/// `free`. The pixel data stays in `delta`; step `i < sets` belongs to `delta.set[i]`.
pub fn plan_texture_ops(
    delta: &egui::TexturesDelta,
    known: &HashMap<egui::TextureId, [u32; 2]>,
) -> Vec<Option<TextureOp>> {
    // Sizes as they will be after the steps planned so far (a texture can be created and
    // then patched within one accumulated delta).
    let mut sizes = known.clone();
    let mut ops = Vec::with_capacity(delta.set.len() + delta.free.len());
    for (id, image_delta) in &delta.set {
        let [w, h] = image_delta.image.size();
        let (width, height) = (w as u32, h as u32);
        let op = match image_delta.pos {
            None => {
                sizes.insert(*id, [width, height]);
                Some(TextureOp::Create {
                    id: *id,
                    width,
                    height,
                    sampler: image_delta.options.into(),
                })
            }
            Some([x, y]) => match sizes.get(id) {
                Some(&[tw, th])
                    if x as u32 + width <= tw && y as u32 + height <= th && w * h > 0 =>
                {
                    Some(TextureOp::Update {
                        id: *id,
                        x: x as u32,
                        y: y as u32,
                        width,
                        height,
                    })
                }
                Some(size) => {
                    log::warn!(
                        "egui: patch {width}x{height} at ({x}, {y}) does not fit texture \
                         {id:?} of size {size:?}; skipped"
                    );
                    None
                }
                None => {
                    log::warn!("egui: patch for unknown texture {id:?}; skipped");
                    None
                }
            },
        };
        ops.push(op);
    }
    for id in &delta.free {
        sizes.remove(id);
        ops.push(Some(TextureOp::Free { id: *id }));
    }
    ops
}

/// The pixels of an egui image as tightly packed RGBA8 bytes (premultiplied alpha, sRGB
/// "gamma" values, exactly as egui stores them), ready for a `R8G8B8A8_UNORM` texture.
#[must_use]
pub fn image_bytes(image: &egui::ImageData) -> Vec<u8> {
    match image {
        egui::ImageData::Color(color) => color.pixels.iter().flat_map(|c| c.to_array()).collect(),
    }
}

/// One egui vertex as the GPU reads it: 20 bytes, matching `shaders/egui.vert`.
///
/// `#[repr(C)]`: fields in this order, no reordering, so the byte offsets are 0, 8, 16
/// (checked by a test). egui's own `Vertex` has the same fields, but we do not rely on
/// another crate's memory layout.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EguiVertex {
    /// Position in points (logical pixels), top-left origin.
    pub pos: [f32; 2],
    /// Texture coordinate, 0..1.
    pub uv: [f32; 2],
    /// Premultiplied sRGB color; read as normalized floats by the vertex input.
    pub color: [u8; 4],
}

impl From<&egui::epaint::Vertex> for EguiVertex {
    fn from(v: &egui::epaint::Vertex) -> Self {
        Self {
            pos: [v.pos.x, v.pos.y],
            uv: [v.uv.x, v.uv.y],
            color: v.color.to_array(),
        }
    }
}

/// One `vkCmdDrawIndexed` of the egui pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawCall {
    pub texture: egui::TextureId,
    /// Scissor rectangle in pixels: x, y, width, height.
    pub scissor: [u32; 4],
    pub first_index: u32,
    pub index_count: u32,
    /// Added to every index (each mesh's indices start at 0 for its own vertices).
    pub vertex_offset: i32,
}

/// Flatten egui's meshes into one vertex list, one index list and the draw calls.
/// Meshes clipped away completely produce no draw call.
pub fn build_draws(
    primitives: &[egui::ClippedPrimitive],
    pixels_per_point: f32,
    target: [u32; 2],
    vertices: &mut Vec<EguiVertex>,
    indices: &mut Vec<u32>,
    draws: &mut Vec<DrawCall>,
) {
    vertices.clear();
    indices.clear();
    draws.clear();
    for prim in primitives {
        let egui::epaint::Primitive::Mesh(mesh) = &prim.primitive else {
            // Paint callbacks (custom GPU drawing inside a panel) are not supported.
            continue;
        };
        if mesh.indices.is_empty() {
            continue;
        }
        let Some(scissor) = clip_to_scissor(prim.clip_rect, pixels_per_point, target) else {
            continue;
        };
        let (Ok(first_index), Ok(index_count), Ok(vertex_offset)) = (
            u32::try_from(indices.len()),
            u32::try_from(mesh.indices.len()),
            i32::try_from(vertices.len()),
        ) else {
            log::warn!("egui: frame too large, meshes dropped");
            return;
        };
        vertices.extend(mesh.vertices.iter().map(EguiVertex::from));
        indices.extend_from_slice(&mesh.indices);
        draws.push(DrawCall {
            texture: mesh.texture_id,
            scissor,
            first_index,
            index_count,
            vertex_offset,
        });
    }
}

/// An egui clip rectangle (points) as a scissor rectangle (pixels), clamped to the
/// `target` size. `None` if nothing of it is visible.
///
/// Rounding: egui places widget edges on pixel boundaries, so `round` maps both corners
/// back onto those boundaries (truncating could cut off the last row of a panel).
#[must_use]
pub fn clip_to_scissor(
    clip: egui::Rect,
    pixels_per_point: f32,
    target: [u32; 2],
) -> Option<[u32; 4]> {
    let to_px = |v: f32, max: u32| (v * pixels_per_point).round().clamp(0.0, max as f32) as u32;
    let x0 = to_px(clip.min.x, target[0]);
    let y0 = to_px(clip.min.y, target[1]);
    let x1 = to_px(clip.max.x, target[0]);
    let y1 = to_px(clip.max.y, target[1]);
    (x1 > x0 && y1 > y0).then(|| [x0, y0, x1 - x0, y1 - y0])
}

/// Things that must outlive the GPU's use of them, per frame slot: put in when retired
/// during the frame recorded in slot `s`, taken out (and dropped) the next time slot `s`
/// is about to be reused, i.e. right after its fence wait.
#[derive(Debug)]
pub struct RetireQueue<T> {
    slots: Vec<Vec<T>>,
}

impl<T> RetireQueue<T> {
    #[must_use]
    pub fn new(frames_in_flight: usize) -> Self {
        Self {
            slots: (0..frames_in_flight).map(|_| Vec::new()).collect(),
        }
    }

    /// Keep `item` alive until slot `slot` comes around again.
    pub fn retire(&mut self, slot: usize, item: T) {
        self.slots[slot].push(item);
    }

    /// Everything retired in slot `slot` (now safe to destroy).
    pub fn collect(&mut self, slot: usize) -> Vec<T> {
        std::mem::take(&mut self.slots[slot])
    }

    /// Everything, from all slots (shutdown, after the device is idle).
    pub fn drain_all(&mut self) -> Vec<T> {
        self.slots.iter_mut().flat_map(std::mem::take).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, ColorImage, ImageData, TextureId, TextureOptions, epaint::ImageDelta};
    use std::sync::Arc;

    fn image(w: usize, h: usize) -> ImageData {
        ImageData::Color(Arc::new(ColorImage::new(
            [w, h],
            vec![Color32::from_rgba_premultiplied(10, 20, 30, 40); w * h],
        )))
    }

    #[test]
    fn create_patch_and_free_in_order() {
        let font = TextureId::Managed(0);
        let mut delta = egui::TexturesDelta::default();
        delta.set.push((
            font,
            ImageDelta::full(image(64, 32), TextureOptions::LINEAR),
        ));
        delta.set.push((
            font,
            ImageDelta::partial([60, 30], image(4, 2), TextureOptions::LINEAR),
        ));
        delta.free.push(TextureId::Managed(7));
        let ops = plan_texture_ops(&delta, &HashMap::new());
        assert_eq!(
            ops,
            vec![
                Some(TextureOp::Create {
                    id: font,
                    width: 64,
                    height: 32,
                    sampler: SamplerKey {
                        mag_linear: true,
                        min_linear: true,
                        wrap: Wrap::Clamp
                    }
                }),
                // The patch refers to the texture created earlier in the same delta.
                Some(TextureOp::Update {
                    id: font,
                    x: 60,
                    y: 30,
                    width: 4,
                    height: 2
                }),
                Some(TextureOp::Free {
                    id: TextureId::Managed(7)
                }),
            ]
        );
    }

    #[test]
    fn bad_patches_are_skipped() {
        let t = TextureId::Managed(1);
        let known = HashMap::from([(t, [16, 16])]);
        let mut delta = egui::TexturesDelta::default();
        // Sticks out of the texture.
        delta.set.push((
            t,
            ImageDelta::partial([10, 10], image(8, 8), TextureOptions::NEAREST),
        ));
        // Unknown texture.
        delta.set.push((
            TextureId::Managed(2),
            ImageDelta::partial([0, 0], image(1, 1), TextureOptions::NEAREST),
        ));
        // Fits exactly.
        delta.set.push((
            t,
            ImageDelta::partial([8, 8], image(8, 8), TextureOptions::NEAREST),
        ));
        let ops = plan_texture_ops(&delta, &known);
        assert_eq!(ops[0], None);
        assert_eq!(ops[1], None);
        assert!(matches!(ops[2], Some(TextureOp::Update { x: 8, y: 8, .. })));
    }

    /// Deltas of frames that were never drawn (minimized window) are appended, not
    /// dropped: the font atlas must still arrive whole.
    #[test]
    fn appended_deltas_keep_every_step() {
        let t = TextureId::Managed(0);
        let mut pending = egui::TexturesDelta::default();
        let mut first = egui::TexturesDelta::default();
        first
            .set
            .push((t, ImageDelta::full(image(8, 8), TextureOptions::LINEAR)));
        let mut second = egui::TexturesDelta::default();
        second.set.push((
            t,
            ImageDelta::partial([0, 0], image(2, 2), TextureOptions::LINEAR),
        ));
        pending.append(first);
        pending.append(second);
        let ops = plan_texture_ops(&pending, &HashMap::new());
        assert!(matches!(ops[0], Some(TextureOp::Create { .. })));
        assert!(matches!(ops[1], Some(TextureOp::Update { .. })));
    }

    #[test]
    fn image_bytes_are_rgba8_premultiplied() {
        let bytes = image_bytes(&image(2, 1));
        assert_eq!(bytes, [10, 20, 30, 40, 10, 20, 30, 40]);
    }

    #[test]
    fn vertex_layout_matches_the_shader() {
        assert_eq!(size_of::<EguiVertex>(), 20);
        assert_eq!(std::mem::offset_of!(EguiVertex, pos), 0);
        assert_eq!(std::mem::offset_of!(EguiVertex, uv), 8);
        assert_eq!(std::mem::offset_of!(EguiVertex, color), 16);
    }

    #[test]
    fn clip_rects_to_scissors() {
        let r = |x0: f32, y0: f32, x1: f32, y1: f32| {
            egui::Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1))
        };
        // Scale 1.5: points -> pixels, rounded.
        assert_eq!(
            clip_to_scissor(r(10.0, 20.0, 110.0, 70.0), 1.5, [1920, 1080]),
            Some([15, 30, 150, 75])
        );
        // Clamped to the target; egui uses huge rects for "no clip".
        assert_eq!(
            clip_to_scissor(r(-1e9, -1e9, 1e9, 1e9), 1.0, [800, 600]),
            Some([0, 0, 800, 600])
        );
        // Fully outside or empty: no draw.
        assert_eq!(
            clip_to_scissor(r(900.0, 0.0, 950.0, 10.0), 1.0, [800, 600]),
            None
        );
        assert_eq!(
            clip_to_scissor(r(5.0, 5.0, 5.0, 50.0), 1.0, [800, 600]),
            None
        );
    }

    #[test]
    fn draws_offset_indices_per_mesh() {
        let mesh = |n: usize, tex: u64| {
            let mut m = egui::epaint::Mesh::with_texture(TextureId::Managed(tex));
            for i in 0..n {
                m.vertices.push(egui::epaint::Vertex {
                    pos: egui::pos2(i as f32, 0.0),
                    uv: egui::pos2(0.0, 0.0),
                    color: Color32::WHITE,
                });
            }
            m.indices = vec![0, 1, 2];
            m
        };
        let prim = |m, clip: egui::Rect| egui::ClippedPrimitive {
            clip_rect: clip,
            primitive: egui::epaint::Primitive::Mesh(m),
        };
        let all = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(100.0, 100.0));
        let none = egui::Rect::from_min_max(egui::pos2(500.0, 0.0), egui::pos2(600.0, 10.0));
        let prims = [
            prim(mesh(3, 0), all),
            prim(mesh(4, 1), none),
            prim(mesh(5, 2), all),
        ];
        let (mut v, mut i, mut d) = (Vec::new(), Vec::new(), Vec::new());
        build_draws(&prims, 1.0, [200, 200], &mut v, &mut i, &mut d);
        assert_eq!(d.len(), 2, "the clipped-away mesh is skipped");
        assert_eq!((d[0].first_index, d[0].vertex_offset), (0, 0));
        assert_eq!((d[1].first_index, d[1].vertex_offset), (3, 3));
        assert_eq!(d[1].texture, TextureId::Managed(2));
        assert_eq!(v.len(), 8);
        assert_eq!(i, [0, 1, 2, 0, 1, 2]);
    }

    #[test]
    fn retire_queue_releases_per_slot() {
        let mut q = RetireQueue::new(2);
        q.retire(0, "a");
        q.retire(1, "b");
        q.retire(0, "c");
        assert_eq!(q.collect(0), ["a", "c"]);
        assert!(q.collect(0).is_empty());
        assert_eq!(q.drain_all(), ["b"]);
    }
}
