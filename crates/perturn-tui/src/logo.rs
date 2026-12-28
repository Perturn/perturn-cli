//! Official Perturn "Interlock" ASCII logo art, 3-stop brand gradient interpolation,
//! and startup animation frames.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::theme::ThemeKind;

/// Official baked 8-row × 22-column Perturn "Interlock" mark (two offset half-turns).
pub const MARK_ART: &[&str] = &[
    "         ▄▄██████▄▄",
    "       ▄████▀▀▀▀████▄",
    "      ▄██▀        ███▄",
    "▄▄▄   ███    ▄▄▄   ███",
    "███   ▀▀▀    ███   ▀▀▀",
    "▀███        ▄██▀",
    " ▀████▄▄▄▄████▀",
    "   ▀▀██████▀▀",
];

/// Visible column width of [`MARK_ART`].
pub const MARK_COLUMNS: u16 = 22;
/// Row height of [`MARK_ART`].
pub const MARK_ROWS: u16 = 8;

/// Compact 4-row × 12-column variant for shorter or narrow terminal windows.
pub const COMPACT_MARK_ART: &[&str] = &["   ▄████▄", "▄▄ █▀  ▀█", "██ ▄█  █▀", " ▀████▀"];

/// Visible column width of [`COMPACT_MARK_ART`].
pub const COMPACT_MARK_COLUMNS: u16 = 10;
/// Row height of [`COMPACT_MARK_ART`].
pub const COMPACT_MARK_ROWS: u16 = 4;

/// Total ticks (at 40 ms/tick ≈ 1.04 s) for the startup loading animation before docking.
pub const STARTUP_ANIM_TICKS: usize = 26;
/// End of left-to-right arc sweep phase.
pub const SWEEP_END_TICK: usize = 12;
/// End of centered shimmer hold phase; ticks `SHIMMER_END_TICK..STARTUP_ANIM_TICKS` glide top-right.
pub const SHIMMER_END_TICK: usize = 18;

const DARK_STOPS: [(u8, u8, u8); 3] = [(0x5b, 0x93, 0xff), (0xa7, 0x8b, 0xfa), (0x22, 0xd3, 0xee)];
const LIGHT_STOPS: [(u8, u8, u8); 3] = [(0x2b, 0x66, 0xe0), (0x7c, 0x3a, 0xed), (0x0e, 0x74, 0x90)];

/// Evaluates the 3-stop Perturn brand gradient (`0.0 -> 0.55 -> 1.0`) at `t` in `[0.0, 1.0]`.
pub fn brand_gradient(kind: ThemeKind, t: f32) -> Color {
    let stops = match kind {
        ThemeKind::Dark => DARK_STOPS,
        ThemeKind::Light => LIGHT_STOPS,
    };
    let u = t.clamp(0.0, 1.0);
    let mid = 0.55_f32;
    let (from, to, span) = if u <= mid {
        (stops[0], stops[1], u / mid)
    } else {
        (stops[1], stops[2], (u - mid) / (1.0 - mid))
    };
    let lerp = |a: u8, b: u8| -> u8 {
        let af = f32::from(a);
        let bf = f32::from(b);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            (af + (bf - af) * span).round().clamp(0.0, 255.0) as u8
        }
    };
    Color::Rgb(lerp(from.0, to.0), lerp(from.1, to.1), lerp(from.2, to.2))
}

