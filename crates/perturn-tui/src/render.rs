//! Pure `ratatui` rendering for the Perturn interactive terminal UI.

use perturn_mcp::{McpAuthStatus, McpToolPolicy, ToolPinView};
use perturn_plugins::PluginStatus;
use perturn_protocol::{ApprovalRisk, NotifyLevel, SubagentStatus, TurnMode};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Padding, Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use crate::app::{
    ActiveOverlay, ActiveStreamStep, McpModalPrompt, ToolCardStatus, TranscriptEntry, TuiApp,
};
use crate::composer::CompletionPopup;
use crate::logo::{
    COMPACT_MARK_COLUMNS, COMPACT_MARK_ROWS, MARK_COLUMNS, MARK_ROWS, render_logo_lines,
    startup_anim_state,
};
use crate::markdown::{render_markdown, render_unified_diff};
use crate::theme::Theme;

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Renders the entire Perturn TUI frame (explicit theme canvas, startup animation, persistent
/// top-right ASCII logo, transcript with graphs & inline images, composer with software cursor,
/// interactive subagents bar, live footer with router-chosen model, popups, and modals).
pub fn render(frame: &mut Frame<'_>, app: &TuiApp) {
    let area = frame.area();
    if area.width < 10 || area.height < 6 {
        return;
    }

    // Paint explicit theme canvas background across the entire viewport so light/dark themes
    // always look crisp regardless of the host terminal's default palette.
    frame.render_widget(Block::default().style(app.theme.base_style()), area);

    let animating = app.is_startup_animating();
    let (reveal, anim_phase, dock) = startup_anim_state(app.startup_tick);

    if animating && dock <= 0.0 {
        render_startup_splash(frame, area, app, reveal, anim_phase);
        return;
    }

    let compact_logo = area.height < 22 || area.width < 60 || app.compact_header;
    let logo_rows = if compact_logo {
        COMPACT_MARK_ROWS
    } else {
        MARK_ROWS
    };
    let logo_cols = if compact_logo {
        COMPACT_MARK_COLUMNS
    } else {
        MARK_COLUMNS
    };
    let header_height = (logo_rows + 1).min(area.height.saturating_sub(6).max(1));
    let composer_lines = app.composer.lines().len().clamp(1, 5);
    let composer_height = u16::try_from(composer_lines + 2).unwrap_or(5);
    let queue_height = u16::from(!app.queued_followups.is_empty());
    let attachment_height = u16::from(!app.attached_images.is_empty());
    let subagent_bar_height = u16::from(!app.subagents.is_empty());

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_height),
            Constraint::Min(3),
            Constraint::Length(queue_height),
            Constraint::Length(attachment_height),
            Constraint::Length(composer_height),
            Constraint::Length(subagent_bar_height),
            Constraint::Length(1),
        ])
        .split(area);

    let target_logo_rect = render_header(frame, chunks[0], app, compact_logo, !animating);
    render_transcript(frame, chunks[1], app);
    if queue_height > 0 {
        render_queue_bar(frame, chunks[2], app);
    }
    if attachment_height > 0 {
        render_attachments_bar(frame, chunks[3], app);
    }
    render_composer(frame, chunks[4], app);
    if subagent_bar_height > 0 {
        render_subagents_bar(frame, chunks[5], app);
    }
    render_footer(frame, chunks[6], app);

    if app.overlay.is_none()
        && !animating
        && !app.subagent_bar_focused
        && let Some(popup) = app
            .composer
            .active_completion(&app.workspace_files, &app.available_models)
    {
        render_completion_popup(
            frame,
            chunks[4],
            &popup,
            app.popup_selected,
            &app.model,
            app.theme,
        );
    }

    if let Some(overlay) = &app.overlay {
        render_overlay(frame, area, overlay, app);
    }

    if let Some(sel) = &app.selection
        && sel.is_non_empty()
    {
        apply_selection_highlight(frame, sel.normalized(), app.theme);
    }

    if animating {
        let start_x = area.x + area.width.saturating_sub(logo_cols) / 2;
        let start_y = area.y + area.height.saturating_sub(logo_rows + 3) / 2;
        let cur_x = lerp_u16(start_x, target_logo_rect.x, dock);
        let cur_y = lerp_u16(start_y, target_logo_rect.y, dock);
        let glide_rect = Rect {
            x: cur_x,
            y: cur_y,
            width: logo_cols.min(area.width.saturating_sub(cur_x.saturating_sub(area.x))),
            height: logo_rows.min(area.height.saturating_sub(cur_y.saturating_sub(area.y))),
        };
        let logo_lines = render_logo_lines(app.theme.kind, reveal, anim_phase, compact_logo);
        frame.render_widget(Clear, glide_rect);
        frame.render_widget(
            Paragraph::new(logo_lines).style(app.theme.base_style()),
            glide_rect,
        );
    }
}

fn render_startup_splash(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, reveal: f32, phase: f32) {
    let theme = app.theme;
    let compact = area.height < 16 || area.width < 36;
    let logo_rows = if compact {
        COMPACT_MARK_ROWS
    } else {
        MARK_ROWS
    };
    let logo_cols = if compact {
        COMPACT_MARK_COLUMNS
    } else {
        MARK_COLUMNS
    };

    let logo_x = area.x + area.width.saturating_sub(logo_cols) / 2;
    let total_h = logo_rows + 4;
    let logo_y = area.y + area.height.saturating_sub(total_h) / 2;

    let logo_rect = Rect {
        x: logo_x,
        y: logo_y,
        width: logo_cols.min(area.width),
        height: logo_rows.min(area.height),
    };
    let logo_lines = render_logo_lines(theme.kind, reveal, phase, compact);
    frame.render_widget(
        Paragraph::new(logo_lines).style(theme.base_style()),
        logo_rect,
    );

    let caption_y = logo_y.saturating_add(logo_rows + 1);
    if caption_y + 2 <= area.y + area.height {
        let spin = SPINNER_FRAMES[app.startup_tick % SPINNER_FRAMES.len()];
        let bar_slots: usize = 16;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let filled = ((reveal * (bar_slots as f32)).round() as usize).min(bar_slots);
        let progress_bar = format!("{}{}", "━".repeat(filled), "─".repeat(bar_slots - filled));

        let caption = vec![
            Line::from(vec![
                Span::styled("P E R T U R N", theme.brand_bold()),
                Span::styled(
                    format!("   v{}", env!("CARGO_PKG_VERSION")),
                    theme.muted_style(),
                ),
            ]),
            Line::from(vec![
                Span::styled(format!("{spin} "), Style::default().fg(theme.accent)),
                Span::styled(progress_bar, Style::default().fg(theme.brand)),
                Span::styled(
                    format!("  {}/{}", app.provider, app.model),
                    theme.muted_style(),
                ),
            ]),
        ];
        let caption_rect = Rect {
            x: area.x,
            y: caption_y,
            width: area.width,
            height: 2,
        };
        frame.render_widget(
            Paragraph::new(caption)
                .style(theme.base_style())
                .alignment(Alignment::Center),
            caption_rect,
        );
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn lerp_u16(start: u16, end: u16, t: f32) -> u16 {
    let s = f32::from(start);
    let e = f32::from(end);
    (s + (e - s) * t.clamp(0.0, 1.0)).round().max(0.0) as u16
}

#[allow(clippy::too_many_lines)]
fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    compact: bool,
    draw_logo: bool,
) -> Rect {
    let theme = app.theme;
    let short_id = &app.session_id.to_string()[..8];
    let logo_cols = if compact {
        COMPACT_MARK_COLUMNS
    } else {
        MARK_COLUMNS
    };
    let logo_rows = if compact {
        COMPACT_MARK_ROWS
    } else {
        MARK_ROWS
    };

    let outer = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(Style::default().fg(theme.border))
        .style(theme.base_style());
    let inner = outer.inner(area);
    frame.render_widget(outer, area);

    let right_width = (logo_cols + 1).min(inner.width);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(10), Constraint::Length(right_width)])
        .split(inner);

    let left_area = cols[0];
    let right_area = Rect {
        x: cols[1].x,
        y: cols[1].y,
        width: logo_cols.min(cols[1].width),
        height: logo_rows.min(cols[1].height),
    };

    let mut left_lines = Vec::new();
    if !compact {
        left_lines.push(Line::default());
    }
    let mut title_spans = vec![
        Span::styled(" PERTURN ", theme.brand_bold()),
        Span::styled(
            format!("v{}", env!("CARGO_PKG_VERSION")),
            theme.muted_style(),
        ),
    ];
    if app.scroll_from_bottom > 0 {
        title_spans.push(Span::styled(
            format!("  [scrolled ↑{}]", app.scroll_from_bottom),
            Style::default().fg(theme.warning),
        ));
    }
    left_lines.push(Line::from(title_spans));

    if !compact {
        left_lines.push(Line::from(Span::styled(
            " Your team's open-source Rust coding agent.",
            theme.muted_style(),
        )));
        left_lines.push(Line::default());
    }

    left_lines.push(Line::from(vec![
        Span::styled(" workspace: ", theme.muted_style()),
        Span::styled(app.workspace.display().to_string(), theme.text_style()),
    ]));

    let target_label = match &app.resolved_model {
        Some(chosen) if chosen != &app.model => {
            format!("{}/{} -> {chosen}", app.provider, app.model)
        }
        _ => format!("{}/{}", app.provider, app.model),
    };
    left_lines.push(Line::from(vec![
        Span::styled(" target:    ", theme.muted_style()),
        Span::styled(
            target_label,
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("  · #{short_id}"), theme.muted_style()),
    ]));

    if !compact {
        left_lines.push(Line::default());
        left_lines.push(Line::from(vec![
            Span::styled(" ", theme.muted_style()),
            Span::styled("/help", Style::default().fg(theme.brand)),
            Span::styled(" commands · ", theme.muted_style()),
            Span::styled("@file", Style::default().fg(theme.brand)),
            Span::styled(" picker · ", theme.muted_style()),
            Span::styled("!cmd", Style::default().fg(theme.brand)),
            Span::styled(" shell · ", theme.muted_style()),
            Span::styled("Ctrl+T", Style::default().fg(theme.brand)),
            Span::styled(" thinking · ", theme.muted_style()),
            Span::styled("Ctrl+O", Style::default().fg(theme.brand)),
            Span::styled(" diffs", theme.muted_style()),
        ]));
    }

    frame.render_widget(
        Paragraph::new(left_lines)
            .style(theme.base_style())
            .wrap(Wrap { trim: false }),
        left_area,
    );

    if draw_logo {
        #[allow(clippy::cast_precision_loss)]
        let live_phase = if app.is_working {
            ((app.spinner_tick as f32) * 0.03).rem_euclid(1.0)
        } else {
            0.0
        };
        let logo_lines = render_logo_lines(theme.kind, 1.0, live_phase, compact);
        frame.render_widget(
            Paragraph::new(logo_lines).style(theme.base_style()),
            right_area,
        );
    }

    right_area
}

fn render_transcript(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let theme = app.theme;
    let inner_width = usize::from(area.width.saturating_sub(2).max(1));
    let mut lines: Vec<Line<'static>> = Vec::new();

    if app.transcript.is_empty() && app.active_stream.is_none() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "  Ready. Ask a question, describe a change, or type / to browse commands.",
            theme.muted_style(),
        )));
    } else {
        for entry in &app.transcript {
            append_entry_lines(&mut lines, entry, app);
            lines.push(Line::default());
        }
        if let Some(active) = &app.active_stream {
            append_active_stream_lines(&mut lines, active, app);
        }
    }

    if app.is_working {
        lines.push(build_working_status_line(app, inner_width));
    }

    let wrapped = wrap_styled_lines(&lines, inner_width);
    let total_rows = wrapped.len();
    let visible_rows = usize::from(area.height).max(1);
    let max_scroll = total_rows.saturating_sub(visible_rows);
    let clamped_offset = usize::from(app.scroll_from_bottom).min(max_scroll);
    let scroll_top = max_scroll.saturating_sub(clamped_offset);
    let end_row = (scroll_top + visible_rows).min(total_rows);
    let slice = wrapped[scroll_top..end_row].to_vec();

    let padded = Block::default()
        .padding(Padding::horizontal(1))
        .style(theme.base_style());
    let paragraph = Paragraph::new(slice).style(theme.base_style());
    frame.render_widget(paragraph.block(padded), area);
}

