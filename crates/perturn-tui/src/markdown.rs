//! Streaming Markdown renderer with `pulldown-cmark` + `syntect` syntax highlighting
//! and colored unified diff rendering for `ratatui`.

use std::sync::OnceLock;

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::ThemeSet;
use syntect::parsing::SyntaxSet;

use crate::graphs::render_graph_block;
use crate::theme::Theme;

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static THEME_SET: OnceLock<ThemeSet> = OnceLock::new();

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn theme_set() -> &'static ThemeSet {
    THEME_SET.get_or_init(ThemeSet::load_defaults)
}

/// Renders Markdown source into styled `ratatui` [`Line`]s, syntax-highlighting fenced code blocks.
#[allow(clippy::too_many_lines)]
pub fn render_markdown(input: &str, theme: Theme) -> Vec<Line<'static>> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_TASKLISTS);

    let parser = Parser::new_ext(input, opts);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current_spans: Vec<Span<'static>> = Vec::new();

    let mut bold = false;
    let mut italic = false;
    let mut strike = false;
    let mut in_heading: Option<HeadingLevel> = None;
    let mut in_blockquote = false;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut in_code_block = false;
    let mut code_lang = String::new();
    let mut code_buf = String::new();

    let flush_line = |lines: &mut Vec<Line<'static>>, spans: &mut Vec<Span<'static>>| {
        if !spans.is_empty() {
            lines.push(Line::from(std::mem::take(spans)));
        }
    };

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    flush_line(&mut lines, &mut current_spans);
                    if !lines.is_empty() {
                        lines.push(Line::default());
                    }
                    in_heading = Some(level);
                    let prefix = match level {
                        HeadingLevel::H1 => "# ",
                        HeadingLevel::H2 => "## ",
                        HeadingLevel::H3 => "### ",
                        _ => "#### ",
                    };
                    current_spans.push(Span::styled(prefix.to_string(), theme.heading_style()));
                }
                Tag::Paragraph => {
                    if in_blockquote && current_spans.is_empty() {
                        current_spans.push(Span::styled("│ ".to_string(), theme.muted_style()));
                    }
                }
                Tag::BlockQuote(_) => {
                    flush_line(&mut lines, &mut current_spans);
                    in_blockquote = true;
                }
                Tag::List(start) => {
                    flush_line(&mut lines, &mut current_spans);
                    list_stack.push(start);
                }
                Tag::Item => {
                    flush_line(&mut lines, &mut current_spans);
                    let indent = "  ".repeat(list_stack.len().saturating_sub(1));
                    let marker = match list_stack.last_mut() {
                        Some(Some(num)) => {
                            let s = format!("{indent}{num}. ");
                            *num += 1;
                            s
                        }
                        _ => format!("{indent}• "),
                    };
                    current_spans.push(Span::styled(marker, Style::default().fg(theme.accent)));
                }
                Tag::CodeBlock(kind) => {
                    flush_line(&mut lines, &mut current_spans);
                    in_code_block = true;
                    code_buf.clear();
                    code_lang = match kind {
                        CodeBlockKind::Fenced(lang) => {
                            lang.split_whitespace().next().unwrap_or("").to_string()
                        }
                        CodeBlockKind::Indented => String::new(),
                    };
                }
                Tag::Strong => bold = true,
                Tag::Emphasis => italic = true,
                Tag::Strikethrough => strike = true,
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Heading(_) => {
                    in_heading = None;
                    flush_line(&mut lines, &mut current_spans);
                }
                TagEnd::Paragraph => {
                    flush_line(&mut lines, &mut current_spans);
                    if list_stack.is_empty() {
                        lines.push(Line::default());
                    }
                }
                TagEnd::BlockQuote(_) => {
                    flush_line(&mut lines, &mut current_spans);
                    in_blockquote = false;
                }
                TagEnd::List(_) => {
                    flush_line(&mut lines, &mut current_spans);
                    list_stack.pop();
                    if list_stack.is_empty() {
                        lines.push(Line::default());
                    }
                }
                TagEnd::Item => {
                    flush_line(&mut lines, &mut current_spans);
                }
                TagEnd::CodeBlock => {
                    in_code_block = false;
                    if let Some(graph_lines) = render_graph_block(&code_buf, &code_lang, theme) {
                        lines.extend(graph_lines);
                    } else {
                        lines.extend(render_code_block(&code_buf, &code_lang, theme));
                    }
                    lines.push(Line::default());
                    code_buf.clear();
                    code_lang.clear();
                }
                TagEnd::Strong => bold = false,
                TagEnd::Emphasis => italic = false,
                TagEnd::Strikethrough => strike = false,
                _ => {}
            },
            Event::Text(text) => {
                if in_code_block {
                    code_buf.push_str(&text);
                } else {
                    let style =
                        active_text_style(theme, in_heading, in_blockquote, bold, italic, strike);
                    for (idx, part) in text.split('\n').enumerate() {
                        if idx > 0 {
                            flush_line(&mut lines, &mut current_spans);
                            if in_blockquote {
                                current_spans
                                    .push(Span::styled("│ ".to_string(), theme.muted_style()));
                            }
                        }
                        if !part.is_empty() {
                            current_spans.push(Span::styled(part.to_string(), style));
                        }
                    }
                }
            }
            Event::Code(code) => {
                let style = Style::default().fg(theme.inline_code_fg).bg(theme.code_bg);
                current_spans.push(Span::styled(format!("`{code}`"), style));
            }
            Event::SoftBreak => {
                current_spans.push(Span::raw(" "));
            }
            Event::HardBreak => {
                flush_line(&mut lines, &mut current_spans);
                if in_blockquote {
                    current_spans.push(Span::styled("│ ".to_string(), theme.muted_style()));
                }
            }
            Event::Rule => {
                flush_line(&mut lines, &mut current_spans);
                lines.push(Line::from(Span::styled(
                    "────────────────────────────────".to_string(),
                    theme.muted_style(),
                )));
            }
            Event::TaskListMarker(checked) => {
                let marker = if checked { "[x] " } else { "[ ] " };
                let color = if checked { theme.success } else { theme.muted };
                current_spans.push(Span::styled(marker.to_string(), Style::default().fg(color)));
            }
            _ => {}
        }
    }

    // Handle an unclosed fenced code block gracefully while streaming tokens mid-block.
    if in_code_block && !code_buf.is_empty() {
        lines.extend(render_code_block(&code_buf, &code_lang, theme));
    } else {
        flush_line(&mut lines, &mut current_spans);
    }

    // Trim trailing blank spacer lines so cards stay tight.
    while lines
        .last()
        .is_some_and(|line| line.spans.is_empty() || line.to_string().trim().is_empty())
    {
        lines.pop();
    }

    lines
}

