//! Terminal-safe text utilities: escape sanitization, width-aware wrapping of
//! styled spans, truncation and small formatters.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Remove terminal control sequences and unsafe control characters from
/// untrusted text. Preserves newlines; expands tabs to two spaces.
pub fn sanitize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                // ESC sequence: CSI, OSC/DCS/APC string, or two-char escape.
                match chars.peek().copied() {
                    Some('[') => {
                        chars.next();
                        // CSI: parameter/intermediate bytes until final 0x40..=0x7e
                        for n in chars.by_ref() {
                            if ('\u{40}'..='\u{7e}').contains(&n) {
                                break;
                            }
                        }
                    }
                    Some(']') | Some('P') | Some('^') | Some('_') => {
                        chars.next();
                        // String until BEL or ST (ESC \)
                        while let Some(n) = chars.next() {
                            if n == '\u{07}' {
                                break;
                            }
                            if n == '\u{1b}' {
                                if chars.peek() == Some(&'\\') {
                                    chars.next();
                                }
                                break;
                            }
                        }
                    }
                    Some('(') | Some(')') | Some('*') | Some('+') => {
                        chars.next();
                        chars.next();
                    }
                    Some(_) => {
                        chars.next();
                    }
                    None => {}
                }
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    // drop CR of CRLF
                } else {
                    out.push('\n');
                }
            }
            '\n' => out.push('\n'),
            '\t' => out.push_str("  "),
            '\u{7f}' => {}
            c if (c as u32) < 0x20 => {}
            c if ('\u{80}'..='\u{9f}').contains(&c) => {}
            c => out.push(c),
        }
    }
    out
}

/// Collapse a string to a single display line (no control characters).
pub fn one_line(input: &str, max_width: usize) -> String {
    let clean = sanitize_text(input);
    let flat: String = clean
        .chars()
        .map(|c| if c == '\n' { ' ' } else { c })
        .collect();
    let collapsed = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_width(&collapsed, max_width)
}

pub fn text_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

