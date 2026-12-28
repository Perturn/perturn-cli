//! Native terminal inline graphics protocol detection and pure-Rust encoders for
//! Kitty Graphics Protocol (APC), iTerm2 Inline Images (OSC 1337), and Sixel (DCS),
//! with safe Unicode half-block (`▀`) fallback for unsupported terminals and multiplexers.

use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::io::Cursor;
use std::str::FromStr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView as _, ImageFormat};

use crate::images::{MAX_IMAGE_LONG_EDGE, decode_bounded_base64_image};

/// Maximum base64 payload bytes per Kitty Graphics APC chunk (spec limit is 4096).
pub const KITTY_CHUNK_SIZE: usize = 4096;
/// Default maximum pixel width for Sixel rendering to keep escape payloads compact and responsive.
pub const DEFAULT_SIXEL_MAX_PX_W: u32 = 480;
/// Default maximum pixel height for Sixel rendering to keep escape payloads compact and responsive.
pub const DEFAULT_SIXEL_MAX_PX_H: u32 = 280;

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const MAX_NATIVE_PNG_PASSTHROUGH_BYTES: usize = 4 * 1024 * 1024;
const MAX_ITERM2_LABEL_CHARS: usize = 64;
const SIXEL_BG: (u8, u8, u8) = (18, 22, 31);
const SIXEL_LEVEL_PCT: [u8; 4] = [0, 33, 67, 100];
const SIXEL_PALETTE_SIZE: usize = 64;
const SIXEL_RLE_MIN_RUN: usize = 4;

/// Concrete terminal image rendering protocol.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TerminalGraphicsProtocol {
    /// Universal truecolor Unicode half-block (`▀`) fallback rendered via `ratatui` cells.
    #[default]
    HalfBlock,
    /// Kitty Graphics Protocol (supported by Kitty, Ghostty, WezTerm).
    Kitty,
    /// iTerm2 OSC 1337 inline images (supported by iTerm2, mintty, Tabby, Hyper).
    ITerm2,
    /// DEC Sixel DCS graphics (supported by foot, mlterm, contour, xterm-sixel, vt340).
    Sixel,
}

impl TerminalGraphicsProtocol {
    /// Short lowercase display label used in status indicators and `/graphics`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::HalfBlock => "half-block",
            Self::Kitty => "kitty",
            Self::ITerm2 => "iterm2",
            Self::Sixel => "sixel",
        }
    }

    /// Advances to the next protocol in deterministic order for `/graphics` cycling.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::HalfBlock => Self::Kitty,
            Self::Kitty => Self::ITerm2,
            Self::ITerm2 => Self::Sixel,
            Self::Sixel => Self::HalfBlock,
        }
    }

    /// Returns `true` when this protocol emits native terminal escape sequences rather than cells.
    pub const fn is_native(self) -> bool {
        !matches!(self, Self::HalfBlock)
    }
}

impl fmt::Display for TerminalGraphicsProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for TerminalGraphicsProtocol {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "kitty" => Ok(Self::Kitty),
            "iterm2" | "iterm" => Ok(Self::ITerm2),
            "sixel" => Ok(Self::Sixel),
            "halfblock" | "half-block" | "half_block" | "unicode" => Ok(Self::HalfBlock),
            other => Err(format!(
                "unknown terminal graphics protocol '{other}' (expected: kitty, iterm2, sixel, half-block)"
            )),
        }
    }
}

/// User preference for terminal graphics rendering (`auto` detection or a forced protocol).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GraphicsPreference {
    #[default]
    Auto,
    Forced(TerminalGraphicsProtocol),
}

impl GraphicsPreference {
    /// Short lowercase label for UI display (`"auto"` or the forced protocol label).
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Forced(proto) => proto.label(),
        }
    }

    /// Resolves this preference into a concrete [`TerminalGraphicsProtocol`].
    pub fn resolve(self) -> TerminalGraphicsProtocol {
        match self {
            Self::Auto => detect_graphics_protocol(),
            Self::Forced(proto) => proto,
        }
    }
}

