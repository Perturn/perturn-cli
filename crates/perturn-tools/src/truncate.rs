//! Head + tail output truncation with overflow spill files so large tool outputs never blow up
//! the LLM context window while remaining inspectable via `read`.

use std::fs;
use std::path::PathBuf;

use uuid::Uuid;

/// Default cap for tool text output before head/tail truncation + spill file.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 32 * 1024;

/// Bounds `text` to `max_bytes` (keeping head and tail). When truncated, writes the full output
/// to a temporary spill file and returns `(truncated_text, Some(spill_path))`.
pub fn bound_output(text: &str, max_bytes: usize) -> (String, Option<String>) {
    if text.len() <= max_bytes {
        return (text.to_string(), None);
    }

    let spill_path = write_spill_file(text);
    let half = max_bytes / 2;
    let mut head_end = half.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(half);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }

    let omitted = text
        .len()
        .saturating_sub(head_end + (text.len() - tail_start));
    let note = match &spill_path {
        Some(path) => format!(
            "\n\n... [{omitted} bytes omitted; full output saved to {}] ...\n\n",
            path.display()
        ),
        None => format!("\n\n... [{omitted} bytes omitted] ...\n\n"),
    };
    let combined = format!("{}{}{}", &text[..head_end], note, &text[tail_start..]);
    (
        combined,
        spill_path.map(|p| p.to_string_lossy().into_owned()),
    )
}

fn write_spill_file(text: &str) -> Option<PathBuf> {
    let dir = std::env::temp_dir().join("perturn-tool-output");
    fs::create_dir_all(&dir).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    let file = dir.join(format!("out-{}.txt", Uuid::new_v4()));
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)
            .ok()?;
        let _ = fs::set_permissions(&file, fs::Permissions::from_mode(0o600));
        f.write_all(text.as_bytes()).ok()?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&file, text).ok()?;
    }
    Some(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_large_output_and_writes_spill_file() {
        let big = "a".repeat(2_000);
        let (bounded, spill) = bound_output(&big, 400);
        assert!(bounded.contains("bytes omitted"));
        let path = spill.expect("spill file path");
        let full = fs::read_to_string(&path).expect("read spill");
        assert_eq!(full.len(), 2_000);
        let _ = fs::remove_file(path);
    }
}
