//! Dark and light color themes for `perturn-tui`.
//!
//! Both themes specify an explicit canvas `bg` so switching between `/theme dark` and
//! `/theme light` updates the entire terminal surface cleanly regardless of host terminal defaults.

use ratatui::style::{Color, Modifier, Style};

/// Active visual theme variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeKind {
    #[default]
    Dark,
    Light,
}

impl ThemeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }
}

/// Complete semantic color palette for all TUI surfaces.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub kind: ThemeKind,
    pub bg: Color,
    pub surface: Color,
    pub border: Color,
    pub border_focused: Color,
    pub text: Color,
    pub muted: Color,
    pub brand: Color,
    pub accent: Color,
    pub user_badge: Color,
    pub assistant_badge: Color,
    pub thinking: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    pub diff_add_fg: Color,
    pub diff_add_bg: Color,
    pub diff_del_fg: Color,
    pub diff_del_bg: Color,
    pub diff_hunk_fg: Color,
    pub code_bg: Color,
    pub inline_code_fg: Color,
    pub selection_bg: Color,
    pub selection_fg: Color,
    pub footer_bg: Color,
    pub cursor_fg: Color,
    pub cursor_bg: Color,
}

impl Theme {
    pub const fn for_kind(kind: ThemeKind) -> Self {
        match kind {
            ThemeKind::Dark => Self::dark(),
            ThemeKind::Light => Self::light(),
        }
    }

    pub const fn dark() -> Self {
        Self {
            kind: ThemeKind::Dark,
            bg: Color::Rgb(13, 16, 23),
            surface: Color::Rgb(22, 26, 36),
            border: Color::Rgb(64, 72, 90),
            border_focused: Color::Rgb(91, 147, 255),
            text: Color::Rgb(232, 236, 244),
            muted: Color::Rgb(136, 146, 166),
            brand: Color::Rgb(91, 147, 255),
            accent: Color::Rgb(167, 139, 250),
            user_badge: Color::Rgb(108, 214, 152),
            assistant_badge: Color::Rgb(91, 147, 255),
            thinking: Color::Rgb(148, 156, 178),
            success: Color::Rgb(98, 212, 138),
            warning: Color::Rgb(242, 193, 94),
            error: Color::Rgb(245, 108, 114),
            diff_add_fg: Color::Rgb(132, 232, 164),
            diff_add_bg: Color::Rgb(22, 54, 34),
            diff_del_fg: Color::Rgb(255, 146, 150),
            diff_del_bg: Color::Rgb(66, 26, 30),
            diff_hunk_fg: Color::Rgb(118, 198, 255),
            code_bg: Color::Rgb(26, 30, 42),
            inline_code_fg: Color::Rgb(245, 194, 118),
            selection_bg: Color::Rgb(46, 74, 118),
            selection_fg: Color::Rgb(245, 248, 255),
            footer_bg: Color::Rgb(19, 23, 33),
            cursor_fg: Color::Rgb(13, 16, 23),
            cursor_bg: Color::Rgb(91, 147, 255),
        }
    }

    pub const fn light() -> Self {
        Self {
            kind: ThemeKind::Light,
            bg: Color::Rgb(248, 250, 253),
            surface: Color::Rgb(238, 242, 249),
            border: Color::Rgb(180, 190, 208),
            border_focused: Color::Rgb(43, 102, 224),
            text: Color::Rgb(24, 30, 42),
            muted: Color::Rgb(96, 108, 128),
            brand: Color::Rgb(43, 102, 224),
            accent: Color::Rgb(124, 58, 237),
            user_badge: Color::Rgb(18, 134, 72),
            assistant_badge: Color::Rgb(43, 102, 224),
            thinking: Color::Rgb(102, 112, 132),
            success: Color::Rgb(20, 134, 72),
            warning: Color::Rgb(176, 110, 8),
            error: Color::Rgb(196, 36, 48),
            diff_add_fg: Color::Rgb(16, 104, 52),
            diff_add_bg: Color::Rgb(220, 246, 228),
            diff_del_fg: Color::Rgb(176, 28, 38),
            diff_del_bg: Color::Rgb(252, 224, 228),
            diff_hunk_fg: Color::Rgb(24, 96, 188),
            code_bg: Color::Rgb(232, 237, 246),
            inline_code_fg: Color::Rgb(154, 68, 14),
            selection_bg: Color::Rgb(202, 222, 252),
            selection_fg: Color::Rgb(18, 28, 44),
            footer_bg: Color::Rgb(230, 236, 246),
            cursor_fg: Color::Rgb(248, 250, 253),
            cursor_bg: Color::Rgb(43, 102, 224),
        }
    }

    pub fn base_style(self) -> Style {
        Style::default().fg(self.text).bg(self.bg)
    }

    pub fn text_style(self) -> Style {
        Style::default().fg(self.text)
    }

    pub fn muted_style(self) -> Style {
        Style::default().fg(self.muted)
    }

    pub fn brand_bold(self) -> Style {
        Style::default().fg(self.brand).add_modifier(Modifier::BOLD)
    }

    pub fn heading_style(self) -> Style {
        Style::default()
            .fg(self.accent)
            .add_modifier(Modifier::BOLD)
    }

    pub fn syntect_theme_name(self) -> &'static str {
        match self.kind {
            ThemeKind::Dark => "base16-ocean.dark",
            ThemeKind::Light => "InspiredGitHub",
        }
    }
}