#[allow(clippy::too_many_lines)]
fn append_entry_lines(lines: &mut Vec<Line<'static>>, entry: &TranscriptEntry, app: &TuiApp) {
    let theme = app.theme;
    match entry {
        TranscriptEntry::User { text, images } => {
            let mut header_spans = vec![Span::styled(
                "▸ you ",
                Style::default()
                    .fg(theme.user_badge)
                    .add_modifier(Modifier::BOLD),
            )];
            for img in images {
                header_spans.push(Span::styled(
                    format!("[img: {}] ", img.label),
                    Style::default().fg(theme.accent),
                ));
            }
            let mut text_lines = text.lines();
            if let Some(first) = text_lines.next() {
                header_spans.push(Span::styled(first.to_string(), theme.text_style()));
            }
            lines.push(Line::from(header_spans));
            for cont in text_lines {
                lines.push(Line::from(vec![
                    Span::raw("      "),
                    Span::styled(cont.to_string(), theme.text_style()),
                ]));
            }
            // Render truecolor Unicode half-block inline image previews right under the prompt.
            for img in images {
                if !img.lines.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!("  ┌─ image: {}", img.label),
                        theme.muted_style(),
                    )));
                    for preview_row in &img.lines {
                        let mut spans = vec![Span::styled("  │ ".to_string(), theme.muted_style())];
                        spans.extend(preview_row.spans.clone());
                        lines.push(Line::from(spans));
                    }
                    lines.push(Line::from(Span::styled(
                        "  └─".to_string(),
                        theme.muted_style(),
                    )));
                }
            }
        }
        TranscriptEntry::Thinking { text, duration_ms } => {
            let line_count = text.lines().count().max(1);
            let dur = format_thinking_duration(*duration_ms);
            if app.show_thinking {
                lines.push(Line::from(Span::styled(
                    format!("▾ thinking ({line_count} lines{dur} — Ctrl+T to collapse)"),
                    Style::default()
                        .fg(theme.thinking)
                        .add_modifier(Modifier::BOLD),
                )));
                for raw in text.lines() {
                    lines.push(Line::from(vec![
                        Span::styled("  │ ", theme.muted_style()),
                        Span::styled(
                            raw.to_string(),
                            Style::default()
                                .fg(theme.thinking)
                                .add_modifier(Modifier::ITALIC),
                        ),
                    ]));
                }
            } else {
                lines.push(Line::from(Span::styled(
                    format!("▸ thinking ({line_count} lines{dur} — Ctrl+T to expand)"),
                    Style::default()
                        .fg(theme.thinking)
                        .add_modifier(Modifier::ITALIC),
                )));
            }
        }
        TranscriptEntry::Assistant { text } => {
            lines.push(Line::from(Span::styled(
                "◆ perturn",
                Style::default()
                    .fg(theme.assistant_badge)
                    .add_modifier(Modifier::BOLD),
            )));
            for md_line in render_markdown(text, theme) {
                let mut spans = vec![Span::raw("  ")];
                spans.extend(md_line.spans);
                lines.push(Line::from(spans));
            }
        }
        TranscriptEntry::ToolCard {
            name,
            summary,
            status,
            progress,
            diff,
            overflow_path,
            images,
            ..
        } => {
            let (icon, icon_color, suffix) = match status {
                ToolCardStatus::Running => (
                    SPINNER_FRAMES[app.spinner_tick % SPINNER_FRAMES.len()],
                    theme.brand,
                    "running…".to_string(),
                ),
                ToolCardStatus::Done { duration_ms } => (
                    "✓",
                    theme.success,
                    if *duration_ms > 0 {
                        format!("{duration_ms}ms")
                    } else {
                        "ok".to_string()
                    },
                ),
                ToolCardStatus::Error { duration_ms } => {
                    ("✗", theme.error, format!("error, {duration_ms}ms"))
                }
            };

            let mut header = vec![
                Span::styled(format!("  {icon} "), Style::default().fg(icon_color)),
                Span::styled(
                    summary.clone(),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
            ];
            if let Some(d) = diff {
                header.push(Span::styled(
                    format!(" (+{} -{})", d.added_lines, d.removed_lines),
                    Style::default().fg(theme.accent),
                ));
            }
            header.push(Span::styled(
                format!("  [{name} · {suffix}]"),
                theme.muted_style(),
            ));
            lines.push(Line::from(header));

            if app.expand_tools {
                if !progress.trim().is_empty() {
                    for p in progress.lines().take(6) {
                        lines.push(Line::from(vec![
                            Span::styled("    │ ", theme.muted_style()),
                            Span::styled(p.to_string(), theme.muted_style()),
                        ]));
                    }
                }
                if let Some(d) = diff {
                    for dl in render_unified_diff(&d.unified_diff, theme, 24) {
                        let mut spans = vec![Span::raw("    ")];
                        spans.extend(dl.spans);
                        lines.push(Line::from(spans));
                    }
                }
                if let Some(ov) = overflow_path {
                    lines.push(Line::from(Span::styled(
                        format!("    ↳ full output saved to {ov}"),
                        theme.muted_style(),
                    )));
                }
                for img in images {
                    if !img.lines.is_empty() {
                        lines.push(Line::from(Span::styled(
                            format!("    ┌─ image: {}", img.label),
                            theme.muted_style(),
                        )));
                        for preview_row in &img.lines {
                            let mut spans =
                                vec![Span::styled("    │ ".to_string(), theme.muted_style())];
                            spans.extend(preview_row.spans.clone());
                            lines.push(Line::from(spans));
                        }
                        lines.push(Line::from(Span::styled(
                            "    └─".to_string(),
                            theme.muted_style(),
                        )));
                    }
                }
            } else if diff.is_some() || !images.is_empty() {
                lines.push(Line::from(Span::styled(
                    "    (details hidden — press Ctrl+O to expand)",
                    theme.muted_style(),
                )));
            }
        }
        TranscriptEntry::ShellEscape {
            command,
            output,
            exit_code,
        } => {
            let status = match exit_code {
                Some(0) => ("ok", theme.success),
                Some(_) => ("failed", theme.error),
                None => ("done", theme.muted),
            };
            lines.push(Line::from(vec![
                Span::styled("  $ ", Style::default().fg(theme.warning)),
                Span::styled(
                    command.clone(),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  [{}]", status.0), Style::default().fg(status.1)),
            ]));
            for out_line in output.lines().take(20) {
                lines.push(Line::from(vec![
                    Span::styled("    │ ", theme.muted_style()),
                    Span::styled(out_line.to_string(), theme.muted_style()),
                ]));
            }
        }
        TranscriptEntry::Notice { level, message } => {
            let (prefix, color) = match level {
                NotifyLevel::Info => ("ℹ ", theme.brand),
                NotifyLevel::Warning => ("▲ ", theme.warning),
                NotifyLevel::Error => ("✗ ", theme.error),
            };
            for (idx, part) in message.lines().enumerate() {
                let lead = if idx == 0 { prefix } else { "  " };
                lines.push(Line::from(vec![
                    Span::styled(lead.to_string(), Style::default().fg(color)),
                    Span::styled(part.to_string(), Style::default().fg(color)),
                ]));
            }
        }
    }
}

fn append_active_stream_lines(
    lines: &mut Vec<Line<'static>>,
    active: &ActiveStreamStep,
    app: &TuiApp,
) {
    let theme = app.theme;

    // When collapsed (`!app.show_thinking`), active thinking stays out of the transcript flow
    // and renders in the transient working status row so streaming text never jitters or splits.
    if app.show_thinking && !active.thinking.is_empty() {
        let line_count = active.thinking.lines().count().max(1);
        let dur = format_thinking_duration(active.thinking_duration_ms());
        let header = if active.is_thinking_active() {
            let spin = SPINNER_FRAMES[app.spinner_tick % SPINNER_FRAMES.len()];
            format!(" {spin} thinking… ({line_count} lines{dur} — Ctrl+T to collapse)")
        } else {
            format!("▾ thinking ({line_count} lines{dur} — Ctrl+T to collapse)")
        };
        lines.push(Line::from(Span::styled(
            header,
            Style::default()
                .fg(theme.thinking)
                .add_modifier(Modifier::BOLD),
        )));
        for raw in active.thinking.lines() {
            lines.push(Line::from(vec![
                Span::styled("  │ ", theme.muted_style()),
                Span::styled(
                    raw.to_string(),
                    Style::default()
                        .fg(theme.thinking)
                        .add_modifier(Modifier::ITALIC),
                ),
            ]));
        }
        lines.push(Line::default());
    }

    if !active.text.is_empty() {
        lines.push(Line::from(Span::styled(
            "◆ perturn",
            Style::default()
                .fg(theme.assistant_badge)
                .add_modifier(Modifier::BOLD),
        )));
        for md_line in render_markdown(&active.text, theme) {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(md_line.spans);
            lines.push(Line::from(spans));
        }
        lines.push(Line::default());
    }
}

fn build_working_status_line(app: &TuiApp, inner_width: usize) -> Line<'static> {
    let theme = app.theme;
    let spin = SPINNER_FRAMES[app.spinner_tick % SPINNER_FRAMES.len()];
    let steer_note = if app.queued_steers > 0 {
        format!(" · {} steer queued", app.queued_steers)
    } else {
        String::new()
    };

    if let Some(active) = &app.active_stream
        && !active.thinking.is_empty()
        && !app.show_thinking
    {
        let line_count = active.thinking.lines().count().max(1);
        let dur = format_thinking_duration(active.thinking_duration_ms());
        if active.is_thinking_active() {
            let preview_budget = inner_width.saturating_sub(42).clamp(16, 72);
            let mut spans = vec![
                Span::styled(
                    format!(" {spin} thinking "),
                    Style::default()
                        .fg(theme.thinking)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("({line_count} lines{dur})"), theme.muted_style()),
            ];
            if let Some(preview) = latest_thinking_preview(&active.thinking, preview_budget) {
                spans.push(Span::styled(
                    format!(": {preview}"),
                    Style::default()
                        .fg(theme.thinking)
                        .add_modifier(Modifier::ITALIC),
                ));
            }
            spans.push(Span::styled(
                format!("  (Ctrl+T to expand{steer_note} · Esc to abort)"),
                theme.muted_style(),
            ));
            return Line::from(spans);
        }

        return Line::from(vec![
            Span::styled(
                format!(" {spin} working… "),
                Style::default()
                    .fg(theme.brand)
                    .add_modifier(Modifier::ITALIC),
            ),
            Span::styled(
                format!(
                    "(thought {line_count} lines{dur} · Ctrl+T to expand{steer_note} · Esc to abort)"
                ),
                theme.muted_style(),
            ),
        ]);
    }

    if app
        .active_stream
        .as_ref()
        .is_some_and(ActiveStreamStep::is_thinking_active)
    {
        return Line::from(Span::styled(
            format!(" {spin} thinking… (Ctrl+T to collapse{steer_note} · Esc to abort)"),
            Style::default()
                .fg(theme.thinking)
                .add_modifier(Modifier::ITALIC),
        ));
    }

    let label = if app.queued_steers > 0 {
        format!(
            " {spin} working… ({} steer queued · Esc to abort)",
            app.queued_steers
        )
    } else {
        format!(" {spin} working… (type to steer mid-turn · Esc to abort)")
    };
    Line::from(Span::styled(
        label,
        Style::default()
            .fg(theme.brand)
            .add_modifier(Modifier::ITALIC),
    ))
}

