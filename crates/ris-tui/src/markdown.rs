//! A small, width-aware Markdown renderer producing styled Ratatui lines.
//!
//! Supports headings, paragraphs, emphasis/strong/code/links, fenced code
//! blocks, blockquotes, ordered/unordered/task lists, simple tables and
//! horizontal rules. It never emits raw terminal escapes; all input is
//! sanitized first.

use crate::text::{sanitize_text, text_width, wrap_plain, wrap_spans};
use crate::theme::Theme;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

pub fn render_markdown(input: &str, width: usize) -> Vec<Line<'static>> {
    let width = width.max(4);
    let clean = sanitize_text(input);
    let lines: Vec<&str> = clean.split('\n').collect();
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut para: Vec<String> = Vec::new();
    let mut code: Option<(String, Vec<String>)> = None;
    let mut i = 0usize;

    let flush_para = |para: &mut Vec<String>, out: &mut Vec<Line<'static>>| {
        if para.is_empty() {
            return;
        }
        let text = para.join(" ");
        para.clear();
        let spans = inline_spans(&text, Theme::base());
        out.extend(wrap_spans(spans, width, vec![], vec![]));
    };

    while i < lines.len() {
        let raw = lines[i];
        let trimmed = raw.trim_start();
        let indent = raw.len() - trimmed.len();

        // Inside a fenced code block.
        if let Some((_lang, buf)) = code.as_mut() {
            if trimmed.starts_with("```") {
                let (lang, buf) = code.take().unwrap();
                flush_code_block(&lang, &buf, width, &mut out);
                out.push(Line::default());
            } else {
                buf.push(raw.to_string());
            }
            i += 1;
            continue;
        }

        // Start of a fenced code block.
        if let Some(rest) = trimmed.strip_prefix("```") {
            flush_para(&mut para, &mut out);
            let lang = rest.split_whitespace().next().unwrap_or("").to_string();
            code = Some((lang, Vec::new()));
            i += 1;
            continue;
        }

        // Blank line.
        if trimmed.is_empty() {
            flush_para(&mut para, &mut out);
            if !out.is_empty() && out.last().map(|l| !l.spans.is_empty()).unwrap_or(false) {
                out.push(Line::default());
            }
            i += 1;
            continue;
        }

        // Horizontal rule.
        if is_hr(trimmed) {
            flush_para(&mut para, &mut out);
            let max_w = width.clamp(3, 48);
            let w = text_width(trimmed).min(max_w).max(3);
            out.push(Line::from(Span::styled("─".repeat(w), Theme::faint())));
            out.push(Line::default());
            i += 1;
            continue;
        }

        // Heading.
        if let Some((level, text)) = parse_heading(trimmed) {
            flush_para(&mut para, &mut out);
            let style = if level <= 2 {
                Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(Theme::TEXT).add_modifier(Modifier::BOLD)
            };
            let spans = inline_spans(text, style);
            let prefix: Vec<Span<'static>> = if level == 1 {
                vec![Span::styled("▌ ", Style::new().fg(Theme::ACCENT))]
            } else {
                vec![]
            };
            let cont: Vec<Span<'static>> = if level == 1 {
                vec![Span::raw("  ")]
            } else {
                vec![]
            };
            out.extend(wrap_spans(spans, width, prefix, cont));
            out.push(Line::default());
            i += 1;
            continue;
        }

        // Table: header row followed by a separator row.
        if raw.contains('|') && i + 1 < lines.len() && is_table_separator(lines[i + 1]) {
            flush_para(&mut para, &mut out);
            let header = parse_row(raw);
            render_table_row(&header, true, width, &mut out);
            let mut j = i + 2;
            while j < lines.len() {
                let row_line = lines[j];
                if row_line.trim().is_empty() || !row_line.contains('|') {
                    break;
                }
                let cells = parse_row(row_line);
                render_table_row(&cells, false, width, &mut out);
                j += 1;
            }
            out.push(Line::default());
            i = j;
            continue;
        }

        // Blockquote (consecutive lines).
        if trimmed.starts_with('>') {
            flush_para(&mut para, &mut out);
            let mut quote = String::new();
            let mut j = i;
            while j < lines.len() {
                let t = lines[j].trim_start();
                if let Some(rest) = t.strip_prefix('>') {
                    let rest = rest.strip_prefix(' ').unwrap_or(rest);
                    if !quote.is_empty() {
                        quote.push(' ');
                    }
                    quote.push_str(rest.trim_end());
                    j += 1;
                } else {
                    break;
                }
            }
            let base = Style::new().fg(Theme::MUTED).add_modifier(Modifier::ITALIC);
            let spans = inline_spans(&quote, base);
            let bar = vec![Span::styled("│ ", Style::new().fg(Theme::ACCENT_SOFT))];
            out.extend(wrap_spans(spans, width, bar.clone(), bar));
            i = j;
            continue;
        }

        // Lists.
        if let Some(item) = parse_list_item(raw) {
            flush_para(&mut para, &mut out);
            let pad = " ".repeat(indent.min(12));
            let (marker, marker_style, rest) = match item {
                ListItem::Bullet(rest) => ("• ".to_string(), Style::new().fg(Theme::CYAN), rest),
                ListItem::Ordered(num, rest) => {
                    (format!("{num}. "), Style::new().fg(Theme::CYAN), rest)
                }
                ListItem::Task(done, rest) => {
                    if done {
                        ("☑ ".to_string(), Style::new().fg(Theme::GREEN), rest)
                    } else {
                        ("☐ ".to_string(), Style::new().fg(Theme::MUTED), rest)
                    }
                }
            };
            let first = vec![
                Span::raw(pad.clone()),
                Span::styled(marker.clone(), marker_style),
            ];
            let cont = vec![Span::raw(pad), Span::raw(" ".repeat(text_width(&marker)))];
            let spans = inline_spans(rest, Theme::base());
            out.extend(wrap_spans(spans, width, first, cont));
            i += 1;
            continue;
        }

        // Plain paragraph line.
        para.push(trimmed.trim_end().to_string());
        i += 1;
    }

    flush_para(&mut para, &mut out);
    if let Some((lang, buf)) = code.take() {
        flush_code_block(&lang, &buf, width, &mut out);
    }
    while out.last().map(|l| l.spans.is_empty()).unwrap_or(false) {
        out.pop();
    }
    out
}

