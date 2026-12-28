//! Native image & SVG loading, longest-edge resizing, and truecolor Unicode half-block (`▀`)
//! inline terminal image rendering (with clean alpha blending onto the active TUI canvas).

use std::io::Cursor;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView as _, ImageReader, Limits};
use perturn_protocol::ContentBlock;
use perturn_tools::load_image_or_svg;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::TuiError;

/// Maximum pixel length along either dimension before sending to an LLM provider.
pub const MAX_IMAGE_LONG_EDGE: u32 = perturn_tools::MAX_IMAGE_LONG_EDGE;
/// Maximum decoded image payload size (16 MiB) accepted from base64 inputs.
pub const MAX_DECODED_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 8192;
const MAX_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
/// Default inline terminal preview bounds (48 columns × 14 terminal rows = 48×28 pixels).
pub const INLINE_PREVIEW_MAX_COLS: u32 = 48;
pub const INLINE_PREVIEW_MAX_ROWS: u32 = 14;

/// Loaded, resized image ready to be attached to a turn and previewed inline in the TUI.
#[derive(Debug, Clone)]
pub struct AttachedImage {
    pub label: String,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub block: ContentBlock,
    pub preview_lines: Vec<Line<'static>>,
}

/// Loads a raster or SVG image from disk (rasterizing SVGs via `resvg`), resizes its longest edge
/// to at most [`MAX_IMAGE_LONG_EDGE`], and pre-renders its inline truecolor half-block preview.
pub fn load_and_resize_image(path: &Path) -> Result<AttachedImage, TuiError> {
    let loaded = load_image_or_svg(path).map_err(TuiError::Image)?;
    let preview_lines = render_inline_image_from_base64(
        &loaded.data_base64,
        INLINE_PREVIEW_MAX_COLS,
        INLINE_PREVIEW_MAX_ROWS,
        None,
    )
    .unwrap_or_default();

    Ok(AttachedImage {
        label: loaded.label,
        media_type: loaded.media_type.clone(),
        width: loaded.width,
        height: loaded.height,
        block: ContentBlock::Image {
            media_type: loaded.media_type,
            data_base64: loaded.data_base64,
        },
        preview_lines,
    })
}

/// Decodes a base64 image payload while enforcing [`MAX_DECODED_IMAGE_BYTES`] and strict
/// [`image::Limits`] to prevent decompression-bomb allocations.
pub(crate) fn decode_bounded_base64_image(data_base64: &str) -> Option<(Vec<u8>, DynamicImage)> {
    let trimmed = data_base64.trim();
    if trimmed.len() > MAX_DECODED_IMAGE_BYTES.div_ceil(3) * 4 {
        return None;
    }
    let raw = STANDARD.decode(trimmed).ok()?;
    if raw.len() > MAX_DECODED_IMAGE_BYTES {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(&raw))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    Some((raw, img))
}

/// Decodes a base64 image payload (e.g. from `attach_image` tool output or session history) into
/// truecolor Unicode half-block terminal lines, alpha-blended onto `backdrop` when transparent.
pub fn render_inline_image_from_base64(
    data_base64: &str,
    max_cols: u32,
    max_rows: u32,
    backdrop: Option<Color>,
) -> Option<Vec<Line<'static>>> {
    let (_, img) = decode_bounded_base64_image(data_base64)?;
    Some(render_inline_image(&img, max_cols, max_rows, backdrop))
}

/// Encodes a base64 image payload into a native terminal graphics escape sequence (Kitty, iTerm2,
/// or Sixel) for `protocol`, returning `None` for [`crate::graphics::TerminalGraphicsProtocol::HalfBlock`]
/// or if decoding fails.
pub fn encode_image_for_protocol(
    data_base64: &str,
    label: &str,
    protocol: crate::graphics::TerminalGraphicsProtocol,
    cols: u16,
    rows: u16,
) -> Option<String> {
    crate::graphics::encode_native_from_base64(data_base64, label, protocol, cols, rows)
}