fn format_thinking_duration(duration_ms: Option<u64>) -> String {
    match duration_ms {
        Some(ms) if ms >= 60_000 => {
            let total_secs = ms / 1_000;
            format!(" · {}m {}s", total_secs / 60, total_secs % 60)
        }
        Some(ms) if ms >= 1_000 => {
            #[allow(clippy::cast_precision_loss)]
            let secs = (ms as f64) / 1_000.0;
            format!(" · {secs:.1}s")
        }
        Some(ms) if ms >= 100 => format!(" · {ms}ms"),
        _ => String::new(),
    }
}

fn latest_thinking_preview(thinking: &str, max_width: usize) -> Option<String> {
    if max_width < 4 {
        return None;
    }
    for raw in thinking.lines().rev() {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("```")
            || trimmed.starts_with("~~~")
            || trimmed
                .chars()
                .all(|c| matches!(c, '-' | '_' | '=' | '*' | '─'))
        {
            continue;
        }
        let stripped = trimmed
            .trim_start_matches(['#', '>', '-', '*', '•', ' '])
            .trim_matches(['*', '_', '`'])
            .trim();
        if stripped.is_empty() {
            continue;
        }
        let collapsed: String = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            return Some(truncate_to_width(&collapsed, max_width));
        }
    }
    None
}

fn render_queue_bar(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let count = app.queued_followups.len();
    let preview: String = app
        .queued_followups
        .first()
        .map(|s| {
            let trimmed = s.trim();
            if trimmed.chars().count() > 54 {
                format!("{}…", trimmed.chars().take(54).collect::<String>())
            } else {
                trimmed.to_string()
            }
        })
        .unwrap_or_default();
    let spans = vec![
        Span::styled(
            format!(" ↳ Queued ({count}): "),
            Style::default()
                .fg(app.theme.brand)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(preview, app.theme.text_style()),
        Span::styled(
            "  (Backspace to edit · /queue clear)",
            app.theme.muted_style(),
        ),
    ];
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(app.theme.base_style()),
        area,
    );
}

fn render_attachments_bar(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let mut spans = vec![Span::styled(" Attachments: ", app.theme.muted_style())];
    for img in &app.attached_images {
        spans.push(Span::styled(
            format!(" [{} {}x{}] ", img.label, img.width, img.height),
            Style::default()
                .fg(app.theme.selection_fg)
                .bg(app.theme.selection_bg),
        ));
        spans.push(Span::raw(" "));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(app.theme.base_style()),
        area,
    );
}

fn render_composer(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let theme = app.theme;
    let focused = app.overlay.is_none() && !app.subagent_bar_focused && !app.is_startup_animating();
    let border_color = if !focused {
        theme.border
    } else if app.is_working {
        theme.warning
    } else {
        theme.border_focused
    };

    let title = if app.is_working {
        " Working (Enter queue follow-up · Ctrl+Enter steer · Esc abort) "
    } else {
        " Prompt (Enter send · Shift+Tab effort · / commands · @ files · ! shell) "
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(Span::styled(title, Style::default().fg(border_color)))
        .style(theme.base_style());

    let inner = block.inner(area);
    let visible_lines = usize::from(inner.height.max(1));
    let (cur_row, cur_col) = app.composer.cursor();
    let start_row = cur_row.saturating_sub(visible_lines.saturating_sub(1));
    let cursor_style = Style::default().fg(theme.cursor_fg).bg(theme.cursor_bg);

    let lines: Vec<Line<'static>> = if app.composer.is_empty() {
        let mut spans = Vec::new();
        if focused {
            spans.push(Span::styled(" ".to_string(), cursor_style));
        }
        spans.push(Span::styled(
            "Ask Perturn to inspect, edit, or run tests…",
            theme.muted_style(),
        ));
        vec![Line::from(spans)]
    } else {
        app.composer
            .lines()
            .iter()
            .enumerate()
            .skip(start_row)
            .take(visible_lines)
            .map(|(row_idx, l)| {
                if focused && row_idx == cur_row {
                    render_line_with_software_cursor(l, cur_col, theme.text_style(), cursor_style)
                } else {
                    Line::from(Span::styled(l.clone(), theme.text_style()))
                }
            })
            .collect()
    };

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Renders one editable line with an inline software block cursor (eliminates ConPTY hardware cursor jumps).
fn render_line_with_software_cursor(
    line: &str,
    char_col: usize,
    text_style: Style,
    cursor_style: Style,
) -> Line<'static> {
    let chars: Vec<char> = line.chars().collect();
    let idx = char_col.min(chars.len());
    let before: String = chars[..idx].iter().collect();
    let mut spans = Vec::new();
    if !before.is_empty() {
        spans.push(Span::styled(before, text_style));
    }
    if idx < chars.len() {
        spans.push(Span::styled(chars[idx].to_string(), cursor_style));
        let after: String = chars[idx + 1..].iter().collect();
        if !after.is_empty() {
            spans.push(Span::styled(after, text_style));
        }
    } else {
        spans.push(Span::styled(" ".to_string(), cursor_style));
    }
    Line::from(spans)
}

/// Interactive Claude-style subagents strip rendered directly below the composer.
fn render_subagents_bar(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let theme = app.theme;
    let running_count = app
        .subagents
        .iter()
        .filter(|s| matches!(s.status, SubagentStatus::Starting | SubagentStatus::Running))
        .count();

    let header_style = if app.subagent_bar_focused {
        Style::default()
            .fg(theme.brand)
            .add_modifier(Modifier::BOLD)
    } else {
        theme.muted_style()
    };

    let mut spans = vec![Span::styled(
        if running_count > 0 {
            format!(" Subagents ({running_count} running): ")
        } else {
            format!(" Subagents ({}): ", app.subagents.len())
        },
        header_style,
    )];

    let sel = app
        .subagent_selected
        .min(app.subagents.len().saturating_sub(1));
    for (idx, sub) in app.subagents.iter().enumerate() {
        let (icon, color) = match sub.status {
            SubagentStatus::Starting | SubagentStatus::Running => (
                SPINNER_FRAMES[app.spinner_tick % SPINNER_FRAMES.len()],
                theme.brand,
            ),
            SubagentStatus::Done => ("✓", theme.success),
            SubagentStatus::Aborted => ("!", theme.warning),
            SubagentStatus::Error => ("✗", theme.error),
        };
        let is_selected = app.subagent_bar_focused && idx == sel;
        let pill_style = if is_selected {
            Style::default()
                .fg(theme.selection_fg)
                .bg(theme.selection_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(color).bg(theme.surface)
        };
        let detail_short: String = sub.detail.chars().take(24).collect();
        let text = if detail_short.is_empty() {
            format!(" {icon} {} ", sub.label)
        } else {
            format!(" {icon} {}: {detail_short} ", sub.label)
        };
        spans.push(Span::styled(text, pill_style));
        spans.push(Span::raw(" "));
    }

    let hint = if app.subagent_bar_focused {
        "  (←/→ select · Enter inspect · ↑ back)"
    } else {
        "  (↓ select subagent)"
    };
    spans.push(Span::styled(hint, theme.muted_style()));

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(theme.base_style()),
        area,
    );
}

fn completion_popup_rows(
    popup: &CompletionPopup,
    active_model: &str,
) -> (&'static str, Vec<(String, String)>) {
    match popup {
        CompletionPopup::Slash { items } => (
            " Slash Commands (Tab/Enter to complete) ",
            items
                .iter()
                .map(|c| (c.usage.to_string(), c.description.to_string()))
                .collect(),
        ),
        CompletionPopup::Models { items, .. } => (
            " Models (↑/↓ · Tab complete · Enter switch) ",
            items
                .iter()
                .map(|m| {
                    let badge = if m == active_model {
                        "active".to_string()
                    } else if m == "auto" {
                        "Perturn smart router".to_string()
                    } else {
                        String::new()
                    };
                    (m.clone(), badge)
                })
                .collect(),
        ),
        CompletionPopup::Files { items, .. } => (
            " Workspace Files (Tab/Enter to insert) ",
            items
                .iter()
                .map(|p| (format!("@{p}"), String::new()))
                .collect(),
        ),
    }
}