fn is_hr(trimmed: &str) -> bool {
    let t: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    t.len() >= 3
        && (t.chars().all(|c| c == '-')
            || t.chars().all(|c| c == '*')
            || t.chars().all(|c| c == '_'))
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if let Some(text) = rest.strip_prefix(' ') {
            return Some((hashes, text.trim()));
        }
        if rest.is_empty() {
            return Some((hashes, ""));
        }
    }
    None
}

enum ListItem<'a> {
    Bullet(&'a str),
    Ordered(u32, &'a str),
    Task(bool, &'a str),
}

fn parse_list_item(line: &str) -> Option<ListItem<'_>> {
    let trimmed = line.trim_start();
    for m in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(m) {
            if let Some(task) = rest
                .strip_prefix("[ ] ")
                .or_else(|| rest.strip_prefix("[x] "))
                .or_else(|| rest.strip_prefix("[X] "))
            {
                let done = !rest.starts_with("[ ] ");
                return Some(ListItem::Task(done, task));
            }
            if rest == "[ ]" || rest == "[x]" || rest == "[X]" {
                return Some(ListItem::Task(!rest.contains(' '), ""));
            }
            return Some(ListItem::Bullet(rest));
        }
    }
    let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && digits <= 4 {
        let rest = &trimmed[digits..];
        if let Some(text) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") "))
            && let Ok(n) = trimmed[..digits].parse::<u32>()
        {
            return Some(ListItem::Ordered(n, text));
        }
    }
    None
}

