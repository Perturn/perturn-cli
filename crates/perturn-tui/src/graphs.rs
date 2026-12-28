//! Native Unicode box-drawing graph, Mermaid diagram, and bar/sparkline chart renderer
//! for `perturn-tui`.
//!
//! Renders fenced `mermaid`, `graph`, and `chart` blocks cleanly in any terminal without
//! external binaries:
//! - Flowcharts & directed graphs (`flowchart TD|LR`, `graph TD|LR`, state diagrams)
//! - Sequence diagrams (`sequenceDiagram`)
//! - Bar & pie charts (`xychart-beta`, `pie`, or `label: value` chart specs)

use std::collections::BTreeMap;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr as _;

use crate::theme::Theme;

/// Attempts to render a fenced `mermaid`, `graph`, or `chart` block into rich styled lines.
/// Returns `None` if the block cannot be parsed as a known diagram/chart (falling back to code).
pub fn render_graph_block(source: &str, lang: &str, theme: Theme) -> Option<Vec<Line<'static>>> {
    let lower_lang = lang.trim().to_ascii_lowercase();
    if !matches!(
        lower_lang.as_str(),
        "mermaid" | "graph" | "chart" | "flowchart" | "sequence"
    ) {
        return None;
    }

    let first_non_empty = source
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("%%"))?;
    let head = first_non_empty.to_ascii_lowercase();

    if head.starts_with("sequencediagram") {
        return render_sequence_diagram(source, theme);
    }
    if (head.starts_with("pie") || head.starts_with("xychart") || lower_lang == "chart")
        && let Some(chart) = render_bar_chart(source, theme)
    {
        return Some(chart);
    }
    if head.starts_with("flowchart")
        || head.starts_with("graph")
        || head.starts_with("statediagram")
        || lower_lang == "graph"
        || lower_lang == "flowchart"
    {
        return render_flowchart(source, theme);
    }
    // Try bar chart fallback if lines look like `Label: 42`.
    render_bar_chart(source, theme)
}

#[derive(Debug, Clone)]
struct FlowEdge {
    from: String,
    to: String,
    label: Option<String>,
    dashed: bool,
}