fn render_completion_popup(
    frame: &mut Frame<'_>,
    composer_area: Rect,
    popup: &CompletionPopup,
    selected: usize,
    active_model: &str,
    theme: Theme,
) {
    let (title, rows) = completion_popup_rows(popup, active_model);

    if rows.is_empty() || composer_area.y < 3 {
        return;
    }

    let popup_height = u16::try_from(rows.len().min(8) + 2)
        .unwrap_or(10)
        .min(composer_area.y);
    let popup_width = composer_area.width.min(84);
    let rect = Rect {
        x: composer_area.x,
        y: composer_area.y.saturating_sub(popup_height),
        width: popup_width,
        height: popup_height,
    };

    let visible_rows = usize::from(popup_height.saturating_sub(2)).max(1);
    let sel_idx = selected.min(rows.len().saturating_sub(1));
    let start = sel_idx.saturating_sub(visible_rows.saturating_sub(1));
    let inner_width = usize::from(popup_width.saturating_sub(2)).max(4);
    let hi = inner_width.saturating_sub(2).min(48);
    let max_left = rows
        .iter()
        .skip(start)
        .take(visible_rows)
        .map(|(l, _)| l.width())
        .max()
        .unwrap_or(24)
        .clamp(16usize.min(hi), hi);

    let lines: Vec<Line<'static>> = rows
        .iter()
        .enumerate()
        .skip(start)
        .take(visible_rows)
        .map(|(i, (left, right))| {
            let is_sel = i == sel_idx;
            let row_style = if is_sel {
                Style::default()
                    .fg(theme.selection_fg)
                    .bg(theme.selection_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                theme.text_style()
            };
            let desc_style = if is_sel {
                Style::default()
                    .fg(theme.selection_fg)
                    .bg(theme.selection_bg)
            } else {
                theme.muted_style()
            };
            if right.is_empty() {
                let text = truncate_to_width(&format!(" {left}"), inner_width);
                Line::from(Span::styled(text, row_style))
            } else {
                let left_clamped = truncate_to_width(left, max_left);
                let pad = max_left.saturating_sub(left_clamped.width());
                let left_col = format!(" {left_clamped}{} ", " ".repeat(pad));
                let rem = inner_width.saturating_sub(left_col.width());
                let right_clamped = truncate_to_width(right, rem);
                Line::from(vec![
                    Span::styled(left_col, row_style),
                    Span::styled(right_clamped, desc_style),
                ])
            }
        })
        .collect();

    let title_str = if rows.len() > visible_rows {
        format!(" {} ({}/{}) ", title.trim(), sel_idx + 1, rows.len())
    } else {
        title.to_string()
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.accent))
        .title(Span::styled(title_str, Style::default().fg(theme.accent)))
        .style(Style::default().fg(theme.text).bg(theme.surface));

    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

fn truncate_to_width(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if s.width() <= max_width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let budget = max_width.saturating_sub(1);
    for ch in s.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

#[allow(clippy::too_many_lines)]
fn render_footer(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let theme = app.theme;
    let (mode_label, mode_color) = match &app.turn_mode {
        TurnMode::Agent => ("AGENT", theme.success),
        TurnMode::Ask => ("ASK", theme.brand),
        TurnMode::Plan => ("PLAN", theme.accent),
        TurnMode::Edit { .. } => ("EDIT", theme.warning),
    };

    let mut spans = vec![
        Span::styled(
            format!(" {mode_label} "),
            Style::default()
                .fg(theme.footer_bg)
                .bg(mode_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {}/{} ", app.provider, app.model),
            Style::default().fg(theme.text),
        ),
    ];

    // Display the actual model chosen by the router whenever it differs from the configured slug (e.g. `auto`).
    if let Some(chosen) = &app.resolved_model
        && chosen != &app.model
    {
        let tier_suffix = app
            .resolved_tier
            .as_deref()
            .map_or_else(String::new, |t| format!(" [{t}]"));
        spans.push(Span::styled(
            format!("→ {chosen}{tier_suffix} "),
            Style::default()
                .fg(theme.brand)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if let Some(effort) = app.reasoning_effort {
        spans.push(Span::styled(
            format!("effort:{effort} "),
            Style::default().fg(theme.brand),
        ));
    }

    if app.sandbox_mode != perturn_tools::SandboxMode::Off {
        spans.push(Span::styled(
            format!("sbx:{} ", app.sandbox_mode.label()),
            Style::default()
                .fg(theme.warning)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if let Some(branch) = &app.git_branch {
        spans.push(Span::styled(
            format!("⎇ {branch} "),
            Style::default().fg(theme.accent),
        ));
    }

    let pct = app
        .context_used
        .saturating_mul(100)
        .checked_div(app.context_window)
        .unwrap_or(0)
        .min(100);
    let bar_slots: usize = 8;
    let filled = usize::try_from((pct * u64::try_from(bar_slots).unwrap_or(8)) / 100)
        .unwrap_or(0)
        .min(bar_slots);
    let bar = format!(
        "[{}{}] {pct}%",
        "█".repeat(filled),
        "░".repeat(bar_slots - filled)
    );
    let bar_color = if pct >= 85 {
        theme.error
    } else if pct >= 65 {
        theme.warning
    } else {
        theme.success
    };
    spans.push(Span::styled("│ ", theme.muted_style()));
    spans.push(Span::styled(bar, Style::default().fg(bar_color)));

    let total_tokens = app.session_usage.input_tokens + app.session_usage.output_tokens;
    let tok_label = format_compact_tokens(total_tokens);
    let cost_suffix = app
        .session_usage
        .cost_usd
        .map(|c| format!(" · ${c:.4}"))
        .unwrap_or_default();
    spans.push(Span::styled(
        format!(" │ {tok_label} tok{cost_suffix}"),
        theme.muted_style(),
    ));

    if let Some(custom) = &app.custom_statusline
        && !custom.is_empty()
    {
        spans.push(Span::styled(" │ ", theme.muted_style()));
        spans.push(Span::styled(
            custom.clone(),
            Style::default().fg(theme.accent),
        ));
    }

    if let Some((toast, _)) = &app.status_toast {
        spans.push(Span::styled(" │ ", theme.muted_style()));
        spans.push(Span::styled(
            toast.clone(),
            Style::default()
                .fg(theme.success)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let footer = Paragraph::new(Line::from(spans))
        .style(Style::default().fg(theme.text).bg(theme.footer_bg));
    frame.render_widget(footer, area);
}

#[allow(clippy::too_many_lines)]
fn render_overlay(frame: &mut Frame<'_>, area: Rect, overlay: &ActiveOverlay, app: &TuiApp) {
    let theme = app.theme;
    let (px, py) = if matches!(
        overlay,
        ActiveOverlay::SubagentView { .. }
            | ActiveOverlay::McpManager { .. }
            | ActiveOverlay::PluginManager { .. }
    ) {
        (88, 84)
    } else {
        (82, 74)
    };
    let modal = centered_rect(area, px, py);
    frame.render_widget(Clear, modal);

    match overlay {
        ActiveOverlay::Approval {
            tool_name,
            title,
            summary,
            risk,
            command,
            diff,
            feedback_mode,
            feedback,
            ..
        } => {
            let (risk_label, risk_color) = match risk {
                ApprovalRisk::Low => ("LOW RISK", theme.success),
                ApprovalRisk::Medium => ("MEDIUM RISK", theme.warning),
                ApprovalRisk::High => ("HIGH RISK", theme.error),
            };
            let mut lines = vec![
                Line::from(vec![
                    Span::styled(
                        format!(" {risk_label} "),
                        Style::default()
                            .fg(theme.footer_bg)
                            .bg(risk_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("  {title}  [{tool_name}]"),
                        Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(Span::styled(summary.clone(), theme.muted_style())),
                Line::default(),
            ];

            if let Some(cmd) = command {
                lines.push(Line::from(vec![
                    Span::styled("$ ", Style::default().fg(theme.warning)),
                    Span::styled(cmd.clone(), theme.text_style()),
                ]));
                lines.push(Line::default());
            }

            if let Some(d) = diff {
                lines.push(Line::from(Span::styled(
                    format!("Diff: {} (+{} -{})", d.path, d.added_lines, d.removed_lines),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                )));
                let max_diff_rows = usize::from(modal.height.saturating_sub(11)).max(4);
                lines.extend(render_unified_diff(&d.unified_diff, theme, max_diff_rows));
                lines.push(Line::default());
            }

            if *feedback_mode {
                lines.push(Line::from(vec![
                    Span::styled(
                        "Deny reason (Enter to send, Esc to cancel): ",
                        Style::default().fg(theme.warning),
                    ),
                    Span::styled(feedback.clone(), theme.text_style()),
                    Span::styled(
                        " ".to_string(),
                        Style::default().fg(theme.cursor_fg).bg(theme.cursor_bg),
                    ),
                ]));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(
                        "[a]",
                        Style::default()
                            .fg(theme.success)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" Allow once   ", theme.text_style()),
                    Span::styled(
                        "[s]",
                        Style::default()
                            .fg(theme.brand)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" Allow for session   ", theme.text_style()),
                    Span::styled(
                        "[d]",
                        Style::default()
                            .fg(theme.error)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" Deny   ", theme.text_style()),
                    Span::styled(
                        "[f]",
                        Style::default()
                            .fg(theme.warning)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" Deny with note", theme.text_style()),
                ]));
            }

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(risk_color))
                .title(Span::styled(
                    " Tool Approval Required ",
                    Style::default().fg(risk_color).add_modifier(Modifier::BOLD),
                ))
                .padding(Padding::uniform(1))
                .style(Style::default().fg(theme.text).bg(theme.surface));

            frame.render_widget(
                Paragraph::new(lines)
                    .block(block)
                    .wrap(Wrap { trim: false }),
                modal,
            );
        }
        ActiveOverlay::Select {
            title,
            options,
            selected,
            ..
        } => {
            let mut lines = vec![
                Line::from(Span::styled(
                    title.clone(),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                )),
                Line::default(),
            ];
            for (i, opt) in options.iter().enumerate() {
                let is_sel = i == *selected;
                let style = if is_sel {
                    Style::default()
                        .fg(theme.selection_fg)
                        .bg(theme.selection_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    theme.text_style()
                };
                let prefix = if is_sel { "▸ " } else { "  " };
                lines.push(Line::from(Span::styled(format!("{prefix}{opt}"), style)));
            }
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "↑/↓ move · Enter select · Esc cancel",
                theme.muted_style(),
            )));

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.brand))
                .title(Span::styled(" Select ", theme.brand_bold()))
                .padding(Padding::uniform(1))
                .style(Style::default().fg(theme.text).bg(theme.surface));

            frame.render_widget(
                Paragraph::new(lines)
                    .block(block)
                    .wrap(Wrap { trim: false }),
                modal,
            );
        }
        ActiveOverlay::Input {
            title,
            placeholder,
            value,
            ..
        } => {
            let mut val_spans = vec![Span::styled("> ", Style::default().fg(theme.brand))];
            if value.is_empty() {
                val_spans.push(Span::styled(
                    " ".to_string(),
                    Style::default().fg(theme.cursor_fg).bg(theme.cursor_bg),
                ));
                val_spans.push(Span::styled(
                    placeholder
                        .as_deref()
                        .unwrap_or("Type your answer…")
                        .to_string(),
                    theme.muted_style(),
                ));
            } else {
                val_spans.push(Span::styled(value.clone(), theme.text_style()));
                val_spans.push(Span::styled(
                    " ".to_string(),
                    Style::default().fg(theme.cursor_fg).bg(theme.cursor_bg),
                ));
            }
            let lines = vec![
                Line::from(Span::styled(
                    title.clone(),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                )),
                Line::default(),
                Line::from(val_spans),
                Line::default(),
                Line::from(Span::styled(
                    "Enter submit · Esc cancel",
                    theme.muted_style(),
                )),
            ];
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.brand))
                .title(Span::styled(" Input ", theme.brand_bold()))
                .padding(Padding::uniform(1))
                .style(Style::default().fg(theme.text).bg(theme.surface));

            frame.render_widget(
                Paragraph::new(lines)
                    .block(block)
                    .wrap(Wrap { trim: false }),
                modal,
            );
        }
        ActiveOverlay::SubagentView {
            label,
            session_id,
            entries,
            scroll,
        } => {
            let mut lines = Vec::new();
            if entries.is_empty() {
                lines.push(Line::from(Span::styled(
                    "Subagent has not recorded messages yet.",
                    theme.muted_style(),
                )));
            } else {
                for entry in entries {
                    append_entry_lines(&mut lines, entry, app);
                    lines.push(Line::default());
                }
            }
            let short_id = &session_id.to_string()[..8];
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.accent))
                .title(Span::styled(
                    format!(" Subagent Session: {label} (#{short_id}) — ↑/↓ scroll · Esc back "),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ))
                .padding(Padding::uniform(1))
                .style(Style::default().fg(theme.text).bg(theme.surface));

            frame.render_widget(
                Paragraph::new(lines)
                    .block(block)
                    .wrap(Wrap { trim: false })
                    .scroll((*scroll, 0)),
                modal,
            );
        }
        ActiveOverlay::ModelPicker { filter, selected } => {
            let matches = app.filtered_picker_models(filter);
            let sel = (*selected).min(matches.len().saturating_sub(1));
            // Reserve 2 borders + 2 padding + 1 filter + 1 top indicator + 1 bottom indicator + 1 footer = 8 rows.
            let visible_rows = usize::from(modal.height.saturating_sub(8)).max(3);
            let inner_width = usize::from(modal.width.saturating_sub(4)).max(12);
            let start = sel.saturating_sub(visible_rows.saturating_sub(1));
            let shown_end = (start + visible_rows).min(matches.len());

            let mut filter_spans = vec![Span::styled("Filter: ", Style::default().fg(theme.brand))];
            if filter.is_empty() {
                filter_spans.push(Span::styled(
                    " ".to_string(),
                    Style::default().fg(theme.cursor_fg).bg(theme.cursor_bg),
                ));
                filter_spans.push(Span::styled("type to search models…", theme.muted_style()));
            } else {
                filter_spans.push(Span::styled(filter.clone(), theme.text_style()));
                filter_spans.push(Span::styled(
                    " ".to_string(),
                    Style::default().fg(theme.cursor_fg).bg(theme.cursor_bg),
                ));
            }
            let counter = if matches.is_empty() {
                format!("   (0 / {})", app.available_models.len())
            } else {
                format!(
                    "   ({}/{} of {})",
                    sel + 1,
                    matches.len(),
                    app.available_models.len()
                )
            };
            filter_spans.push(Span::styled(counter, theme.muted_style()));

            let top_cue = if start > 0 {
                Line::from(Span::styled(
                    format!("  ↑ {start} more above"),
                    theme.muted_style(),
                ))
            } else {
                Line::default()
            };
            let mut lines = vec![Line::from(filter_spans), top_cue];

            if matches.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No matching models.",
                    theme.muted_style(),
                )));
            } else {
                for (i, m) in matches.iter().enumerate().skip(start).take(visible_rows) {
                    let is_sel = i == sel;
                    let is_active = m == &app.model;
                    let prefix = if is_sel { "▸ " } else { "  " };
                    let dot = if is_active { "● " } else { "  " };
                    let suffix = if is_active {
                        "  (active)"
                    } else if m == "auto" {
                        "  (smart router)"
                    } else {
                        ""
                    };
                    let style = if is_sel {
                        Style::default()
                            .fg(theme.selection_fg)
                            .bg(theme.selection_bg)
                            .add_modifier(Modifier::BOLD)
                    } else if is_active {
                        Style::default()
                            .fg(theme.brand)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        theme.text_style()
                    };
                    let row_text =
                        truncate_to_width(&format!("{prefix}{dot}{m}{suffix}"), inner_width);
                    lines.push(Line::from(Span::styled(row_text, style)));
                }
            }

            let below = matches.len().saturating_sub(shown_end);
            let bottom_cue = if below > 0 {
                Line::from(Span::styled(
                    format!("  ↓ {below} more below"),
                    theme.muted_style(),
                ))
            } else {
                Line::default()
            };
            lines.push(bottom_cue);
            lines.push(Line::from(Span::styled(
                truncate_to_width(
                    "Type to filter · ↑/↓/PgUp/PgDn scroll · Enter switch · Esc cancel",
                    inner_width,
                ),
                theme.muted_style(),
            )));

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.brand))
                .title(Span::styled(
                    format!(" Select Model ({}) ", app.provider),
                    theme.brand_bold(),
                ))
                .padding(Padding::uniform(1))
                .style(Style::default().fg(theme.text).bg(theme.surface));

            frame.render_widget(Paragraph::new(lines).block(block), modal);
        }
        ActiveOverlay::McpManager {
            servers,
            perturn_proxy_enabled,
            selected_server,
            selected_tool,
            prompt,
        } => {
            let proxy_badge = if *perturn_proxy_enabled {
                Span::styled(
                    " Perturn MCP Proxy: ON ",
                    Style::default()
                        .fg(theme.footer_bg)
                        .bg(theme.success)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                Span::styled(
                    " Perturn MCP Proxy: OFF ",
                    Style::default()
                        .fg(theme.footer_bg)
                        .bg(theme.warning)
                        .add_modifier(Modifier::BOLD),
                )
            };

            let mut lines = vec![
                Line::from(vec![
                    proxy_badge,
                    Span::styled(
                        format!(
                            "   {} server(s) · {} tools discovered",
                            servers.len(),
                            servers.iter().map(|s| s.tools.len()).sum::<usize>()
                        ),
                        theme.muted_style(),
                    ),
                ]),
                Line::default(),
            ];

            if let Some(ti) = *selected_tool
                && let Some(srv) = servers.get(*selected_server)
            {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("Server: {} ", srv.name),
                        Style::default()
                            .fg(theme.brand)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("({})", srv.transport_label), theme.muted_style()),
                ]));
                lines.push(Line::default());

                let visible_rows = usize::from(modal.height.saturating_sub(11)).max(4);
                let sel = ti.min(srv.tools.len().saturating_sub(1));
                let start = sel.saturating_sub(visible_rows.saturating_sub(1));

                for (i, tool) in srv.tools.iter().enumerate().skip(start).take(visible_rows) {
                    let is_sel = i == sel;
                    let prefix = if is_sel { "▸ " } else { "  " };
                    let (pol_tag, pol_color) = match tool.policy {
                        McpToolPolicy::Allow => ("[ALLOW]", theme.success),
                        McpToolPolicy::Ask => ("[ASK]  ", theme.warning),
                        McpToolPolicy::Deny => ("[DENY] ", theme.error),
                    };
                    let pin_tag = match tool.pin_status {
                        ToolPinView::Drifted => " [DRIFTED!]",
                        ToolPinView::NewlyPinned => " [new]",
                        ToolPinView::Verified => "",
                    };
                    let active_tag = if tool.active { " ●" } else { "" };
                    let ro_tag = if tool.read_only { " ro" } else { "" };
                    let desc_short: String = tool.description.chars().take(44).collect();

                    if is_sel {
                        let sel_style = Style::default()
                            .fg(theme.selection_fg)
                            .bg(theme.selection_bg)
                            .add_modifier(Modifier::BOLD);
                        lines.push(Line::from(Span::styled(
                            format!(
                                "{prefix}{pol_tag} {}{ro_tag}{pin_tag}{active_tag} — {desc_short}",
                                tool.remote_name
                            ),
                            sel_style,
                        )));
                    } else {
                        lines.push(Line::from(vec![
                            Span::styled(prefix, theme.text_style()),
                            Span::styled(
                                format!("{pol_tag} "),
                                Style::default().fg(pol_color).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(tool.remote_name.clone(), theme.text_style()),
                            Span::styled(
                                format!("{ro_tag}{pin_tag}{active_tag}"),
                                if tool.pin_status == ToolPinView::Drifted {
                                    Style::default().fg(theme.error)
                                } else {
                                    theme.muted_style()
                                },
                            ),
                            Span::styled(format!(" — {desc_short}"), theme.muted_style()),
                        ]));
                    }
                }
                lines.push(Line::default());
                lines.push(Line::from(Span::styled(
                    "Space cycle policy · 1 Allow · 2 Ask · 3 Deny · Shift+A Approve all · Enter activate · Esc back",
                    theme.muted_style(),
                )));
            } else {
                if servers.is_empty() {
                    lines.push(Line::from(Span::styled(
                        "  No MCP servers configured yet. Press [a] to add one, or `perturn login` for Perturn MCP Proxy.",
                        theme.muted_style(),
                    )));
                } else {
                    let sel = (*selected_server).min(servers.len().saturating_sub(1));
                    for (i, srv) in servers.iter().enumerate() {
                        let is_sel = i == sel;
                        let prefix = if is_sel { "▸ " } else { "  " };
                        let (dot, status_color) = if srv.connected {
                            ("●", theme.success)
                        } else if srv.auth_status == McpAuthStatus::NeedsAuth {
                            ("⚠", theme.warning)
                        } else {
                            ("○", theme.error)
                        };
                        let drifted = srv
                            .tools
                            .iter()
                            .filter(|t| t.pin_status == ToolPinView::Drifted)
                            .count();
                        let drift_suffix = if drifted > 0 {
                            format!(" · {drifted} drifted")
                        } else {
                            String::new()
                        };
                        let err_suffix = srv
                            .error
                            .as_deref()
                            .map(|e| {
                                let short: String = e.chars().take(36).collect();
                                format!(" ({short})")
                            })
                            .unwrap_or_default();

                        if is_sel {
                            lines.push(Line::from(Span::styled(
                                format!(
                                    "{prefix}{dot} {} [{}]  {} tools{drift_suffix}  {}{err_suffix}",
                                    srv.name,
                                    srv.scope,
                                    srv.tools.len(),
                                    srv.transport_label
                                ),
                                Style::default()
                                    .fg(theme.selection_fg)
                                    .bg(theme.selection_bg)
                                    .add_modifier(Modifier::BOLD),
                            )));
                        } else {
                            lines.push(Line::from(vec![
                                Span::styled(prefix, theme.text_style()),
                                Span::styled(format!("{dot} "), Style::default().fg(status_color)),
                                Span::styled(
                                    srv.name.clone(),
                                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(
                                    format!(
                                        " [{}]  {} tools{drift_suffix}  {}{err_suffix}",
                                        srv.scope,
                                        srv.tools.len(),
                                        srv.transport_label
                                    ),
                                    theme.muted_style(),
                                ),
                            ]));
                        }
                    }
                }

                if let Some(active_prompt) = prompt {
                    lines.push(Line::default());
                    match active_prompt {
                        McpModalPrompt::AddServer { value } => {
                            lines.push(Line::from(vec![
                                Span::styled(
                                    "Add (<name> <https://url | cmd args>): ",
                                    Style::default().fg(theme.brand),
                                ),
                                Span::styled(value.clone(), theme.text_style()),
                                Span::styled(
                                    " ".to_string(),
                                    Style::default().fg(theme.cursor_fg).bg(theme.cursor_bg),
                                ),
                            ]));
                        }
                        McpModalPrompt::BearerToken { server, value } => {
                            let masked = "•".repeat(value.chars().count());
                            lines.push(Line::from(vec![
                                Span::styled(
                                    format!("Bearer token for '{server}' (saved in OS store): "),
                                    Style::default().fg(theme.warning),
                                ),
                                Span::styled(masked, theme.text_style()),
                                Span::styled(
                                    " ".to_string(),
                                    Style::default().fg(theme.cursor_fg).bg(theme.cursor_bg),
                                ),
                            ]));
                        }
                    }
                }

                lines.push(Line::default());
                lines.push(Line::from(Span::styled(
                    "Enter tools · [a] add · [t] OAuth/portal · [b] bearer token · [p] proxy on/off · [r] reload · [d] remove · Esc close",
                    theme.muted_style(),
                )));
            }

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.brand))
                .title(Span::styled(
                    " MCP Servers & Tool Approvals (/mcp) ",
                    theme.brand_bold(),
                ))
                .padding(Padding::uniform(1))
                .style(Style::default().fg(theme.text).bg(theme.surface));

            frame.render_widget(
                Paragraph::new(lines)
                    .block(block)
                    .wrap(Wrap { trim: false }),
                modal,
            );
        }
        ActiveOverlay::PluginManager { plugins, selected } => {
            let active_count = plugins
                .iter()
                .filter(|p| p.status == PluginStatus::Active)
                .count();
            let mut lines = vec![
                Line::from(Span::styled(
                    format!(
                        "{} plugin(s) discovered · {} active   (install official packs: /plugins install official:git-workflow | security-guard | code-quality | perturn-team)",
                        plugins.len(),
                        active_count
                    ),
                    theme.muted_style(),
                )),
                Line::default(),
            ];

            if plugins.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No plugins installed yet. Try `/plugins install official:security-guard` or `perturn plugin create my-plugin`.",
                    theme.muted_style(),
                )));
            } else {
                let sel = (*selected).min(plugins.len().saturating_sub(1));
                for (i, p) in plugins.iter().enumerate() {
                    let is_sel = i == sel;
                    let prefix = if is_sel { "▸ " } else { "  " };
                    let (tag, color) = match &p.status {
                        PluginStatus::Active => ("[ACTIVE]   ", theme.success),
                        PluginStatus::Disabled => ("[DISABLED] ", theme.muted),
                        PluginStatus::Untrusted => ("[UNTRUSTED]", theme.warning),
                        PluginStatus::Drifted { .. } => ("[DRIFTED!] ", theme.error),
                        PluginStatus::Invalid { .. } => ("[INVALID]  ", theme.error),
                    };
                    let meta = format!(
                        "{} v{} [{}] ({} cmd · {} hook · {} mcp) — {}",
                        p.id,
                        p.version,
                        p.scope.as_str(),
                        p.command_names.len(),
                        p.hook_count,
                        p.mcp_server_names.len(),
                        p.description.chars().take(38).collect::<String>()
                    );
                    if is_sel {
                        lines.push(Line::from(Span::styled(
                            format!("{prefix}{tag} {meta}"),
                            Style::default()
                                .fg(theme.selection_fg)
                                .bg(theme.selection_bg)
                                .add_modifier(Modifier::BOLD),
                        )));
                    } else {
                        lines.push(Line::from(vec![
                            Span::styled(prefix, theme.text_style()),
                            Span::styled(
                                format!("{tag} "),
                                Style::default().fg(color).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(meta, theme.text_style()),
                        ]));
                    }
                }
            }
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "↑/↓ select · Space enable/disable · [a] approve drifted · [r] reload · [d] remove · Esc close",
                theme.muted_style(),
            )));

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.brand))
                .title(Span::styled(
                    " Perturn Plugins (/plugins) ",
                    theme.brand_bold(),
                ))
                .padding(Padding::uniform(1))
                .style(Style::default().fg(theme.text).bg(theme.surface));

            frame.render_widget(
                Paragraph::new(lines)
                    .block(block)
                    .wrap(Wrap { trim: false }),
                modal,
            );
        }
    }
}