impl fmt::Display for GraphicsPreference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for GraphicsPreference {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let normalized = s.trim().to_ascii_lowercase();
        if normalized.is_empty() || normalized == "auto" {
            return Ok(Self::Auto);
        }
        TerminalGraphicsProtocol::from_str(&normalized)
            .map(Self::Forced)
            .map_err(|_| {
                format!(
                    "unknown graphics preference '{normalized}' (expected: auto, kitty, iterm2, sixel, half-block)"
                )
            })
    }
}

/// Detects the active terminal's native graphics capability from process environment variables.
pub fn detect_graphics_protocol() -> TerminalGraphicsProtocol {
    let override_val = env_non_empty("PERTURN_GRAPHICS");
    let term = env_non_empty("TERM");
    let term_program = env_non_empty("TERM_PROGRAM");
    let kitty_window_id = env_non_empty("KITTY_WINDOW_ID");
    let wezterm_exe = env_non_empty("WEZTERM_EXECUTABLE");
    let ghostty_dir = env_non_empty("GHOSTTY_RESOURCES_DIR");
    let in_multiplexer = env_non_empty("TMUX").is_some() || env_non_empty("STY").is_some();

    detect_graphics_protocol_from_env(
        override_val.as_deref(),
        term.as_deref(),
        term_program.as_deref(),
        kitty_window_id.as_deref(),
        wezterm_exe.as_deref(),
        ghostty_dir.as_deref(),
        in_multiplexer,
    )
}

/// Pure, testable terminal graphics capability detector operating on explicit environment inputs.
pub fn detect_graphics_protocol_from_env(
    override_val: Option<&str>,
    term: Option<&str>,
    term_program: Option<&str>,
    kitty_window_id: Option<&str>,
    wezterm_exe: Option<&str>,
    ghostty_dir: Option<&str>,
    in_multiplexer: bool,
) -> TerminalGraphicsProtocol {
    if let Some(raw) = override_val
        && let Ok(GraphicsPreference::Forced(proto)) = GraphicsPreference::from_str(raw)
    {
        return proto;
    }

    if in_multiplexer {
        return TerminalGraphicsProtocol::HalfBlock;
    }

    let term_lc = term
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let prog_lc = term_program
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    if is_non_empty(kitty_window_id)
        || is_non_empty(ghostty_dir)
        || is_non_empty(wezterm_exe)
        || term_lc.contains("kitty")
        || term_lc.contains("ghostty")
        || matches!(prog_lc.as_str(), "ghostty" | "kitty" | "wezterm")
    {
        return TerminalGraphicsProtocol::Kitty;
    }

    if matches!(prog_lc.as_str(), "iterm.app" | "mintty" | "tabby" | "hyper") {
        return TerminalGraphicsProtocol::ITerm2;
    }

    if term_lc.contains("sixel")
        || term_lc.contains("foot")
        || term_lc.contains("mlterm")
        || term_lc.contains("contour")
        || term_lc.contains("vt340")
    {
        return TerminalGraphicsProtocol::Sixel;
    }

    TerminalGraphicsProtocol::HalfBlock
}

/// Encodes raw PNG bytes into chunked Kitty Graphics Protocol APC escape sequences
/// (`\x1b_Ga=T,f=100,c={cols},r={rows},q=2,m={more};{chunk}\x1b\\`).
pub fn encode_kitty_png(png_bytes: &[u8], cols: u16, rows: u16) -> String {
    if png_bytes.is_empty() {
        return String::new();
    }

    let cols = cols.max(1);
    let rows = rows.max(1);
    let encoded = STANDARD.encode(png_bytes);
    let total_chunks = encoded.len().div_ceil(KITTY_CHUNK_SIZE);
    let mut out = String::with_capacity(encoded.len() + total_chunks.saturating_mul(48));

    for idx in 0..total_chunks {
        let start = idx * KITTY_CHUNK_SIZE;
        let end = (start + KITTY_CHUNK_SIZE).min(encoded.len());
        let chunk = &encoded[start..end];
        let more = u8::from(idx + 1 < total_chunks);
        if idx == 0 {
            let _ = write!(
                out,
                "\x1b_Ga=T,f=100,c={cols},r={rows},q=2,m={more};{chunk}\x1b\\"
            );
        } else {
            let _ = write!(out, "\x1b_Gm={more};{chunk}\x1b\\");
        }
    }

    out
}

