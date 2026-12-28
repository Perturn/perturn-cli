//! Terminal mouse text-selection extraction and cross-platform clipboard copy
//! (instant OSC 52 + non-blocking native OS clipboard write).

use std::io::{self, Write as _};
use std::process::{Command, Stdio};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ratatui::buffer::Buffer;

/// Normalizes two `(col, row)` screen coordinates into reading order `(start, end)`.
pub const fn normalize_selection(a: (u16, u16), b: (u16, u16)) -> ((u16, u16), (u16, u16)) {
    if a.1 < b.1 || (a.1 == b.1 && a.0 <= b.0) {
        (a, b)
    } else {
        (b, a)
    }
}

/// Extracts visible text from `buf` across the inclusive reading-order range `start..=end`.
pub fn extract_selection_text(buf: &Buffer, start: (u16, u16), end: (u16, u16)) -> String {
    let area = buf.area;
    if area.width == 0 || area.height == 0 {
        return String::new();
    }
    let ((x0, y0), (x1, y1)) = normalize_selection(start, end);
    let max_x = area.right().saturating_sub(1);
    let max_y = area.bottom().saturating_sub(1);

    let y_start = y0.clamp(area.y, max_y);
    let y_end = y1.clamp(area.y, max_y);
    let mut lines = Vec::with_capacity(usize::from(y_end.saturating_sub(y_start)) + 1);

    for y in y_start..=y_end {
        let row_x0 = if y == y_start {
            x0.clamp(area.x, max_x)
        } else {
            area.x
        };
        let row_x1 = if y == y_end {
            x1.clamp(area.x, max_x)
        } else {
            max_x
        };
        let mut row = String::new();
        for x in row_x0..=row_x1 {
            let sym = buf[(x, y)].symbol();
            if !sym.is_empty() {
                row.push_str(sym);
            }
        }
        lines.push(row.trim_end().to_string());
    }

    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    while lines.first().is_some_and(String::is_empty) {
        lines.remove(0);
    }
    lines.join("\n")
}

/// Copies `text` to the clipboard via instant OSC 52 (for modern terminals & SSH) plus a
/// background native OS clipboard command so Ctrl+V works everywhere without blocking the TUI.
pub fn copy_to_clipboard(text: &str) {
    if text.is_empty() {
        return;
    }

    // 1. Instant OSC 52 escape sequence supported by Windows Terminal, iTerm2, Ghostty, Kitty, WezTerm.
    let encoded = STANDARD.encode(text.as_bytes());
    let mut stdout = io::stdout();
    let _ = write!(stdout, "\x1b]52;c;{encoded}\x07");
    let _ = stdout.flush();

    // 2. Non-blocking native OS clipboard write so Ctrl+V works even if OSC 52 is disabled.
    let owned = text.to_string();
    std::thread::spawn(move || {
        write_native_clipboard(&owned);
    });
}

fn write_native_clipboard(text: &str) {
    #[cfg(windows)]
    {
        // Use PowerShell `Set-Clipboard` with explicit UTF-8 stdin so Unicode/code copies losslessly.
        let mut cmd = Command::new("powershell");
        cmd.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::InputEncoding = [System.Text.Encoding]::UTF8; $v = [Console]::In.ReadToEnd(); Set-Clipboard -Value $v",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(mut child) = Command::new("pbcopy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let candidates: &[(&str, &[&str])] = &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ];
        for (bin, args) in candidates {
            if let Ok(mut child) = Command::new(bin)
                .args(*args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                if child.wait().is_ok_and(|s| s.success()) {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    use super::*;

    #[test]
    fn extracts_single_and_multiline_selection_in_reading_order() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 4));
        buf.set_string(0, 0, "hello perturn world", Style::default());
        buf.set_string(0, 1, "second line here", Style::default());
        buf.set_string(0, 2, "third line", Style::default());

        assert_eq!(extract_selection_text(&buf, (6, 0), (12, 0)), "perturn");
        // Reverse drag (bottom-right to top-left) normalizes cleanly.
        assert_eq!(extract_selection_text(&buf, (12, 0), (6, 0)), "perturn");
        assert_eq!(
            extract_selection_text(&buf, (6, 0), (5, 1)),
            "perturn world\nsecond"
        );
    }
}