pub fn truncate_width(s: &str, max_width: usize) -> String {
    if text_width(s) <= max_width {
        return s.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for c in s.chars() {
        let cw = UnicodeWidthChar::width(c).unwrap_or(0);
        if w + cw + 1 > max_width {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// Extract the characters intersecting display columns `[start_col, end_col)`.
pub fn slice_columns(s: &str, start_col: usize, end_col: usize) -> String {
    if end_col <= start_col {
        return String::new();
    }
    let mut out = String::new();
    let mut col = 0usize;
    for ch in s.chars() {
        if col >= end_col {
            break;
        }
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        let next = col + w;
        if next > start_col && col < end_col {
            if w == 0 {
                if !out.is_empty() {
                    out.push(ch);
                }
            } else {
                out.push(ch);
            }
        }
        col = next;
    }
    out
}

/// Truncate styled spans to a maximum display width, appending an ellipsis.
pub fn truncate_spans(spans: Vec<Span<'static>>, max_width: usize) -> Vec<Span<'static>> {
    if spans_width(&spans) <= max_width {
        return spans;
    }
    if max_width == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut w = 0usize;
    let budget = max_width.saturating_sub(1);
    let mut truncated = false;
    for span in spans {
        if truncated {
            break;
        }
        let style = span.style;
        let content = span.content.into_owned();
        let mut piece = String::new();
        for c in content.chars() {
            let cw = UnicodeWidthChar::width(c).unwrap_or(0);
            if w + cw > budget {
                truncated = true;
                break;
            }
            piece.push(c);
            w += cw;
        }
        if !piece.is_empty() {
            out.push(Span::styled(piece, style));
        }
    }
    out.push(Span::styled(
        "…",
        Style::new().fg(crate::theme::Theme::MUTED),
    ));
    out
}

pub fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| text_width(&s.content)).sum()
}

/// Wrap plain text to `width` columns, preserving explicit newlines. Wide
/// characters are never split. Returns lines without trailing spaces.
pub fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0usize;
        for ch in raw_line.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if cur_w + cw > width && !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            cur.push(ch);
            cur_w += cw;
        }
        lines.push(cur);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Word-wrap styled spans to `width`, prefixing every visual line. Wide
/// characters never split; long words break by character as a last resort.
pub fn wrap_spans(
    spans: Vec<Span<'static>>,
    width: usize,
    first_prefix: Vec<Span<'static>>,
    cont_prefix: Vec<Span<'static>>,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let first_w = spans_width(&first_prefix);
    let cont_w = spans_width(&cont_prefix);
    let first_budget = width.saturating_sub(first_w).max(1);
    let cont_budget = width.saturating_sub(cont_w).max(1);

    // Flatten to styled characters, splitting into hard-newline paragraphs.
    let mut paragraphs: Vec<Vec<(char, Style)>> = Vec::new();
    let mut cur: Vec<(char, Style)> = Vec::new();
    for span in spans {
        let style = span.style;
        for ch in span.content.chars() {
            if ch == '\n' {
                paragraphs.push(std::mem::take(&mut cur));
            } else {
                cur.push((ch, style));
            }
        }
    }
    paragraphs.push(cur);

    let mut out: Vec<Line<'static>> = Vec::new();
    let mut first_line_overall = true;
    for para in paragraphs {
        let mut wrapped = wrap_styled_chars(para, first_budget, cont_budget);
        if wrapped.is_empty() {
            wrapped.push(Vec::new());
        }
        for (i, chars) in wrapped.into_iter().enumerate() {
            let prefix = if first_line_overall && i == 0 {
                first_prefix.clone()
            } else {
                cont_prefix.clone()
            };
            first_line_overall = false;
            let mut line_spans = prefix;
            line_spans.extend(chars_to_spans(chars));
            out.push(Line::from(line_spans));
        }
    }
    out
}

/// Wrap one paragraph of styled characters. First visual line uses
/// `first_budget`, continuation lines use `cont_budget`.
fn wrap_styled_chars(
    chars: Vec<(char, Style)>,
    first_budget: usize,
    cont_budget: usize,
) -> Vec<Vec<(char, Style)>> {
    let mut lines: Vec<Vec<(char, Style)>> = Vec::new();
    let mut current: Vec<(char, Style)> = Vec::new();
    let mut cur_w = 0usize;

    let flush = |lines: &mut Vec<Vec<(char, Style)>>, current: &mut Vec<(char, Style)>| {
        while current
            .last()
            .map(|(c, _)| c.is_whitespace())
            .unwrap_or(false)
        {
            current.pop();
        }
        lines.push(std::mem::take(current));
    };

    for (ch, style) in chars {
        let budget = if lines.is_empty() {
            first_budget
        } else {
            cont_budget
        };
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cur_w + cw <= budget || current.is_empty() {
            // A single wide char wider than the budget still occupies a line.
            current.push((ch, style));
            cur_w += cw;
            continue;
        }
        // Need to wrap. Prefer breaking at the last whitespace in `current`.
        if ch.is_whitespace() {
            flush(&mut lines, &mut current);
            cur_w = 0;
            continue;
        }
        if let Some(space_idx) = current.iter().rposition(|(c, _)| c.is_whitespace()) {
            if space_idx > 0 {
                let tail: Vec<(char, Style)> = current.split_off(space_idx + 1);
                let _space = current.pop();
                flush(&mut lines, &mut current);
                current = tail;
                // A leading space on the new line is dropped.
                while current
                    .first()
                    .map(|(c, _)| c.is_whitespace())
                    .unwrap_or(false)
                {
                    current.remove(0);
                }
                cur_w = current
                    .iter()
                    .map(|(c, _)| UnicodeWidthChar::width(*c).unwrap_or(0))
                    .sum();
            } else {
                flush(&mut lines, &mut current);
                cur_w = 0;
            }
        } else {
            flush(&mut lines, &mut current);
            cur_w = 0;
        }
        let budget2 = if lines.is_empty() {
            first_budget
        } else {
            cont_budget
        };
        if cur_w + cw > budget2 && !current.is_empty() {
            flush(&mut lines, &mut current);
            cur_w = 0;
        }
        current.push((ch, style));
        cur_w += cw;
    }
    flush(&mut lines, &mut current);
    lines
}

pub fn chars_to_spans(chars: Vec<(char, Style)>) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut cur = String::new();
    let mut cur_style: Option<Style> = None;
    for (ch, style) in chars {
        if cur_style != Some(style) {
            if let Some(s) = cur_style
                && !cur.is_empty()
            {
                out.push(Span::styled(std::mem::take(&mut cur), s));
            }
            cur_style = Some(style);
        }
        cur.push(ch);
    }
    if let Some(s) = cur_style
        && !cur.is_empty()
    {
        out.push(Span::styled(cur, s));
    }
    out
}

pub fn format_duration(ms: u64) -> String {
    let secs = ms as f64 / 1000.0;
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let m = (secs / 60.0).floor() as u64;
        let s = (secs % 60.0).floor() as u64;
        format!("{m}m{s:02}s")
    }
}