fn centered_rect(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    let max_w = u32::from(area.width);
    let max_h = u32::from(area.height);
    let width = ((max_w * u32::from(percent_x)) / 100).clamp(24u32.min(max_w), max_w);
    let height = ((max_h * u32::from(percent_y)) / 100).clamp(8u32.min(max_h), max_h);
    let w = u16::try_from(width).unwrap_or(area.width).min(area.width);
    let h = u16::try_from(height)
        .unwrap_or(area.height)
        .min(area.height);
    Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    }
}

/// Highlights the active mouse drag text selection directly over the rendered frame buffer.
fn apply_selection_highlight(frame: &mut Frame<'_>, range: ((u16, u16), (u16, u16)), theme: Theme) {
    let buf = frame.buffer_mut();
    let area = buf.area;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let ((x0, y0), (x1, y1)) = range;
    let max_x = area.right().saturating_sub(1);
    let max_y = area.bottom().saturating_sub(1);
    let y_start = y0.clamp(area.y, max_y);
    let y_end = y1.clamp(area.y, max_y);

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
        for x in row_x0..=row_x1 {
            buf[(x, y)]
                .set_fg(theme.selection_fg)
                .set_bg(theme.selection_bg);
        }
    }
}

/// Deterministically wraps styled [`Line`]s to `max_width` display columns so exact scroll math
/// never clips the bottom rows (prompt echoes, `/cost`, `/compact`, or streaming output).
fn wrap_styled_lines(lines: &[Line<'static>], max_width: usize) -> Vec<Line<'static>> {
    let limit = max_width.max(1);
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        if line.spans.is_empty() {
            out.push(Line::default());
            continue;
        }
        let total_w: usize = line.spans.iter().map(|s| s.content.as_ref().width()).sum();
        if total_w <= limit {
            out.push(line.clone());
            continue;
        }

        // Tokenize preserving exact styles across word boundaries and hard-break overlong tokens.
        let mut cur_spans: Vec<Span<'static>> = Vec::new();
        let mut cur_w = 0usize;

        for span in &line.spans {
            let style = span.style;
            for piece in split_preserving_whitespace(span.content.as_ref()) {
                let piece_w = piece.width();
                if cur_w > 0 && cur_w + piece_w > limit && !piece.trim().is_empty() {
                    out.push(Line::from(std::mem::take(&mut cur_spans)));
                    cur_w = 0;
                }
                if cur_w + piece_w <= limit {
                    push_styled_text(&mut cur_spans, piece, style);
                    cur_w += piece_w;
                } else {
                    // Hard-wrap character by character when a single token exceeds `limit`.
                    let mut chunk = String::new();
                    for ch in piece.chars() {
                        let cw = ch.width().unwrap_or(0);
                        if cur_w + cw > limit && cur_w > 0 {
                            if !chunk.is_empty() {
                                push_styled_text(&mut cur_spans, &chunk, style);
                                chunk.clear();
                            }
                            out.push(Line::from(std::mem::take(&mut cur_spans)));
                            cur_w = 0;
                        }
                        chunk.push(ch);
                        cur_w += cw;
                    }
                    if !chunk.is_empty() {
                        push_styled_text(&mut cur_spans, &chunk, style);
                    }
                }
            }
        }
        out.push(Line::from(cur_spans));
    }
    out
}

fn split_preserving_whitespace(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_ws: Option<bool> = None;
    for (idx, ch) in text.char_indices() {
        let ws = ch.is_whitespace();
        if let Some(prev) = in_ws
            && prev != ws
        {
            parts.push(&text[start..idx]);
            start = idx;
        }
        in_ws = Some(ws);
    }
    if start < text.len() {
        parts.push(&text[start..]);
    }
    parts
}

fn push_styled_text(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
        return;
    }
    spans.push(Span::styled(text.to_string(), style));
}