/// Encodes raw PNG bytes into an iTerm2 OSC 1337 inline image escape sequence.
pub fn encode_iterm2_png(png_bytes: &[u8], label: &str, cols: u16, rows: u16) -> String {
    if png_bytes.is_empty() {
        return String::new();
    }

    let cols = cols.max(1);
    let rows = rows.max(1);
    let safe_label = sanitize_iterm2_label(label);
    let b64_label = STANDARD.encode(safe_label.as_bytes());
    let b64_png = STANDARD.encode(png_bytes);
    let len = png_bytes.len();
    format!(
        "\x1b]1337;File=name={b64_label};size={len};width={cols};height={rows};inline=1:{b64_png}\x07"
    )
}

fn sanitize_iterm2_label(label: &str) -> String {
    let base = label.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_ITERM2_LABEL_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "image.png".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Encodes `img` into a Sixel DCS escape sequence (`\x1bPq...\x1b\\`), resizing within
/// `max_px_w` × `max_px_h`, quantizing to a 64-color (4×4×4 RGB cube) palette with only used
/// color registers emitted, and compressing 6-pixel-tall bands with RLE (`!<count><ch>`).
pub fn encode_sixel(img: &DynamicImage, max_px_w: u32, max_px_h: u32) -> String {
    let (src_w, src_h) = img.dimensions();
    if src_w == 0 || src_h == 0 || max_px_w == 0 || max_px_h == 0 {
        return String::new();
    }

    let rgba = if src_w > max_px_w || src_h > max_px_h {
        img.resize(max_px_w, max_px_h, FilterType::Triangle)
            .to_rgba8()
    } else {
        img.to_rgba8()
    };

    let (width_u32, height_u32) = rgba.dimensions();
    let Ok(width) = usize::try_from(width_u32) else {
        return String::new();
    };
    let Ok(height) = usize::try_from(height_u32) else {
        return String::new();
    };
    if width == 0 || height == 0 {
        return String::new();
    }

    let mut pixel_regs = Vec::with_capacity(width.saturating_mul(height));
    let mut cube_used = [false; SIXEL_PALETTE_SIZE];
    for px in rgba.pixels() {
        let red = blend_channel(px[0], SIXEL_BG.0, px[3]);
        let green = blend_channel(px[1], SIXEL_BG.1, px[3]);
        let blue = blend_channel(px[2], SIXEL_BG.2, px[3]);
        let red_q = quantize_channel(red);
        let green_q = quantize_channel(green);
        let blue_q = quantize_channel(blue);
        let cube_idx = (red_q << 4) | (green_q << 2) | blue_q;
        cube_used[usize::from(cube_idx)] = true;
        pixel_regs.push(cube_idx);
    }

    let mut cube_to_reg = [u8::MAX; SIXEL_PALETTE_SIZE];
    let mut palette: Vec<(u8, u8, u8)> = Vec::new();
    for (cube_idx, &is_used) in cube_used.iter().enumerate() {
        if is_used {
            let reg = u8::try_from(palette.len()).unwrap_or(63);
            cube_to_reg[cube_idx] = reg;
            let red_pct = SIXEL_LEVEL_PCT[(cube_idx >> 4) & 0x03];
            let green_pct = SIXEL_LEVEL_PCT[(cube_idx >> 2) & 0x03];
            let blue_pct = SIXEL_LEVEL_PCT[cube_idx & 0x03];
            palette.push((red_pct, green_pct, blue_pct));
        }
    }

    for slot in &mut pixel_regs {
        *slot = cube_to_reg[usize::from(*slot)];
    }

    let mut out = String::with_capacity(width.saturating_mul(height) / 2 + 128);
    let _ = write!(out, "\x1bPq\"1;1;{width};{height}");
    for (reg, &(red_pct, green_pct, blue_pct)) in palette.iter().enumerate() {
        let _ = write!(out, "#{reg};2;{red_pct};{green_pct};{blue_pct}");
    }

    let grid = SixelGrid {
        regs: &pixel_regs,
        width,
        height,
    };
    let mut band_row = vec![0u8; width];
    for band_y in (0..height).step_by(6) {
        if band_y > 0 {
            out.push('-');
        }
        encode_sixel_band(&mut out, &grid, band_y, palette.len(), &mut band_row);
    }

    out.push_str("\x1b\\");
    out
}

/// Encodes `img` / `png_bytes` into a native terminal graphics escape sequence for `protocol`.
///
/// Returns `None` for [`TerminalGraphicsProtocol::HalfBlock`] (which renders through `ratatui`
/// cells) or when the input image/bytes are empty.
pub fn encode_native_image(
    img: &DynamicImage,
    png_bytes: &[u8],
    label: &str,
    protocol: TerminalGraphicsProtocol,
    cols: u16,
    rows: u16,
) -> Option<String> {
    let seq = match protocol {
        TerminalGraphicsProtocol::HalfBlock => return None,
        TerminalGraphicsProtocol::Kitty => encode_kitty_png(png_bytes, cols, rows),
        TerminalGraphicsProtocol::ITerm2 => encode_iterm2_png(png_bytes, label, cols, rows),
        TerminalGraphicsProtocol::Sixel => {
            let max_px_w = u32::from(cols.max(1))
                .saturating_mul(10)
                .min(DEFAULT_SIXEL_MAX_PX_W);
            let max_px_h = u32::from(rows.max(1))
                .saturating_mul(20)
                .min(DEFAULT_SIXEL_MAX_PX_H);
            encode_sixel(img, max_px_w, max_px_h)
        }
    };

    if seq.is_empty() { None } else { Some(seq) }
}

/// Decodes a base64 image payload and encodes it for `protocol`.
///
/// Enforces bounded decode size and strict image dimension/allocation limits, resizes images
/// larger than [`MAX_IMAGE_LONG_EDGE`] (or PNGs larger than 4 MiB) before passing them to
/// Kitty/iTerm2, and passes smaller PNG bytes through without re-encoding. Returns `None` for
/// [`TerminalGraphicsProtocol::HalfBlock`] or invalid/oversized image data.
pub fn encode_native_from_base64(
    data_base64: &str,
    label: &str,
    protocol: TerminalGraphicsProtocol,
    cols: u16,
    rows: u16,
) -> Option<String> {
    if matches!(protocol, TerminalGraphicsProtocol::HalfBlock) {
        return None;
    }

    let (raw, img) = decode_bounded_base64_image(data_base64)?;
    let (w, h) = img.dimensions();
    let oversized_dims = w > MAX_IMAGE_LONG_EDGE || h > MAX_IMAGE_LONG_EDGE;
    let oversized_bytes = raw.len() > MAX_NATIVE_PNG_PASSTHROUGH_BYTES;

    let resized = if matches!(protocol, TerminalGraphicsProtocol::Sixel) {
        None
    } else if oversized_dims {
        Some(img.resize(
            MAX_IMAGE_LONG_EDGE,
            MAX_IMAGE_LONG_EDGE,
            FilterType::Triangle,
        ))
    } else if oversized_bytes {
        let target = (MAX_IMAGE_LONG_EDGE / 2).max(1);
        Some(img.resize(target, target, FilterType::Triangle))
    } else {
        None
    };
    let target_img = resized.as_ref().unwrap_or(&img);

    let png_bytes: Cow<'_, [u8]> = if matches!(protocol, TerminalGraphicsProtocol::Sixel) {
        Cow::Borrowed(&[])
    } else if raw.starts_with(PNG_MAGIC) && !oversized_dims && !oversized_bytes {
        Cow::Borrowed(&raw)
    } else {
        let mut buf = Cursor::new(Vec::new());
        target_img.write_to(&mut buf, ImageFormat::Png).ok()?;
        Cow::Owned(buf.into_inner())
    };

    encode_native_image(target_img, &png_bytes, label, protocol, cols, rows)
}