pub fn format_tokens(n: u64) -> String {
    if n < 1_000 {
        format!("{n}")
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

/// Compact token count shared with mote/jig status lines:
/// one decimal below 10k, integer k below 1M, one decimal M above.
pub fn format_tokens_compact(n: u64) -> String {
    if n < 1_000 {
        format!("{n}")
    } else if n < 10_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else if n < 1_000_000 {
        format!("{}k", n / 1_000)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

pub fn relative_time(ts_ms: i64, now_ms: i64) -> String {
    let diff = (now_ms - ts_ms).max(0) / 1000;
    if diff < 60 {
        "just now".into()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86400)
    }
}

pub fn progress_bar(percent: u8, width: usize) -> String {
    let p = percent.min(100) as usize;
    let filled = (p * width + 50) / 100;
    let mut s = String::new();
    for i in 0..width {
        s.push(if i < filled { '█' } else { '░' });
    }
    s
}

pub fn add_modifier(style: Style, m: Modifier) -> Style {
    style.add_modifier(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    #[test]
    fn strips_csi_osc_and_controls() {
        let raw = "ok\x1b[2Jcleared\x1b]0;title\x07 after\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\\x07\r\ntab\there";
        let clean = sanitize_text(raw);
        assert!(!clean.contains('\u{1b}'));
        assert!(!clean.contains('\u{07}'));
        assert!(clean.contains("okcleared afterlink"));
        assert!(clean.contains("tab  here"));
        assert_eq!(clean.matches('\n').count(), 1);
    }

    #[test]
    fn wraps_styled_spans_at_words_and_preserves_style() {
        let spans = vec![
            Span::styled("hello ", Style::new().fg(Color::Red)),
            Span::styled(
                "world foo bar",
                Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD),
            ),
        ];
        let lines = wrap_spans(spans, 11, vec![Span::raw("> ")], vec![Span::raw("  ")]);
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .collect();
        assert_eq!(rendered[0], "> hello");
        assert!(rendered[1].starts_with("  world"), "{rendered:?}");
        assert!(lines.iter().all(|l| {
            text_width(
                &l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>(),
            ) <= 11
        }));
    }

    #[test]
    fn wide_chars_are_not_split_and_widths_count_correctly() {
        let lines = wrap_plain("你好世界你好", 5);
        for l in &lines {
            assert!(text_width(l) <= 5, "{l:?}");
        }
        assert_eq!(
            lines.iter().map(|l| l.as_str()).collect::<String>(),
            "你好世界你好"
        );
        assert_eq!(truncate_width("你好世界", 5), "你好…");
    }

    #[test]
    fn formatters() {
        assert_eq!(format_tokens(1500), "1.5k");
        assert_eq!(format_tokens_compact(999), "999");
        assert_eq!(format_tokens_compact(3_400), "3.4k");
        assert_eq!(format_tokens_compact(12_000), "12k");
        assert_eq!(format_tokens_compact(1_200_000), "1.2M");
        assert_eq!(format_duration(1234), "1.2s");
        assert_eq!(format_duration(65_000), "1m05s");
        assert_eq!(progress_bar(50, 4), "██░░");
    }
}