/// Renders [`MARK_ART`] or [`COMPACT_MARK_ART`] into gradient-colored `ratatui` [`Line`]s.
///
/// - `reveal`: `0.0..=1.0` progressive sweep fraction (upper half sweeps left→right, lower half sweeps right→left).
/// - `phase`: `0.0..1.0` cyclic shimmer shift across the 3-stop brand gradient.
/// - `compact`: selects the 4-row compact variant when true, full 8-row mark when false.
pub fn render_logo_lines(
    kind: ThemeKind,
    reveal: f32,
    phase: f32,
    compact: bool,
) -> Vec<Line<'static>> {
    let art = if compact { COMPACT_MARK_ART } else { MARK_ART };
    let max_cols = usize::from(if compact {
        COMPACT_MARK_COLUMNS
    } else {
        MARK_COLUMNS
    });
    let last_col = (max_cols.saturating_sub(1)).max(1);
    let mid_row = art.len() / 2;
    let reveal_clamped = reveal.clamp(0.0, 1.0);

    art.iter()
        .enumerate()
        .map(|(row_idx, raw_line)| {
            let mut spans: Vec<Span<'static>> = Vec::with_capacity(max_cols);
            let chars: Vec<char> = raw_line.chars().collect();
            for col in 0..max_cols {
                let ch = chars.get(col).copied().unwrap_or(' ');
                if ch == ' ' {
                    spans.push(Span::raw(" "));
                    continue;
                }

                #[allow(clippy::cast_precision_loss)]
                let norm_x = (col as f32) / (last_col as f32);
                // Upper arc reveals left->right, lower arc reveals right->left (interlocked turns).
                let progress = if row_idx < mid_row {
                    norm_x
                } else {
                    1.0 - norm_x
                };

                if progress > reveal_clamped {
                    spans.push(Span::raw(" "));
                    continue;
                }

                // Cyclic smooth shimmer shift when `phase > 0`.
                let shifted = (norm_x + phase).rem_euclid(1.0);
                let wave = if phase > 0.0 {
                    // Ping-pong smoothly so gradient doesn't jump at wrap boundary.
                    if shifted <= 0.5 {
                        shifted * 2.0
                    } else {
                        (1.0 - shifted) * 2.0
                    }
                } else {
                    norm_x
                };
                let color = brand_gradient(kind, wave);
                spans.push(Span::styled(ch.to_string(), Style::default().fg(color)));
            }
            Line::from(spans)
        })
        .collect()
}

/// Computes `(reveal_fraction, shimmer_phase, dock_progress)` for startup animation tick `tick`.
/// `dock_progress == 0.0` is centered; `1.0` is fully docked at top-right.
#[allow(clippy::cast_precision_loss)]
pub fn startup_anim_state(tick: usize) -> (f32, f32, f32) {
    if tick >= STARTUP_ANIM_TICKS {
        return (1.0, 0.0, 1.0);
    }
    let reveal = if tick <= SWEEP_END_TICK {
        (tick as f32) / (SWEEP_END_TICK as f32)
    } else {
        1.0
    };
    let phase = ((tick as f32) * 0.045).rem_euclid(1.0);
    let dock = if tick <= SHIMMER_END_TICK {
        0.0
    } else {
        let linear =
            ((tick - SHIMMER_END_TICK) as f32) / ((STARTUP_ANIM_TICKS - SHIMMER_END_TICK) as f32);
        // Cubic ease-out for crisp settling into the top-right corner.
        1.0 - (1.0 - linear.clamp(0.0, 1.0)).powi(3)
    };
    (reveal, phase, dock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_full_and_compact_logo_with_progressive_reveal() {
        let empty = render_logo_lines(ThemeKind::Dark, 0.0, 0.0, false);
        assert_eq!(empty.len(), usize::from(MARK_ROWS));

        let full = render_logo_lines(ThemeKind::Dark, 1.0, 0.0, false);
        assert_eq!(full.len(), usize::from(MARK_ROWS));
        let joined: String = full.iter().map(ToString::to_string).collect();
        assert!(joined.contains("▄▄██████▄▄"));
        assert!(joined.contains("▀▀██████▀▀"));

        let compact = render_logo_lines(ThemeKind::Light, 1.0, 0.25, true);
        assert_eq!(compact.len(), usize::from(COMPACT_MARK_ROWS));
    }

    #[test]
    fn startup_anim_transitions_from_sweep_to_docked() {
        let (r0, _, d0) = startup_anim_state(0);
        assert!(r0 < 0.01);
        assert!(d0 < 0.01);

        let (r_mid, _, d_mid) = startup_anim_state(SHIMMER_END_TICK);
        assert!((r_mid - 1.0).abs() < 0.01);
        assert!(d_mid < 0.01);

        let (r_end, _, d_end) = startup_anim_state(STARTUP_ANIM_TICKS);
        assert!((r_end - 1.0).abs() < 0.01);
        assert!((d_end - 1.0).abs() < 0.01);
    }
}