struct SixelGrid<'a> {
    regs: &'a [u8],
    width: usize,
    height: usize,
}

fn encode_sixel_band(
    out: &mut String,
    grid: &SixelGrid<'_>,
    band_y: usize,
    palette_len: usize,
    band_row: &mut [u8],
) {
    let band_h = (grid.height - band_y).min(6);
    let mut active = [false; SIXEL_PALETTE_SIZE];
    for dy in 0..band_h {
        let row_start = (band_y + dy) * grid.width;
        for &reg in &grid.regs[row_start..row_start + grid.width] {
            active[usize::from(reg)] = true;
        }
    }

    let mut first_pass = true;
    for (reg_usize, &is_active) in active.iter().take(palette_len).enumerate() {
        if !is_active {
            continue;
        }
        let Ok(reg) = u8::try_from(reg_usize) else {
            continue;
        };

        if first_pass {
            first_pass = false;
        } else {
            out.push('$');
        }
        let _ = write!(out, "#{reg}");

        band_row.fill(0);
        for dy in 0..band_h {
            let bit = 1u8 << dy;
            let row_start = (band_y + dy) * grid.width;
            for (slot, &px_reg) in band_row
                .iter_mut()
                .zip(&grid.regs[row_start..row_start + grid.width])
            {
                if px_reg == reg {
                    *slot |= bit;
                }
            }
        }

        let effective_len = band_row
            .iter()
            .rposition(|&bits| bits != 0)
            .map_or(0, |last| last + 1);
        emit_sixel_row_rle(out, &band_row[..effective_len]);
    }
}

