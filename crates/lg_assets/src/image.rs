//! Images referenced by materials, kept *encoded* until a renderer asks for pixels.
//!
//! glTF images are PNG or JPEG files, either embedded in the binary chunk of a `.glb`
//! (a buffer view) or next to a `.gltf` file (a relative URI). Loading a level records
//! *where* each image is ([`ImageSource`]); [`ImageAsset::decode`] turns it into RGBA8
//! pixels, and only exists with the crate feature `decode`.
//!
//! Why lazy? The dedicated server loads the very same level file, for collision only.
//! Decoding a few dozen 2048² JPEGs would cost it seconds of CPU and hundreds of MB of
//! RAM for pixels it never looks at, and linking the codecs would bloat it. Keeping the
//! encoded bytes is a cheap copy (a `.glb` level with embedded textures) or just a path.

use std::path::{Path, PathBuf};

/// Where an image's encoded bytes are.
#[derive(Debug, Clone, PartialEq)]
pub enum ImageSource {
    /// Embedded in the glTF binary data (a `.glb` buffer view), copied out.
    Embedded {
        bytes: Vec<u8>,
        /// `image/png` or `image/jpeg` (glTF requires it for embedded images).
        mime_type: String,
    },
    /// An image file next to the `.gltf` (URI already resolved against its folder).
    File(PathBuf),
    /// Could not be located (e.g. a `data:` URI, a bad buffer view). The renderer uses a
    /// fallback texture; the reason was logged at load time.
    Missing(String),
}

/// One glTF image.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageAsset {
    /// glTF name, or the URI, or `image <index>`.
    pub name: String,
    pub source: ImageSource,
}

/// Decoded pixels: `width * height` RGBA8 texels, rows top to bottom (glTF's UV origin
/// is the top-left corner of the image, so no flip is needed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA, 4 bytes per texel, as stored in the file (sRGB-encoded for
    /// color images: the GPU format decides how they are interpreted).
    pub rgba8: Vec<u8>,
}

#[cfg(feature = "decode")]
impl ImageAsset {
    /// Decode to RGBA8 (feature `decode`). PNG and JPEG, like glTF 2.0 allows.
    ///
    /// # Errors
    /// If the file cannot be read, the image is missing, or the bytes are not a valid
    /// PNG/JPEG.
    pub fn decode(&self) -> anyhow::Result<DecodedImage> {
        use anyhow::Context;
        let bytes: std::borrow::Cow<'_, [u8]> = match &self.source {
            ImageSource::Embedded { bytes, .. } => bytes.as_slice().into(),
            ImageSource::File(path) => std::fs::read(path)
                .with_context(|| format!("cannot read image {}", path.display()))?
                .into(),
            ImageSource::Missing(why) => anyhow::bail!("image '{}' is missing: {why}", self.name),
        };
        // The format is sniffed from the bytes ("magic numbers"), not trusted from the MIME
        // type or file extension, which are sometimes wrong in the wild.
        let decoded = ::image::load_from_memory(&bytes)
            .with_context(|| format!("cannot decode image '{}'", self.name))?
            .into_rgba8();
        Ok(DecodedImage {
            width: decoded.width(),
            height: decoded.height(),
            rgba8: decoded.into_raw(),
        })
    }
}

/// Locate every image of `document`.
pub(crate) fn read_all(
    document: &gltf::Document,
    buffers: &[Vec<u8>],
    base_dir: Option<&Path>,
) -> Vec<ImageAsset> {
    document
        .images()
        .map(|image| {
            let index = image.index();
            let (source, uri_name) = match image.source() {
                gltf::image::Source::View { view, mime_type } => {
                    let start = view.offset();
                    let end = start + view.length();
                    let source = match buffers.get(view.buffer().index()) {
                        Some(buffer) if end <= buffer.len() => ImageSource::Embedded {
                            bytes: buffer[start..end].to_vec(),
                            mime_type: mime_type.to_owned(),
                        },
                        _ => ImageSource::Missing(format!(
                            "buffer view {} is out of range",
                            view.index()
                        )),
                    };
                    (source, None)
                }
                gltf::image::Source::Uri { uri, .. } => {
                    let source = if uri.starts_with("data:") {
                        ImageSource::Missing(
                            "embedded base64 images (data: URIs) are not supported; use .glb"
                                .into(),
                        )
                    } else if let Some(dir) = base_dir {
                        ImageSource::File(dir.join(percent_decode(uri)))
                    } else {
                        ImageSource::Missing("external image but no base directory".into())
                    };
                    (source, Some(uri.to_owned()))
                }
            };
            let name = image
                .name()
                .map(str::to_owned)
                .or(uri_name)
                .unwrap_or_else(|| format!("image {index}"));
            if let ImageSource::Missing(why) = &source {
                log::warn!("glTF image '{name}': {why}; a default texture is used instead");
            }
            ImageAsset { name, source }
        })
        .collect()
}

/// Undo URI percent-encoding (`My%20Texture.png` -> `My Texture.png`). glTF URIs are
/// RFC 3986 references, so file names with spaces or non-ASCII letters are encoded.
#[must_use]
pub fn percent_decode(uri: &str) -> String {
    let bytes = uri.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        let escaped = if bytes[i] == b'%' && i + 2 < bytes.len() {
            hex(bytes[i + 1]).zip(hex(bytes[i + 2]))
        } else {
            None
        };
        match escaped {
            Some((h, l)) => {
                // Two hex digits: always < 256.
                out.push(u8::try_from(h * 16 + l).unwrap_or(b'?'));
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::percent_decode;

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("My%20Texture.png"), "My Texture.png");
        assert_eq!(percent_decode("plain.png"), "plain.png");
        assert_eq!(percent_decode("bad%2"), "bad%2");
        assert_eq!(percent_decode("%C3%A9.jpg"), "é.jpg");
    }
}