#[allow(clippy::too_many_lines)]
fn render_flowchart(source: &str, theme: Theme) -> Option<Vec<Line<'static>>> {
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    let mut edges: Vec<FlowEdge> = Vec::new();
    let mut horizontal = false;
    let mut is_state = false;

    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with("%%")
            || line.starts_with("subgraph")
            || line == "end"
            || line.starts_with("classDef")
            || line.starts_with("style ")
        {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("flowchart") || lower.starts_with("graph") {
            if lower.contains(" lr") || lower.contains(" rl") {
                horizontal = true;
            }
            continue;
        }
        if lower.starts_with("statediagram") {
            is_state = true;
            continue;
        }

        // Parse edge lines: `A[Start] -->|ok| B[End]`, `A -- yes --> B`, `A -.-> B`, `A ==> B`.
        if let Some(edge) = parse_flow_edge(line, &mut labels) {
            edges.push(edge);
        } else if let Some((id, lbl)) = parse_node_token(line) {
            labels.entry(id).or_insert(lbl);
        }
    }

    if edges.is_empty() && labels.is_empty() {
        return None;
    }

    let title = if is_state {
        "┌─ State Diagram"
    } else if horizontal {
        "┌─ Flowchart (LR)"
    } else {
        "┌─ Flowchart (TD)"
    };
    let mut out = vec![Line::from(Span::styled(
        title.to_string(),
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
    ))];

    if horizontal {
        // Render each edge cleanly as a horizontal boxed chain: ╭─ A ─╮ ──label──▶ ╭─ B ─╮
        for edge in &edges {
            let from_lbl = labels
                .get(&edge.from)
                .map_or(edge.from.as_str(), String::as_str);
            let to_lbl = labels
                .get(&edge.to)
                .map_or(edge.to.as_str(), String::as_str);
            let fw = from_lbl.width() + 2;
            let tw = to_lbl.width() + 2;
            let arrow_text = match (&edge.label, edge.dashed) {
                (Some(lbl), true) => format!(" ╌ {lbl} ╌▶ "),
                (Some(lbl), false) => format!(" ─ {lbl} ─▶ "),
                (None, true) => " ╌╌╌▶ ".to_string(),
                (None, false) => " ───▶ ".to_string(),
            };
            let arrow_pad = " ".repeat(arrow_text.width());

            out.push(Line::from(vec![
                Span::styled("│ ", theme.muted_style()),
                Span::styled(
                    format!("╭{}╮", "─".repeat(fw)),
                    Style::default().fg(theme.brand),
                ),
                Span::raw(arrow_pad.clone()),
                Span::styled(
                    format!("╭{}╮", "─".repeat(tw)),
                    Style::default().fg(theme.accent),
                ),
            ]));
            out.push(Line::from(vec![
                Span::styled("│ ", theme.muted_style()),
                Span::styled("│ ", Style::default().fg(theme.brand)),
                Span::styled(
                    from_lbl.to_string(),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(" │", Style::default().fg(theme.brand)),
                Span::styled(arrow_text, Style::default().fg(theme.warning)),
                Span::styled("│ ", Style::default().fg(theme.accent)),
                Span::styled(
                    to_lbl.to_string(),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(" │", Style::default().fg(theme.accent)),
            ]));
            out.push(Line::from(vec![
                Span::styled("│ ", theme.muted_style()),
                Span::styled(
                    format!("╰{}╯", "─".repeat(fw)),
                    Style::default().fg(theme.brand),
                ),
                Span::raw(arrow_pad),
                Span::styled(
                    format!("╰{}╯", "─".repeat(tw)),
                    Style::default().fg(theme.accent),
                ),
            ]));
        }
    } else {
        // Top-down layered rendering: emit unique ordered nodes with downward arrows & branch labels.
        let mut emitted: Vec<String> = Vec::new();
        for edge in &edges {
            if !emitted.contains(&edge.from) {
                emitted.push(edge.from.clone());
            }
            if !emitted.contains(&edge.to) {
                emitted.push(edge.to.clone());
            }
        }
        for id in labels.keys() {
            if !emitted.contains(id) {
                emitted.push(id.clone());
            }
        }

        let box_w = emitted
            .iter()
            .map(|id| labels.get(id).map_or(id.width(), |l| l.width()))
            .max()
            .unwrap_or(8)
            .clamp(8, 44);

        for (idx, id) in emitted.iter().enumerate() {
            let lbl = labels.get(id).map_or(id.as_str(), String::as_str);
            let pad_total = box_w.saturating_sub(lbl.width());
            let pad_l = pad_total / 2;
            let pad_r = pad_total - pad_l;
            let border_color = if idx == 0 {
                theme.success
            } else if idx + 1 == emitted.len() {
                theme.accent
            } else {
                theme.brand
            };

            out.push(Line::from(vec![
                Span::styled("│   ", theme.muted_style()),
                Span::styled(
                    format!("╭{}╮", "─".repeat(box_w + 2)),
                    Style::default().fg(border_color),
                ),
            ]));
            out.push(Line::from(vec![
                Span::styled("│   ", theme.muted_style()),
                Span::styled("│ ", Style::default().fg(border_color)),
                Span::raw(" ".repeat(pad_l)),
                Span::styled(
                    lbl.to_string(),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" ".repeat(pad_r)),
                Span::styled(" │", Style::default().fg(border_color)),
            ]));
            out.push(Line::from(vec![
                Span::styled("│   ", theme.muted_style()),
                Span::styled(
                    format!("╰{}╯", "─".repeat(box_w + 2)),
                    Style::default().fg(border_color),
                ),
            ]));

            // Draw outgoing connectors from this node.
            let outgoing: Vec<&FlowEdge> = edges.iter().filter(|e| e.from == *id).collect();
            if !outgoing.is_empty() {
                let stem_pad = " ".repeat(usize::midpoint(box_w, 2));
                let next_id = emitted.get(idx + 1).map(String::as_str);
                for edge in &outgoing {
                    let target_lbl = labels
                        .get(&edge.to)
                        .map_or(edge.to.as_str(), String::as_str);
                    let arrow = if edge.dashed { "┆" } else { "│" };
                    let tip = if Some(edge.to.as_str()) == next_id {
                        match &edge.label {
                            Some(l) => format!("▼ ({l})"),
                            None => "▼".to_string(),
                        }
                    } else {
                        match &edge.label {
                            Some(l) => format!("╰─ {l} ─▶ {target_lbl}"),
                            None => format!("╰──▶ {target_lbl}"),
                        }
                    };
                    out.push(Line::from(vec![
                        Span::styled("│   ", theme.muted_style()),
                        Span::raw(stem_pad.clone()),
                        Span::styled(arrow.to_string(), Style::default().fg(theme.warning)),
                    ]));
                    out.push(Line::from(vec![
                        Span::styled("│   ", theme.muted_style()),
                        Span::raw(stem_pad.clone()),
                        Span::styled(tip, Style::default().fg(theme.warning)),
                    ]));
                }
            }
        }
    }

    out.push(Line::from(Span::styled(
        "└─".to_string(),
        theme.muted_style(),
    )));
    Some(out)
}

fn parse_flow_edge(line: &str, labels: &mut BTreeMap<String, String>) -> Option<FlowEdge> {
    // Support `-- label -->`, `-->|label|`, `-.->`, `==>`, `-->`, `->`.
    let connectors = [
        ("-.->", true),
        ("==>", false),
        ("--->", false),
        ("-->", false),
        ("->", false),
    ];

    for (conn, dashed) in connectors {
        if let Some(pos) = line.find(conn) {
            let mut left = line[..pos].trim();
            let mut right = line[pos + conn.len()..].trim();
            let mut edge_label: Option<String> = None;

            // `A -- yes --> B` style
            if let Some(dash_idx) = left.rfind(" -- ") {
                edge_label = Some(left[dash_idx + 4..].trim().to_string());
                left = left[..dash_idx].trim();
            }

            // `-->|yes| B` style
            if let Some(rest) = right.strip_prefix('|')
                && let Some(end_pipe) = rest.find('|')
            {
                edge_label = Some(rest[..end_pipe].trim().to_string());
                right = rest[end_pipe + 1..].trim();
            }

            // `A --> B : label` (stateDiagram style)
            if edge_label.is_none()
                && let Some((target_part, lbl_part)) = right.split_once(':')
            {
                right = target_part.trim();
                let clean = lbl_part.trim();
                if !clean.is_empty() {
                    edge_label = Some(clean.to_string());
                }
            }

            let (from_id, from_lbl) = parse_node_token(left)?;
            let (to_id, to_lbl) = parse_node_token(right)?;
            labels.entry(from_id.clone()).or_insert(from_lbl);
            labels.entry(to_id.clone()).or_insert(to_lbl);
            return Some(FlowEdge {
                from: from_id,
                to: to_id,
                label: edge_label,
                dashed,
            });
        }
    }
    None
}

fn parse_node_token(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim().trim_end_matches(';');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "[*]" {
        return Some(("__start_end__".to_string(), "●".to_string()));
    }
    for (open, close) in [('[', ']'), ('(', ')'), ('{', '}')] {
        if let Some(start) = trimmed.find(open)
            && let Some(end) = trimmed.rfind(close)
            && end > start
        {
            let id = trimmed[..start].trim();
            let inner = trimmed[start + 1..end]
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim_matches('(')
                .trim_matches(')')
                .trim_matches('[')
                .trim_matches(']');
            let clean_id = if id.is_empty() { inner } else { id };
            return Some((clean_id.to_string(), inner.to_string()));
        }
    }
    let clean = trimmed.trim_matches('"').trim_matches('\'');
    Some((clean.to_string(), clean.to_string()))
}

#[allow(clippy::too_many_lines)]
fn render_sequence_diagram(source: &str, theme: Theme) -> Option<Vec<Line<'static>>> {
    let mut participants: Vec<(String, String)> = Vec::new();
    let mut messages: Vec<(String, String, String, bool)> = Vec::new();

    let mut ensure_participant = |id: &str, alias: Option<&str>| {
        if let Some(existing) = participants.iter_mut().find(|(k, _)| k == id) {
            if let Some(a) = alias {
                existing.1 = a.to_string();
            }
        } else {
            participants.push((id.to_string(), alias.unwrap_or(id).to_string()));
        }
    };

    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with("%%")
            || line.to_ascii_lowercase().starts_with("sequencediagram")
        {
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("participant ")
            .or_else(|| line.strip_prefix("actor "))
        {
            if let Some((id, alias)) = rest.split_once(" as ") {
                ensure_participant(id.trim(), Some(alias.trim().trim_matches('"')));
            } else {
                ensure_participant(rest.trim(), None);
            }
            continue;
        }
        for (arrow, dashed) in [("-->>", true), ("->>", false), ("-->", true), ("->", false)] {
            if let Some(pos) = line.find(arrow) {
                let from = line[..pos].trim();
                let after = line[pos + arrow.len()..].trim();
                let (to, msg) = after
                    .split_once(':')
                    .map_or((after, ""), |(t, m)| (t.trim(), m.trim()));
                if !from.is_empty() && !to.is_empty() {
                    ensure_participant(from, None);
                    ensure_participant(to, None);
                    messages.push((from.to_string(), to.to_string(), msg.to_string(), dashed));
                }
                break;
            }
        }
    }

    if participants.is_empty() {
        return None;
    }

    let col_w: usize = 16;
    let mut out = vec![Line::from(Span::styled(
        "┌─ Sequence Diagram".to_string(),
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
    ))];

    let mut hdr_spans = vec![Span::styled("│ ", theme.muted_style())];
    for (_, name) in &participants {
        let clipped: String = name.chars().take(col_w - 2).collect();
        hdr_spans.push(Span::styled(
            format!("[{clipped:^width$}] ", width = col_w - 3),
            Style::default()
                .fg(theme.brand)
                .add_modifier(Modifier::BOLD),
        ));
    }
    out.push(Line::from(hdr_spans));

    for (from, to, msg, dashed) in &messages {
        let from_idx = participants
            .iter()
            .position(|(k, _)| k == from)
            .unwrap_or(0);
        let to_idx = participants.iter().position(|(k, _)| k == to).unwrap_or(0);
        let arrow_str = if *dashed { "╌╌▶" } else { "──▶" };
        let from_name = &participants[from_idx].1;
        let to_name = &participants[to_idx].1;
        let indent = " ".repeat((from_idx.min(to_idx)) * 4);
        out.push(Line::from(vec![
            Span::styled("│ ", theme.muted_style()),
            Span::raw(indent),
            Span::styled(from_name.clone(), Style::default().fg(theme.brand)),
            Span::styled(format!(" {arrow_str} "), Style::default().fg(theme.warning)),
            Span::styled(to_name.clone(), Style::default().fg(theme.accent)),
            Span::styled(format!(": {msg}"), theme.text_style()),
        ]));
    }

    out.push(Line::from(Span::styled(
        "└─".to_string(),
        theme.muted_style(),
    )));
    Some(out)
}

