//! Small procedural PBR texture sets for the test level, generated in code (no art files,
//! byte-for-byte deterministic) and embedded in the `.glb` as PNGs.
//!
//! Each set is three 256 x 256 images, the usual glTF split:
//! - **albedo** (base color, sRGB): mostly light grey with variation, so the material's
//!   `baseColorFactor` still decides the hue (one tile texture serves several colors);
//! - **normal** (linear): the tangent-space normal of a height field (grooves between
//!   tiles, mortar between bricks, gaps between planks);
//! - **ORM** (linear): R = ambient occlusion, G = roughness, B = metallic. glTF reads
//!   occlusion from R and metal/rough from B/G, so one image can serve both slots.
//!
//! Everything starts from a *height* function `h(x, y)` (texels; `y` = image row, growing
//! downward = growing `v`): the normal is `normalize(-dh/du, -dh/dv, 1 / strength)`,
//! with `u` along the image's X and `v` along its rows. This matches how the renderer
//! builds the tangent frame (tangent = direction of growing `u`, bitangent = growing `v`).
//! All patterns wrap around at the image border, so the textures tile seamlessly.

use anyhow::Result;

/// Texture side in texels.
pub const SIZE: u32 = 256;

/// One generated texture set, PNG-encoded.
pub struct TextureSet {
    pub name: &'static str,
    pub albedo_png: Vec<u8>,
    pub normal_png: Vec<u8>,
    pub orm_png: Vec<u8>,
}

/// What a set looks like at one texel: height (0..1), albedo brightness (0..1),
/// roughness (0..1), ambient occlusion (0..1).
#[derive(Clone, Copy)]
struct Texel {
    height: f32,
    albedo: f32,
    roughness: f32,
    occlusion: f32,
}

/// Floor tiles, bricks and wooden planks.
pub fn all() -> Result<Vec<TextureSet>> {
    Ok(vec![
        build("tiles", 3.0, tiles)?,
        build("bricks", 2.5, bricks)?,
        build("planks", 2.0, planks)?,
    ])
}

/// Sample `pattern` everywhere and encode the three images. `strength` scales the
/// height field's slopes in the normal map.
fn build(name: &'static str, strength: f32, pattern: fn(i32, i32) -> Texel) -> Result<TextureSet> {
    let n = SIZE as i32;
    let at = |x: i32, y: i32| pattern(x.rem_euclid(n), y.rem_euclid(n));
    let mut albedo = Vec::with_capacity((SIZE * SIZE * 3) as usize);
    let mut normal = Vec::with_capacity((SIZE * SIZE * 3) as usize);
    let mut orm = Vec::with_capacity((SIZE * SIZE * 3) as usize);
    for y in 0..n {
        for x in 0..n {
            let t = at(x, y);
            // Central differences (wrapping): slope of the height field per texel.
            let du = (at(x + 1, y).height - at(x - 1, y).height) * 0.5;
            let dv = (at(x, y + 1).height - at(x, y - 1).height) * 0.5;
            let (nx, ny, nz) = (-du * strength, -dv * strength, 1.0);
            let len = (nx * nx + ny * ny + nz * nz).sqrt();
            // [-1, 1] -> [0, 255]: the standard normal map encoding.
            let enc = |c: f32| unorm8(c / len * 0.5 + 0.5);
            normal.extend([enc(nx), enc(ny), enc(nz)]);
            // Albedo is *stored* sRGB-encoded (like any image), so a value meant as a
            // linear reflectance is encoded on the way out.
            let a = srgb8(t.albedo);
            albedo.extend([a, a, a]);
            orm.extend([unorm8(t.occlusion), unorm8(t.roughness), 0]);
        }
    }
    Ok(TextureSet {
        name,
        albedo_png: png(&albedo)?,
        normal_png: png(&normal)?,
        orm_png: png(&orm)?,
    })
}

