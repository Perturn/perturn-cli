//! Clipboard image paste (`Ctrl+V`), OSC 9 terminal desktop notifications, and `$VISUAL`/`$EDITOR`
//! external prompt editing (`Ctrl+G`).

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use uuid::Uuid;

use crate::images::{AttachedImage, load_and_resize_image};

const MAX_NOTIFICATION_CHARS: usize = 256;

/// RAII guard that removes a private temporary directory on drop.
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(prefix: &str) -> io::Result<Self> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Attempts to read a PNG image from the OS clipboard without extra native crate dependencies.
///
/// Saves clipboard image bytes to a private temporary PNG file, loads and resizes it via
/// [`crate::images::load_and_resize_image`], and always deletes the temporary file.
/// Returns `None` cleanly when the clipboard contains text, is empty, or no clipboard utility is
/// available.
pub fn read_clipboard_image() -> Option<AttachedImage> {
    let temp_dir = TempDirGuard::create("perturn-clip").ok()?;
    let png_path = temp_dir.path().join("clipboard.png");

    if !export_clipboard_png(&png_path) {
        return None;
    }

    let metadata = fs::metadata(&png_path).ok()?;
    if metadata.len() == 0 {
        return None;
    }

    let mut attached = load_and_resize_image(&png_path).ok()?;
    attached.label = "clipboard.png".to_string();
    Some(attached)
}

fn export_clipboard_png(dest: &Path) -> bool {
    #[cfg(windows)]
    {
        const SCRIPT: &str = "\
            Add-Type -AssemblyName System.Windows.Forms; \
            Add-Type -AssemblyName System.Drawing; \
            $img = [System.Windows.Forms.Clipboard]::GetImage(); \
            if ($null -eq $img) { exit 2 }; \
            try { \
                $img.Save($env:PERTURN_CLIPBOARD_OUT, [System.Drawing.Imaging.ImageFormat]::Png) \
            } finally { \
                $img.Dispose() \
            }";

        Command::new("powershell")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-STA",
                "-Command",
                SCRIPT,
            ])
            .env("PERTURN_CLIPBOARD_OUT", dest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(target_os = "macos")]
    {
        const APPLESCRIPT: &str = r#"
            set outPath to system attribute "PERTURN_CLIPBOARD_OUT"
            try
                set pngData to the clipboard as «class PNGf»
                set outFile to open for access POSIX file outPath with write permission
                set eof outFile to 0
                write pngData to outFile
                close access outFile
            on error
                try
                    close access POSIX file outPath
                end try
                error number -128
            end try
        "#;

        if Command::new("pngpaste")
            .arg(dest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return true;
        }

        Command::new("osascript")
            .args(["-e", APPLESCRIPT])
            .env("PERTURN_CLIPBOARD_OUT", dest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let candidates: &[(&str, &[&str])] = &[
            ("wl-paste", &["--no-newline", "--type", "image/png"]),
            (
                "xclip",
                &["-selection", "clipboard", "-t", "image/png", "-o"],
            ),
        ];
        for (bin, args) in candidates {
            if let Ok(output) = Command::new(bin)
                .args(*args)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                && output.status.success()
                && !output.stdout.is_empty()
                && fs::write(dest, &output.stdout).is_ok()
            {
                return true;
            }
        }
        false
    }
}