/// Renders `img` as truecolor Unicode upper-half-block (`▀`) terminal art where each character cell
/// encodes 2 vertical pixels (`fg = top pixel`, `bg = bottom pixel`).
/// Transparent pixels in SVGs/PNGs are alpha-blended onto `backdrop` (defaults to dark slate).
pub fn render_inline_image(
    img: &DynamicImage,
    max_cols: u32,
    max_rows: u32,
    backdrop: Option<Color>,
) -> Vec<Line<'static>> {
    let (src_w, src_h) = img.dimensions();
    if src_w == 0 || src_h == 0 || max_cols == 0 || max_rows == 0 {
        return Vec::new();
    }

    let bg = match backdrop {
        Some(Color::Rgb(r, g, b)) => (r, g, b),
        _ => (18, 22, 31),
    };

    let max_px_h = max_rows.saturating_mul(2);
    let scaled = img.resize(max_cols, max_px_h, FilterType::Triangle);
    let rgba = scaled.to_rgba8();
    let (w, h) = rgba.dimensions();

    let mut lines = Vec::with_capacity(usize::try_from(h.div_ceil(2)).unwrap_or(1));
    let mut y = 0u32;
    while y < h {
        let mut spans = Vec::with_capacity(usize::try_from(w).unwrap_or(16));
        for x in 0..w {
            let top = blend_rgba(*rgba.get_pixel(x, y), bg);
            if y + 1 < h {
                let bot = blend_rgba(*rgba.get_pixel(x, y + 1), bg);
                spans.push(Span::styled(
                    "▀".to_string(),
                    Style::default().fg(top).bg(bot),
                ));
            } else {
                spans.push(Span::styled(
                    "▀".to_string(),
                    Style::default().fg(top).bg(Color::Rgb(bg.0, bg.1, bg.2)),
                ));
            }
        }
        lines.push(Line::from(spans));
        y += 2;
    }
    lines
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn blend_rgba(px: image::Rgba<u8>, bg: (u8, u8, u8)) -> Color {
    let a = f32::from(px[3]) / 255.0;
    let inv = 1.0 - a;
    let r = (f32::from(px[0]) * a + f32::from(bg.0) * inv).round() as u8;
    let g = (f32::from(px[1]) * a + f32::from(bg.1) * inv).round() as u8;
    let b = (f32::from(px[2]) * a + f32::from(bg.2) * inv).round() as u8;
    Color::Rgb(r, g, b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};
    use tempfile::tempdir;

    #[test]
    fn resizes_oversized_image_and_renders_inline_halfblock_preview() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("wide.png");
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(3200, 1600, Rgba([20, 120, 220, 255]));
        img.save(&path).expect("save png");

        let attached = load_and_resize_image(&path).expect("load and resize");
        assert_eq!(attached.media_type, "image/png");
        assert!(attached.width <= MAX_IMAGE_LONG_EDGE);
        assert!(attached.height <= MAX_IMAGE_LONG_EDGE);
        assert_eq!(attached.width, MAX_IMAGE_LONG_EDGE);
        assert_eq!(attached.height, MAX_IMAGE_LONG_EDGE / 2);
        assert!(attached.preview_lines.len() >= 2);
        assert!(attached.preview_lines[0].to_string().contains('▀'));
        if let ContentBlock::Image { data_base64, .. } = &attached.block {
            let decoded =
                render_inline_image_from_base64(data_base64, 16, 6, None).expect("decode");
            assert!(decoded.len() >= 2);
        } else {
            panic!("expected ContentBlock::Image");
        }
    }

    #[test]
    fn loads_and_renders_svg_inline_preview() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("mark.svg");
        std::fs::write(
            &path,
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
                <rect width="100" height="100" rx="16" fill="#2b66e0"/>
                <circle cx="50" cy="50" r="28" fill="#22d3ee"/>
            </svg>"##,
        )
        .expect("write svg");

        let attached = load_and_resize_image(&path).expect("load svg");
        assert_eq!(attached.media_type, "image/png");
        assert!(attached.preview_lines.len() >= 2);
        assert!(attached.preview_lines[0].to_string().contains('▀'));
    }

    #[test]
    fn encodes_rasterized_svg_for_native_terminal_protocols() {
        use crate::graphics::TerminalGraphicsProtocol;

        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("badge.svg");
        std::fs::write(
            &path,
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
                <rect width="100" height="100" rx="16" fill="#2b66e0"/>
                <circle cx="50" cy="50" r="28" fill="#22d3ee"/>
            </svg>"##,
        )
        .expect("write svg");

        let attached = load_and_resize_image(&path).expect("load svg");
        let ContentBlock::Image { data_base64, .. } = &attached.block else {
            panic!("expected ContentBlock::Image");
        };

        assert!(
            encode_image_for_protocol(
                data_base64,
                &attached.label,
                TerminalGraphicsProtocol::HalfBlock,
                32,
                10,
            )
            .is_none()
        );

        let kitty = encode_image_for_protocol(
            data_base64,
            &attached.label,
            TerminalGraphicsProtocol::Kitty,
            32,
            10,
        )
        .expect("kitty sequence");
        assert!(kitty.starts_with("\x1b_Ga=T,f=100,c=32,r=10,q=2,m="));
        assert!(kitty.ends_with("\x1b\\"));

        let iterm = encode_image_for_protocol(
            data_base64,
            &attached.label,
            TerminalGraphicsProtocol::ITerm2,
            32,
            10,
        )
        .expect("iterm2 sequence");
        assert!(iterm.starts_with("\x1b]1337;File=name="));
        assert!(iterm.ends_with('\x07'));

        let sixel = encode_image_for_protocol(
            data_base64,
            &attached.label,
            TerminalGraphicsProtocol::Sixel,
            32,
            10,
        )
        .expect("sixel sequence");
        assert!(sixel.starts_with("\x1bPq"));
        assert!(sixel.ends_with("\x1b\\"));
        assert!(sixel.contains('-'));
    }

    #[test]
    fn rejects_oversized_base64_image_payloads() {
        let oversized = "A".repeat(MAX_DECODED_IMAGE_BYTES.div_ceil(3) * 4 + 4);
        assert!(render_inline_image_from_base64(&oversized, 16, 6, None).is_none());
    }
}