/// 4 x 4 square tiles (64 texels each) with beveled grout lines.
fn tiles(x: i32, y: i32) -> Texel {
    let cell = 64;
    let (tx, ty) = (x / cell, y / cell);
    let (lx, ly) = (x % cell, y % cell);
    // Distance (texels) to the nearest tile edge.
    let edge = lx.min(cell - 1 - lx).min(ly).min(cell - 1 - ly) as f32;
    let grout = edge < 2.0;
    let bevel = smoothstep(1.5, 5.0, edge);
    let tile_tint = 0.82 + 0.16 * hash01(tx, ty, 1);
    let grain = fbm(x, y, 8, 2) * 0.12;
    if grout {
        Texel {
            height: 0.0,
            albedo: 0.35,
            roughness: 0.95,
            occlusion: 0.55,
        }
    } else {
        Texel {
            height: 0.6 * bevel + 0.05 * fbm(x, y, 16, 3),
            albedo: (tile_tint - grain).clamp(0.0, 1.0),
            // Polished tiles with worn patches.
            roughness: 0.35 + 0.35 * fbm(x + 17, y + 5, 32, 4) + 0.1 * hash01(tx, ty, 2),
            occlusion: 0.8 + 0.2 * bevel,
        }
    }
}

/// Running-bond bricks: 8 rows of 32 texels, 4 bricks of 64 texels per row, every other
/// row shifted by half a brick; 3-texel mortar.
fn bricks(x: i32, y: i32) -> Texel {
    let (bw, bh) = (64, 32);
    let row = y / bh;
    let shifted = x + if row % 2 == 1 { bw / 2 } else { 0 };
    let col = shifted.rem_euclid(256) / bw;
    let (lx, ly) = (shifted.rem_euclid(bw), y % bh);
    let edge = lx.min(bw - 1 - lx).min(ly).min(bh - 1 - ly) as f32;
    let mortar = edge < 2.0;
    let bevel = smoothstep(1.0, 4.0, edge);
    if mortar {
        Texel {
            height: 0.1 * fbm(x, y, 4, 2),
            albedo: 0.55 + 0.1 * fbm(x, y, 4, 2),
            roughness: 1.0,
            occlusion: 0.5,
        }
    } else {
        let tint = 0.65 + 0.3 * hash01(col, row, 3);
        let pits = fbm(x, y, 8, 3);
        Texel {
            height: 0.7 * bevel + 0.15 * pits,
            albedo: (tint - 0.15 * pits).clamp(0.0, 1.0),
            roughness: 0.8 + 0.15 * pits,
            occlusion: 0.75 + 0.25 * bevel,
        }
    }
}

/// Four vertical planks (64 texels) with 2-texel gaps and a wood grain along `v`.
fn planks(x: i32, y: i32) -> Texel {
    let w = 64;
    let plank = x / w;
    let lx = x % w;
    let edge = lx.min(w - 1 - lx) as f32;
    // Grain: stretched noise (8 texels across, 64 along the plank) plus fine streaks.
    let grain = fbm(x * 8, y, 64, 3);
    let streak = hash01(x, plank, 7) * 0.15;
    let tint = 0.7 + 0.25 * hash01(plank, 0, 5);
    if edge < 1.0 {
        Texel {
            height: 0.0,
            albedo: 0.25,
            roughness: 0.9,
            occlusion: 0.4,
        }
    } else {
        Texel {
            height: 0.5 * smoothstep(0.5, 3.0, edge) + 0.08 * grain,
            albedo: (tint * (0.8 + 0.2 * grain) - streak).clamp(0.0, 1.0),
            roughness: 0.6 + 0.25 * grain,
            occlusion: 0.85 + 0.15 * smoothstep(0.5, 3.0, edge),
        }
    }
}