/// Sanitizes notification text by stripping ANSI/OSC escape sequences and all control characters,
/// collapsing whitespace into single spaces, and bounding length so terminal escape framing stays
/// well-formed.
pub fn sanitize_notification_text(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len().min(MAX_NOTIFICATION_CHARS));
    let mut chars = text.chars().peekable();
    let mut last_was_space = true;

    while let Some(ch) = chars.next() {
        // Strip ANSI/OSC escape sequences starting with ESC (0x1B).
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    // Consume CSI parameters until final byte in 0x40..=0x7E.
                    for next_ch in chars.by_ref() {
                        if ('@'..='~').contains(&next_ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    // Consume OSC payload until BEL (0x07) or ST (ESC \).
                    while let Some(next_ch) = chars.next() {
                        if next_ch == '\x07' {
                            break;
                        }
                        if next_ch == '\x1b' && chars.peek() == Some(&'\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }

        if ch == '\n' || ch == '\r' || ch == '\t' || ch.is_whitespace() {
            if !last_was_space {
                cleaned.push(' ');
                last_was_space = true;
            }
            continue;
        }

        // Drop C0/DEL/C1 control characters (including BEL \x07, NUL, etc.).
        if ch.is_control() {
            continue;
        }

        cleaned.push(ch);
        last_was_space = false;

        if cleaned.chars().count() >= MAX_NOTIFICATION_CHARS {
            break;
        }
    }

    cleaned.trim().to_string()
}

/// Formats a sanitized OSC 9 terminal notification escape sequence (`\x1b]9;<title>: <body>\x07`).
/// Returns `None` if both `title` and `body` sanitize to empty strings.
pub fn format_osc9_notification(title: &str, body: &str) -> Option<String> {
    let clean_title = sanitize_notification_text(title);
    let clean_body = sanitize_notification_text(body);

    match (clean_title.is_empty(), clean_body.is_empty()) {
        (true, true) => None,
        (false, true) => Some(format!("\x1b]9;{clean_title}\x07")),
        (true, false) => Some(format!("\x1b]9;{clean_body}\x07")),
        (false, false) => Some(format!("\x1b]9;{clean_title}: {clean_body}\x07")),
    }
}

/// Sends a desktop notification through the active terminal emulator using OSC 9
/// (supported by Windows Terminal, iTerm2, Ghostty, WezTerm, etc.).
pub fn send_terminal_notification(title: &str, body: &str) {
    let Some(seq) = format_osc9_notification(title, body) else {
        return;
    };
    let mut stdout = io::stdout();
    let _ = stdout.write_all(seq.as_bytes());
    let _ = stdout.flush();
}

/// Opens `$VISUAL` or `$EDITOR` (falling back to `notepad` on Windows or `vi` on Unix) on a
/// private temporary `.md` file seeded with `initial_text`.
///
/// Returns `Ok(Some(updated))` when the user modifies and saves the file, `Ok(None)` when the
/// text is unchanged, or `Err` if launching the editor fails or it exits with a non-zero status.
pub fn open_external_editor(initial_text: &str) -> Result<Option<String>, String> {
    let editor_raw = resolve_editor_env();
    let (program, args) = parse_editor_command(&editor_raw)
        .ok_or_else(|| "no external editor configured in $VISUAL or $EDITOR".to_string())?;

    let temp_dir = TempDirGuard::create("perturn-edit")
        .map_err(|err| format!("failed to create temporary editor directory: {err}"))?;
    let file_path = temp_dir.path().join("prompt.md");

    write_private_file(&file_path, initial_text.as_bytes())
        .map_err(|err| format!("failed to write temporary prompt file: {err}"))?;

    let status = Command::new(&program)
        .args(&args)
        .arg(&file_path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|err| format!("failed to launch external editor `{program}`: {err}"))?;

    if !status.success() {
        return Err(format!(
            "external editor `{program}` exited with status {status}"
        ));
    }

    let edited = fs::read_to_string(&file_path)
        .map_err(|err| format!("failed to read edited prompt file: {err}"))?;

    if edited == initial_text {
        Ok(None)
    } else {
        Ok(Some(edited))
    }
}

fn resolve_editor_env() -> String {
    for var in ["VISUAL", "EDITOR"] {
        if let Ok(val) = std::env::var(var)
            && !val.trim().is_empty()
        {
            return val;
        }
    }
    if cfg!(windows) {
        "notepad".to_string()
    } else {
        "vi".to_string()
    }
}

/// Splits an `$EDITOR` / `$VISUAL` command string into `(program, args)`, respecting single and
/// double quotes for paths with spaces (e.g. `"C:/Program Files/VS Code/code.exe" --wait`).
pub fn parse_editor_command(raw: &str) -> Option<(String, Vec<String>)> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;

    for ch in raw.chars() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    let mut iter = tokens.into_iter();
    let program = iter.next()?;
    let args: Vec<String> = iter.collect();
    Some((program, args))
}

fn write_private_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(contents)?;
    file.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_control_chars_and_escape_sequences_in_notifications() {
        let dirty = "\x1b[31mPerturn\x1b[0m\x07\nApproval\tneeded\r\n\x00now\u{0085}!";
        assert_eq!(
            sanitize_notification_text(dirty),
            "Perturn Approval needed now !"
        );

        let osc_injection = "Done\x1b]9;spoofed\x07 safely";
        assert_eq!(sanitize_notification_text(osc_injection), "Done safely");
    }

    #[test]
    fn formats_osc9_notification_safely() {
        let seq = format_osc9_notification("Perturn", "Turn finished\x07\nCheck diff")
            .expect("osc9 sequence");
        assert_eq!(seq, "\x1b]9;Perturn: Turn finished Check diff\x07");

        // Exactly one ESC at start and one BEL at end.
        assert_eq!(seq.matches('\x1b').count(), 1);
        assert_eq!(seq.matches('\x07').count(), 1);

        assert_eq!(
            format_osc9_notification("Perturn", "   \x07\n"),
            Some("\x1b]9;Perturn\x07".to_string())
        );
        assert_eq!(
            format_osc9_notification("", "Approval needed"),
            Some("\x1b]9;Approval needed\x07".to_string())
        );
        assert_eq!(format_osc9_notification("\x07", "\r\n"), None);
    }

    #[test]
    fn parses_editor_commands_with_quotes_and_flags() {
        assert_eq!(
            parse_editor_command("code --wait --new-window"),
            Some((
                "code".to_string(),
                vec!["--wait".to_string(), "--new-window".to_string()]
            ))
        );
        assert_eq!(
            parse_editor_command("\"C:/Program Files/Editor/ed.exe\" --wait"),
            Some((
                "C:/Program Files/Editor/ed.exe".to_string(),
                vec!["--wait".to_string()]
            ))
        );
        assert_eq!(parse_editor_command("   "), None);
    }
}