#[allow(clippy::fn_params_excessive_bools)]
fn active_text_style(
    theme: Theme,
    heading: Option<HeadingLevel>,
    blockquote: bool,
    bold: bool,
    italic: bool,
    strike: bool,
) -> Style {
    let mut style = if heading.is_some() {
        theme.heading_style()
    } else if blockquote {
        theme.muted_style()
    } else {
        theme.text_style()
    };
    if bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if strike {
        style = style.add_modifier(Modifier::CROSSED_OUT);
    }
    style
}

/// Highlights a fenced code block using `syntect` (with graceful fallback to plain monospace).
pub fn render_code_block(code: &str, lang: &str, theme: Theme) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let header_label = if lang.is_empty() {
        "┌─ code".to_string()
    } else {
        format!("┌─ {lang}")
    };
    out.push(Line::from(Span::styled(header_label, theme.muted_style())));

    let ss = syntax_set();
    let ts = theme_set();
    let syntax = if lang.is_empty() {
        ss.find_syntax_plain_text()
    } else {
        ss.find_syntax_by_token(lang)
            .unwrap_or_else(|| ss.find_syntax_plain_text())
    };
    let syn_theme = ts
        .themes
        .get(theme.syntect_theme_name())
        .or_else(|| ts.themes.values().next());

    if let Some(syn_theme) = syn_theme {
        let mut highlighter = HighlightLines::new(syntax, syn_theme);
        for raw_line in code.lines() {
            let mut spans = vec![Span::styled("│ ".to_string(), theme.muted_style())];
            let line_with_nl = format!("{raw_line}\n");
            if let Ok(ranges) = highlighter.highlight_line(&line_with_nl, ss) {
                for (syn_style, slice) in ranges {
                    let clean = slice.trim_end_matches('\n');
                    if clean.is_empty() {
                        continue;
                    }
                    let fg = Color::Rgb(
                        syn_style.foreground.r,
                        syn_style.foreground.g,
                        syn_style.foreground.b,
                    );
                    spans.push(Span::styled(
                        clean.to_string(),
                        Style::default().fg(fg).bg(theme.code_bg),
                    ));
                }
            } else {
                spans.push(Span::styled(
                    raw_line.to_string(),
                    Style::default().fg(theme.text).bg(theme.code_bg),
                ));
            }
            out.push(Line::from(spans));
        }
    } else {
        for raw_line in code.lines() {
            out.push(Line::from(vec![
                Span::styled("│ ".to_string(), theme.muted_style()),
                Span::styled(
                    raw_line.to_string(),
                    Style::default().fg(theme.text).bg(theme.code_bg),
                ),
            ]));
        }
    }

    out.push(Line::from(Span::styled(
        "└─".to_string(),
        theme.muted_style(),
    )));
    out
}