/// Integer hash (PCG-style) of a lattice point and a seed, to [0, 1). Pure integer math:
/// the same bytes on every machine, so the generated textures (and the committed .glb)
/// are reproducible.
fn hash01(x: i32, y: i32, seed: u32) -> f32 {
    let mut h = (x as u32)
        .wrapping_mul(0x8da6_b343)
        .wrapping_add((y as u32).wrapping_mul(0xd816_3841))
        .wrapping_add(seed.wrapping_mul(0xcb1a_b31f));
    h ^= h >> 15;
    h = h.wrapping_mul(0x2c1b_3c6d);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297a_2d39);
    h ^= h >> 15;
    (h >> 8) as f32 / (1u32 << 24) as f32
}

/// Smooth value noise with lattice spacing `cell` texels, wrapping at 256 texels
/// (256 must be a multiple of `cell`), in [0, 1).
fn value_noise(x: i32, y: i32, cell: i32, seed: u32) -> f32 {
    let period = 256 / cell;
    let (cx, cy) = (x.div_euclid(cell), y.div_euclid(cell));
    let (fx, fy) = (
        x.rem_euclid(cell) as f32 / cell as f32,
        y.rem_euclid(cell) as f32 / cell as f32,
    );
    let corner = |dx: i32, dy: i32| {
        hash01(
            (cx + dx).rem_euclid(period),
            (cy + dy).rem_euclid(period),
            seed,
        )
    };
    let (sx, sy) = (fx * fx * (3.0 - 2.0 * fx), fy * fy * (3.0 - 2.0 * fy));
    let top = corner(0, 0) + (corner(1, 0) - corner(0, 0)) * sx;
    let bottom = corner(0, 1) + (corner(1, 1) - corner(0, 1)) * sx;
    top + (bottom - top) * sy
}

/// A few octaves of value noise (halving the cell size each time), in [0, 1).
fn fbm(x: i32, y: i32, cell: i32, octaves: u32) -> f32 {
    let (mut sum, mut weight, mut total) = (0.0, 1.0, 0.0);
    let mut c = cell;
    for octave in 0..octaves {
        sum += weight * value_noise(x, y, c.max(1), 11 + octave);
        total += weight;
        weight *= 0.5;
        c = (c / 2).max(1);
    }
    sum / total
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// [0, 1] -> 0..=255.
fn unorm8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Linear [0, 1] -> 8-bit sRGB (the standard sRGB transfer function).
fn srgb8(linear: f32) -> u8 {
    let l = linear.clamp(0.0, 1.0);
    let s = if l <= 0.003_130_8 {
        l * 12.92
    } else {
        // libm (pure Rust), not the platform's powf: identical bits on Linux and Windows,
        // so the committed .glb is reproducible everywhere.
        1.055 * libm::powf(l, 1.0 / 2.4) - 0.055
    };
    unorm8(s)
}

/// Encode a `SIZE x SIZE` RGB8 image as PNG (best compression: the file is committed).
fn png(rgb: &[u8]) -> Result<Vec<u8>> {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Best, FilterType::Adaptive)
        .write_image(rgb, SIZE, SIZE, image::ExtendedColorType::Rgb8)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_tile_and_stay_in_range() {
        for pattern in [tiles as fn(i32, i32) -> Texel, bricks, planks] {
            for y in 0..256 {
                for x in 0..256 {
                    let t = pattern(x, y);
                    for v in [t.height, t.albedo, t.roughness, t.occlusion] {
                        assert!((0.0..=1.0).contains(&v), "{v} at {x},{y}");
                    }
                }
            }
        }
        // Wrapping noise: the texel after the last one equals the first one.
        assert_eq!(value_noise(256, 7, 16, 3), value_noise(0, 7, 16, 3));
    }

    #[test]
    fn srgb_encoding() {
        assert_eq!(srgb8(0.0), 0);
        assert_eq!(srgb8(1.0), 255);
        // Linear 0.216 is sRGB 128 (mid-grey on screen is ~21% of the light).
        assert_eq!(srgb8(0.216), 128);
    }
}