#[allow(clippy::too_many_lines)]
fn render_bar_chart(source: &str, theme: Theme) -> Option<Vec<Line<'static>>> {
    let mut title = "Chart".to_string();
    let mut rows: Vec<(String, f64)> = Vec::new();
    let mut x_labels: Vec<String> = Vec::new();
    let mut y_vals: Vec<f64> = Vec::new();

    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("title ") {
            title = rest.trim().trim_matches('"').to_string();
            continue;
        }
        if let Some(rest) = line.strip_prefix("pie title ") {
            title = rest.trim().trim_matches('"').to_string();
            continue;
        }
        if let Some(rest) = line.strip_prefix("x-axis ")
            && let Some(start) = rest.find('[')
            && let Some(end) = rest.rfind(']')
        {
            x_labels = rest[start + 1..end]
                .split(',')
                .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_string())
                .filter(|s| !s.is_empty())
                .collect();
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("bar ")
            .or_else(|| line.strip_prefix("line "))
            && let Some(start) = rest.find('[')
            && let Some(end) = rest.rfind(']')
        {
            y_vals = rest[start + 1..end]
                .split(',')
                .filter_map(|s| s.trim().parse::<f64>().ok())
                .collect();
            continue;
        }
        // Generic `Label: 42.5` or `"Slice": 30`
        if let Some((lbl, val_str)) = line.split_once(':')
            && let Ok(v) = val_str.trim().trim_end_matches('%').parse::<f64>()
        {
            let clean_lbl = lbl.trim().trim_matches('"').trim_matches('\'');
            if !clean_lbl.is_empty() {
                rows.push((clean_lbl.to_string(), v));
            }
        }
    }

    if rows.is_empty() && !x_labels.is_empty() && !y_vals.is_empty() {
        for (lbl, val) in x_labels.into_iter().zip(y_vals) {
            rows.push((lbl, val));
        }
    }

    if rows.is_empty() {
        return None;
    }

    let max_val = rows
        .iter()
        .map(|(_, v)| v.abs())
        .fold(0.0_f64, f64::max)
        .max(1e-9);
    let label_w = rows
        .iter()
        .map(|(l, _)| l.width())
        .max()
        .unwrap_or(6)
        .clamp(4, 24);
    let bar_max: usize = 28;
    let palette: [Color; 4] = [theme.brand, theme.accent, theme.success, theme.warning];

    let mut out = vec![Line::from(Span::styled(
        format!("┌─ {title}"),
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
    ))];

    for (idx, (lbl, val)) in rows.iter().enumerate() {
        let ratio = (val.abs() / max_val).clamp(0.0, 1.0);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let filled =
            ((ratio * (bar_max as f64)).round() as usize).clamp(usize::from(*val > 0.0), bar_max);
        let color = palette[idx % palette.len()];
        let val_str = if (val.fract()).abs() < 1e-6 {
            format!("{val:.0}")
        } else {
            format!("{val:.2}")
        };
        let clipped: String = lbl.chars().take(label_w).collect();
        out.push(Line::from(vec![
            Span::styled("│ ", theme.muted_style()),
            Span::styled(format!("{clipped:>label_w$} "), theme.text_style()),
            Span::styled("█".repeat(filled), Style::default().fg(color)),
            Span::styled("░".repeat(bar_max - filled), theme.muted_style()),
            Span::styled(format!(" {val_str}"), Style::default().fg(color)),
        ]));
    }

    out.push(Line::from(Span::styled(
        "└─".to_string(),
        theme.muted_style(),
    )));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_mermaid_flowchart_sequence_and_bar_chart() {
        let flow = "flowchart LR\n  A[Client] -->|RPC| B[Core]\n  B --> C[LLM]\n";
        let flow_lines = render_graph_block(flow, "mermaid", Theme::dark()).expect("flowchart");
        let flow_text: String = flow_lines.iter().map(ToString::to_string).collect();
        assert!(flow_text.contains("Client"));
        assert!(flow_text.contains("Core"));
        assert!(flow_text.contains("RPC"));
        assert!(flow_text.contains("╭"));

        let seq = "sequenceDiagram\n  participant U as User\n  participant A as Agent\n  U->>A: Run tests\n  A-->>U: All green\n";
        let seq_lines = render_graph_block(seq, "mermaid", Theme::dark()).expect("sequence");
        let seq_text: String = seq_lines.iter().map(ToString::to_string).collect();
        assert!(seq_text.contains("Sequence Diagram"));
        assert!(seq_text.contains("Run tests"));

        let chart = "xychart-beta\n  title \"Binary Size (MB)\"\n  x-axis [\"Bun\", \"Rust\"]\n  bar [128, 10]\n";
        let chart_lines = render_graph_block(chart, "mermaid", Theme::dark()).expect("chart");
        let chart_text: String = chart_lines.iter().map(ToString::to_string).collect();
        assert!(chart_text.contains("Binary Size (MB)"));
        assert!(chart_text.contains("█"));
        assert!(chart_text.contains("Rust"));
    }
}