fn emit_sixel_row_rle(out: &mut String, row: &[u8]) {
    let mut iter = row.iter().copied();
    let Some(mut cur_bits) = iter.next() else {
        return;
    };
    let mut run_len = 1usize;
    for bits in iter {
        if bits == cur_bits {
            run_len += 1;
        } else {
            push_sixel_rle(out, char::from(63 + cur_bits), run_len);
            cur_bits = bits;
            run_len = 1;
        }
    }
    push_sixel_rle(out, char::from(63 + cur_bits), run_len);
}

fn push_sixel_rle(out: &mut String, ch: char, count: usize) {
    if count >= SIXEL_RLE_MIN_RUN {
        let _ = write!(out, "!{count}{ch}");
    } else {
        for _ in 0..count {
            out.push(ch);
        }
    }
}

fn blend_channel(fg: u8, bg: u8, alpha: u8) -> u8 {
    let a = u16::from(alpha);
    let inv = 255 - a;
    let blended = (u16::from(fg) * a + u16::from(bg) * inv + 127) / 255;
    u8::try_from(blended).unwrap_or(255)
}

fn quantize_channel(val: u8) -> u8 {
    u8::try_from((u16::from(val) * 3 + 127) / 255).unwrap_or(3)
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn is_non_empty(val: Option<&str>) -> bool {
    val.is_some_and(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    fn make_png_base64(width: u32, height: u32, color: Rgba<u8>) -> String {
        let img = DynamicImage::ImageRgba8(ImageBuffer::from_pixel(width, height, color));
        let mut buf = Cursor::new(Vec::new());
        img.write_to(&mut buf, ImageFormat::Png)
            .expect("encode png");
        STANDARD.encode(buf.into_inner())
    }

    #[test]
    fn protocol_labels_cycling_and_parsing() {
        assert_eq!(TerminalGraphicsProtocol::HalfBlock.label(), "half-block");
        assert_eq!(TerminalGraphicsProtocol::Kitty.label(), "kitty");
        assert_eq!(TerminalGraphicsProtocol::ITerm2.label(), "iterm2");
        assert_eq!(TerminalGraphicsProtocol::Sixel.label(), "sixel");

        let p = TerminalGraphicsProtocol::HalfBlock;
        assert_eq!(p.next(), TerminalGraphicsProtocol::Kitty);
        assert_eq!(p.next().next(), TerminalGraphicsProtocol::ITerm2);
        assert_eq!(p.next().next().next(), TerminalGraphicsProtocol::Sixel);
        assert_eq!(
            p.next().next().next().next(),
            TerminalGraphicsProtocol::HalfBlock
        );

        assert_eq!(
            GraphicsPreference::from_str("auto").expect("auto"),
            GraphicsPreference::Auto
        );
        assert_eq!(
            GraphicsPreference::from_str("KITTY").expect("kitty"),
            GraphicsPreference::Forced(TerminalGraphicsProtocol::Kitty)
        );
        assert_eq!(
            GraphicsPreference::from_str("iterm").expect("iterm"),
            GraphicsPreference::Forced(TerminalGraphicsProtocol::ITerm2)
        );
        assert_eq!(
            GraphicsPreference::from_str("sixel").expect("sixel"),
            GraphicsPreference::Forced(TerminalGraphicsProtocol::Sixel)
        );
        assert_eq!(
            GraphicsPreference::from_str("unicode").expect("unicode"),
            GraphicsPreference::Forced(TerminalGraphicsProtocol::HalfBlock)
        );
        assert_eq!(
            GraphicsPreference::from_str("half-block").expect("half-block"),
            GraphicsPreference::Forced(TerminalGraphicsProtocol::HalfBlock)
        );
        assert!(GraphicsPreference::from_str("unknown").is_err());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn detects_native_protocols_from_env() {
        // Ghostty via resources dir, TERM, or TERM_PROGRAM
        assert_eq!(
            detect_graphics_protocol_from_env(
                None,
                Some("xterm-256color"),
                None,
                None,
                None,
                Some("/usr/share/ghostty"),
                false,
            ),
            TerminalGraphicsProtocol::Kitty
        );
        assert_eq!(
            detect_graphics_protocol_from_env(
                None,
                Some("xterm-ghostty"),
                None,
                None,
                None,
                None,
                false
            ),
            TerminalGraphicsProtocol::Kitty
        );
        assert_eq!(
            detect_graphics_protocol_from_env(
                None,
                Some("xterm-256color"),
                Some("Ghostty"),
                None,
                None,
                None,
                false,
            ),
            TerminalGraphicsProtocol::Kitty
        );

        // Kitty via KITTY_WINDOW_ID or TERM
        assert_eq!(
            detect_graphics_protocol_from_env(None, None, None, Some("1"), None, None, false),
            TerminalGraphicsProtocol::Kitty
        );
        assert_eq!(
            detect_graphics_protocol_from_env(
                None,
                Some("xterm-kitty"),
                None,
                None,
                None,
                None,
                false
            ),
            TerminalGraphicsProtocol::Kitty
        );

        // WezTerm via WEZTERM_EXECUTABLE or TERM_PROGRAM
        assert_eq!(
            detect_graphics_protocol_from_env(
                None,
                Some("xterm-256color"),
                None,
                None,
                Some("/usr/bin/wezterm-gui"),
                None,
                false,
            ),
            TerminalGraphicsProtocol::Kitty
        );
        assert_eq!(
            detect_graphics_protocol_from_env(
                None,
                Some("xterm-256color"),
                Some("WezTerm"),
                None,
                None,
                None,
                false,
            ),
            TerminalGraphicsProtocol::Kitty
        );

        // iTerm2, mintty, Tabby, Hyper
        for prog in ["iTerm.app", "mintty", "Tabby", "Hyper"] {
            assert_eq!(
                detect_graphics_protocol_from_env(
                    None,
                    Some("xterm-256color"),
                    Some(prog),
                    None,
                    None,
                    None,
                    false,
                ),
                TerminalGraphicsProtocol::ITerm2
            );
        }

        // Sixel terminals
        for term in [
            "foot",
            "foot-extra",
            "xterm-sixel",
            "mlterm",
            "contour",
            "vt340",
        ] {
            assert_eq!(
                detect_graphics_protocol_from_env(None, Some(term), None, None, None, None, false),
                TerminalGraphicsProtocol::Sixel
            );
        }
    }

    #[test]
    fn multiplexer_fallback_and_env_override() {
        // Safe fallback inside tmux / screen even if outer terminal env vars leak through
        assert_eq!(
            detect_graphics_protocol_from_env(
                None,
                Some("xterm-kitty"),
                Some("iTerm.app"),
                Some("42"),
                Some("/usr/bin/wezterm"),
                Some("/usr/share/ghostty"),
                true,
            ),
            TerminalGraphicsProtocol::HalfBlock
        );

        // Dumb or unknown terminal falls back to HalfBlock
        assert_eq!(
            detect_graphics_protocol_from_env(None, Some("dumb"), None, None, None, None, false),
            TerminalGraphicsProtocol::HalfBlock
        );
        assert_eq!(
            detect_graphics_protocol_from_env(None, None, None, None, None, None, false),
            TerminalGraphicsProtocol::HalfBlock
        );

        // Explicit PERTURN_GRAPHICS override wins over everything, including multiplexers
        assert_eq!(
            detect_graphics_protocol_from_env(
                Some("kitty"),
                Some("dumb"),
                None,
                None,
                None,
                None,
                true,
            ),
            TerminalGraphicsProtocol::Kitty
        );
        assert_eq!(
            detect_graphics_protocol_from_env(
                Some("sixel"),
                Some("xterm-kitty"),
                Some("Ghostty"),
                Some("1"),
                None,
                None,
                false,
            ),
            TerminalGraphicsProtocol::Sixel
        );
        assert_eq!(
            detect_graphics_protocol_from_env(
                Some("halfblock"),
                Some("xterm-kitty"),
                None,
                Some("1"),
                None,
                None,
                false,
            ),
            TerminalGraphicsProtocol::HalfBlock
        );
    }

    #[test]
    fn encodes_kitty_single_and_multi_chunk_apc_frames() {
        // Single-chunk payload (< 4096 base64 chars)
        let small = b"\x89PNG\r\n\x1a\nsmall-payload";
        let single = encode_kitty_png(small, 32, 10);
        let expected_b64 = STANDARD.encode(small);
        assert_eq!(
            single,
            format!("\x1b_Ga=T,f=100,c=32,r=10,q=2,m=0;{expected_b64}\x1b\\")
        );

        // Multi-chunk payload (> 4096 base64 chars => 4000 raw bytes -> 5336 base64 chars -> 2 chunks)
        let large = vec![0xABu8; 4000];
        let multi = encode_kitty_png(&large, 48, 14);
        let frames: Vec<&str> = multi.split("\x1b\\").filter(|s| !s.is_empty()).collect();
        assert_eq!(frames.len(), 2);
        assert!(frames[0].starts_with("\x1b_Ga=T,f=100,c=48,r=14,q=2,m=1;"));
        assert!(frames[1].starts_with("\x1b_Gm=0;"));

        let (_, chunk0) = frames[0].split_once(';').expect("header separator");
        let (_, chunk1) = frames[1].split_once(';').expect("continuation separator");
        assert_eq!(chunk0.len(), KITTY_CHUNK_SIZE);
        assert!(chunk1.len() <= KITTY_CHUNK_SIZE);
        let reassembled = format!("{chunk0}{chunk1}");
        assert_eq!(STANDARD.decode(reassembled).expect("base64"), large);
    }

    #[test]
    fn encodes_iterm2_osc_1337_inline_image() {
        let payload = b"\x89PNG\r\n\x1a\nhello-iterm";
        let seq = encode_iterm2_png(payload, "diagram.png", 40, 12);
        let b64_name = STANDARD.encode("diagram.png");
        let b64_data = STANDARD.encode(payload);
        assert_eq!(
            seq,
            format!(
                "\x1b]1337;File=name={b64_name};size={};width=40;height=12;inline=1:{b64_data}\x07",
                payload.len()
            )
        );
    }

    #[test]
    fn encodes_sixel_with_dcs_framing_palette_bands_and_rle() {
        // 16x12 two-color image (left half pure red, right half pure cyan) => 2 sixel bands
        let mut buf: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::new(16, 12);
        for y in 0..12 {
            for x in 0..16 {
                let px = if x < 8 {
                    Rgba([255, 0, 0, 255])
                } else {
                    Rgba([0, 255, 255, 255])
                };
                buf.put_pixel(x, y, px);
            }
        }
        let img = DynamicImage::ImageRgba8(buf);
        let seq = encode_sixel(&img, 480, 280);

        assert!(seq.starts_with("\x1bPq"));
        assert!(seq.ends_with("\x1b\\"));
        // Only the two used registers should be emitted (cyan=(0,100,100) and red=(100,0,0))
        assert!(seq.contains("#0;2;0;100;100"));
        assert!(seq.contains("#1;2;100;0;0"));
        assert!(!seq.contains("#2;2;"));
        // Two 6-pixel bands separated by `-` and two colors within a band separated by `$`
        assert!(seq.contains('-'));
        assert!(seq.contains('$'));
        // Runs of 8 pixels compress with RLE `!<count><ch>`
        assert!(seq.contains("!8~"));
    }

    #[test]
    fn encode_native_from_base64_handles_all_protocols() {
        let b64 = make_png_base64(24, 18, Rgba([40, 160, 250, 255]));

        assert!(
            encode_native_from_base64(
                &b64,
                "sample.png",
                TerminalGraphicsProtocol::HalfBlock,
                20,
                8
            )
            .is_none()
        );

        let kitty =
            encode_native_from_base64(&b64, "sample.png", TerminalGraphicsProtocol::Kitty, 20, 8)
                .expect("kitty");
        assert!(kitty.starts_with("\x1b_Ga=T,f=100,c=20,r=8,q=2,m="));
        assert!(kitty.ends_with("\x1b\\"));

        let iterm =
            encode_native_from_base64(&b64, "sample.png", TerminalGraphicsProtocol::ITerm2, 20, 8)
                .expect("iterm2");
        assert!(iterm.starts_with("\x1b]1337;File=name="));
        assert!(iterm.ends_with('\x07'));

        let sixel =
            encode_native_from_base64(&b64, "sample.png", TerminalGraphicsProtocol::Sixel, 20, 8)
                .expect("sixel");
        assert!(sixel.starts_with("\x1bPq"));
        assert!(sixel.ends_with("\x1b\\"));

        // Non-PNG input (JPEG) is transparently re-encoded to PNG for Kitty
        let rgb_img =
            DynamicImage::ImageRgb8(ImageBuffer::from_pixel(16, 12, image::Rgb([30, 140, 240])));
        let mut jpeg_buf = Cursor::new(Vec::new());
        rgb_img
            .write_to(&mut jpeg_buf, ImageFormat::Jpeg)
            .expect("encode jpeg");
        let jpeg_b64 = STANDARD.encode(jpeg_buf.into_inner());
        let kitty_from_jpeg = encode_native_from_base64(
            &jpeg_b64,
            "photo.jpg",
            TerminalGraphicsProtocol::Kitty,
            20,
            8,
        )
        .expect("kitty from jpeg");
        let (_, payload_b64) = kitty_from_jpeg
            .trim_end_matches("\x1b\\")
            .split_once(';')
            .expect("kitty header");
        let decoded_png = STANDARD.decode(payload_b64).expect("decode re-encoded png");
        assert!(decoded_png.starts_with(PNG_MAGIC));
    }

    #[test]
    fn sanitizes_iterm2_label_and_resizes_oversized_native_png() {
        let payload = b"\x89PNG\r\n\x1a\nhello";
        let seq = encode_iterm2_png(
            payload,
            "C:\\Users\\dev\\sub/dir\\bad\x07\x1bname.png",
            20,
            8,
        );
        let expected_name = STANDARD.encode("badname.png");
        assert!(seq.contains(&format!("name={expected_name};")));

        let seq_ctrl = encode_iterm2_png(payload, "/tmp/\x07\x1b\n", 20, 8);
        let fallback_name = STANDARD.encode("image.png");
        assert!(seq_ctrl.contains(&format!("name={fallback_name};")));

        let long_label = format!("/var/tmp/{}.png", "x".repeat(100));
        let seq_long = encode_iterm2_png(payload, &long_label, 20, 8);
        let expected_long = STANDARD.encode("x".repeat(MAX_ITERM2_LABEL_CHARS));
        assert!(seq_long.contains(&format!("name={expected_long};")));

        // Oversized PNG (> MAX_IMAGE_LONG_EDGE) is resized before Kitty emission.
        let wide_b64 = make_png_base64(MAX_IMAGE_LONG_EDGE + 400, 200, Rgba([10, 20, 30, 255]));
        let kitty = encode_native_from_base64(
            &wide_b64,
            "wide.png",
            TerminalGraphicsProtocol::Kitty,
            40,
            10,
        )
        .expect("resized kitty");
        let reassembled: String = kitty
            .split("\x1b\\")
            .filter(|s| !s.is_empty())
            .map(|frame| frame.split_once(';').expect("chunk sep").1)
            .collect();
        let out_png = STANDARD.decode(reassembled).expect("decode kitty png");
        let decoded = image::load_from_memory(&out_png).expect("valid resized png");
        assert!(decoded.width() <= MAX_IMAGE_LONG_EDGE);
        assert!(decoded.height() <= MAX_IMAGE_LONG_EDGE);

        // Payloads exceeding 16 MiB are rejected before decoding.
        let huge_b64 = "A".repeat(crate::images::MAX_DECODED_IMAGE_BYTES.div_ceil(3) * 4 + 4);
        assert!(
            encode_native_from_base64(
                &huge_b64,
                "huge.png",
                TerminalGraphicsProtocol::Kitty,
                20,
                8
            )
            .is_none()
        );
    }
}