/// Renders a unified diff string with green additions, red deletions, and cyan hunk headers.
pub fn render_unified_diff(
    unified_diff: &str,
    theme: Theme,
    max_lines: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let total = unified_diff.lines().count();
    for raw in unified_diff.lines().take(max_lines) {
        let style = if raw.starts_with("+++") || raw.starts_with("---") {
            theme.muted_style().add_modifier(Modifier::BOLD)
        } else if raw.starts_with("@@") {
            Style::default().fg(theme.diff_hunk_fg)
        } else if raw.starts_with('+') {
            Style::default().fg(theme.diff_add_fg).bg(theme.diff_add_bg)
        } else if raw.starts_with('-') {
            Style::default().fg(theme.diff_del_fg).bg(theme.diff_del_bg)
        } else {
            theme.muted_style()
        };
        lines.push(Line::from(Span::styled(raw.to_string(), style)));
    }
    if total > max_lines {
        lines.push(Line::from(Span::styled(
            format!("… ({} more diff lines)", total - max_lines),
            theme.muted_style(),
        )));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_markdown_headings_lists_and_rust_code_blocks() {
        let md = "# Title\n\nSome **bold** and `code`.\n\n- item one\n- item two\n\n```rust\nfn main() { println!(\"hi\"); }\n```\n";
        let lines = render_markdown(md, Theme::dark());
        let plain: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert!(plain.iter().any(|l| l.contains("# Title")));
        assert!(plain.iter().any(|l| l.contains("`code`")));
        assert!(plain.iter().any(|l| l.contains("• item one")));
        assert!(plain.iter().any(|l| l.contains("┌─ rust")));
        assert!(plain.iter().any(|l| l.contains("fn main()")));
    }

    #[test]
    fn renders_unified_diff_with_truncation_notice() {
        let diff = "--- a/f.rs\n+++ b/f.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n context\n";
        let lines = render_unified_diff(diff, Theme::dark(), 4);
        assert_eq!(lines.len(), 5);
        assert!(lines[4].to_string().contains("2 more diff lines"));
    }
}