fn flush_code_block(lang: &str, buf: &[String], width: usize, out: &mut Vec<Line<'static>>) {
    let label = if lang.trim().is_empty() {
        "code".to_string()
    } else {
        lang.trim().to_string()
    };
    out.push(Line::from(Span::styled(
        format!("╭─ {label}"),
        Theme::faint(),
    )));
    let code_style = Style::new()
        .fg(ratatui::style::Color::Rgb(214, 226, 255))
        .bg(Theme::CODE_BG);
    let bar_style = Style::new().fg(Theme::FAINT).bg(Theme::CODE_BG);
    let inner_w = width.saturating_sub(2).max(1);
    for raw_line in buf {
        let wrapped = wrap_plain(raw_line, inner_w);
        for wl in wrapped {
            out.push(Line::from(vec![
                Span::styled("│ ", bar_style),
                Span::styled(wl, code_style),
            ]));
        }
    }
    out.push(Line::from(Span::styled("╰─", Theme::faint())));
}

fn is_table_separator(line: &str) -> bool {
    let cells = parse_row(line);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let t = c.trim().trim_matches(':').trim_matches('-');
            t.is_empty() && c.contains('-')
        })
}

fn parse_row(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|c| c.trim().to_string()).collect()
}

fn render_table_row(cells: &[String], header: bool, width: usize, out: &mut Vec<Line<'static>>) {
    let base = if header {
        Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Theme::base()
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (idx, cell) in cells.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" │ ", Theme::faint()));
        }
        spans.extend(inline_spans(cell, base));
    }
    let prefix = vec![Span::styled("│ ", Theme::faint())];
    let cont = vec![Span::styled("│ ", Theme::faint())];
    out.extend(wrap_spans(spans, width, prefix, cont));
}

