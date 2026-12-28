//! Pure-Rust image & SVG loading, rasterization (`resvg`), and longest-edge resizing.
//!
//! Supports PNG, JPEG, WebP, GIF, and SVG (rasterized via `resvg` into crisp RGBA PNG so
//! multimodal LLM providers and inline terminal previews can both display vector graphics).

use std::io::Cursor;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader, Limits, RgbaImage};

/// Maximum pixel length along either dimension before sending to an LLM provider.
pub const MAX_IMAGE_LONG_EDGE: u32 = 1568;
/// Maximum accepted image file size on disk before reading into memory (16 MiB).
pub const MAX_IMAGE_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum raster image width or height accepted by the decoder (guards decompression bombs).
const MAX_DECODE_DIMENSION: u32 = 8192;
/// Maximum total memory allocated by the raster image decoder (64 MiB).
const MAX_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
/// Minimum rasterized longest edge for small SVG icons so vector art remains sharp.
const MIN_SVG_LONG_EDGE: u32 = 320;
/// Default rasterized longest edge for SVGs when no larger viewBox is specified.
const DEFAULT_SVG_LONG_EDGE: u32 = 768;

/// Loaded and resized image ready for multimodal tool results and inline TUI rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedImage {
    pub label: String,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub data_base64: String,
}

/// Returns `true` if `path` has a `.svg` extension.
pub fn is_svg_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
}

/// Returns `true` if `path` has a supported raster or vector image extension.
pub fn is_supported_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg"
            )
        })
}

/// Loads a raster image (`png`, `jpg`, `jpeg`, `webp`, `gif`) or vector SVG (`svg`) from disk,
/// rasterizes SVGs cleanly with `resvg`, resizes longest edge to `<= MAX_IMAGE_LONG_EDGE`, and
/// encodes it as base64 PNG/JPEG.
pub fn load_image_or_svg(path: &Path) -> Result<LoadedImage, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if meta.len() > MAX_IMAGE_FILE_BYTES {
        return Err(format!(
            "image {} exceeds maximum size ({} bytes > {MAX_IMAGE_FILE_BYTES} bytes)",
            path.display(),
            meta.len()
        ));
    }

    let raw = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let raw_len = u64::try_from(raw.len()).unwrap_or(u64::MAX);
    if raw_len > MAX_IMAGE_FILE_BYTES {
        return Err(format!(
            "image {} exceeds maximum size ({raw_len} bytes > {MAX_IMAGE_FILE_BYTES} bytes)",
            path.display()
        ));
    }
    let label = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("image")
        .to_string();

    let is_svg = is_svg_path(path) || looks_like_svg(&raw);
    let img = if is_svg {
        rasterize_svg(&raw, path.parent())?
    } else {
        let decoded = decode_raster_bounded(&raw, path)?;
        let (w, h) = (decoded.width(), decoded.height());
        if w > MAX_IMAGE_LONG_EDGE || h > MAX_IMAGE_LONG_EDGE {
            decoded.resize(
                MAX_IMAGE_LONG_EDGE,
                MAX_IMAGE_LONG_EDGE,
                FilterType::Lanczos3,
            )
        } else {
            decoded
        }
    };

    let (out_w, out_h) = (img.width(), img.height());
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let (format, media_type) = match (is_svg, ext.as_deref()) {
        (false, Some("jpg" | "jpeg")) => (ImageFormat::Jpeg, "image/jpeg"),
        _ => (ImageFormat::Png, "image/png"),
    };

    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, format)
        .map_err(|e| format!("encode {}: {e}", path.display()))?;
    let data_base64 = STANDARD.encode(buf.into_inner());

    Ok(LoadedImage {
        label,
        media_type: media_type.to_string(),
        width: out_w,
        height: out_h,
        data_base64,
    })
}

fn decode_raster_bounded(raw: &[u8], path: &Path) -> Result<DynamicImage, String> {
    let mut reader = ImageReader::new(Cursor::new(raw))
        .with_guessed_format()
        .map_err(|e| format!("inspect {}: {e}", path.display()))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    reader
        .decode()
        .map_err(|e| format!("decode {}: {e}", path.display()))
}

