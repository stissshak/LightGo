//! Turning the GPU's output image into a PNG file.
//!
//! The renderer copies its `R16G16B16A16_SFLOAT` storage image (linear color, see
//! `trace_pass::STORAGE_FORMAT`) into a host-visible buffer; this module converts those
//! pixels to 8-bit sRGB, the encoding PNG viewers expect, and writes the file.

use std::path::Path;

use anyhow::{Context, Result};

/// Convert tightly packed RGBA16F pixels (8 bytes each, native endianness) to RGBA8 sRGB.
#[must_use]
pub fn rgba16f_to_srgb8(pixels: &[u8]) -> Vec<u8> {
    pixels
        .chunks_exact(2)
        .enumerate()
        .map(|(i, half)| {
            let value = f16_to_f32(u16::from_ne_bytes([half[0], half[1]]));
            if i % 4 == 3 {
                // Alpha is not a color: stored linearly.
                (value.clamp(0.0, 1.0) * 255.0).round() as u8
            } else {
                linear_to_srgb8(value)
            }
        })
        .collect()
}

/// Write `rgba8` (`width * height * 4` bytes) as a PNG file.
pub fn save_png(path: &Path, rgba8: &[u8], width: u32, height: u32) -> Result<()> {
    image::save_buffer(path, rgba8, width, height, image::ExtendedColorType::Rgba8)
        .with_context(|| format!("failed to write screenshot to {}", path.display()))
}

/// Decode an IEEE 754 half-precision float (1 sign, 5 exponent, 10 mantissa bits).
fn f16_to_f32(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((bits >> 10) & 0x1F);
    let mantissa = f32::from(bits & 0x3FF);
    match exponent {
        // Zero and subnormals: no implicit leading 1, fixed exponent of -14.
        0 => sign * mantissa * 2f32.powi(-24),
        // Infinity / NaN.
        31 if mantissa == 0.0 => sign * f32::INFINITY,
        31 => f32::NAN,
        // Normal numbers: 1.mantissa * 2^(exponent - 15).
        _ => sign * (1.0 + mantissa / 1024.0) * 2f32.powi(exponent - 15),
    }
}

/// Linear light (0..1, clamped) to the 8-bit sRGB transfer curve monitors expect.
fn linear_to_srgb8(linear: f32) -> u8 {
    let c = if linear.is_nan() {
        0.0
    } else {
        linear.clamp(0.0, 1.0)
    };
    let srgb = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_half_floats() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0x3C00), 1.0);
        assert_eq!(f16_to_f32(0x3800), 0.5);
        assert_eq!(f16_to_f32(0xC000), -2.0);
        assert_eq!(f16_to_f32(0x7BFF), 65504.0); // largest finite half
        assert_eq!(f16_to_f32(0x0001), 2f32.powi(-24)); // smallest subnormal
        assert!(f16_to_f32(0x7C00).is_infinite());
        assert!(f16_to_f32(0x7E00).is_nan());
    }

    #[test]
    fn encodes_srgb() {
        assert_eq!(linear_to_srgb8(0.0), 0);
        assert_eq!(linear_to_srgb8(1.0), 255);
        assert_eq!(linear_to_srgb8(2.0), 255);
        assert_eq!(linear_to_srgb8(0.5), 188); // mid-grey in linear is bright in sRGB
    }

    #[test]
    fn converts_pixels() {
        // One pixel: (1.0, 0.0, 0.5, 1.0) as halves.
        let halves: [u16; 4] = [0x3C00, 0x0000, 0x3800, 0x3C00];
        let bytes: Vec<u8> = halves.iter().flat_map(|h| h.to_ne_bytes()).collect();
        assert_eq!(rgba16f_to_srgb8(&bytes), vec![255, 0, 188, 255]);
    }
}