/// Parse inline markdown into styled spans. Unknown/unclosed markers stay literal.
pub fn inline_spans(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut cur = String::new();
    let mut i = 0usize;
    fn flush(cur: &mut String, out: &mut Vec<Span<'static>>, base: Style) {
        if !cur.is_empty() {
            out.push(Span::styled(std::mem::take(cur), base));
        }
    }
    while i < text.len() {
        let rest = &text[i..];
        let ch = rest.chars().next().unwrap();
        // Backslash escape
        if ch == '\\'
            && let Some(next) = rest[1..].chars().next()
        {
            cur.push(next);
            i += 1 + next.len_utf8();
            continue;
        }
        // Inline code
        if ch == '`'
            && let Some(end) = rest[1..].find('`')
        {
            let code = &rest[1..1 + end];
            if !code.is_empty() {
                flush(&mut cur, &mut out, base);
                out.push(Span::styled(
                    code.replace('\n', " "),
                    Style::new().fg(Theme::CYAN),
                ));
                i += 1 + end + 1;
                continue;
            }
        }
        // Strong: **text** or __text__
        if rest.starts_with("**") || rest.starts_with("__") {
            let marker = &text[i..i + 2];
            if let Some(end) = rest[2..].find(marker) {
                let inner = &rest[2..2 + end];
                if !inner.is_empty() {
                    flush(&mut cur, &mut out, base);
                    out.extend(inline_spans(inner, base.add_modifier(Modifier::BOLD)));
                    i += 2 + end + 2;
                    continue;
                }
            }
        }
        // Strikethrough
        if rest.starts_with("~~")
            && let Some(end) = rest[2..].find("~~")
        {
            let inner = &rest[2..2 + end];
            if !inner.is_empty() {
                flush(&mut cur, &mut out, base);
                let st = base.add_modifier(Modifier::CROSSED_OUT).fg(Theme::MUTED);
                out.extend(inline_spans(inner, st));
                i += 2 + end + 2;
                continue;
            }
        }
        // Italic: *text*
        if ch == '*'
            && !rest.starts_with("**")
            && let Some(end) = rest[1..].find('*')
        {
            let inner = &rest[1..1 + end];
            if !inner.is_empty() && !inner.starts_with(' ') && !inner.ends_with(' ') {
                flush(&mut cur, &mut out, base);
                out.extend(inline_spans(inner, base.add_modifier(Modifier::ITALIC)));
                i += 1 + end + 1;
                continue;
            }
        }
        // Link: [label](url) — label is shown, URL kept out of the transcript view.
        if ch == '['
            && let Some(close) = rest.find("](")
            && let Some(end_paren) = rest[close + 2..].find(')')
        {
            let label = &rest[1..close];
            if !label.is_empty() {
                flush(&mut cur, &mut out, base);
                let link = base
                    .fg(Theme::ACCENT_SOFT)
                    .add_modifier(Modifier::UNDERLINED);
                out.push(Span::styled(label.to_string(), link));
                i += close + 2 + end_paren + 1;
                continue;
            }
        }
        cur.push(ch);
        i += ch.len_utf8();
    }
    flush(&mut cur, &mut out, base);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .collect()
    }

    #[test]
    fn renders_heading_paragraph_inline_styles_and_lists() {
        let md = "# Title\n\nHello **bold** and `code` with [link](https://example.com) and *italic*.\n\n- one\n- two\n  - nested\n1. first\n2. second\n- [x] done\n- [ ] todo\n\n> quoted text\n\n---";
        let lines = render_markdown(md, 60);
        let text = plain(&lines);
        let joined = text.join("\n");
        assert!(joined.contains("▌ Title"));
        assert!(joined.contains("Hello bold and code with link and italic."));
        assert!(joined.contains("• one"));
        assert!(joined.contains("• nested"));
        assert!(joined.contains("1. first"));
        assert!(joined.contains("☑ done"));
        assert!(joined.contains("☐ todo"));
        assert!(joined.contains("│ quoted text"));
        assert!(!joined.contains("**"));
        assert!(!joined.contains("https://example.com"));
        // Styles: bold span and code span exist.
        let all_spans: Vec<&Span> = lines.iter().flat_map(|l| l.spans.iter()).collect();
        assert!(
            all_spans
                .iter()
                .any(|s| s.content == "bold" && s.style.add_modifier.contains(Modifier::BOLD))
        );
        assert!(
            all_spans
                .iter()
                .any(|s| s.content == "code" && s.style.fg == Some(Theme::CYAN))
        );
    }

    #[test]
    fn code_block_is_fenced_and_not_parsed_as_markdown() {
        let md = "Before\n```rust\nlet x = **not bold**;\nfn main() {}\n```\nAfter";
        let lines = render_markdown(md, 40);
        let joined = plain(&lines).join("\n");
        assert!(joined.contains("╭─ rust"));
        assert!(joined.contains("│ let x = **not bold**;"));
        assert!(joined.contains("╰─"));
        assert!(joined.contains("After"));
        assert!(joined.contains("Before"));
    }

    #[test]
    fn wraps_long_markdown_lines_to_width() {
        let md = "This is a fairly long paragraph that should wrap cleanly into several lines without overflowing the narrow width.";
        let lines = render_markdown(md, 20);
        assert!(lines.len() > 2);
        for l in &lines {
            let w: usize = l.spans.iter().map(|s| text_width(&s.content)).sum();
            assert!(w <= 20, "line too wide ({w}): {l:?}");
        }
    }

    #[test]
    fn unclosed_markers_render_literally_and_tables_render() {
        let lines = render_markdown("a **unclosed and `tick", 40);
        assert!(plain(&lines)[0].contains("**unclosed"));
        let table = "| Name | Value |\n| --- | --- |\n| alpha | 1 |\n";
        let t = plain(&render_markdown(table, 50)).join("\n");
        assert!(t.contains("Name"));
        assert!(t.contains("alpha"));
        assert!(t.contains("│"));
    }

    #[test]
    fn streaming_partial_code_block_is_stable() {
        let lines = render_markdown("```py\nprint(1)\n", 30);
        let joined = plain(&lines).join("\n");
        assert!(joined.contains("╭─ py"));
        assert!(joined.contains("│ print(1)"));
        assert!(joined.contains("╰─"));
    }
}