fn looks_like_svg(raw: &[u8]) -> bool {
    let prefix = std::str::from_utf8(&raw[..raw.len().min(512)]).unwrap_or("");
    let trimmed = prefix.trim_start_matches('\u{feff}').trim_start();
    trimmed.starts_with("<svg")
        || (trimmed.starts_with("<?xml") && trimmed.to_ascii_lowercase().contains("<svg"))
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn rasterize_svg(raw: &[u8], resources_dir: Option<&Path>) -> Result<DynamicImage, String> {
    let mut opt = resvg::usvg::Options::default();
    if let Some(dir) = resources_dir {
        opt.resources_dir = Some(dir.to_path_buf());
    }
    let tree =
        resvg::usvg::Tree::from_data(raw, &opt).map_err(|e| format!("parse SVG failed: {e}"))?;

    let src = tree.size();
    let src_w = src.width().max(1.0);
    let src_h = src.height().max(1.0);
    let long_edge = src_w.max(src_h);

    let target_long = if long_edge > MAX_IMAGE_LONG_EDGE as f32 {
        MAX_IMAGE_LONG_EDGE as f32
    } else if long_edge < MIN_SVG_LONG_EDGE as f32 {
        DEFAULT_SVG_LONG_EDGE as f32
    } else {
        long_edge
    };
    let scale = (target_long / long_edge).max(0.01);
    let out_w = ((src_w * scale).round() as u32).clamp(1, MAX_IMAGE_LONG_EDGE);
    let out_h = ((src_h * scale).round() as u32).clamp(1, MAX_IMAGE_LONG_EDGE);

    let mut pixmap = resvg::tiny_skia::Pixmap::new(out_w, out_h)
        .ok_or_else(|| format!("invalid SVG raster dimensions {out_w}x{out_h}"))?;
    let transform =
        resvg::tiny_skia::Transform::from_scale((out_w as f32) / src_w, (out_h as f32) / src_h);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // `tiny_skia` outputs premultiplied RGBA; un-premultiply so standard PNG encoders preserve crisp alpha.
    let mut rgba = Vec::with_capacity(pixmap.data().len());
    for &px in pixmap.data().as_chunks::<4>().0 {
        let a = px[3];
        if a == 0 {
            rgba.extend_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            rgba.extend_from_slice(&px);
        } else {
            let af = f32::from(a) / 255.0;
            let r = (f32::from(px[0]) / af).round().clamp(0.0, 255.0) as u8;
            let g = (f32::from(px[1]) / af).round().clamp(0.0, 255.0) as u8;
            let b = (f32::from(px[2]) / af).round().clamp(0.0, 255.0) as u8;
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }

    let img = RgbaImage::from_raw(out_w, out_h, rgba)
        .ok_or_else(|| "failed to build RGBA buffer from rasterized SVG".to_string())?;
    Ok(DynamicImage::ImageRgba8(img))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rasterizes_svg_into_valid_png_base64() {
        let dir = tempdir().expect("tempdir");
        let svg_path = dir.path().join("logo.svg");
        std::fs::write(
            &svg_path,
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 120 60">
                <rect x="4" y="4" width="112" height="52" rx="10" fill="#5b93ff"/>
                <circle cx="60" cy="30" r="16" fill="#22d3ee"/>
            </svg>"##,
        )
        .expect("write svg");

        let loaded = load_image_or_svg(&svg_path).expect("rasterize svg");
        assert_eq!(loaded.label, "logo.svg");
        assert_eq!(loaded.media_type, "image/png");
        assert!(loaded.width >= 320);
        assert!(loaded.height >= 160);
        let decoded_bytes = STANDARD.decode(&loaded.data_base64).expect("base64");
        let decoded = image::load_from_memory(&decoded_bytes).expect("valid png");
        assert_eq!(decoded.width(), loaded.width);
        assert_eq!(decoded.height(), loaded.height);
    }

    #[test]
    fn rejects_oversized_image_file_before_reading() {
        let dir = tempdir().expect("tempdir");
        let big_path = dir.path().join("huge.png");
        let file = std::fs::File::create(&big_path).expect("create file");
        file.set_len(MAX_IMAGE_FILE_BYTES + 1)
            .expect("set oversized length");

        let err = load_image_or_svg(&big_path).expect_err("oversized image must fail");
        assert!(
            err.contains("exceeds maximum size"),
            "unexpected error: {err}"
        );
    }
}