#[allow(clippy::cast_precision_loss)]
fn format_compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use perturn_protocol::{
        AgentEvent, ApprovalDecision, ApprovalRisk, FileDiff, Message, SubagentStatus, TokenUsage,
        TurnMode, UiRequest, UiResponse,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;
    use tokio::sync::oneshot;
    use uuid::Uuid;

    use super::*;
    use crate::TuiOptions;
    use crate::app::{AppAction, AppInit};
    use crate::theme::ThemeKind;

    fn sample_app(theme: ThemeKind) -> TuiApp {
        TuiApp::new(AppInit {
            session_id: Uuid::nil(),
            provider: "perturn".to_string(),
            model: "auto".to_string(),
            workspace: PathBuf::from("/workspace/demo"),
            turn_mode: TurnMode::Agent,
            options: TuiOptions {
                show_thinking: false,
                expand_tools: true,
                compact_header: false,
                skip_startup_animation: true,
                theme,
                ..TuiOptions::default()
            },
            initial_messages: Vec::new(),
        })
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn renders_branded_header_footer_router_model_and_light_canvas() {
        let mut app = sample_app(ThemeKind::Light);
        app.apply_agent_event(AgentEvent::ModelResolved {
            model: "anthropic/claude-sonnet-4".to_string(),
            tier: Some("high".to_string()),
            cost_usd: Some(0.0125),
        });
        let backend = TestBackend::new(110, 26);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &app)).expect("draw");

        // Verify explicit light background canvas is painted on the viewport.
        assert_eq!(
            terminal.backend().buffer()[(2, 12)].bg,
            Color::Rgb(248, 250, 253)
        );

        let screen = buffer_text(&terminal);
        assert!(screen.contains("PERTURN"));
        assert!(screen.contains("perturn/auto"));
        assert!(screen.contains("anthropic/claude-sonnet-4 [high]"));
        assert!(screen.contains("AGENT"));
        let top_row = screen.lines().next().expect("top row");
        assert!(top_row.contains("▄▄██████▄▄"));
    }

    #[test]
    fn startup_animation_sweeps_glides_and_docks_logo_top_right() {
        let mut app = TuiApp::new(AppInit {
            session_id: Uuid::nil(),
            provider: "perturn".to_string(),
            model: "auto".to_string(),
            workspace: PathBuf::from("/workspace/demo"),
            turn_mode: TurnMode::Agent,
            options: TuiOptions {
                skip_startup_animation: false,
                ..TuiOptions::default()
            },
            initial_messages: Vec::new(),
        });
        assert!(app.is_startup_animating());

        let backend = TestBackend::new(100, 28);
        let mut terminal = Terminal::new(backend).expect("terminal");

        for _ in 0..14 {
            app.tick_animation();
        }
        terminal.draw(|f| render(f, &app)).expect("draw splash");
        let splash = buffer_text(&terminal);
        assert!(splash.contains("P E R T U R N"));
        assert!(splash.contains("▄▄██████▄▄"));

        while app.is_startup_animating() {
            app.tick_animation();
        }
        terminal.draw(|f| render(f, &app)).expect("draw docked");
        let docked = buffer_text(&terminal);
        let top_row = docked.lines().next().expect("top row");
        assert!(top_row.contains("▄▄██████▄▄"));
        assert!(docked.contains("AGENT"));
    }

    #[test]
    fn cost_notice_remains_visible_after_long_wrapped_transcript() {
        let mut app = sample_app(ThemeKind::Dark);
        for i in 0..12 {
            app.transcript.push(TranscriptEntry::Assistant {
                text: format!(
                    "Paragraph {i}: This is a deliberately long sentence with multiple words that wraps across several narrow terminal rows cleanly."
                ),
            });
        }
        app.composer.set_text("/cost");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let backend = TestBackend::new(72, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &app)).expect("draw");
        let screen = buffer_text(&terminal);
        assert!(
            screen.contains("Session usage"),
            "expected /cost notice at bottom of scrolled transcript, got:\n{screen}"
        );
    }

    #[test]
    fn subagents_bar_navigation_selects_and_opens_session_inspector() {
        let mut app = sample_app(ThemeKind::Dark);
        let sub_id = Uuid::now_v7();
        app.apply_agent_event(AgentEvent::SubagentProgress {
            subagent_id: format!("subagent:{sub_id}"),
            label: "auth-audit".to_string(),
            status: SubagentStatus::Done,
            detail: "checked DPAPI & lock".to_string(),
        });

        // Down arrow from empty composer focuses the subagents strip.
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(app.subagent_bar_focused);

        let actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            actions.first(),
            Some(AppAction::InspectSubagent { id, .. }) if *id == sub_id
        ));

        app.open_subagent_view(
            sub_id,
            "auth-audit".to_string(),
            &[Message::assistant_text("DPAPI verified cleanly.")],
        );
        let backend = TestBackend::new(100, 28);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| render(f, &app))
            .expect("draw subagent modal");
        let screen = buffer_text(&terminal);
        assert!(screen.contains("Subagent Session: auth-audit"));
        assert!(screen.contains("DPAPI verified cleanly."));
    }

    #[test]
    fn renders_streaming_markdown_graphs_collapsible_thinking_and_tool_diff_cards() {
        let mut app = sample_app(ThemeKind::Dark);
        app.transcript.push(TranscriptEntry::User {
            text: "Fix greeting".to_string(),
            images: Vec::new(),
        });
        app.apply_agent_event(AgentEvent::TurnStarted {
            turn_id: "t1".to_string(),
            mode: TurnMode::Agent,
        });
        app.apply_agent_event(AgentEvent::ThinkingDelta {
            turn_id: "t1".to_string(),
            text: "checking src/lib.rs".to_string(),
        });
        app.apply_agent_event(AgentEvent::ToolStarted {
            turn_id: "t1".to_string(),
            tool_use_id: "c1".to_string(),
            name: "edit".to_string(),
            summary: "edit src/lib.rs".to_string(),
        });
        app.apply_agent_event(AgentEvent::ToolFinished {
            turn_id: "t1".to_string(),
            tool_use_id: "c1".to_string(),
            name: "edit".to_string(),
            is_error: false,
            duration_ms: 14,
            diff: Some(FileDiff {
                path: "src/lib.rs".to_string(),
                unified_diff: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n"
                    .to_string(),
                added_lines: 1,
                removed_lines: 1,
                truncated: false,
            }),
            overflow_path: None,
            images: Vec::new(),
        });
        app.apply_agent_event(AgentEvent::MessageDelta {
            turn_id: "t1".to_string(),
            text: "Updated `src/lib.rs`:\n\n```mermaid\nflowchart LR\n  A[Edit] --> B[Test]\n```"
                .to_string(),
        });
        app.apply_agent_event(AgentEvent::ContextUsage {
            used_tokens: 40_000,
            window_tokens: 200_000,
        });
        app.apply_agent_event(AgentEvent::TurnSettled {
            turn_id: "t1".to_string(),
            usage: TokenUsage {
                input_tokens: 1_500,
                output_tokens: 250,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_usd: Some(0.0125),
            },
            aborted: false,
        });

        let backend = TestBackend::new(100, 38);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &app)).expect("draw");
        let collapsed = buffer_text(&terminal);
        assert!(collapsed.contains("Ctrl+T to expand"));
        assert!(collapsed.contains("edit src/lib.rs"));
        assert!(collapsed.contains("+new"));
        assert!(collapsed.contains("Flowchart (LR)"));
        assert!(collapsed.contains("20%"));
        assert!(collapsed.contains("1.8k tok"));

        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        terminal.draw(|f| render(f, &app)).expect("draw expanded");
        let expanded = buffer_text(&terminal);
        assert!(expanded.contains("checking src/lib.rs"));
    }

    #[test]
    fn renders_approval_modal_and_dispatches_session_allow() {
        let mut app = sample_app(ThemeKind::Light);
        let (tx, mut rx) = oneshot::channel();
        app.open_ui_prompt(
            UiRequest::Approval {
                request_id: "req_42".to_string(),
                tool_name: "bash".to_string(),
                title: "Run shell command".to_string(),
                summary: "Run cargo test".to_string(),
                risk: ApprovalRisk::High,
                command: Some("cargo test".to_string()),
                diff: None,
            },
            tx,
        );

        let backend = TestBackend::new(90, 26);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &app)).expect("draw modal");
        let screen = buffer_text(&terminal);
        assert!(screen.contains("Tool Approval Required"));
        assert!(screen.contains("HIGH RISK"));
        assert!(screen.contains("cargo test"));
        assert!(screen.contains("[s] Allow for session"));

        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        assert!(app.overlay.is_none());
        let resp = rx.try_recv().expect("response").expect("some");
        assert_eq!(
            resp,
            UiResponse::Approval {
                request_id: "req_42".to_string(),
                decision: ApprovalDecision::AllowSession,
                feedback: None,
            }
        );
    }

    #[test]
    fn renders_slash_completion_and_narrow_terminal_without_panic() {
        let mut app = sample_app(ThemeKind::Dark);
        app.composer.set_text("/mo");

        let backend = TestBackend::new(50, 18);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &app)).expect("draw narrow");
        let screen = buffer_text(&terminal);
        assert!(screen.contains("/model"));
        assert!(screen.contains("/mode"));
    }

    #[test]
    fn model_command_autocompletes_inline_and_opens_searchable_picker_menu() {
        let mut app = sample_app(ThemeKind::Dark);
        // 1. Typing `/model son` shows live inline model autocomplete and Enter switches immediately.
        app.composer.set_text("/model son");
        let backend = TestBackend::new(90, 26);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| render(f, &app))
            .expect("draw model popup");
        let popup_screen = buffer_text(&terminal);
        assert!(popup_screen.contains("anthropic/claude-sonnet-4"));

        let actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            actions.first(),
            Some(AppAction::SwitchModel(m)) if m == "anthropic/claude-sonnet-4"
        ));
        assert_eq!(app.model, "anthropic/claude-sonnet-4");

        // 2. Submitting bare `/model` opens the interactive searchable ModelPicker menu.
        app.composer.set_text("/model");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            app.overlay,
            Some(ActiveOverlay::ModelPicker { .. })
        ));

        // Type `gpt` to filter and press Enter to switch to `openai/gpt-5`.
        for ch in "gpt".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        terminal
            .draw(|f| render(f, &app))
            .expect("draw model picker");
        let picker_screen = buffer_text(&terminal);
        assert!(picker_screen.contains("Select Model (perturn)"));
        assert!(picker_screen.contains("openai/gpt-5"));

        let pick_actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.overlay.is_none());
        assert!(matches!(
            pick_actions.first(),
            Some(AppAction::SwitchModel(m)) if m == "openai/gpt-5"
        ));
        assert_eq!(app.model, "openai/gpt-5");
    }

    #[test]
    fn prompt_renders_immediately_and_mouse_drag_selects_and_copies() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let mut app = sample_app(ThemeKind::Dark);
        // Seed long wrapped transcript before submitting a new prompt.
        for i in 0..20 {
            app.transcript.push(TranscriptEntry::Assistant {
                text: format!(
                    "Long wrapped turn {i}: {}",
                    "verylongidentifier_without_breaks_for_wrapping ".repeat(4)
                ),
            });
        }

        // Submit a prompt — must appear immediately in transcript BEFORE any AgentEvent arrives.
        app.composer.set_text("Explain the router architecture");
        let actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            actions.first(),
            Some(AppAction::SubmitTurn { .. })
        ));

        let backend = TestBackend::new(90, 26);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &app)).expect("draw");
        let screen = buffer_text(&terminal);
        assert!(
            screen.contains("Explain the router architecture"),
            "submitted prompt must appear immediately on the next frame:\n{screen}"
        );

        // Mouse drag across row 1 of the header ("PERTURN") highlights cells and emits CopySelection.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 18,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        let copy_actions = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 18,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        let Some(&AppAction::CopySelection { start, end }) = copy_actions.first() else {
            panic!("expected CopySelection on drag release");
        };
        terminal
            .draw(|f| render(f, &app))
            .expect("draw with selection highlight");
        let selected_text =
            crate::clipboard::extract_selection_text(terminal.backend().buffer(), start, end);
        assert!(
            selected_text.contains("PERTURN"),
            "expected selected text to contain PERTURN, got: {selected_text:?}"
        );
    }

    #[test]
    fn slash_popup_runs_cost_immediately_and_tool_card_renders_svg_image() {
        let mut app = sample_app(ThemeKind::Dark);
        // Typing `/cost` via prefix `/cos` + Enter executes `/cost` immediately in one keystroke.
        app.composer.set_text("/cos");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let backend = TestBackend::new(96, 34);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &app)).expect("draw cost");
        let screen = buffer_text(&terminal);
        assert!(
            screen.contains("Session usage"),
            "expected /cost notice visible immediately:\n{screen}"
        );

        // Agent calling `attach_image` on an SVG renders inline half-block art inside ToolCard.
        let dir = tempfile::tempdir().expect("tempdir");
        let svg_path = dir.path().join("badge.svg");
        std::fs::write(
            &svg_path,
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 80 40">
                <rect width="80" height="40" fill="#5b93ff"/>
                <circle cx="40" cy="20" r="12" fill="#22d3ee"/>
            </svg>"##,
        )
        .expect("write svg");
        let loaded = perturn_tools::load_image_or_svg(&svg_path).expect("load svg");

        app.apply_agent_event(AgentEvent::ToolStarted {
            turn_id: "t2".to_string(),
            tool_use_id: "img1".to_string(),
            name: "attach_image".to_string(),
            summary: "attach_image(badge.svg)".to_string(),
        });
        app.apply_agent_event(AgentEvent::ToolFinished {
            turn_id: "t2".to_string(),
            tool_use_id: "img1".to_string(),
            name: "attach_image".to_string(),
            is_error: false,
            duration_ms: 9,
            diff: None,
            overflow_path: None,
            images: vec![perturn_protocol::ToolImageAttachment {
                label: "badge.svg".to_string(),
                media_type: loaded.media_type,
                data_base64: loaded.data_base64,
            }],
        });

        terminal.draw(|f| render(f, &app)).expect("draw tool image");
        let img_screen = buffer_text(&terminal);
        assert!(img_screen.contains("attach_image(badge.svg)"));
        assert!(img_screen.contains("image: badge.svg (image/png)"));
        assert!(img_screen.contains('▀'));
    }

    #[test]
    fn mcp_manager_modal_renders_perturn_proxy_and_approves_tools() {
        use crate::app::McpAppCommand;
        use perturn_mcp::{
            McpAuthStatus, McpServerSnapshot, McpToolPolicy, McpToolSnapshot, ToolPinView,
        };

        let mut app = sample_app(ThemeKind::Dark);
        // Typing `/mcp ` shows subcommand autocomplete.
        app.composer.set_text("/mcp a");
        let backend = TestBackend::new(104, 30);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &app)).expect("draw mcp popup");
        let popup_screen = buffer_text(&terminal);
        assert!(popup_screen.contains("/mcp add"));
        assert!(popup_screen.contains("/mcp auth"));
        assert!(popup_screen.contains("/mcp approve"));

        // Bare `/mcp` emits OpenManager and renders servers + Perturn MCP Proxy.
        app.composer.set_text("/mcp");
        let open_actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            open_actions.first(),
            Some(AppAction::Mcp(McpAppCommand::OpenManager))
        ));

        app.open_or_refresh_mcp_manager(
            vec![McpServerSnapshot {
                name: "perturn".to_string(),
                transport_label: "perturn-proxy → https://app.perturn.ai/mcp".to_string(),
                scope: "perturn".to_string(),
                is_perturn_proxy: true,
                connected: true,
                auth_status: McpAuthStatus::Authenticated,
                error: None,
                tools: vec![McpToolSnapshot {
                    server_name: "perturn".to_string(),
                    remote_name: "team__search".to_string(),
                    qualified_name: "mcp__perturn__team__search".to_string(),
                    description: "Search team context".to_string(),
                    read_only: true,
                    pin_hash: "abcdef0123456789".to_string(),
                    pin_status: ToolPinView::Verified,
                    policy: McpToolPolicy::Ask,
                    active: false,
                }],
            }],
            true,
            true,
        );

        terminal
            .draw(|f| render(f, &app))
            .expect("draw mcp servers modal");
        let modal_screen = buffer_text(&terminal);
        assert!(modal_screen.contains("Perturn MCP Proxy: ON"));
        assert!(modal_screen.contains("https://app.perturn.ai/mcp"));

        // Press Enter to drill into tools, then Space to cycle Ask -> Allow!
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        terminal
            .draw(|f| render(f, &app))
            .expect("draw mcp tools modal");
        let tools_screen = buffer_text(&terminal);
        assert!(tools_screen.contains("team__search"));
        assert!(tools_screen.contains("[ASK]"));

        let approve_actions = app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert!(matches!(
            approve_actions.first(),
            Some(AppAction::Mcp(McpAppCommand::Approve {
                target,
                policy: McpToolPolicy::Allow
            })) if target == "mcp__perturn__team__search"
        ));
    }

    #[test]
    fn model_autocomplete_matches_anywhere_and_arrows_scroll_popup_and_picker() {
        let mut app = sample_app(ThemeKind::Dark);
        app.provider = "perturn".to_string();
        app.model = "auto".to_string();
        app.startup_tick = crate::logo::STARTUP_ANIM_TICKS;

        let mut models = vec!["auto".to_string()];
        for i in 1..=25 {
            models.push(format!("vendor{i}/model-alpha-{i:02}-pro"));
        }
        models.push("anthropic/claude-opus-4-6-20260205".to_string());
        app.set_available_models(models);

        // 1. Inline `/model ` autocomplete matches substring anywhere in the model name (not just prefix).
        app.composer.set_text("/model opus 4-6");
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| render(f, &app))
            .expect("draw substring popup");
        let sub_screen = buffer_text(&terminal);
        assert!(sub_screen.contains("anthropic/claude-opus-4-6-20260205"));

        // 2. Inline `/model ` arrow-down scrolls past the 8-row visible popup window.
        app.composer.set_text("/model ");
        for _ in 0..15 {
            app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        terminal
            .draw(|f| render(f, &app))
            .expect("draw scrolled popup");
        let scrolled_popup = buffer_text(&terminal);
        assert!(scrolled_popup.contains("vendor15/model-alpha-15-pro"));
        assert!(scrolled_popup.contains("(16/27)"));

        // 3. Full ModelPicker modal scrolls smoothly with Down arrow past visible rows.
        app.composer.set_text("/model");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        for _ in 0..20 {
            app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        terminal
            .draw(|f| render(f, &app))
            .expect("draw scrolled picker");
        let picker_screen = buffer_text(&terminal);
        assert!(picker_screen.contains("vendor20/model-alpha-20-pro"));
        assert!(picker_screen.contains("more above"));
    }

    #[test]
    fn v02_followup_queue_effort_cycling_workflow_commands_and_skill_invocation() {
        let mut app = sample_app(ThemeKind::Dark);
        app.startup_tick = crate::logo::STARTUP_ANIM_TICKS;
        app.available_skills.push(perturn_core::DiscoveredSkill {
            name: "rust-audit".to_string(),
            description: "Audit Rust crate safety".to_string(),
            path: std::path::PathBuf::from("skills/rust-audit/SKILL.md"),
        });

        // 1. Shift+Tab cycles reasoning effort and displays effort badge in footer.
        let eff_actions = app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert!(matches!(
            eff_actions.as_slice(),
            [crate::app::AppAction::SetEffort(Some(
                perturn_protocol::ReasoningEffort::Low
            ))]
        ));
        let backend = TestBackend::new(110, 26);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &app)).expect("draw effort");
        assert!(buffer_text(&terminal).contains("effort:low"));

        // 2. While working, Enter queues follow-up (shown in queue pill), Backspace pops to edit,
        //    and Ctrl+Enter sends an immediate mid-turn steer.
        app.is_working = true;
        app.composer.set_text("Run clippy after the fix");
        let q_actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(q_actions.is_empty());
        assert_eq!(app.queued_followups, vec!["Run clippy after the fix"]);
        terminal.draw(|f| render(f, &app)).expect("draw queue bar");
        let queue_screen = buffer_text(&terminal);
        assert!(queue_screen.contains("Queued (1)"));
        assert!(queue_screen.contains("Run clippy after the fix"));

        // Backspace on empty composer pops queued prompt back for editing.
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(app.queued_followups.len(), 0);
        assert_eq!(app.composer.text(), "Run clippy after the fix");

        // Re-queue it, then send a separate Ctrl+Enter mid-turn steer.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.composer.set_text("Check edge case in parser");
        let steer_actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        assert!(matches!(
            steer_actions.as_slice(),
            [crate::app::AppAction::Steer(s)] if s == "Check edge case in parser"
        ));

        // When turn settles, take_next_followup_action dispatches the queued follow-up.
        app.is_working = false;
        let next = app.take_next_followup_action();
        assert!(matches!(
            next,
            Some(crate::app::AppAction::SubmitTurn { .. })
        ));
        assert_eq!(app.queued_followups.len(), 0);

        // 3. Workflow commands: /fork, /export, /effort high, /init, /review, and /<skill>.
        app.is_working = false;
        app.composer.set_text("/fork experiment");
        assert!(matches!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).as_slice(),
            [crate::app::AppAction::ForkSession(Some(t))] if t == "experiment"
        ));

        app.composer.set_text("/export out.md");
        assert!(matches!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).as_slice(),
            [crate::app::AppAction::ExportSession(Some(p))] if p == "out.md"
        ));

        app.composer.set_text("/effort high");
        assert!(matches!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .as_slice(),
            [crate::app::AppAction::SetEffort(Some(
                perturn_protocol::ReasoningEffort::High
            ))]
        ));

        app.composer.set_text("/rust-audit check crates");
        assert!(matches!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).as_slice(),
            [crate::app::AppAction::InvokeSkill { name, args }]
                if name == "rust-audit" && args == "check crates"
        ));
    }

    #[test]
    fn v03_sandbox_graphics_and_custom_statusline_render_in_footer() {
        let mut app = sample_app(ThemeKind::Dark);
        app.composer.set_text("/sandbox workspace-write");
        let actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            actions.as_slice(),
            [crate::app::AppAction::SetSandbox(
                perturn_tools::SandboxMode::WorkspaceWrite
            )]
        ));
        assert_eq!(app.sandbox_mode, perturn_tools::SandboxMode::WorkspaceWrite);

        app.composer.set_text("/graphics kitty");
        let gfx_actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(gfx_actions.len(), 0);
        assert_eq!(
            app.graphics_protocol,
            crate::graphics::TerminalGraphicsProtocol::Kitty
        );

        app.custom_statusline = Some("ci:green".to_string());
        let mut terminal = Terminal::new(TestBackend::new(140, 30)).expect("terminal");
        terminal.draw(|f| render(f, &app)).expect("draw");
        let out = buffer_text(&terminal);
        assert!(
            out.contains("sbx:ws"),
            "expected sandbox footer badge: {out}"
        );
        assert!(
            out.contains("ci:green"),
            "expected custom statusline in footer: {out}"
        );
    }

    #[test]
    fn v04_batch_and_worktree_slash_commands_dispatch_actions() {
        let mut app = sample_app(ThemeKind::Dark);
        app.composer.set_text("/worktree list");
        assert!(matches!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .as_slice(),
            [crate::app::AppAction::Worktree(
                crate::app::WorktreeAppCommand::List
            )]
        ));

        app.composer.set_text("/worktree merge feat-x --remove");
        assert!(matches!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).as_slice(),
            [crate::app::AppAction::Worktree(
                crate::app::WorktreeAppCommand::Merge { target, remove: true }
            )] if target == "feat-x"
        ));

        app.composer.set_text("/batch add unit tests to all crates");
        let batch_actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            batch_actions.as_slice(),
            [crate::app::AppAction::SubmitTurn {
                mode: TurnMode::Agent,
                ..
            }]
        ));
    }

    #[test]
    fn renders_modal_and_completion_popup_on_tiny_14x7_terminal_without_panic() {
        let mut app = sample_app(ThemeKind::Dark);
        app.composer.set_text("/mo");

        let mut terminal = Terminal::new(TestBackend::new(14, 7)).expect("tiny terminal");
        terminal
            .draw(|f| render(f, &app))
            .expect("draw completion popup on 14x7");

        let (tx, _rx) = oneshot::channel();
        app.open_ui_prompt(
            UiRequest::Approval {
                request_id: "req_tiny".to_string(),
                tool_name: "bash".to_string(),
                title: "Confirm".to_string(),
                summary: "Run check".to_string(),
                risk: ApprovalRisk::Medium,
                command: Some("echo hi".to_string()),
                diff: None,
            },
            tx,
        );
        terminal
            .draw(|f| render(f, &app))
            .expect("draw modal overlay on 14x7");
    }

    #[test]
    fn interleaved_thinking_and_notices_do_not_split_streaming_assistant_lines() {
        let mut app = sample_app(ThemeKind::Dark);
        app.apply_agent_event(AgentEvent::TurnStarted {
            turn_id: "t1".to_string(),
            mode: TurnMode::Agent,
        });

        // Previous step finishes with a tool card.
        app.apply_agent_event(AgentEvent::ToolStarted {
            turn_id: "t1".to_string(),
            tool_use_id: "c0".to_string(),
            name: "bash".to_string(),
            summary: "bash(check docs)".to_string(),
        });
        app.apply_agent_event(AgentEvent::ToolFinished {
            turn_id: "t1".to_string(),
            tool_use_id: "c0".to_string(),
            name: "bash".to_string(),
            is_error: false,
            duration_ms: 251,
            diff: None,
            overflow_path: None,
            images: Vec::new(),
        });

        // Next step interleaves ThinkingDelta mid-word inside MessageDelta.
        app.apply_agent_event(AgentEvent::ThinkingDelta {
            turn_id: "t1".to_string(),
            text: "line1\nline2\n".to_string(),
        });
        app.apply_agent_event(AgentEvent::MessageDelta {
            turn_id: "t1".to_string(),
            text: "First, the harness self-test (documented control r".to_string(),
        });
        app.apply_agent_event(AgentEvent::ThinkingDelta {
            turn_id: "t1".to_string(),
            text: "**Checking edge typecheck**\n".to_string(),
        });

        // While thinking is actively streaming and collapsed, thinking renders in the
        // transient working status row (with live preview) instead of splitting assistant text.
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| render(f, &app))
            .expect("draw active thinking");
        let live_thinking_screen = buffer_text(&terminal);
        assert!(
            live_thinking_screen.contains("Checking edge typecheck"),
            "expected live thinking preview in status row, got:\n{live_thinking_screen}"
        );
        assert!(
            !live_thinking_screen.contains("▸ thinking"),
            "active collapsed thinking must not insert inline transcript cards:\n{live_thinking_screen}"
        );

        // Resume assistant text mid-word and inject a mid-stream notice.
        app.apply_agent_event(AgentEvent::MessageDelta {
            turn_id: "t1".to_string(),
            text: "un, all local) and the edge tests in parallel.".to_string(),
        });
        app.push_notice(NotifyLevel::Info, "Steer sent: keep going");
        app.apply_agent_event(AgentEvent::MessageDelta {
            turn_id: "t1".to_string(),
            text: " Done.".to_string(),
        });

        terminal.draw(|f| render(f, &app)).expect("draw live text");
        let live_text_screen = buffer_text(&terminal);
        assert!(
            live_text_screen.contains("documented control run, all local"),
            "expected unbroken assistant sentence while streaming, got:\n{live_text_screen}"
        );
        assert!(
            live_text_screen.contains("thought 3 lines"),
            "expected transient thought summary in working row, got:\n{live_text_screen}"
        );
        assert_eq!(
            live_text_screen.matches("◆ perturn").count(),
            1,
            "expected a single assistant header while streaming, got:\n{live_text_screen}"
        );

        // Pressing Ctrl+T mid-stream expands live thinking cleanly above the assistant block.
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        terminal
            .draw(|f| render(f, &app))
            .expect("draw live expanded");
        let expanded_live = buffer_text(&terminal);
        assert!(expanded_live.contains("Checking edge typecheck"));
        assert!(expanded_live.contains("documented control run, all local"));
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));

        // Committing the step flushes one Thinking entry + one Assistant entry to `transcript`.
        app.apply_agent_event(AgentEvent::ContextUsage {
            used_tokens: 1_000,
            window_tokens: 200_000,
        });
        assert!(app.active_stream.is_none());
        let tail = &app.transcript[app.transcript.len() - 2..];
        assert!(matches!(
            &tail[0],
            TranscriptEntry::Thinking { text, .. } if text == "line1\nline2\n**Checking edge typecheck**\n"
        ));
        assert!(matches!(
            &tail[1],
            TranscriptEntry::Assistant { text }
                if text == "First, the harness self-test (documented control run, all local) and the edge tests in parallel. Done."
        ));
    }

    #[test]
    fn thinking_after_text_inserts_above_and_resets_across_tool_steps() {
        let mut app = sample_app(ThemeKind::Dark);
        app.apply_agent_event(AgentEvent::TurnStarted {
            turn_id: "t1".to_string(),
            mode: TurnMode::Agent,
        });
        app.apply_agent_event(AgentEvent::MessageDelta {
            turn_id: "t1".to_string(),
            text: "Step one.".to_string(),
        });
        app.apply_agent_event(AgentEvent::ContextUsage {
            used_tokens: 1_000,
            window_tokens: 200_000,
        });
        app.apply_agent_event(AgentEvent::ToolStarted {
            turn_id: "t1".to_string(),
            tool_use_id: "c1".to_string(),
            name: "bash".to_string(),
            summary: "bash(run tests)".to_string(),
        });
        app.apply_agent_event(AgentEvent::ToolFinished {
            turn_id: "t1".to_string(),
            tool_use_id: "c1".to_string(),
            name: "bash".to_string(),
            is_error: false,
            duration_ms: 42,
            diff: None,
            overflow_path: None,
            images: Vec::new(),
        });
        // Even if text arrives before thinking on the next step, committing orders thinking
        // above text and keeps step 1 and step 2 cleanly separated.
        app.apply_agent_event(AgentEvent::MessageDelta {
            turn_id: "t1".to_string(),
            text: "All tests ".to_string(),
        });
        app.apply_agent_event(AgentEvent::ThinkingDelta {
            turn_id: "t1".to_string(),
            text: "verifying exit code".to_string(),
        });
        app.apply_agent_event(AgentEvent::MessageDelta {
            turn_id: "t1".to_string(),
            text: "passed.".to_string(),
        });
        app.apply_agent_event(AgentEvent::TurnSettled {
            turn_id: "t1".to_string(),
            usage: TokenUsage::default(),
            aborted: false,
        });

        assert_eq!(app.transcript.len(), 4);
        assert!(matches!(
            &app.transcript[0],
            TranscriptEntry::Assistant { text } if text == "Step one."
        ));
        assert!(matches!(
            &app.transcript[1],
            TranscriptEntry::ToolCard { tool_use_id, .. } if tool_use_id == "c1"
        ));
        assert!(matches!(
            &app.transcript[2],
            TranscriptEntry::Thinking { text, .. } if text == "verifying exit code"
        ));
        assert!(matches!(
            &app.transcript[3],
            TranscriptEntry::Assistant { text } if text == "All tests passed."
        ));
    }

    #[test]
    fn persisted_history_coalesces_interleaved_thinking_and_text_blocks() {
        use perturn_protocol::{ContentBlock, Role};

        let msg = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    text: "part 1\n".to_string(),
                    signature: None,
                },
                ContentBlock::Text {
                    text: "documented control r".to_string(),
                },
                ContentBlock::Thinking {
                    text: "part 2".to_string(),
                    signature: None,
                },
                ContentBlock::Text {
                    text: "un, all local".to_string(),
                },
            ],
            timestamp: None,
        };

        let entries = TuiApp::messages_to_entries(&[msg], None);
        assert_eq!(entries.len(), 2);
        assert!(matches!(
            &entries[0],
            TranscriptEntry::Thinking { text, duration_ms: None } if text == "part 1\npart 2"
        ));
        assert!(matches!(
            &entries[1],
            TranscriptEntry::Assistant { text } if text == "documented control run, all local"
        ));
    }

    #[test]
    fn thinking_preview_and_duration_formatting_handle_markdown_and_bounds() {
        assert_eq!(
            latest_thinking_preview("intro\n\n## **Checking edge worker**\n```\n", 40).as_deref(),
            Some("Checking edge worker")
        );
        assert_eq!(latest_thinking_preview("   \n---\n```\n", 40), None);
        assert_eq!(format_thinking_duration(None), "");
        assert_eq!(format_thinking_duration(Some(40)), "");
        assert_eq!(format_thinking_duration(Some(350)), " · 350ms");
        assert_eq!(format_thinking_duration(Some(3_240)), " · 3.2s");
        assert_eq!(format_thinking_duration(Some(75_000)), " · 1m 15s");
    }
}
