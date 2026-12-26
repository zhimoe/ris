//! Ratatui rendering: header, transcript (cached per-item lines), sidebar,
//! input dock, toasts and overlays.

use crate::app::*;
use crate::command::{COMMANDS, SlashCommand};
use crate::editor::layout_editor_with_cursor;
use crate::markdown::render_markdown;
use crate::text::*;
use crate::theme::Theme;
use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ris_wire::*;
use std::collections::{HashMap, HashSet};

// 8-dot Braille spinner with a single blank dot rotating clockwise around the
// perimeter (dots 1→4→5→6→8→7→3→2). Keep this exact order; 6-dot spinners
// (⠋..⠏) leave row 4 empty and visually float above ASCII x-height.
const SPINNER: [&str; 8] = ["⣾", "⣷", "⣯", "⣟", "⡿", "⢿", "⣻", "⣽"];
const SIDEBAR_WIDTH: u16 = 30;
const TURN_COLLAPSE_MIN_LINES: usize = 8;

pub fn spinner_char(tick: usize) -> &'static str {
    SPINNER[(tick / 2) % SPINNER.len()]
}

#[derive(Default)]
pub struct RenderCache {
    items: HashMap<ItemId, CachedItem>,
}

struct CachedItem {
    rev: u64,
    width: u16,
    flags: u8,
    lines: Vec<Line<'static>>,
}

impl RenderCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    fn item_lines(&mut self, app: &App, item: &Item, width: u16) -> Vec<Line<'static>> {
        let rev = app.item_rev(&item.id);
        let spin = if item.status == ItemStatus::Running {
            ((app.spinner_tick / 2) % SPINNER.len()) as u8
        } else {
            0
        };
        let item_expanded = app.expanded_items.contains(&item.id);
        let flags = (app.verbose_tools as u8)
            | ((app.show_thinking as u8) << 1)
            | ((item_expanded as u8) << 2)
            | (spin << 3);
        if let Some(c) = self.items.get(&item.id)
            && c.rev == rev
            && c.width == width
            && c.flags == flags
        {
            return c.lines.clone();
        }
        let lines = render_item(app, item, width as usize);
        self.items.insert(
            item.id.clone(),
            CachedItem {
                rev,
                width,
                flags,
                lines: lines.clone(),
            },
        );
        lines
    }

    fn push_segment(
        &mut self,
        app: &App,
        range: std::ops::Range<usize>,
        width: u16,
        owner: (Option<usize>, usize),
        prefix: Option<Span<'static>>,
        out: &mut FlatTranscript,
    ) {
        let items = &app.session.items;
        let (start_idx, end_idx) = (range.start, range.end);
        let (cur_user, cur_user_start) = owner;
        let mut i = start_idx;
        let inner_w = if prefix.is_some() {
            width.saturating_sub(2).max(8)
        } else {
            width
        };
        let emit_line =
            |out: &mut FlatTranscript, mut line: Line<'static>, target: Option<ClickTarget>| {
                if let Some(pref) = &prefix {
                    let mut spans = Vec::with_capacity(line.spans.len() + 1);
                    spans.push(pref.clone());
                    spans.extend(line.spans);
                    line = Line::from(spans);
                }
                out.push_line(line, cur_user, cur_user_start, target);
            };
        while i < end_idx {
            let need_blank = i > start_idx
                && !out.lines.is_empty()
                && !(is_compact_step(items, i - 1) && is_compact_step(items, i));
            if need_blank && prefix.is_none() {
                out.push_line(Line::default(), cur_user, cur_user_start, None);
            }

            if !app.verbose_tools
                && let Some(cat) = tool_category_of(&items[i])
            {
                if cat == ToolCat::SilentMeta {
                    i += 1;
                    continue;
                }
                if cat.is_groupable() {
                    let start = i;
                    i += 1;
                    while i < end_idx {
                        match tool_category_of(&items[i]) {
                            Some(c) if c == cat || c == ToolCat::SilentMeta => i += 1,
                            _ => break,
                        }
                    }
                    let mut end = i;
                    while end > start + 1
                        && tool_category_of(&items[end - 1]) == Some(ToolCat::SilentMeta)
                    {
                        end -= 1;
                    }
                    let run = &items[start..end];
                    let group_id = run[0].id.clone();
                    let group_expanded = app.expanded_items.contains(&group_id);
                    let lines = if cat == ToolCat::Agent {
                        render_agent_group(app, run, group_expanded, inner_w as usize)
                    } else {
                        render_tool_group(app, run, cat, group_expanded, inner_w as usize)
                    };
                    let mut iter = lines.into_iter();
                    if let Some(first) = iter.next() {
                        emit_line(out, first, Some(ClickTarget::Group(group_id)));
                    }
                    for line in iter {
                        emit_line(out, line, None);
                    }
                    continue;
                }
                let item = &items[i];
                let clickable = matches!(item.kind, ItemKind::ToolCall { .. });
                let lines = self.item_lines(app, item, inner_w);
                let mut iter = lines.into_iter();
                if let Some(first) = iter.next() {
                    let tgt = clickable.then(|| ClickTarget::Item(item.id.clone()));
                    emit_line(out, first, tgt);
                }
                for line in iter {
                    emit_line(out, line, None);
                }
                i += 1;
                continue;
            }

            let item = &items[i];
            let clickable = matches!(
                item.kind,
                ItemKind::Reasoning { .. } | ItemKind::ToolCall { .. }
            );
            let lines = self.item_lines(app, item, inner_w);
            let mut iter = lines.into_iter();
            if let Some(first) = iter.next() {
                let tgt = clickable.then(|| ClickTarget::Item(item.id.clone()));
                emit_line(out, first, tgt);
            }
            for line in iter {
                emit_line(out, line, None);
            }
            i += 1;
        }
    }

    fn flat_transcript(&mut self, app: &App, width: u16) -> FlatTranscript {
        let mut out = FlatTranscript::default();
        let items = &app.session.items;
        if items.is_empty() {
            return out;
        }

        // Render any leading items before the first user message flat.
        let mut i = 0usize;
        while i < items.len() && !matches!(items[i].kind, ItemKind::UserMessage { .. }) {
            i += 1;
        }
        if i > 0 {
            self.push_segment(app, 0..i, width, (None, 0), None, &mut out);
        }

        while i < items.len() {
            let user_idx = i;
            let mut turn_end = user_idx + 1;
            while turn_end < items.len()
                && !matches!(items[turn_end].kind, ItemKind::UserMessage { .. })
            {
                turn_end += 1;
            }
            if !out.lines.is_empty() {
                out.push_line(Line::default(), Some(user_idx), out.lines.len(), None);
            }
            let user_start = out.lines.len();
            for line in self.item_lines(app, &items[user_idx], width) {
                out.push_line(line, Some(user_idx), user_start, None);
            }

            if !app.verbose_tools
                && let Some(final_agent) =
                    turn_rollup_range(items, user_idx, turn_end, width as usize)
            {
                if !out.lines.is_empty() {
                    out.push_line(Line::default(), Some(user_idx), user_start, None);
                }
                let turn_id = items[user_idx].id.clone();
                let expanded = app.expanded_turns.contains(&turn_id);
                let header = render_turn_summary_header(
                    &items[user_idx + 1..final_agent],
                    expanded,
                    width as usize,
                );
                out.push_line(
                    header,
                    Some(user_idx),
                    user_start,
                    Some(ClickTarget::Turn(turn_id)),
                );
                if expanded {
                    self.push_segment(
                        app,
                        (user_idx + 1)..final_agent,
                        width,
                        (Some(user_idx), user_start),
                        Some(Span::styled("│ ", Theme::faint())),
                        &mut out,
                    );
                }
                out.push_line(Line::default(), Some(user_idx), user_start, None);
                self.push_segment(
                    app,
                    final_agent..turn_end,
                    width,
                    (Some(user_idx), user_start),
                    None,
                    &mut out,
                );
            } else if user_idx + 1 < turn_end {
                out.push_line(Line::default(), Some(user_idx), user_start, None);
                self.push_segment(
                    app,
                    (user_idx + 1)..turn_end,
                    width,
                    (Some(user_idx), user_start),
                    None,
                    &mut out,
                );
            }

            i = turn_end;
        }
        out
    }
}

#[derive(Default)]
struct FlatTranscript {
    lines: Vec<Line<'static>>,
    owner_user: Vec<Option<usize>>,
    owner_start_line: Vec<usize>,
    click_targets: Vec<Option<ClickTarget>>,
}

impl FlatTranscript {
    fn push_line(
        &mut self,
        line: Line<'static>,
        owner: Option<usize>,
        start_line: usize,
        click_target: Option<ClickTarget>,
    ) {
        self.lines.push(line);
        self.owner_user.push(owner);
        self.owner_start_line.push(start_line);
        self.click_targets.push(click_target);
    }
}

fn collapsed_segment_line_count(items: &[Item], start_idx: usize, end_idx: usize) -> usize {
    let mut lines = 0usize;
    let mut i = start_idx;
    while i < end_idx {
        match &items[i].kind {
            ItemKind::Reasoning { .. } => {
                lines += 1;
                i += 1;
            }
            ItemKind::AgentMessage { text } => {
                lines += text.lines().count().max(1);
                i += 1;
            }
            ItemKind::ToolCall { .. } => {
                let Some(cat) = tool_category_of(&items[i]) else {
                    i += 1;
                    continue;
                };
                if cat == ToolCat::SilentMeta {
                    i += 1;
                    continue;
                }
                if cat.is_groupable() {
                    let start = i;
                    i += 1;
                    while i < end_idx {
                        match tool_category_of(&items[i]) {
                            Some(c) if c == cat || c == ToolCat::SilentMeta => i += 1,
                            _ => break,
                        }
                    }
                    let mut visible = 0usize;
                    let mut errors = 0usize;
                    for item in &items[start..i] {
                        if tool_category_of(item) == Some(ToolCat::SilentMeta) {
                            continue;
                        }
                        visible += 1;
                        if matches!(item.status, ItemStatus::Failed | ItemStatus::Denied)
                            || matches!(&item.kind, ItemKind::ToolCall { is_error: true, .. })
                        {
                            errors += 1;
                        }
                    }
                    if visible > 0 {
                        lines += 1;
                        if cat == ToolCat::Agent && visible >= 2 {
                            lines += visible + errors;
                        } else {
                            lines += errors;
                        }
                    }
                } else {
                    lines += 1;
                    if matches!(items[i].status, ItemStatus::Failed | ItemStatus::Denied)
                        || matches!(&items[i].kind, ItemKind::ToolCall { is_error: true, .. })
                    {
                        lines += 1;
                    }
                    i += 1;
                }
            }
            _ => {
                lines += 1;
                i += 1;
            }
        }
    }
    lines
}

fn turn_rollup_range(
    items: &[Item],
    user_idx: usize,
    turn_end: usize,
    _width: usize,
) -> Option<usize> {
    let proc_start = user_idx + 1;
    if proc_start >= turn_end {
        return None;
    }
    let mut final_agent: Option<usize> = None;
    for k in (proc_start..turn_end).rev() {
        match &items[k].kind {
            ItemKind::Error { .. } if final_agent.is_none() => return None,
            ItemKind::AgentMessage { .. } if final_agent.is_none() => final_agent = Some(k),
            ItemKind::ToolCall { .. } | ItemKind::Reasoning { .. } if final_agent.is_none() => {
                return None;
            }
            _ => {}
        }
    }
    let final_idx = final_agent?;
    if final_idx <= proc_start {
        return None;
    }
    if items[proc_start..turn_end]
        .iter()
        .any(|it| matches!(it.status, ItemStatus::Running | ItemStatus::Pending))
    {
        return None;
    }
    if collapsed_segment_line_count(items, proc_start, final_idx) < TURN_COLLAPSE_MIN_LINES {
        return None;
    }
    Some(final_idx)
}

fn render_turn_summary_header(proc_items: &[Item], expanded: bool, width: usize) -> Line<'static> {
    let mut reads = 0usize;
    let mut searches = 0usize;
    let mut listings = 0usize;
    let mut edits = 0usize;
    let mut commands = 0usize;
    let mut web = 0usize;
    let mut mcp = 0usize;
    let mut agents = 0usize;
    let mut other = 0usize;
    let mut failed = 0usize;
    let mut denied = 0usize;
    let mut tool_refs: Vec<&Item> = Vec::new();

    for item in proc_items {
        let ItemKind::ToolCall { name, is_error, .. } = &item.kind else {
            continue;
        };
        let Some(cat) = tool_category_of(item) else {
            continue;
        };
        if cat == ToolCat::SilentMeta {
            continue;
        }
        tool_refs.push(item);
        if item.status == ItemStatus::Denied {
            denied += 1;
        } else if *is_error || item.status == ItemStatus::Failed {
            failed += 1;
        }
        match cat {
            ToolCat::Explore => match name.as_str() {
                "grep" => searches += 1,
                "glob" | "ls" => listings += 1,
                _ => reads += 1,
            },
            ToolCat::Edit => edits += 1,
            ToolCat::Command => commands += 1,
            ToolCat::Web => web += 1,
            ToolCat::Mcp => mcp += 1,
            ToolCat::Agent => agents += 1,
            ToolCat::Standalone => other += 1,
            ToolCat::SilentMeta => {}
        }
    }

    let mut parts: Vec<String> = Vec::new();
    let mut add = |n: usize, one: &str, many: &str| {
        if n == 1 {
            parts.push(one.to_string());
        } else if n > 1 {
            parts.push(many.replace("{}", &n.to_string()));
        }
    };
    add(
        searches,
        "searched for 1 pattern",
        "searched for {} patterns",
    );
    add(reads, "read 1 file", "read {} files");
    add(listings, "listed 1 directory", "listed {} directories");
    add(edits, "edited 1 file", "edited {} files");
    add(commands, "ran 1 command", "ran {} commands");
    add(web, "checked 1 web source", "checked {} web sources");
    add(mcp, "queried 1 MCP tool", "queried {} MCP tools");
    add(agents, "ran 1 subagent", "ran {} subagents");
    add(other, "ran 1 other tool", "ran {} other tools");

    let dur_ms = group_wall_duration_ms(&tool_refs);
    let label = if dur_ms > 0 {
        format!("Worked for {}", format_duration(dur_ms))
    } else {
        "Worked".to_string()
    };
    let (icon, title_style, hint) = if expanded {
        (
            "✦",
            Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD),
            "click to collapse",
        )
    } else {
        ("✧", Theme::muted(), "click / Ctrl+O")
    };

    let mut spans = vec![Span::styled(format!("{icon} {label}"), title_style)];
    if !parts.is_empty() {
        spans.push(Span::styled(
            format!(" · {}", parts.join(", ")),
            Theme::muted(),
        ));
    }
    if failed > 0 {
        spans.push(Span::styled(
            format!(" · {failed} failed"),
            Style::new().fg(Theme::RED),
        ));
    } else if denied > 0 {
        spans.push(Span::styled(
            format!(" · {denied} denied"),
            Style::new().fg(Theme::AMBER),
        ));
    }
    let left_w = spans_width(&spans);
    let hint_w = text_width(hint);
    if left_w + hint_w + 3 <= width {
        spans.push(Span::raw(" ".repeat(width - left_w - hint_w)));
        spans.push(Span::styled(hint, Theme::faint()));
    }
    Line::from(truncate_spans(spans, width))
}

fn is_compact_step(items: &[Item], index: usize) -> bool {
    match &items[index].kind {
        ItemKind::ToolCall { .. } | ItemKind::Reasoning { .. } => true,
        // Interim assistant narration belongs to the same compact process
        // block; only the final answer gets a blank line above it.
        ItemKind::AgentMessage { .. } => !is_final_output(items, index),
        _ => false,
    }
}

fn is_final_output(items: &[Item], index: usize) -> bool {
    if !matches!(items[index].kind, ItemKind::AgentMessage { .. }) {
        return false;
    }
    !items[index + 1..]
        .iter()
        .take_while(|item| !matches!(item.kind, ItemKind::UserMessage { .. }))
        .any(|item| {
            matches!(
                item.kind,
                ItemKind::ToolCall { .. } | ItemKind::Reasoning { .. }
            )
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolCat {
    Explore,
    Edit,
    Command,
    Web,
    Mcp,
    Agent,
    Standalone,
    SilentMeta,
}

impl ToolCat {
    fn is_groupable(self) -> bool {
        matches!(
            self,
            ToolCat::Explore
                | ToolCat::Edit
                | ToolCat::Command
                | ToolCat::Web
                | ToolCat::Mcp
                | ToolCat::Agent
        )
    }
}

fn tool_kind_for(presentation: Option<&ToolPresentation>, name: &str) -> ToolKind {
    presentation.map(|p| p.kind).unwrap_or_else(|| match name {
        "read" | "ls" => ToolKind::Read,
        "write" | "edit" => ToolKind::Edit,
        "glob" | "grep" | "web_search" => ToolKind::Search,
        "shell" | "shell_output" | "shell_kill" => ToolKind::Exec,
        "web_fetch" => ToolKind::Fetch,
        "task" => ToolKind::Task,
        "use_skill" => ToolKind::Skill,
        "update_plan" => ToolKind::Plan,
        "mcp_search_tools" | "mcp_list_resources" | "mcp_read_resource" | "mcp_list_prompts"
        | "mcp_get_prompt" => ToolKind::Mcp,
        n if n.starts_with("mcp__") => ToolKind::Mcp,
        _ => ToolKind::Other,
    })
}

fn tool_category_of(item: &Item) -> Option<ToolCat> {
    let ItemKind::ToolCall {
        name, presentation, ..
    } = &item.kind
    else {
        return None;
    };
    let n = name.as_str();
    // Exact disambiguation for meta tools and web_search (which shares ToolKind::Search).
    if matches!(n, "update_plan" | "mcp_search_tools") {
        return Some(ToolCat::SilentMeta);
    }
    if matches!(n, "web_fetch" | "web_search") {
        return Some(ToolCat::Web);
    }
    let cat = match tool_kind_for(presentation.as_ref(), n) {
        ToolKind::Read | ToolKind::Search => ToolCat::Explore,
        ToolKind::Edit => ToolCat::Edit,
        ToolKind::Exec => ToolCat::Command,
        ToolKind::Fetch => ToolCat::Web,
        ToolKind::Mcp => ToolCat::Mcp,
        ToolKind::Task => ToolCat::Agent,
        ToolKind::Plan => ToolCat::SilentMeta,
        ToolKind::Skill | ToolKind::Other => ToolCat::Standalone,
    };
    Some(cat)
}

fn counted(n: usize, singular: &str, plural: &str) -> String {
    if n == 1 {
        format!("1 {singular}")
    } else {
        format!("{n} {plural}")
    }
}

fn short_path_label(raw: &str) -> String {
    let cleaned = raw.split(" → ").next().unwrap_or(raw).trim();
    std::path::Path::new(cleaned)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(cleaned)
        .to_string()
}

fn shorten_web_url(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let without_scheme = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let without_query = without_scheme
        .split(['?', '#'])
        .next()
        .unwrap_or(without_scheme);
    let mut parts = without_query.split('/').filter(|p| !p.is_empty());
    let Some(host) = parts.next() else {
        return one_line(s, 40);
    };
    let path_parts: Vec<&str> = parts.collect();
    if path_parts.is_empty() {
        return one_line(host, 40);
    }
    let tail = path_parts.last().copied().unwrap_or_default();
    let label = if path_parts.len() > 1 {
        format!("{host}/…/{tail}")
    } else {
        format!("{host}/{tail}")
    };
    one_line(&label, 40)
}

fn mcp_server_and_tool(name: &str) -> (String, String) {
    if let Some(rest) = name.strip_prefix("mcp__") {
        if let Some((srv, tool)) = rest.split_once("__")
            && !srv.is_empty()
        {
            return (srv.to_string(), tool.to_string());
        }
        return ("MCP".to_string(), rest.to_string());
    }
    if let Some(rest) = name.strip_prefix("mcp_") {
        return ("MCP".to_string(), rest.to_string());
    }
    ("MCP".to_string(), name.to_string())
}

fn group_wall_duration_ms(items: &[&Item]) -> u64 {
    let mut min_start: Option<i64> = None;
    let mut max_end: Option<i64> = None;
    let mut all_stamped = !items.is_empty();
    for item in items {
        if item.created_at <= 0 {
            all_stamped = false;
            break;
        }
        let Some(done) = item.completed_at else {
            all_stamped = false;
            break;
        };
        if done < item.created_at {
            all_stamped = false;
            break;
        }
        min_start = Some(min_start.map_or(item.created_at, |m| m.min(item.created_at)));
        max_end = Some(max_end.map_or(done, |m| m.max(done)));
    }
    if all_stamped
        && let (Some(s), Some(e)) = (min_start, max_end)
        && e > s
    {
        return (e - s) as u64;
    }
    // Fallback when timestamps are equal (e.g. instant fixtures) or missing:
    // if multiple items share the same turn_id, use max duration as parallel wall estimate;
    // otherwise sum individual durations.
    let same_turn = items.len() >= 2
        && items[0].turn_id.is_some()
        && items.iter().all(|it| it.turn_id == items[0].turn_id);
    if same_turn {
        items
            .iter()
            .filter_map(|it| match &it.kind {
                ItemKind::ToolCall { duration_ms, .. } => *duration_ms,
                _ => None,
            })
            .max()
            .unwrap_or(0)
    } else {
        items
            .iter()
            .filter_map(|it| match &it.kind {
                ItemKind::ToolCall { duration_ms, .. } => *duration_ms,
                _ => None,
            })
            .fold(0u64, |acc, d| acc.saturating_add(d))
    }
}

fn format_preview_list(previews: &[String], total_targets: usize) -> Option<String> {
    if previews.is_empty() {
        return None;
    }
    let mut s = previews.join(", ");
    if total_targets > previews.len() {
        s.push_str(&format!(" +{}", total_targets - previews.len()));
    }
    Some(format!("({s})"))
}

fn render_agent_group(
    app: &App,
    items: &[Item],
    expanded: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let visible: Vec<&Item> = items
        .iter()
        .filter(|it| tool_category_of(it) != Some(ToolCat::SilentMeta))
        .collect();
    if visible.is_empty() {
        return Vec::new();
    }
    let mut any_running = false;
    let mut done_count = 0usize;
    let mut failed_count = 0usize;
    let mut denied_count = 0usize;
    for item in &visible {
        if matches!(item.status, ItemStatus::Running | ItemStatus::Pending) {
            any_running = true;
        } else {
            done_count += 1;
        }
        if item.status == ItemStatus::Denied {
            denied_count += 1;
        } else if item.status == ItemStatus::Failed
            || matches!(&item.kind, ItemKind::ToolCall { is_error: true, .. })
        {
            failed_count += 1;
        }
    }

    let task_desc = |item: &Item| -> String {
        let ItemKind::ToolCall {
            name,
            arguments,
            presentation,
            ..
        } = &item.kind
        else {
            return String::new();
        };
        if let Some(d) = arguments
            .get("description")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            return one_line(d, 56);
        }
        if let Some(p) = presentation
            && !p.title.trim().is_empty()
        {
            return one_line(p.title.strip_prefix("Subagent: ").unwrap_or(&p.title), 56);
        }
        name.clone()
    };

    // Single subagent card (single leading status glyph, no stacked icons).
    if visible.len() == 1 {
        let item = visible[0];
        let (glyph, gstyle) = status_glyph(app, item);
        let desc = task_desc(item);
        let title_style = if expanded {
            Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(Theme::TEXT).add_modifier(Modifier::BOLD)
        };
        let mut spans = vec![
            Span::styled(format!("{glyph} "), gstyle),
            Span::styled("Subagent", title_style),
        ];
        if !desc.is_empty() {
            spans.push(Span::styled(format!(" · {desc}"), Theme::muted()));
        }
        if let ItemKind::ToolCall { duration_ms, .. } = &item.kind {
            if let Some(d) = duration_ms {
                spans.push(Span::styled(
                    format!(" · {}", format_duration(*d)),
                    Theme::faint(),
                ));
            } else if matches!(item.status, ItemStatus::Running | ItemStatus::Pending) {
                let elapsed = (app.now_ms() - item.created_at).max(0) as u64;
                if elapsed >= 1000 {
                    spans.push(Span::styled(
                        format!(" · {}", format_duration(elapsed)),
                        Theme::faint(),
                    ));
                }
            }
        }
        let hint = if expanded {
            "click to collapse"
        } else {
            "Ctrl+O to expand"
        };
        let left_w = spans_width(&spans);
        let hint_w = text_width(hint);
        if !any_running && left_w + hint_w + 3 <= width {
            spans.push(Span::raw(" ".repeat(width - left_w - hint_w)));
            spans.push(Span::styled(hint, Theme::faint()));
        }
        let mut out = vec![Line::from(truncate_spans(spans, width))];
        if expanded {
            out.extend(render_expanded_group_items(app, &visible, width));
            return out;
        }
        if let ItemKind::ToolCall {
            progress,
            output,
            is_error,
            ..
        } = &item.kind
        {
            if matches!(item.status, ItemStatus::Running | ItemStatus::Pending) {
                if let Some(p) = progress.as_deref().filter(|p| !p.trim().is_empty()) {
                    out.push(Line::from(vec![
                        Span::styled("  ⎿ ", Theme::faint()),
                        Span::styled(one_line(p, width.saturating_sub(6)), Theme::muted()),
                    ]));
                }
            } else if (*is_error
                || item.status == ItemStatus::Failed
                || item.status == ItemStatus::Denied)
                && let Some(first) = output
                    .as_deref()
                    .and_then(|o| o.lines().find(|l| !l.trim().is_empty()))
            {
                let color = if item.status == ItemStatus::Denied {
                    Theme::AMBER
                } else {
                    Theme::RED
                };
                out.push(Line::from(vec![
                    Span::styled("  ⎿ ", Theme::faint()),
                    Span::styled(
                        one_line(first, width.saturating_sub(6)),
                        Style::new().fg(color),
                    ),
                ]));
            }
        }
        return out;
    }

    // Parallel / consecutive subagents rendered as a unified tree.
    let mut header_spans: Vec<Span<'static>> = Vec::new();
    let title_style = if expanded {
        Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(Theme::TEXT).add_modifier(Modifier::BOLD)
    };
    if any_running {
        header_spans.push(Span::styled(
            format!("{} ", spinner_char(app.spinner_tick)),
            Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD),
        ));
        let mut label = format!(
            "Running {}",
            counted(visible.len(), "subagent", "subagents")
        );
        if done_count > 0 {
            label.push_str(&format!(" ({done_count}/{} done)", visible.len()));
        } else {
            label.push('…');
        }
        header_spans.push(Span::styled(label, title_style));
    } else {
        let (glyph, gstyle) = if failed_count > 0 {
            ("✗", Style::new().fg(Theme::RED))
        } else if denied_count > 0 {
            ("⊘", Style::new().fg(Theme::AMBER))
        } else {
            ("✓", Style::new().fg(Theme::GREEN))
        };
        header_spans.push(Span::styled(format!("{glyph} "), gstyle));
        header_spans.push(Span::styled(
            format!(
                "{} finished",
                counted(visible.len(), "subagent", "subagents")
            ),
            title_style,
        ));
        if failed_count > 0 {
            header_spans.push(Span::styled(
                format!(" · {failed_count} failed"),
                Style::new().fg(Theme::RED),
            ));
        } else if denied_count > 0 {
            header_spans.push(Span::styled(
                format!(" · {denied_count} denied"),
                Style::new().fg(Theme::AMBER),
            ));
        }
        let dur = group_wall_duration_ms(&visible);
        if dur > 0 {
            header_spans.push(Span::styled(
                format!(" · {}", format_duration(dur)),
                Theme::faint(),
            ));
        }
    }
    let hint = if expanded {
        "click to collapse"
    } else {
        "Ctrl+O to expand"
    };
    let left_w = spans_width(&header_spans);
    let hint_w = text_width(hint);
    if !any_running && left_w + hint_w + 3 <= width {
        header_spans.push(Span::raw(" ".repeat(width - left_w - hint_w)));
        header_spans.push(Span::styled(hint, Theme::faint()));
    }
    let mut out = vec![Line::from(truncate_spans(header_spans, width))];
    if expanded {
        out.extend(render_expanded_group_items(app, &visible, width));
        return out;
    }

    for (idx, item) in visible.iter().enumerate() {
        let is_last = idx + 1 == visible.len();
        let branch = if is_last { "  └─ " } else { "  ├─ " };
        let cont = if is_last { "     ⎿ " } else { "  │  ⎿ " };
        let (glyph, gstyle) = status_glyph(app, item);
        let desc = task_desc(item);
        let mut row = vec![
            Span::styled(branch, Theme::faint()),
            Span::styled(format!("{glyph} "), gstyle),
            Span::styled(
                one_line(&desc, width.saturating_sub(24).max(10)),
                Style::new().fg(Theme::TEXT_SOFT),
            ),
        ];
        if let ItemKind::ToolCall {
            duration_ms,
            progress,
            output,
            is_error,
            ..
        } = &item.kind
        {
            if let Some(d) = duration_ms {
                row.push(Span::styled(
                    format!(" · {}", format_duration(*d)),
                    Theme::faint(),
                ));
            }
            if item.status == ItemStatus::Completed && !*is_error {
                row.push(Span::styled(" · Done", Theme::faint()));
            }
            out.push(Line::from(truncate_spans(row, width)));
            if matches!(item.status, ItemStatus::Running | ItemStatus::Pending) {
                let status = progress
                    .as_deref()
                    .filter(|p| !p.trim().is_empty())
                    .unwrap_or("Running…");
                out.push(Line::from(vec![
                    Span::styled(cont, Theme::faint()),
                    Span::styled(one_line(status, width.saturating_sub(10)), Theme::muted()),
                ]));
            } else if (*is_error
                || item.status == ItemStatus::Failed
                || item.status == ItemStatus::Denied)
                && let Some(first) = output
                    .as_deref()
                    .and_then(|o| o.lines().find(|l| !l.trim().is_empty()))
            {
                let color = if item.status == ItemStatus::Denied {
                    Theme::AMBER
                } else {
                    Theme::RED
                };
                out.push(Line::from(vec![
                    Span::styled(cont, Theme::faint()),
                    Span::styled(
                        one_line(first, width.saturating_sub(10)),
                        Style::new().fg(color),
                    ),
                ]));
            }
        } else {
            out.push(Line::from(truncate_spans(row, width)));
        }
    }
    out
}

fn render_expanded_group_items(app: &App, items: &[&Item], width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let inner_w = width.saturating_sub(2).max(8);
    for item in items {
        let ItemKind::ToolCall {
            name,
            arguments,
            output,
            is_error,
            presentation,
            progress,
            duration_ms,
            ..
        } = &item.kind
        else {
            continue;
        };
        let rendered = render_tool_inner(
            app,
            item,
            name,
            arguments,
            output.as_deref(),
            *is_error,
            presentation.as_ref(),
            progress.as_deref(),
            *duration_ms,
            inner_w,
            true,
            false,
        );
        for line in rendered {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(line.spans);
            out.push(Line::from(truncate_spans(spans, width)));
        }
    }
    out
}

fn render_tool_group(
    app: &App,
    items: &[Item],
    cat: ToolCat,
    expanded: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let visible: Vec<&Item> = items
        .iter()
        .filter(|it| tool_category_of(it) != Some(ToolCat::SilentMeta))
        .collect();
    if visible.is_empty() {
        return Vec::new();
    }

    let mut any_running = false;
    let mut done_count = 0usize;
    let mut failed_count = 0usize;
    let mut denied_count = 0usize;
    let mut files: Vec<String> = Vec::new();
    let mut unknown_files = 0usize;
    let mut searches = 0usize;
    let mut listings = 0usize;
    let mut commands = 0usize;
    let mut fetches = 0usize;
    let mut web_searches = 0usize;
    let mut mcp_calls = 0usize;
    let mut mcp_servers: Vec<String> = Vec::new();
    let mut total_targets = 0usize;
    let mut previews: Vec<String> = Vec::new();
    let mut active_previews: Vec<String> = Vec::new();
    let mut running_progress: Option<String> = None;
    let mut slowest_cmd_ms = 0u64;
    let mut slowest_cmd_lines = 0usize;
    let mut error_lines: Vec<Line<'static>> = Vec::new();
    let mut live_tail: Vec<Line<'static>> = Vec::new();

    let mut add_preview = |s: String| {
        let s = one_line(&s, 40);
        if s.is_empty() || previews.len() >= 2 || previews.iter().any(|p| p == &s) {
            return;
        }
        previews.push(s);
    };
    let mut add_active = |s: String| {
        let s = one_line(&s, 40);
        if s.is_empty() || active_previews.len() >= 2 || active_previews.iter().any(|p| p == &s) {
            return;
        }
        active_previews.push(s);
    };

    for item in &visible {
        let ItemKind::ToolCall {
            name,
            arguments,
            output,
            is_error,
            presentation,
            progress,
            ..
        } = &item.kind
        else {
            continue;
        };

        let summary = presentation
            .as_ref()
            .and_then(|p| p.summary.clone())
            .or_else(|| derive_tool_summary(name, arguments))
            .unwrap_or_default();

        if matches!(item.status, ItemStatus::Running | ItemStatus::Pending) {
            any_running = true;
            let active_label = match name.as_str() {
                "web_fetch" => arguments
                    .get("url")
                    .and_then(|v| v.as_str())
                    .map(shorten_web_url)
                    .unwrap_or_else(|| shorten_web_url(&summary)),
                "web_search" => arguments
                    .get("query")
                    .and_then(|v| v.as_str())
                    .map(|q| format!("\"{}\"", one_line(q, 36)))
                    .unwrap_or_else(|| summary.clone()),
                _ => summary.clone(),
            };
            add_active(active_label);
            if running_progress.is_none() {
                running_progress = progress.clone().filter(|p| !p.trim().is_empty());
            }
            if cat == ToolCat::Command {
                let elapsed = (app.now_ms() - item.created_at).max(0) as u64;
                if elapsed > slowest_cmd_ms {
                    slowest_cmd_ms = elapsed;
                    slowest_cmd_lines = output.as_deref().map(|o| o.lines().count()).unwrap_or(0);
                }
                if let Some(out_txt) = output.as_deref().filter(|o| !o.trim().is_empty()) {
                    let clean = sanitize_text(out_txt);
                    let tail_lines: Vec<&str> = clean.lines().collect();
                    let start = tail_lines.len().saturating_sub(4);
                    let tail_w = width.saturating_sub(4).max(8);
                    for raw in &tail_lines[start..] {
                        live_tail.push(Line::from(vec![
                            Span::styled("  │ ", Theme::faint()),
                            Span::styled(one_line(raw, tail_w), Style::new().fg(Theme::TEXT_SOFT)),
                        ]));
                    }
                }
            }
        } else {
            done_count += 1;
        }

        if item.status == ItemStatus::Denied {
            denied_count += 1;
        } else if *is_error || item.status == ItemStatus::Failed {
            failed_count += 1;
        }

        match cat {
            ToolCat::Explore | ToolCat::Edit => match name.as_str() {
                "grep" => {
                    searches += 1;
                    total_targets += 1;
                    add_preview(summary.clone());
                }
                "glob" | "ls" => {
                    listings += 1;
                    total_targets += 1;
                    add_preview(summary.clone());
                }
                _ => {
                    let target = arguments
                        .get("path")
                        .and_then(|p| p.as_str())
                        .unwrap_or(summary.as_str())
                        .trim();
                    if target.is_empty() {
                        unknown_files += 1;
                        total_targets += 1;
                    } else if !files.iter().any(|f| f == target) {
                        files.push(target.to_string());
                        total_targets += 1;
                        add_preview(short_path_label(target));
                    }
                }
            },
            ToolCat::Command => {
                commands += 1;
                total_targets += 1;
                let cmd_prev = if !summary.is_empty() {
                    summary.clone()
                } else {
                    presentation
                        .as_ref()
                        .map(|p| p.title.clone())
                        .unwrap_or_else(|| name.clone())
                };
                add_preview(cmd_prev);
            }
            ToolCat::Web => {
                total_targets += 1;
                if name == "web_search" {
                    web_searches += 1;
                    let q = arguments
                        .get("query")
                        .and_then(|v| v.as_str())
                        .map(|q| format!("\"{}\"", one_line(q, 36)))
                        .unwrap_or_else(|| summary.clone());
                    add_preview(q);
                } else {
                    fetches += 1;
                    let host_label = arguments
                        .get("url")
                        .and_then(|v| v.as_str())
                        .map(shorten_web_url)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            presentation
                                .as_ref()
                                .and_then(|p| p.title.strip_prefix("Fetch "))
                                .map(|s| one_line(s, 40))
                        })
                        .unwrap_or_else(|| shorten_web_url(&summary));
                    add_preview(host_label);
                }
            }
            ToolCat::Mcp => {
                mcp_calls += 1;
                total_targets += 1;
                let (srv, short_tool) = mcp_server_and_tool(name);
                if !mcp_servers.iter().any(|s| s == &srv) {
                    mcp_servers.push(srv);
                }
                add_preview(short_tool);
            }
            _ => {}
        }

        if (*is_error || item.status == ItemStatus::Failed || item.status == ItemStatus::Denied)
            && let Some(first) = output
                .as_deref()
                .and_then(|o| o.lines().find(|l| !l.trim().is_empty()))
        {
            let glyph = if item.status == ItemStatus::Denied {
                "⊘"
            } else {
                "✗"
            };
            let color = if item.status == ItemStatus::Denied {
                Theme::AMBER
            } else {
                Theme::RED
            };
            let target = match name.as_str() {
                "web_fetch" => arguments
                    .get("url")
                    .and_then(|v| v.as_str())
                    .map(shorten_web_url)
                    .unwrap_or_default(),
                _ => one_line(&summary, 28),
            };
            let who = if target.is_empty() {
                name.clone()
            } else {
                format!("{name} ({target})")
            };
            let txt = one_line(first, width.saturating_sub(who.len() + 12).min(120));
            error_lines.push(Line::from(vec![
                Span::styled("  ⎿ ", Theme::faint()),
                Span::styled(format!("{glyph} {who}: "), Style::new().fg(color)),
                Span::styled(txt, Style::new().fg(color)),
            ]));
        }
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let total = visible.len();
    if any_running {
        spans.push(Span::styled(
            format!("{} ", spinner_char(app.spinner_tick)),
            Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD),
        ));
        let mut label = match cat {
            ToolCat::Explore => {
                if total >= 2 {
                    if searches == 0 && listings == 0 {
                        format!("Reading {}", counted(total, "file", "files"))
                    } else if files.is_empty() && unknown_files == 0 && listings == 0 {
                        format!("Searching {}", counted(total, "pattern", "patterns"))
                    } else {
                        format!("Exploring {}", counted(total, "item", "items"))
                    }
                } else if searches == 1 {
                    "Searching…".to_string()
                } else if listings == 1 {
                    "Listing…".to_string()
                } else if !files.is_empty() || unknown_files > 0 {
                    "Reading…".to_string()
                } else {
                    "Exploring…".to_string()
                }
            }
            ToolCat::Edit => {
                if total >= 2 {
                    format!("Editing {}", counted(total, "file", "files"))
                } else {
                    "Editing file…".to_string()
                }
            }
            ToolCat::Command => {
                if total >= 2 {
                    format!("Running {}", counted(total, "command", "commands"))
                } else {
                    "Running command…".to_string()
                }
            }
            ToolCat::Web => {
                if fetches > 0 && web_searches == 0 {
                    if fetches >= 2 {
                        format!("Fetching {}", counted(fetches, "page", "pages"))
                    } else {
                        "Fetching page…".to_string()
                    }
                } else if web_searches > 0 && fetches == 0 {
                    "Searching web…".to_string()
                } else {
                    "Browsing web…".to_string()
                }
            }
            ToolCat::Mcp => {
                let srv = mcp_servers.first().map(String::as_str).unwrap_or("MCP");
                format!("Querying {srv}…")
            }
            _ => "Running tool…".to_string(),
        };
        if total >= 2 && done_count > 0 {
            label.push_str(&format!(" ({done_count}/{total} done)"));
        } else if total >= 2 && !label.ends_with('…') {
            label.push('…');
        }
        spans.push(Span::styled(
            label,
            Style::new().fg(Theme::TEXT).add_modifier(Modifier::BOLD),
        ));
        let active_total = total.saturating_sub(done_count);
        if let Some(prev) = format_preview_list(&active_previews, active_total) {
            spans.push(Span::styled(format!(" {prev}"), Theme::muted()));
        }
        if cat == ToolCat::Command && slowest_cmd_ms >= 2000 {
            let hb = if slowest_cmd_lines > 0 {
                format!(
                    " ({} · {})",
                    format_duration(slowest_cmd_ms),
                    counted(slowest_cmd_lines, "line", "lines")
                )
            } else {
                format!(" ({})", format_duration(slowest_cmd_ms))
            };
            spans.push(Span::styled(hb, Theme::faint()));
        }
        if let Some(prog) = running_progress {
            spans.push(Span::styled(
                format!(" · {}", one_line(&prog, 48)),
                Style::new().fg(Theme::CYAN),
            ));
        }
    } else {
        let (glyph, gstyle) = if failed_count > 0 {
            ("✗", Style::new().fg(Theme::RED))
        } else if denied_count > 0 {
            ("⊘", Style::new().fg(Theme::AMBER))
        } else {
            ("✓", Style::new().fg(Theme::GREEN))
        };
        spans.push(Span::styled(format!("{glyph} "), gstyle));

        let mut parts: Vec<String> = Vec::new();
        let label = match cat {
            ToolCat::Explore => {
                let file_count = files.len() + unknown_files;
                if file_count > 0 {
                    parts.push(counted(file_count, "file", "files"));
                }
                if searches > 0 {
                    parts.push(counted(searches, "search", "searches"));
                }
                if listings > 0 {
                    parts.push(counted(listings, "listing", "listings"));
                }
                "Explored".to_string()
            }
            ToolCat::Edit => {
                let file_count = files.len() + unknown_files;
                if file_count > 0 {
                    parts.push(counted(file_count, "file", "files"));
                }
                "Edited".to_string()
            }
            ToolCat::Command => {
                if commands > 0 {
                    parts.push(counted(commands, "command", "commands"));
                }
                "Ran".to_string()
            }
            ToolCat::Web => {
                if fetches > 0 && web_searches == 0 {
                    parts.push(counted(fetches, "page", "pages"));
                    "Fetched".to_string()
                } else if web_searches > 0 && fetches == 0 {
                    if web_searches > 1 {
                        parts.push(counted(web_searches, "time", "times"));
                    }
                    "Searched web".to_string()
                } else {
                    if web_searches > 0 {
                        parts.push(counted(web_searches, "search", "searches"));
                    }
                    if fetches > 0 {
                        parts.push(counted(fetches, "page", "pages"));
                    }
                    "Browsed web".to_string()
                }
            }
            ToolCat::Mcp => {
                if mcp_servers.len() > 1 {
                    parts.push(format!("({})", counted(mcp_calls, "call", "calls")));
                } else if mcp_calls > 1 {
                    parts.push(counted(mcp_calls, "time", "times"));
                }
                format!("Queried {}", mcp_servers.join(", "))
            }
            _ => "Ran".to_string(),
        };

        let title_style = if expanded {
            Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(Theme::TEXT).add_modifier(Modifier::BOLD)
        };
        spans.push(Span::styled(label.clone(), title_style));
        if !parts.is_empty() {
            let sep = if cat == ToolCat::Web && label == "Browsed web" {
                " · "
            } else {
                " "
            };
            spans.push(Span::styled(
                format!("{sep}{}", parts.join(", ")),
                Style::new().fg(Theme::TEXT_SOFT),
            ));
        }
        if let Some(prev) = format_preview_list(&previews, total_targets) {
            spans.push(Span::styled(format!(" {prev}"), Theme::muted()));
        }
        if failed_count > 0 {
            spans.push(Span::styled(
                format!(" · {failed_count} failed"),
                Style::new().fg(Theme::RED),
            ));
        } else if denied_count > 0 {
            spans.push(Span::styled(
                format!(" · {denied_count} denied"),
                Style::new().fg(Theme::AMBER),
            ));
        }
        let total_ms = group_wall_duration_ms(&visible);
        if total_ms > 0 {
            spans.push(Span::styled(
                format!(" · {}", format_duration(total_ms)),
                Theme::faint(),
            ));
        }
    }

    // Right-align subtle expand/collapse hint when room allows.
    let hint = if expanded {
        "click to collapse"
    } else {
        "Ctrl+O to expand"
    };
    let left_w = spans_width(&spans);
    let hint_w = text_width(hint);
    if !any_running && left_w + hint_w + 3 <= width {
        spans.push(Span::raw(" ".repeat(width - left_w - hint_w)));
        spans.push(Span::styled(hint, Theme::faint()));
    }

    let mut out = vec![Line::from(truncate_spans(spans, width))];
    if expanded {
        out.extend(render_expanded_group_items(app, &visible, width));
        return out;
    }
    out.extend(live_tail);
    out.extend(error_lines);
    out
}

pub fn draw(frame: &mut Frame, app: &mut App, cache: &mut RenderCache) {
    let area = frame.area();
    // Full-canvas background.
    frame.render_widget(Block::default().style(Theme::canvas()), area);
    if area.width < 20 || area.height < 8 {
        let msg = Paragraph::new("Terminal too small").style(Theme::muted());
        frame.render_widget(msg, area);
        return;
    }

    let welcome = app.session.items.is_empty() && !app.running;
    let header_h = 0u16;

    // ---- Dock layout (measured bottom-up) ----
    let full_inner_w = area.width.saturating_sub(2);
    let show_sidebar = !welcome && app.sidebar && area.width >= 104 && area.height >= 18;
    let transcript_w = if show_sidebar {
        full_inner_w.saturating_sub(SIDEBAR_WIDTH + 1)
    } else {
        full_inner_w
    };
    let editor_text_w = transcript_w.saturating_sub(2).max(8) as usize; // border 2
    let (editor_lines, cursor_pos) =
        layout_editor_with_cursor(&app.input.text, app.input.cursor, editor_text_w);
    let editor_rows =
        (editor_lines.len().clamp(1, 10) as u16).min(area.height.saturating_sub(7).max(1));
    let input_block_h = editor_rows + 2;

    let activity_h: u16 = if app.running || !app.activity.is_empty() {
        1
    } else {
        0
    };
    let queue_h: u16 =
        if !app.session.queue.followups.is_empty() || !app.session.queue.steering.is_empty() {
            1
        } else {
            0
        };
    let todo_lines = todo_strip_lines(app, transcript_w as usize);

    let suggestions = if app.overlay.is_none() {
        app.slash_suggestions()
    } else {
        Vec::new()
    };
    // Reserve space for input, status and at least one transcript row.
    let spare = area.height.saturating_sub(header_h + input_block_h + 3);
    let sugg_h = (suggestions.len().min(6) as u16).min(spare);
    let activity_h = activity_h.min(spare - sugg_h);
    let queue_h = queue_h.min(spare - sugg_h - activity_h);
    let todo_h = (todo_lines.len() as u16).min(spare - sugg_h - activity_h - queue_h);
    let hint_h = 1u16;
    let status_h = 1u16;
    let dock_h = activity_h + queue_h + todo_h + sugg_h + input_block_h + hint_h + status_h;
    let body_h = area.height.saturating_sub(header_h + dock_h).max(1);
    let body_rect = Rect {
        x: 0,
        y: area.y + header_h,
        width: area.width,
        height: body_h,
    };
    let dock_y = body_rect.y + body_h;

    // ---- Transcript ----
    let transcript_rect = Rect {
        x: 1,
        y: body_rect.y,
        width: transcript_w,
        height: body_h,
    };
    render_transcript(frame, app, cache, transcript_rect);

    // ---- Sidebar ----
    if show_sidebar {
        let sx = area.width.saturating_sub(SIDEBAR_WIDTH + 1);
        let sidebar_rect = Rect {
            x: sx,
            y: body_rect.y,
            width: SIDEBAR_WIDTH,
            height: body_h,
        };
        render_sidebar(frame, app, sidebar_rect);
    }

    // ---- Dock (top to bottom) ----
    let mut y = dock_y;
    let dock_x = 1u16;
    if activity_h > 0 {
        render_activity(
            frame,
            app,
            Rect {
                x: dock_x,
                y,
                width: transcript_w,
                height: 1,
            },
        );
        y += 1;
    }
    if queue_h > 0 {
        render_queue_strip(
            frame,
            app,
            Rect {
                x: dock_x,
                y,
                width: transcript_w,
                height: 1,
            },
        );
        y += 1;
    }
    if todo_h > 0 {
        let rect = Rect {
            x: dock_x,
            y,
            width: transcript_w,
            height: todo_h,
        };
        frame.render_widget(
            Paragraph::new(Text::from(todo_lines)).style(Theme::base()),
            rect,
        );
        y += todo_h;
    }
    if sugg_h > 0 {
        render_slash_popup(
            frame,
            app,
            &suggestions,
            Rect {
                x: dock_x,
                y,
                width: transcript_w,
                height: sugg_h,
            },
        );
        y += sugg_h;
    }
    let input_rect = Rect {
        x: dock_x,
        y,
        width: transcript_w,
        height: input_block_h,
    };
    render_input(
        frame,
        app,
        input_rect,
        &editor_lines,
        cursor_pos,
        editor_rows,
    );
    y += input_block_h;
    let hint_rect = Rect {
        x: dock_x,
        y,
        width: transcript_w,
        height: hint_h,
    };
    render_hint(frame, app, hint_rect);
    y += hint_h;
    let status_rect = Rect {
        x: dock_x,
        y,
        width: transcript_w,
        height: status_h,
    };
    render_statusline(frame, app, status_rect);

    // ---- Toast ----
    if let Some(toast) = &app.toast {
        render_toast(
            frame,
            toast,
            Rect {
                x: area.x + 1,
                y: dock_y.saturating_sub(1).max(body_rect.y),
                width: area.width.saturating_sub(2),
                height: 1,
            },
        );
    }

    // ---- Overlay ----
    if let Some(mut overlay) = app.overlay.take() {
        render_overlay(frame, app, &mut overlay, area);
        app.overlay = Some(overlay);
    }
}

// ---------------------------------------------------------------------------
// Path & Session helpers
// ---------------------------------------------------------------------------

fn session_title(app: &App) -> String {
    let t = app.session.meta.title.trim();
    if !t.is_empty() {
        return t.to_string();
    }
    app.session
        .items
        .iter()
        .find_map(|i| match &i.kind {
            ItemKind::UserMessage { text, .. } if !text.trim().is_empty() => {
                Some(one_line(text, 46))
            }
            _ => None,
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "new session".to_string())
}

fn strip_windows_verbatim(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

fn display_cwd(cwd: &str) -> String {
    let clean = strip_windows_verbatim(cwd);
    let home_os = std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|s| !s.is_empty()));
    if let Some(home) = home_os {
        let home = strip_windows_verbatim(&home.to_string_lossy());
        if !home.is_empty()
            && let Some(rest) = clean.strip_prefix(home.as_str())
        {
            if rest.is_empty() {
                return "~".into();
            }
            if rest.starts_with('/') || rest.starts_with('\\') {
                return format!("~{rest}");
            }
        }
    }
    clean
}

impl Theme {
    pub fn mode_color(mode: PermissionMode) -> Color {
        match mode {
            PermissionMode::Plan => Theme::CYAN,
            PermissionMode::Default => Theme::ACCENT_SOFT,
            PermissionMode::AcceptEdits => Theme::GREEN,
            PermissionMode::Yolo => Theme::AMBER,
        }
    }
}

// ---------------------------------------------------------------------------
// Transcript
// ---------------------------------------------------------------------------

fn render_transcript(frame: &mut Frame, app: &mut App, cache: &mut RenderCache, rect: Rect) {
    if rect.height == 0 || rect.width == 0 {
        return;
    }
    let width = rect.width as usize;
    if app.session.items.is_empty() && !app.running {
        let lines = welcome_lines(app, width, rect.height as usize);
        let total = lines.len();
        app.transcript_metrics(total, rect.height as usize);
        let top = app.scroll.top.min(total);
        let end = (top + rect.height as usize).min(total);
        let visible: Vec<Line<'static>> = lines[top..end].to_vec();
        app.transcript_view = TranscriptView {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            lines: visible.iter().map(line_plain).collect(),
            click_targets: vec![None; visible.len()],
        };
        frame.render_widget(
            Paragraph::new(Text::from(visible)).style(Theme::base()),
            rect,
        );
        if let Some(selection) = &app.selection {
            highlight_selection(frame.buffer_mut(), rect, selection);
        }
        return;
    }
    let flat = cache.flat_transcript(app, rect.width);
    let total = flat.lines.len();
    let viewport_h = rect.height as usize;
    app.transcript_metrics(total, viewport_h);
    let top = app.scroll.top.min(total);
    let end = (top + viewport_h).min(total);

    // Niya-style sticky turn header: ONLY shown when `top > 0` and the owning
    // user message of the first visible body row has scrolled above the viewport.
    let mut visible: Vec<Line<'static>> = Vec::with_capacity(viewport_h);
    let mut visible_targets: Vec<Option<ClickTarget>> = Vec::with_capacity(viewport_h);
    let mut body_start = top;
    if top > 0 && viewport_h > 1 && top + 1 < total {
        let probe = top + 1;
        if let Some(user_idx) = flat.owner_user[probe]
            && flat.owner_start_line[probe] < top
            && let Some(ItemKind::UserMessage { text, .. }) =
                app.session.items.get(user_idx).map(|it| &it.kind)
        {
            visible.push(render_sticky_turn_header(
                text,
                top + 1,
                app.scroll.follow,
                width,
            ));
            visible_targets.push(None);
            body_start = top + 1;
        }
    }
    visible.extend(flat.lines[body_start..end].iter().cloned());
    visible_targets.extend(flat.click_targets[body_start..end].iter().cloned());
    app.transcript_view = TranscriptView {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
        lines: visible.iter().map(line_plain).collect(),
        click_targets: visible_targets,
    };
    frame.render_widget(
        Paragraph::new(Text::from(visible)).style(Theme::base()),
        rect,
    );
    if let Some(selection) = &app.selection {
        highlight_selection(frame.buffer_mut(), rect, selection);
    }

    // "new output" hint pinned to the bottom-right when scrolled up.
    if !app.scroll.follow && app.scroll.new_output && rect.height > 1 {
        let hint = Line::from(Span::styled(
            " ↓ new output ",
            Style::new()
                .fg(Theme::AMBER)
                .bg(Theme::SURFACE_HI)
                .add_modifier(Modifier::BOLD),
        ));
        let hint_w = 13u16;
        let hint_rect = Rect {
            x: rect.x + rect.width.saturating_sub(hint_w + 1),
            y: rect.y + rect.height - 1,
            width: hint_w.min(rect.width),
            height: 1,
        };
        frame.render_widget(Paragraph::new(hint), hint_rect);
    }
}

fn line_plain(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn highlight_selection(buf: &mut ratatui::buffer::Buffer, rect: Rect, selection: &TextSelection) {
    let (start, end) = selection.ordered();
    if start.line >= rect.height as usize {
        return;
    }
    let last = end.line.min(rect.height.saturating_sub(1) as usize);
    for line in start.line..=last {
        let y = rect.y + line as u16;
        if y >= rect.y.saturating_add(rect.height) {
            break;
        }
        let from = if line == start.line { start.col } else { 0 };
        let to = if line == end.line {
            end.col
        } else {
            rect.width as usize
        };
        let from = from.min(rect.width as usize) as u16;
        let to = to.min(rect.width as usize) as u16;
        for dx in from..to {
            if let Some(cell) = buf.cell_mut((rect.x + dx, y)) {
                let style = cell.style().add_modifier(Modifier::REVERSED);
                cell.set_style(style);
            }
        }
    }
}

fn render_sticky_turn_header(
    prompt: &str,
    above: usize,
    at_bottom: bool,
    width: usize,
) -> Line<'static> {
    let hint = if at_bottom {
        format!("{above} lines above")
    } else {
        format!("{above} lines above · End ⇣")
    };
    let bar = Style::new()
        .fg(Theme::ACCENT)
        .bg(Theme::USER_BG)
        .add_modifier(Modifier::BOLD);
    let body = Style::new().fg(Theme::TEXT_SOFT).bg(Theme::USER_BG);
    let hint_style = Style::new().fg(Theme::MUTED).bg(Theme::USER_BG);

    let prefix_w = 2usize; // "▌ "
    let hint_w = text_width(&hint);
    let show_hint = width >= 40 && width.saturating_sub(prefix_w) >= hint_w + 16;
    let prompt_w = if show_hint {
        width.saturating_sub(prefix_w + hint_w + 2)
    } else {
        width.saturating_sub(prefix_w)
    };
    let clean = one_line(prompt, prompt_w);
    let mut spans = vec![Span::styled("▌ ", bar), Span::styled(clean, body)];
    if show_hint {
        let used = spans_width(&spans);
        let gap = width.saturating_sub(used + hint_w).max(1);
        spans.push(Span::styled(
            " ".repeat(gap),
            Style::new().bg(Theme::USER_BG),
        ));
        spans.push(Span::styled(hint, hint_style));
    }
    Line::from(pad_bg_spans(spans, width, Theme::USER_BG))
}

fn shortcut_line(width: usize, parts: &[&str]) -> String {
    let mut out = String::new();
    for part in parts {
        let sep = if out.is_empty() { "" } else { " · " };
        if text_width(&out) + text_width(sep) + text_width(part) > width {
            break;
        }
        out.push_str(sep);
        out.push_str(part);
    }
    out
}

fn welcome_lines(app: &App, width: usize, height: usize) -> Vec<Line<'static>> {
    let meta = &app.session.meta;
    let model = format!("{}/{}", meta.provider, meta.model);
    let mut title = vec![
        Span::styled(format!("  {APP_MARK} {APP_NAME}"), Theme::accent_bold()),
        Span::styled(format!(" · v{APP_VERSION}"), Theme::muted()),
    ];
    let tagline = format!("    {APP_TAGLINE}");
    if spans_width(&title) + text_width(&tagline) <= width {
        title.push(Span::styled(tagline, Theme::bold()));
    }
    let mut lines = Vec::new();
    let rule = Line::from(Span::styled(
        "─".repeat(width),
        Style::new().fg(Theme::BORDER),
    ));
    if height >= 8 {
        lines.push(rule.clone());
    }
    lines.push(Line::from(title));
    if height >= 10 {
        lines.push(Line::default());
    }
    let row = |label: &str, value: &str, style: Style| {
        let label = format!("  {label:<10} ");
        let room = width.saturating_sub(text_width(&label));
        Line::from(vec![
            Span::styled(label, Theme::muted()),
            Span::styled(one_line(value, room), style),
        ])
    };
    if height >= 4 {
        lines.push(row("Workspace", &display_cwd(&meta.cwd), Theme::bold()));
    }
    if height >= 2 {
        lines.push(row("Model", &model, Theme::base()));
    }
    if height >= 5 {
        let mode = Theme::mode_label(meta.mode);
        let desc = Theme::mode_description(meta.mode);
        let mut line = row("Mode", mode, Theme::mode_style(meta.mode));
        if 16 + text_width(mode) + text_width(desc) <= width {
            line.spans
                .push(Span::styled(format!(" · {desc}"), Theme::muted()));
        }
        lines.push(line);
    }
    if height >= 6 {
        let count = app.providers.len();
        let resources = shortcut_line(
            width.saturating_sub(13),
            &[
                &format!("{count} provider{}", if count == 1 { "" } else { "s" }),
                &format!(
                    "{} model{}",
                    app.models.len(),
                    if app.models.len() == 1 { "" } else { "s" }
                ),
                &format!(
                    "{} commands",
                    COMMANDS.len() - usize::from(!app.manages_providers)
                ),
            ],
        );
        if !resources.is_empty() {
            lines.push(row("Resources", &resources, Theme::muted()));
        }
    }
    if height >= 3 {
        let shortcuts = shortcut_line(
            width.saturating_sub(13),
            &[
                "/help",
                if app.manages_providers {
                    "/connect"
                } else {
                    "/status"
                },
                "/model",
                "/sessions",
                "Ctrl+P palette",
                "Shift+Tab mode",
            ],
        );
        lines.push(row("Shortcuts", &shortcuts, Theme::accent()));
    }
    if height >= 8 {
        lines.push(rule);
    }
    lines
}

fn status_glyph(app: &App, item: &Item) -> (&'static str, Style) {
    match item.status {
        ItemStatus::Pending => ("◌", Style::new().fg(Theme::MUTED)),
        ItemStatus::Running => (
            spinner_char(app.spinner_tick),
            Style::new().fg(Theme::ACCENT),
        ),
        ItemStatus::Completed => ("✓", Style::new().fg(Theme::GREEN)),
        ItemStatus::Failed => ("✗", Style::new().fg(Theme::RED)),
        ItemStatus::Denied => ("⊘", Style::new().fg(Theme::AMBER)),
        ItemStatus::Cancelled => ("·", Style::new().fg(Theme::FAINT)),
    }
}

fn render_item(app: &App, item: &Item, width: usize) -> Vec<Line<'static>> {
    match &item.kind {
        ItemKind::UserMessage { text, images } => render_user(text, images.len(), width),
        ItemKind::Reasoning {
            text,
            redacted,
            duration_ms,
            ..
        } => render_reasoning(app, item, text, redacted.as_deref(), *duration_ms, width),
        ItemKind::AgentMessage { text } => render_agent(app, item, text, width),
        ItemKind::ToolCall {
            name,
            arguments,
            output,
            is_error,
            presentation,
            progress,
            duration_ms,
            ..
        } => render_tool(
            app,
            item,
            name,
            arguments,
            output.as_deref(),
            *is_error,
            presentation.as_ref(),
            progress.as_deref(),
            *duration_ms,
            width,
        ),
        ItemKind::Compaction {
            summary,
            tokens_before,
            tokens_after,
        } => render_compaction(app, item, summary, *tokens_before, *tokens_after, width),
        ItemKind::Error { message } => {
            let spans = vec![
                Span::styled(
                    "✗ ",
                    Style::new().fg(Theme::RED).add_modifier(Modifier::BOLD),
                ),
                Span::styled(sanitize_text(message), Style::new().fg(Theme::RED)),
            ];
            wrap_spans(spans, width, vec![], vec![Span::raw("  ")])
        }
    }
}

fn pad_bg_spans(mut spans: Vec<Span<'static>>, width: usize, bg: Color) -> Vec<Span<'static>> {
    let w = spans_width(&spans);
    if w < width {
        spans.push(Span::styled(" ".repeat(width - w), Style::new().bg(bg)));
    }
    spans
}

fn render_user(text: &str, images: usize, width: usize) -> Vec<Line<'static>> {
    let clean = sanitize_text(text);
    let bar = Style::new()
        .fg(Theme::ACCENT)
        .bg(Theme::USER_BG)
        .add_modifier(Modifier::BOLD);
    let body = Style::new().fg(Theme::TEXT).bg(Theme::USER_BG);
    let first_prefix = vec![Span::styled("▌ ", bar)];
    let cont_prefix = vec![Span::styled("▌ ", bar)];
    let spans = vec![Span::styled(clean, body)];
    let mut lines = wrap_spans(spans, width, first_prefix, cont_prefix);
    if images > 0 {
        let mut sp = vec![
            Span::styled("▌ ", bar),
            Span::styled(
                format!("     [{images} image attachment(s)]"),
                Style::new().fg(Theme::MUTED).bg(Theme::USER_BG),
            ),
        ];
        sp = pad_bg_spans(sp, width, Theme::USER_BG);
        lines.push(Line::from(sp));
    }
    for line in lines.iter_mut() {
        let spans = std::mem::take(&mut line.spans);
        line.spans = pad_bg_spans(spans, width, Theme::USER_BG);
    }
    lines
}

fn render_reasoning(
    app: &App,
    item: &Item,
    text: &str,
    redacted: Option<&str>,
    duration_ms: Option<u64>,
    width: usize,
) -> Vec<Line<'static>> {
    let running = item.status == ItemStatus::Running;
    let elapsed = duration_ms.unwrap_or_else(|| (app.now_ms() - item.created_at).max(0) as u64);
    let dur = format_duration(elapsed);
    let expanded = app.show_thinking || app.expanded_items.contains(&item.id);
    let glyph = if running {
        spinner_char(app.spinner_tick)
    } else if expanded {
        "✦"
    } else {
        "✧"
    };
    let clean = sanitize_text(text);
    let has_redacted = redacted.is_some();
    let (glyph_style, header_style) = if running {
        (
            Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD),
            if expanded {
                Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(Theme::MUTED)
            },
        )
    } else if expanded {
        let s = Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD);
        (s, s)
    } else {
        let s = Style::new().fg(Theme::MUTED);
        (s, s)
    };

    let mut header_spans = vec![Span::styled(format!("{glyph} "), glyph_style)];
    if running {
        header_spans.push(Span::styled(
            "Thinking",
            header_style.add_modifier(Modifier::ITALIC),
        ));
        header_spans.push(Span::styled(format!(" · {dur}"), Theme::faint()));
    } else {
        let label = if elapsed > 0 || duration_ms.is_some() {
            format!("Thought for {dur}")
        } else {
            "Thought".to_string()
        };
        header_spans.push(Span::styled(
            label,
            header_style.add_modifier(Modifier::ITALIC),
        ));
    }

    if !expanded {
        let preview = if clean.trim().is_empty() {
            if has_redacted {
                "encrypted reasoning".to_string()
            } else {
                String::new()
            }
        } else {
            let last_line = clean
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("");
            one_line(last_line, width.saturating_sub(24))
        };
        let hint = if running { "" } else { "Ctrl+T to expand" };
        let hint_w = text_width(hint);
        let base_w = spans_width(&header_spans);
        if !preview.is_empty() {
            let reserve = if !hint.is_empty() && base_w + hint_w + 18 <= width {
                hint_w + 3
            } else {
                0
            };
            let max_prev = width.saturating_sub(base_w + 3 + reserve);
            if max_prev >= 8 {
                header_spans.push(Span::styled(
                    format!(" · {}", one_line(&preview, max_prev)),
                    Style::new().fg(Theme::FAINT).add_modifier(Modifier::ITALIC),
                ));
            }
        }
        let left_w = spans_width(&header_spans);
        if !hint.is_empty() && left_w + hint_w + 3 <= width {
            header_spans.push(Span::raw(" ".repeat(width - left_w - hint_w)));
            header_spans.push(Span::styled(hint, Theme::faint()));
        }
        return vec![Line::from(truncate_spans(header_spans, width))];
    }

    let hint = if running {
        ""
    } else {
        "click / Ctrl+T to collapse"
    };
    let left_w = spans_width(&header_spans);
    let hint_w = text_width(hint);
    if !hint.is_empty() && left_w + hint_w + 3 <= width {
        header_spans.push(Span::raw(" ".repeat(width - left_w - hint_w)));
        header_spans.push(Span::styled(hint, Theme::faint()));
    }
    let mut out = vec![Line::from(truncate_spans(header_spans, width))];
    let detail_w = width.saturating_sub(4).max(4);
    if !clean.trim().is_empty() {
        let style = Style::new().fg(Theme::MUTED).add_modifier(Modifier::ITALIC);
        for raw in clean.lines() {
            if raw.is_empty() {
                out.push(Line::from(Span::styled("  │ ", Theme::faint())));
                continue;
            }
            for wl in wrap_plain(raw, detail_w) {
                out.push(Line::from(vec![
                    Span::styled("  │ ", Theme::faint()),
                    Span::styled(wl, style),
                ]));
            }
        }
    }
    if has_redacted {
        out.push(Line::from(vec![
            Span::styled("  │ ", Theme::faint()),
            Span::styled(
                "[encrypted reasoning block preserved for replay]",
                Theme::faint(),
            ),
        ]));
    }
    out
}

fn render_agent(_app: &App, item: &Item, text: &str, width: usize) -> Vec<Line<'static>> {
    let inner_w = width.saturating_sub(2).max(4);
    let md = render_markdown(text, inner_w);
    let mut out: Vec<Line<'static>> = Vec::new();
    if md.is_empty() {
        out.push(Line::from(vec![
            Span::styled("✦ ", Theme::accent_bold()),
            Span::styled("Ris", Theme::accent()),
        ]));
        return out;
    }
    for (i, line) in md.into_iter().enumerate() {
        let mut spans: Vec<Span<'static>> = Vec::new();
        if i == 0 {
            spans.push(Span::styled(
                "✦ ",
                Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::raw("  "));
        }
        spans.extend(line.spans);
        out.push(Line::from(spans));
    }
    if item.status == ItemStatus::Running
        && let Some(last) = out.last_mut()
    {
        last.spans
            .push(Span::styled(" ▍", Style::new().fg(Theme::ACCENT)));
    }
    out
}

#[allow(clippy::too_many_arguments)] // render helper mirrors UI row fields
fn render_tool(
    app: &App,
    item: &Item,
    name: &str,
    arguments: &serde_json::Value,
    output: Option<&str>,
    is_error: bool,
    presentation: Option<&ToolPresentation>,
    progress: Option<&str>,
    duration_ms: Option<u64>,
    width: usize,
) -> Vec<Line<'static>> {
    let clicked = app.expanded_items.contains(&item.id);
    let show_details = app.verbose_tools || clicked;
    render_tool_inner(
        app,
        item,
        name,
        arguments,
        output,
        is_error,
        presentation,
        progress,
        duration_ms,
        width,
        show_details,
        clicked,
    )
}

#[allow(clippy::too_many_arguments)] // render helper mirrors UI row fields
fn render_tool_inner(
    app: &App,
    item: &Item,
    name: &str,
    arguments: &serde_json::Value,
    output: Option<&str>,
    is_error: bool,
    presentation: Option<&ToolPresentation>,
    progress: Option<&str>,
    duration_ms: Option<u64>,
    width: usize,
    show_details: bool,
    highlight_title: bool,
) -> Vec<Line<'static>> {
    let (glyph, glyph_style) = status_glyph(app, item);
    let running = matches!(item.status, ItemStatus::Running | ItemStatus::Pending);
    let title = match name {
        "use_skill" => {
            if running {
                "Loading skill…".to_string()
            } else if item.status == ItemStatus::Completed {
                "Loaded skill".to_string()
            } else {
                "Load skill".to_string()
            }
        }
        "ask_user" => {
            if running {
                "Asking user…".to_string()
            } else if item.status == ItemStatus::Completed {
                "Asked user".to_string()
            } else {
                "Ask user".to_string()
            }
        }
        "search_sessions" => {
            if running {
                "Searching sessions…".to_string()
            } else if item.status == ItemStatus::Completed {
                "Searched sessions".to_string()
            } else {
                "Search sessions".to_string()
            }
        }
        _ => presentation
            .map(|p| p.title.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| name.to_string()),
    };
    let summary = presentation
        .and_then(|p| p.summary.clone())
        .or_else(|| derive_tool_summary(name, arguments));
    // Single leading status glyph per row — avoid stacking a second category icon.
    let mut spans: Vec<Span<'static>> = vec![Span::styled(format!("{glyph} "), glyph_style)];
    let title_style = if highlight_title {
        Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(Theme::TEXT).add_modifier(Modifier::BOLD)
    };
    spans.push(Span::styled(title, title_style));
    if let Some(sum) = summary.filter(|s| !s.trim().is_empty()) {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            ris_wire::truncate_chars(&one_line(&sum, 120), 80),
            Style::new().fg(Theme::MUTED),
        ));
    }
    if let Some(d) = duration_ms {
        spans.push(Span::styled(
            format!("  · {}", format_duration(d)),
            Theme::faint(),
        ));
    }
    if let Some(p) = progress.filter(|p| !p.trim().is_empty())
        && item.status == ItemStatus::Running
    {
        spans.push(Span::styled(
            format!("  · {}", one_line(p, 50)),
            Style::new().fg(Theme::CYAN),
        ));
    }
    let mut out: Vec<Line<'static>> = vec![Line::from(truncate_spans(spans, width))];

    if !show_details {
        if is_error
            && let Some(first) = output.and_then(|o| o.lines().find(|l| !l.trim().is_empty()))
        {
            let prefix_w = 4usize;
            let txt = one_line(first, width.saturating_sub(prefix_w).min(140));
            out.push(Line::from(vec![
                Span::styled("  ⎿ ", Theme::faint()),
                Span::styled(txt, Style::new().fg(Theme::RED)),
            ]));
        }
        return out;
    }

    let detail_w = width.saturating_sub(4).max(4);
    if let Some(diff) = presentation
        .and_then(|p| p.diff.as_deref())
        .filter(|d| !d.trim().is_empty())
    {
        let clean = sanitize_text(diff);
        for (line_no, raw) in clean.lines().enumerate() {
            if line_no >= 300 {
                out.push(Line::from(Span::styled(
                    format!(
                        "  … diff truncated ({} omitted)",
                        counted(
                            clean.lines().count().saturating_sub(300),
                            "more line",
                            "more lines"
                        )
                    ),
                    Theme::faint(),
                )));
                break;
            }
            let style = if raw.starts_with("+++") || raw.starts_with("---") {
                Style::new().fg(Theme::MUTED).add_modifier(Modifier::BOLD)
            } else if raw.starts_with("@@") {
                Style::new().fg(Theme::CYAN)
            } else if raw.starts_with('+') {
                Style::new().fg(Theme::GREEN)
            } else if raw.starts_with('-') {
                Style::new().fg(Theme::RED)
            } else {
                Style::new().fg(Theme::TEXT_SOFT)
            };
            for wl in wrap_plain(raw, detail_w) {
                out.push(Line::from(vec![
                    Span::styled("  │ ", Theme::faint()),
                    Span::styled(wl, style),
                ]));
            }
        }
    } else if let Some(output) = output.filter(|o| !o.trim().is_empty()) {
        let clean = sanitize_text(output);
        let total_lines = clean.lines().count();
        let text_style = if is_error {
            Style::new().fg(Color::Rgb(244, 170, 180))
        } else {
            Style::new().fg(Theme::TEXT_SOFT)
        };
        let mut shown = 0usize;
        for raw in clean.lines().take(400) {
            for wl in wrap_plain(raw, detail_w) {
                out.push(Line::from(vec![
                    Span::styled("  │ ", Theme::faint()),
                    Span::styled(wl, text_style),
                ]));
            }
            shown += 1;
        }
        if total_lines > shown {
            out.push(Line::from(Span::styled(
                format!(
                    "  … +{} omitted (full output saved to spill file)",
                    counted(total_lines - shown, "more line", "more lines")
                ),
                Theme::faint(),
            )));
        }
    } else {
        let args_txt = serde_json::to_string(arguments).unwrap_or_default();
        let txt = one_line(&args_txt, detail_w.saturating_mul(2).min(300));
        out.push(Line::from(vec![
            Span::styled("  │ ", Theme::faint()),
            Span::styled(txt, Style::new().fg(Theme::MUTED)),
        ]));
    }
    out
}

fn derive_tool_summary(name: &str, args: &serde_json::Value) -> Option<String> {
    match name {
        "read" | "write" | "edit" | "ls" => args
            .get("path")
            .and_then(|p| p.as_str())
            .map(str::to_string),
        "glob" => args
            .get("pattern")
            .and_then(|p| p.as_str())
            .map(str::to_string),
        "grep" => args
            .get("pattern")
            .and_then(|p| p.as_str())
            .map(|p| format!("\"{p}\"")),
        "shell" => args
            .get("command")
            .and_then(|p| p.as_str())
            .map(str::to_string),
        "web_fetch" => args.get("url").and_then(|p| p.as_str()).map(str::to_string),
        "task" => args
            .get("description")
            .and_then(|p| p.as_str())
            .map(str::to_string),
        "use_skill" => args
            .get("name")
            .and_then(|p| p.as_str())
            .map(str::to_string),
        "update_plan" => args
            .get("todos")
            .and_then(|t| t.as_array())
            .map(|a| format!("{} tasks", a.len())),
        _ => None,
    }
}

fn render_compaction(
    app: &App,
    item: &Item,
    summary: &str,
    before: u32,
    after: u32,
    width: usize,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let label = if item.status == ItemStatus::Running {
        format!("{} Compacting context…", spinner_char(app.spinner_tick))
    } else {
        format!(
            "── Context compacted · {} → {} tokens ──",
            format_tokens(before as u64),
            format_tokens(after as u64)
        )
    };
    let w = text_width(&label).min(width);
    let pad = width.saturating_sub(w) / 2;
    out.push(Line::from(vec![
        Span::raw(" ".repeat(pad)),
        Span::styled(
            label,
            Style::new().fg(Theme::CYAN).add_modifier(Modifier::DIM),
        ),
        Span::styled("─".repeat(pad), Theme::faint()),
    ]));
    if app.verbose_tools && !summary.trim().is_empty() {
        let md = render_markdown(summary, width.saturating_sub(4).max(4));
        for l in md {
            let mut spans = vec![Span::styled("  │ ", Theme::faint())];
            spans.extend(l.spans);
            out.push(Line::from(spans));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Sidebar
// ---------------------------------------------------------------------------

fn render_sidebar(frame: &mut Frame, app: &App, rect: Rect) {
    frame.render_widget(Block::default().style(Theme::panel()), rect);
    let inner = Rect {
        x: rect.x + 1,
        y: rect.y + 1,
        width: rect.width.saturating_sub(2),
        height: rect.height.saturating_sub(2),
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let w = inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let section = |title: &str| -> Line<'static> {
        Line::from(Span::styled(
            title.to_string(),
            Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD),
        ))
    };

    // Session
    lines.push(section("SESSION"));
    let title = session_title(app);
    for l in wrap_plain(&title, w).into_iter().take(2) {
        lines.push(Line::from(Span::styled(l, Theme::bold())));
    }
    lines.push(Line::from(Span::styled(
        format!("#{}", app.session.meta.id.short()),
        Theme::faint(),
    )));
    for l in wrap_plain(&display_cwd(&app.session.meta.cwd), w)
        .into_iter()
        .take(2)
    {
        lines.push(Line::from(Span::styled(l, Theme::muted())));
    }
    if let Some(b) = &app.session.git_branch {
        lines.push(Line::from(Span::styled(
            format!("({b})"),
            Style::new().fg(Theme::CYAN),
        )));
    }
    lines.push(Line::default());

    // Context
    lines.push(section("CONTEXT"));
    let ctx = &app.session.context;
    let pct = ctx.percent();
    let color = if pct >= 90 {
        Theme::RED
    } else if pct >= 70 {
        Theme::AMBER
    } else {
        Theme::GREEN
    };
    lines.push(Line::from(vec![
        Span::styled(progress_bar(pct, 12), Style::new().fg(color)),
        Span::styled(
            format!("  {pct}%"),
            Style::new().fg(color).add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(Span::styled(
        format!(
            "{} / {} tokens{}",
            format_tokens(ctx.used_tokens),
            format_tokens(ctx.context_window as u64),
            if ctx.estimated { " (est)" } else { "" }
        ),
        Theme::muted(),
    )));
    lines.push(Line::from(Span::styled(
        format!("cost ${:.4}", ctx.cost_usd.max(app.session.meta.cost_usd)),
        Theme::faint(),
    )));
    lines.push(Line::default());

    // Plan
    lines.push(section("PLAN"));
    if app.session.meta.todos.is_empty() {
        lines.push(Line::from(Span::styled("(no plan yet)", Theme::faint())));
    } else {
        let done = app
            .session
            .meta
            .todos
            .iter()
            .filter(|t| t.status == TodoStatus::Completed)
            .count();
        lines.push(Line::from(Span::styled(
            format!("{done}/{} completed", app.session.meta.todos.len()),
            Theme::muted(),
        )));
        for todo in &app.session.meta.todos {
            let (glyph, style) = match todo.status {
                TodoStatus::Completed => ("✓", Style::new().fg(Theme::FAINT)),
                TodoStatus::InProgress => (
                    "▸",
                    Style::new().fg(Theme::AMBER).add_modifier(Modifier::BOLD),
                ),
                TodoStatus::Pending => ("-", Theme::muted()),
            };
            let content = one_line(&todo.content, w.saturating_sub(2));
            lines.push(Line::from(vec![
                Span::styled(format!("{glyph} "), style),
                Span::styled(content, style),
            ]));
        }
    }
    lines.push(Line::default());

    // Queue
    lines.push(section("QUEUE"));
    if app.session.queue.steering.is_empty() && app.session.queue.followups.is_empty() {
        lines.push(Line::from(Span::styled("(empty)", Theme::faint())));
    } else {
        for q in &app.session.queue.steering {
            lines.push(Line::from(vec![
                Span::styled("↪ ", Style::new().fg(Theme::CYAN)),
                Span::styled(one_line(&q.text, w.saturating_sub(2)), Theme::muted()),
            ]));
        }
        for q in &app.session.queue.followups {
            lines.push(Line::from(vec![
                Span::styled("▸ ", Style::new().fg(Theme::AMBER)),
                Span::styled(one_line(&q.text, w.saturating_sub(2)), Theme::muted()),
            ]));
        }
    }
    lines.push(Line::default());

    // Files touched (from completed tool calls on the active branch).
    let mut seen: HashSet<String> = HashSet::new();
    let mut files: Vec<(String, u32, u32)> = Vec::new();
    for item in app.session.items.iter().rev() {
        if let ItemKind::ToolCall { file_changes, .. } = &item.kind {
            for fc in file_changes {
                if seen.insert(fc.path.clone()) {
                    files.push((fc.path.clone(), fc.added, fc.removed));
                }
            }
        }
    }
    lines.push(section("FILES"));
    if files.is_empty() {
        lines.push(Line::from(Span::styled("(no file edits)", Theme::faint())));
    } else {
        for (p, a, r) in files.iter().take(8) {
            lines.push(Line::from(vec![
                Span::styled("✎ ", Style::new().fg(Theme::ACCENT_SOFT)),
                Span::styled(
                    one_line(p, w.saturating_sub(2)),
                    Style::new().fg(Theme::TEXT_SOFT),
                ),
            ]));
            if *a > 0 || *r > 0 {
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(format!("+{a}"), Style::new().fg(Theme::GREEN)),
                    Span::raw(" "),
                    Span::styled(format!("-{r}"), Style::new().fg(Theme::RED)),
                ]));
            }
        }
    }

    let visible: Vec<Line<'static>> = lines.into_iter().take(inner.height as usize).collect();
    frame.render_widget(
        Paragraph::new(Text::from(visible)).style(Theme::panel()),
        inner,
    );
}

// ---------------------------------------------------------------------------
// Dock pieces
// ---------------------------------------------------------------------------

const MAX_VISIBLE_PLAN_STEPS: usize = 7;

fn todo_strip_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let todos = &app.session.meta.todos;
    if todos.is_empty() {
        return Vec::new();
    }
    let has_active = todos.iter().any(|t| t.status != TodoStatus::Completed);
    if !has_active {
        return Vec::new();
    }
    let done = todos
        .iter()
        .filter(|t| t.status == TodoStatus::Completed)
        .count();
    let total = todos.len();
    let shown = total.min(MAX_VISIBLE_PLAN_STEPS);
    let start = if total <= MAX_VISIBLE_PLAN_STEPS {
        0
    } else {
        let anchor = todos
            .iter()
            .position(|t| t.status == TodoStatus::InProgress)
            .or_else(|| todos.iter().position(|t| t.status != TodoStatus::Completed))
            .unwrap_or(total.saturating_sub(1));
        anchor.saturating_sub(3).min(total.saturating_sub(shown))
    };
    let earlier = start;
    let more = total.saturating_sub(start + shown);

    let mut lines = Vec::new();
    let header = vec![
        Span::styled("▸ ", Style::new().fg(Theme::ACCENT)),
        Span::styled(
            "Plan",
            Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {done}/{total}"), Theme::muted()),
    ];
    lines.push(Line::from(truncate_spans(header, width)));
    if earlier > 0 {
        lines.push(Line::from(Span::styled(
            format!("  ⋮ {earlier} earlier"),
            Theme::faint(),
        )));
    }
    for todo in &todos[start..start + shown] {
        let (glyph, gstyle, tstyle) = match todo.status {
            TodoStatus::InProgress => (
                "▸",
                Style::new().fg(Theme::AMBER).add_modifier(Modifier::BOLD),
                Style::new().fg(Theme::TEXT).add_modifier(Modifier::BOLD),
            ),
            TodoStatus::Completed => ("✓", Style::new().fg(Theme::GREEN), Theme::faint()),
            TodoStatus::Pending => ("-", Theme::muted(), Theme::muted()),
        };
        lines.push(Line::from(vec![
            Span::styled(format!("  {glyph} "), gstyle),
            Span::styled(one_line(&todo.content, width.saturating_sub(5)), tstyle),
        ]));
    }
    if more > 0 {
        lines.push(Line::from(Span::styled(
            format!("  ⋮ {more} more"),
            Theme::faint(),
        )));
    }
    lines
}

fn render_activity(frame: &mut Frame, app: &App, rect: Rect) {
    let spin = Span::styled(
        format!("{} ", spinner_char(app.spinner_tick)),
        Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD),
    );
    let mut spans = vec![spin];
    if app.running || !app.activity.is_empty() {
        let activity = if app.activity.is_empty() {
            "Working".to_string()
        } else {
            app.activity.clone()
        };
        spans.push(Span::styled(activity, Style::new().fg(Theme::ACCENT_SOFT)));
    }
    if let Some(start) = app.turn_started_at
        && app.running
    {
        spans.push(Span::styled(
            format!(" · {:.1}s", start.elapsed().as_secs_f32()),
            Theme::muted(),
        ));
    }
    let left_w = spans_width(&spans);
    let hint = if app.running {
        "Esc cancel · Enter steer · Tab queue"
    } else {
        ""
    };
    let hint_w = text_width(hint);
    let room = rect.width as usize;
    if left_w + hint_w + 2 <= room && !hint.is_empty() {
        spans.push(Span::raw(" ".repeat(room - left_w - hint_w)));
        spans.push(Span::styled(hint, Theme::faint()));
    }
    frame.render_widget(
        Paragraph::new(Line::from(truncate_spans(spans, room))),
        rect,
    );
}

fn render_queue_strip(frame: &mut Frame, app: &App, rect: Rect) {
    let room = rect.width as usize;
    if room == 0 {
        return;
    }
    let f = &app.session.queue.followups;
    let s = &app.session.queue.steering;
    let mut spans: Vec<Span<'static>> = Vec::new();
    if !s.is_empty() {
        spans.push(Span::styled("↪ ", Style::new().fg(Theme::CYAN)));
        let label = if s.len() > 1 {
            format!("{} steering · ", s.len())
        } else {
            "steering · ".to_string()
        };
        spans.push(Span::styled(
            label,
            Style::new().fg(Theme::CYAN).add_modifier(Modifier::BOLD),
        ));
        if let Some(q) = s.first() {
            let extra_q = if f.is_empty() {
                String::new()
            } else {
                format!("  (+{} queued)", f.len())
            };
            let used = spans_width(&spans) + text_width(&extra_q);
            let max_preview = room.saturating_sub(used).min(48);
            if max_preview > 4 {
                spans.push(Span::styled(one_line(&q.text, max_preview), Theme::muted()));
            }
            if !extra_q.is_empty() {
                spans.push(Span::styled(extra_q, Theme::faint()));
            }
        }
    } else if let Some(first) = f.first() {
        let can_promote = first.images.is_empty();
        let hint_full = if can_promote {
            "  (Alt+M to send immediately · /queue)"
        } else {
            "  (/queue to manage)"
        };
        let hint_short = if can_promote {
            "  (Alt+M · /queue)"
        } else {
            "  (/queue)"
        };

        spans.push(Span::styled(
            "▸ ",
            Style::new().fg(Theme::AMBER).add_modifier(Modifier::BOLD),
        ));
        if f.len() > 1 {
            spans.push(Span::styled(
                format!("{} queued · ", f.len()),
                Style::new().fg(Theme::AMBER).add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(
                "queued · ",
                Style::new().fg(Theme::AMBER).add_modifier(Modifier::BOLD),
            ));
        }

        let extra_badge = if f.len() > 1 {
            format!(" (+{})", f.len() - 1)
        } else {
            String::new()
        };
        let used = spans_width(&spans) + text_width(&extra_badge);
        let full_w = text_width(hint_full);
        let short_w = text_width(hint_short);
        let (hint, preview_room) = if used + full_w + 12 <= room {
            (hint_full, room.saturating_sub(used + full_w).min(48))
        } else if used + short_w + 10 <= room {
            (hint_short, room.saturating_sub(used + short_w).min(48))
        } else {
            ("", room.saturating_sub(used))
        };

        if preview_room > 0 {
            spans.push(Span::styled(
                one_line(&first.text, preview_room),
                Style::new().fg(Theme::TEXT_SOFT),
            ));
        }
        if !extra_badge.is_empty() {
            spans.push(Span::styled(extra_badge, Theme::faint()));
        }
        if !hint.is_empty() {
            spans.push(Span::styled(hint, Theme::faint()));
        }
    }
    frame.render_widget(
        Paragraph::new(Line::from(truncate_spans(spans, room))),
        rect,
    );
}

fn command_rows(
    commands: &[&SlashCommand],
    selected: usize,
    rows: usize,
    width: usize,
) -> Vec<Line<'static>> {
    let start = selected.saturating_add(1).saturating_sub(rows);
    let column: usize = if width >= 54 { 24 } else { 13 };
    commands
        .iter()
        .enumerate()
        .skip(start)
        .take(rows)
        .map(|(i, c)| {
            let label = if width >= 54 {
                c.usage()
            } else {
                format!("/{}", c.name)
            };
            let prefix = if i == selected { "▸ " } else { "  " };
            let mut spans = vec![Span::styled(format!("{prefix}{label}"), Theme::accent())];
            if width >= 32 {
                let padding = column.saturating_sub(spans_width(&spans));
                spans.push(Span::raw(" ".repeat(padding)));
                spans.push(Span::styled(
                    truncate_width(c.description, width.saturating_sub(column)),
                    Theme::muted(),
                ));
            }
            select_row(spans, i == selected, width)
        })
        .collect()
}

fn render_slash_popup(
    frame: &mut Frame,
    app: &App,
    suggestions: &[&'static SlashCommand],
    rect: Rect,
) {
    if rect.height == 0 {
        return;
    }
    let selected = app.slash_selected.min(suggestions.len().saturating_sub(1));
    let shown = suggestions.len().min(rect.height as usize);
    let lines = command_rows(suggestions, selected, shown, rect.width as usize);
    frame.render_widget(
        Paragraph::new(Text::from(lines)),
        Rect {
            y: rect.y,
            height: shown as u16,
            ..rect
        },
    );
}

fn render_input(
    frame: &mut Frame,
    app: &App,
    rect: Rect,
    editor_lines: &[String],
    cursor_pos: (usize, usize),
    editor_rows: u16,
) {
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if app.running {
            Style::new().fg(Theme::ACCENT_SOFT)
        } else {
            Style::new().fg(Theme::BORDER)
        })
        .style(Theme::panel());
    if editor_lines.len() > 1 {
        block = block.title_bottom(
            Line::from(Span::styled(
                format!(" {} lines ", editor_lines.len()),
                Theme::faint(),
            ))
            .alignment(Alignment::Right),
        );
    }
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let text_w = inner.width as usize;
    let empty = app.input.text.is_empty();
    if empty {
        let placeholder = if app.running {
            "Steer the running turn…  (Tab queues a follow-up)"
        } else if text_w >= 38 {
            "Describe a task or type / for commands"
        } else if text_w >= 17 {
            "Ask Ris or type /"
        } else {
            "Ask Ris…"
        };
        let p = Paragraph::new(Line::from(Span::styled(
            truncate_width(placeholder, text_w),
            Style::new().fg(Theme::FAINT),
        )))
        .style(Theme::panel());
        frame.render_widget(p, inner);
        if app.overlay.is_none() {
            frame.set_cursor_position((inner.x, inner.y));
        }
        return;
    }
    let (crow, ccol) = cursor_pos;
    let total = editor_lines.len();
    let max_rows = editor_rows as usize;
    let start = if crow >= max_rows {
        crow + 1 - max_rows
    } else {
        0
    };
    let shown = total.saturating_sub(start).min(max_rows);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for l in editor_lines.iter().skip(start).take(shown) {
        lines.push(Line::from(Span::styled(
            l.clone(),
            Style::new().fg(Theme::TEXT).bg(Theme::SURFACE),
        )));
    }
    let p = Paragraph::new(Text::from(lines)).style(Theme::panel());
    frame.render_widget(
        p,
        Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: inner.height,
        },
    );
    if app.overlay.is_none() {
        let cy = inner.y + (crow.saturating_sub(start)) as u16;
        let cx = inner.x + (ccol.min(text_w) as u16);
        frame.set_cursor_position((
            cx.min(inner.x + inner.width - 1),
            cy.min(inner.y + inner.height - 1),
        ));
    }
}

fn render_hint(frame: &mut Frame, app: &App, rect: Rect) {
    let w = rect.width as usize;
    let text = if !app.slash_suggestions().is_empty() {
        shortcut_line(
            w,
            &[
                "↑↓ choose",
                "Tab complete",
                "Enter run",
                "Esc dismiss",
                "Ctrl+P palette",
            ],
        )
    } else if !app.scroll.follow {
        format!(
            "Scrolled {} / {} · PgDn to follow",
            app.scroll.top, app.scroll.max
        )
    } else if app.running {
        shortcut_line(
            w,
            &[
                "Enter steer",
                "Tab queue",
                "Esc cancel",
                "Ctrl+O details",
                "Ctrl+T thinking",
                "F1 help",
            ],
        )
    } else {
        shortcut_line(
            w,
            &[
                "Enter send",
                "Shift+Enter / \\+Enter newline",
                "/ commands",
                "Ctrl+O expand",
                "Shift+Tab mode",
                "F1 help",
            ],
        )
    };
    let p = Paragraph::new(Line::from(Span::styled(
        truncate_width(&text, rect.width as usize),
        Theme::faint(),
    )))
    .alignment(Alignment::Left);
    frame.render_widget(p, rect);
}

// ---------------------------------------------------------------------------
// Unified status line (shared contract with mote and jig)
//   ● <mode> · <model>[:<effort>] · <cwd> (<branch>)   ctx N% · ↑in ↓out tok
// ---------------------------------------------------------------------------

const STATUS_CWD_FULL: usize = 28;
const STATUS_CWD_SHORT: usize = 16;

fn shorten_cwd(cwd: &str, max_width: usize) -> String {
    let display = display_cwd(cwd);
    if text_width(&display) <= max_width {
        return display;
    }
    let parts: Vec<&str> = display
        .split(['/', '\\'])
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() >= 2 {
        let two = format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]);
        if text_width(&two) <= max_width {
            return two;
        }
    }
    if let Some(last) = parts.last() {
        let tail = format!("…/{last}");
        if text_width(&tail) <= max_width {
            return tail;
        }
    }
    truncate_width(&display, max_width)
}

fn status_sep() -> Span<'static> {
    Span::styled(" · ", Style::new().fg(Theme::FAINT))
}

fn status_left(app: &App, cwd_width: Option<usize>, with_branch: bool) -> Vec<Span<'static>> {
    let mut spans = vec![Span::styled(
        format!("▸ {}", Theme::mode_label(app.session.meta.mode)),
        Theme::mode_style(app.session.meta.mode),
    )];
    if !app.session.meta.model.is_empty() {
        spans.push(status_sep());
        let label = match app.session.meta.effort.as_deref() {
            Some(eff) if !eff.is_empty() => format!("{}:{eff}", app.session.meta.model),
            _ => app.session.meta.model.clone(),
        };
        spans.push(Span::styled(
            sanitize_text(&label),
            Style::new().fg(Theme::TEXT),
        ));
    }
    if let Some(max_w) = cwd_width {
        let cwd = shorten_cwd(&sanitize_text(&app.session.meta.cwd), max_w);
        if !cwd.is_empty() {
            spans.push(status_sep());
            spans.push(Span::styled(cwd, Style::new().fg(Theme::MUTED)));
            if with_branch
                && let Some(branch) = app.session.git_branch.as_deref().filter(|b| !b.is_empty())
            {
                spans.push(Span::raw(" "));
                spans.push(Span::styled(
                    format!("({})", sanitize_text(branch)),
                    Style::new().fg(Theme::CYAN),
                ));
            }
        }
        let running_subs = app
            .session
            .items
            .iter()
            .filter(|it| {
                matches!(it.status, ItemStatus::Running | ItemStatus::Pending)
                    && tool_category_of(it) == Some(ToolCat::Agent)
            })
            .count();
        if running_subs > 0 {
            spans.push(status_sep());
            spans.push(Span::styled(
                format!("{running_subs} sub"),
                Style::new().fg(Theme::CYAN),
            ));
        }
        if let Some(goal) = &app.session.active_goal
            && goal.status == GoalStatus::Running
        {
            spans.push(status_sep());
            spans.push(Span::styled(
                format!("goal {}/{}", goal.cycle.max(1), goal.max_cycles),
                Style::new().fg(Theme::CYAN),
            ));
        }
    }
    spans
}

fn status_stats(app: &App, full: bool) -> Vec<Span<'static>> {
    let ctx = &app.session.context;
    let ctx_span = if ctx.context_window > 0 {
        let pct = ctx.percent();
        let color = if pct >= 90 {
            Theme::RED
        } else if pct >= 70 {
            Theme::AMBER
        } else {
            Theme::MUTED
        };
        Some(Span::styled(format!("ctx {pct}%"), Style::new().fg(color)))
    } else {
        None
    };
    let usage = &app.session.meta.usage;
    let tok_span = if usage.input_tokens > 0 || usage.output_tokens > 0 {
        Some(Span::styled(
            format!(
                "↑{} ↓{} tok",
                format_tokens_compact(usage.input_tokens),
                format_tokens_compact(usage.output_tokens)
            ),
            Style::new().fg(Theme::MUTED),
        ))
    } else {
        None
    };
    if !full {
        return ctx_span.or(tok_span).into_iter().collect();
    }
    let mut spans = Vec::new();
    for span in [ctx_span, tok_span].into_iter().flatten() {
        if !spans.is_empty() {
            spans.push(status_sep());
        }
        spans.push(span);
    }
    spans
}

fn compose_status(
    left: &[Span<'static>],
    stats: &[Span<'static>],
    width: usize,
) -> Option<Vec<Span<'static>>> {
    let lw = spans_width(left);
    if stats.is_empty() {
        return (lw <= width).then(|| left.to_vec());
    }
    let rw = spans_width(stats);
    if lw + 2 + rw > width {
        return None;
    }
    let mut out = left.to_vec();
    out.push(Span::raw(" ".repeat(width - lw - rw)));
    out.extend(stats.iter().cloned());
    Some(out)
}

fn render_statusline(frame: &mut Frame, app: &App, rect: Rect) {
    if rect.width == 0 {
        return;
    }
    let width = rect.width as usize;
    let left_full = status_left(app, Some(STATUS_CWD_FULL), true);
    let left_compact = status_left(app, Some(STATUS_CWD_SHORT), false);
    let left_min = status_left(app, None, false);
    let stats_full = status_stats(app, true);
    let stats_short = status_stats(app, false);
    let candidates = [
        (&left_full, &stats_full),
        (&left_compact, &stats_full),
        (&left_min, &stats_full),
        (&left_min, &stats_short),
    ];
    let line = candidates
        .into_iter()
        .find_map(|(left, stats)| compose_status(left, stats, width))
        .unwrap_or_else(|| truncate_spans(left_min.clone(), width));
    frame.render_widget(Paragraph::new(Line::from(line)).style(Theme::base()), rect);
}

fn render_toast(frame: &mut Frame, toast: &Toast, rect: Rect) {
    if rect.width == 0 {
        return;
    }
    let (icon, color) = match toast.level {
        NoticeLevel::Info => ("i", Theme::CYAN),
        NoticeLevel::Warn => ("!", Theme::AMBER),
        NoticeLevel::Error => ("✗", Theme::RED),
    };
    let clean = one_line(&toast.text, rect.width.saturating_sub(8) as usize);
    let w = (text_width(&clean) + 6).min(rect.width as usize) as u16;
    let crect = Rect {
        x: rect.x + rect.width.saturating_sub(w + 1),
        y: rect.y,
        width: w,
        height: 1,
    };
    clear_overlay_area(frame, crect);
    let line = Line::from(vec![
        Span::styled(
            format!(" {icon} "),
            Style::new()
                .fg(color)
                .bg(Theme::SURFACE_HI)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            truncate_width(&clean, w.saturating_sub(5) as usize),
            Style::new().fg(Theme::TEXT).bg(Theme::SURFACE_HI),
        ),
        Span::styled(" ", Style::new().bg(Theme::SURFACE_HI)),
    ]);
    frame.render_widget(
        Paragraph::new(line).style(Style::new().bg(Theme::SURFACE_HI)),
        crect,
    );
}

// ---------------------------------------------------------------------------
// Overlays
// ---------------------------------------------------------------------------

fn center_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

/// Clear an overlay rectangle and neutralize any double-width glyph straddling
/// its left edge (`rect.x - 1`) so ratatui's buffer diff does not skip the
/// overlay's left border cell (`rect.x`).
fn clear_overlay_area(frame: &mut Frame, rect: Rect) {
    if rect.x > 0 {
        let buf = frame.buffer_mut();
        let left_x = rect.x - 1;
        let max_y = rect.y.saturating_add(rect.height);
        for y in rect.y..max_y {
            if let Some(cell) = buf.cell_mut((left_x, y))
                && text_width(cell.symbol()) > 1
            {
                cell.set_symbol(" ");
            }
        }
    }
    frame.render_widget(Clear, rect);
}

fn modal_shell(
    frame: &mut Frame,
    area: Rect,
    width: u16,
    height: u16,
    title: &str,
    border: Color,
) -> Option<(Rect, Rect)> {
    let outer = center_rect(area, width, height);
    if outer.width < 8 || outer.height < 4 {
        return None;
    }
    clear_overlay_area(frame, outer);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border))
        .style(Theme::panel())
        .title(Line::from(Span::styled(
            format!(" {title} "),
            Style::new().fg(border).add_modifier(Modifier::BOLD),
        )));
    let inner = block.inner(outer);
    frame.render_widget(block, outer);
    Some((outer, inner))
}

fn render_overlay(frame: &mut Frame, app: &App, overlay: &mut Overlay, area: Rect) {
    match overlay {
        Overlay::Approval(m) => render_approval(frame, m, area),
        Overlay::Question(m) => render_question(frame, m, area),
        Overlay::Palette(p) => render_palette(frame, app, p, area),
        Overlay::Sessions(p) => render_sessions(frame, app, p, area),
        Overlay::Models(p) => render_models(frame, app, p, area),
        Overlay::Modes(p) => render_modes(frame, p, area),
        Overlay::Rewind(p) => render_rewind(frame, p, area),
        Overlay::Queue(m) => render_queue_modal(frame, m, area),
        Overlay::History(p) => render_history(frame, p, area),
        Overlay::Info(m) => render_info(frame, m, area),
    }
}

fn render_approval(frame: &mut Frame, m: &ApprovalModal, area: Rect) {
    let width = area.width.saturating_sub(8).clamp(44, 90);
    let max_height = area.height.saturating_sub(4).clamp(12, 24);
    let inner_w = width.saturating_sub(2) as usize;
    let max_content = max_height as usize - 2;
    let options_rows = 4usize; // blank + 3 options
    let hint_row = 1usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let req = &m.request;
    lines.push(Line::from(vec![
        Span::styled("Tool  ", Theme::faint()),
        Span::styled(
            req.tool.clone(),
            Style::new().fg(Theme::TEXT).add_modifier(Modifier::BOLD),
        ),
    ]));
    for l in wrap_plain(
        &format!("  {}", one_line(&req.summary, inner_w.saturating_mul(2))),
        inner_w,
    ) {
        lines.push(Line::from(Span::styled(
            l,
            Style::new().fg(Theme::TEXT_SOFT),
        )));
    }
    let prov = &req.provenance;
    let mut prov_spans = vec![
        Span::styled("Policy  ", Theme::faint()),
        Span::styled(prov.stage.clone(), Style::new().fg(Theme::AMBER)),
    ];
    if let Some(rule) = &prov.rule {
        prov_spans.push(Span::styled(format!(" · rule: {rule}"), Theme::muted()));
    }
    lines.push(Line::from(truncate_spans(prov_spans, inner_w)));
    if let Some(detail) = &prov.detail {
        for l in wrap_plain(
            &format!("  {}", one_line(detail, inner_w.saturating_mul(2))),
            inner_w,
        ) {
            lines.push(Line::from(Span::styled(l, Theme::muted())));
        }
    }
    lines.push(Line::default());

    // Build as many preview/output rows as fit while reserving the option rows.
    let preview_limit = max_content.saturating_sub(lines.len() + options_rows + hint_row);
    if preview_limit > 0 {
        let detail = if let Some(preview) = &req.preview {
            sanitize_text(preview)
        } else {
            sanitize_text(&serde_json::to_string_pretty(&req.arguments).unwrap_or_default())
        };
        let detail_lines: Vec<&str> = detail.lines().collect();
        let mut added = 0usize;
        for raw in &detail_lines {
            if added >= preview_limit {
                break;
            }
            let style = if req.preview.is_some() {
                let t = raw.trim_start();
                if t.starts_with('+') {
                    Style::new().fg(Theme::GREEN)
                } else if t.starts_with('-') {
                    Style::new().fg(Theme::RED)
                } else {
                    Style::new().fg(Theme::TEXT_SOFT)
                }
            } else {
                Style::new().fg(Theme::TEXT_SOFT)
            };
            for wl in wrap_plain(raw, inner_w.saturating_sub(4)) {
                if added >= preview_limit {
                    break;
                }
                lines.push(Line::from(vec![
                    Span::styled("  │ ", Theme::faint()),
                    Span::styled(wl, style),
                ]));
                added += 1;
            }
        }
        if added < detail_lines.len()
            && lines.len() < max_content.saturating_sub(options_rows + hint_row)
        {
            lines.push(Line::from(Span::styled(
                format!(
                    "  … {} hidden",
                    counted(
                        detail_lines.len().saturating_sub(added),
                        "more line",
                        "more lines"
                    )
                ),
                Theme::faint(),
            )));
        }
    }
    lines.truncate(
        max_content
            .saturating_sub(options_rows + hint_row)
            .max(lines.len().min(6)),
    );
    lines.push(Line::default());
    for (i, (_key, label, _choice)) in ApprovalModal::OPTIONS.iter().enumerate() {
        let selected = i == m.selected;
        let mut spans = vec![
            Span::styled(
                format!("  {}. ", i + 1),
                if selected {
                    Style::new()
                        .fg(Theme::BG)
                        .bg(Theme::ACCENT)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(Theme::ACCENT)
                },
            ),
            Span::styled(
                (*label).to_string(),
                if selected {
                    Style::new()
                        .fg(Theme::TEXT)
                        .bg(Theme::SURFACE_HI)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(Theme::TEXT_SOFT)
                },
            ),
        ];
        if selected {
            let used = spans_width(&spans);
            if used < inner_w {
                spans.push(Span::styled(
                    " ".repeat(inner_w - used),
                    Style::new().bg(Theme::SURFACE_HI),
                ));
            }
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(Span::styled(
        truncate_width(
            "↑↓ select · Enter confirm · 1/2/3 or y/s/n · Esc deny",
            inner_w,
        ),
        Theme::faint(),
    )));
    let height = (lines.len() + 2).clamp(10, max_height as usize) as u16;
    let Some((_outer, inner)) = modal_shell(
        frame,
        area,
        width,
        height,
        "Permission required",
        Theme::AMBER,
    ) else {
        return;
    };
    frame.render_widget(
        Paragraph::new(Text::from(lines)).style(Theme::panel()),
        inner,
    );
}

fn render_question(frame: &mut Frame, m: &QuestionModal, area: Rect) {
    let width = area.width.saturating_sub(8).clamp(44, 80);
    let height = (area.height.saturating_sub(6)).clamp(10, 22);
    let Some((_outer, inner)) = modal_shell(frame, area, width, height, "Question", Theme::CYAN)
    else {
        return;
    };
    let w = inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    for l in wrap_plain(&sanitize_text(&m.request.question), w.saturating_sub(2)) {
        lines.push(Line::from(Span::styled(
            l,
            Style::new().fg(Theme::TEXT).add_modifier(Modifier::BOLD),
        )));
    }
    lines.push(Line::default());
    if m.custom {
        let before = format!("  › {}", m.input);
        for (i, l) in wrap_plain(&before, w.saturating_sub(1))
            .into_iter()
            .enumerate()
        {
            let _ = i;
            lines.push(Line::from(Span::styled(l, Style::new().fg(Theme::TEXT))));
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            truncate_width("Enter submit · Esc back", w),
            Theme::faint(),
        )));
    } else {
        let mut options = m.request.options.clone();
        if m.request.allow_free_text {
            options.push("Other… (type an answer)".into());
        }
        for (i, opt) in options.iter().enumerate() {
            let selected = i == m.selected;
            let text = format!("  {}. {}", i + 1, one_line(opt, w.saturating_sub(8)));
            if selected {
                let mut spans = vec![Span::styled(
                    text,
                    Style::new()
                        .fg(Theme::TEXT)
                        .bg(Theme::SURFACE_HI)
                        .add_modifier(Modifier::BOLD),
                )];
                let used = spans_width(&spans);
                if used < w {
                    spans.push(Span::styled(
                        " ".repeat(w - used),
                        Style::new().bg(Theme::SURFACE_HI),
                    ));
                }
                lines.push(Line::from(spans));
            } else {
                lines.push(Line::from(Span::styled(
                    text,
                    Style::new().fg(Theme::TEXT_SOFT),
                )));
            }
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            truncate_width(
                "↑↓ select · Enter confirm · 1-9 quick pick · Esc dismiss",
                w,
            ),
            Theme::faint(),
        )));
    }
    lines.truncate(inner.height as usize);
    frame.render_widget(
        Paragraph::new(Text::from(lines)).style(Theme::panel()),
        inner,
    );
}

fn render_palette(frame: &mut Frame, app: &App, p: &PaletteState, area: Rect) {
    let width = area.width.saturating_sub(8).clamp(44, 74);
    let height = area.height.saturating_sub(4).clamp(10, 20);
    let Some((_outer, inner)) = modal_shell(frame, area, width, height, "Commands", Theme::ACCENT)
    else {
        return;
    };
    let w = inner.width as usize;
    let results = app.palette_commands(&p.query);
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            "› ",
            Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(p.query.clone(), Style::new().fg(Theme::TEXT)),
        Span::styled("█", Style::new().fg(Theme::ACCENT)),
    ]));
    lines.push(Line::from(Span::styled("─".repeat(w), Theme::faint())));
    let list_rows = (inner.height as usize).saturating_sub(3);
    if results.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No matching commands",
            Theme::muted(),
        )));
    }
    lines.extend(command_rows(&results, p.selected, list_rows, w));
    lines.push(picker_footer("↑↓ choose · Enter run · Esc close", w));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).style(Theme::panel()),
        inner,
    );
}

fn picker_lines<T, F>(p: &PickerState<T>, inner_h: usize, mut render: F) -> Vec<Line<'static>>
where
    F: FnMut(&T, bool, usize) -> Line<'static>,
{
    let list_rows = inner_h.saturating_sub(4);
    let mut lines = Vec::new();
    if p.items.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("  {}", p.empty_text),
            Theme::muted(),
        )));
        return lines;
    }
    lines.push(Line::from(vec![
        Span::styled(
            "› ",
            Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(p.query.clone(), Style::new().fg(Theme::TEXT)),
        Span::styled("█", Style::new().fg(Theme::ACCENT)),
    ]));
    lines.push(Line::from(Span::styled("─".repeat(20), Theme::faint())));
    if p.filtered.is_empty() {
        lines.push(Line::from(Span::styled("  No matches", Theme::muted())));
    }
    // Keep the selected row visible.
    let start = if p.selected >= list_rows {
        p.selected + 1 - list_rows
    } else {
        0
    };
    for (row, &idx) in p.filtered.iter().enumerate().skip(start).take(list_rows) {
        let (_, value) = &p.items[idx];
        lines.push(render(value, row == p.selected, 0));
    }
    lines
}

fn picker_footer(text: &str, width: usize) -> Line<'static> {
    Line::from(Span::styled(truncate_width(text, width), Theme::faint()))
}

fn select_row(spans: Vec<Span<'static>>, selected: bool, width: usize) -> Line<'static> {
    if selected {
        let mut spans: Vec<Span<'static>> = spans
            .into_iter()
            .map(|s| {
                let mut st = s.style;
                st = st.bg(Theme::SURFACE_HI);
                if st.fg.is_none() {
                    st = st.fg(Theme::TEXT);
                }
                Span::styled(s.content, st.add_modifier(Modifier::BOLD))
            })
            .collect();
        if spans.is_empty() {
            spans.push(Span::raw(" "));
        }
        let used = spans_width(&spans);
        if used < width {
            spans.push(Span::styled(
                " ".repeat(width - used),
                Style::new().bg(Theme::SURFACE_HI),
            ));
        }
        Line::from(spans)
    } else {
        Line::from(spans)
    }
}

fn render_sessions(frame: &mut Frame, app: &App, p: &PickerState<SessionSummary>, area: Rect) {
    let width = area.width.saturating_sub(8).clamp(50, 86);
    let height = area.height.saturating_sub(6).clamp(10, 22);
    let Some((_outer, inner)) = modal_shell(frame, area, width, height, &p.title, Theme::ACCENT)
    else {
        return;
    };
    let w = inner.width as usize;
    let now = app.now_ms();
    let mut lines = picker_lines(p, inner.height as usize, |s, sel, _| {
        let clean_title = sanitize_text(&s.title);
        let title = if clean_title.trim().is_empty() {
            "untitled"
        } else {
            clean_title.as_str()
        };
        let mut spans = vec![
            Span::raw(if sel { "▸ " } else { "  " }),
            Span::styled(truncate_width(title, 28), Style::new().fg(Theme::TEXT)),
        ];
        spans.push(Span::styled(format!("  #{}", s.id.short()), Theme::faint()));
        spans.push(Span::styled(
            format!(
                "  {}/{}",
                sanitize_text(&s.provider),
                sanitize_text(&s.model)
            ),
            Theme::muted(),
        ));
        spans.push(Span::styled(
            format!("  {}", relative_time(s.updated_at, now)),
            Theme::faint(),
        ));
        if s.id == app.session.meta.id {
            spans.push(Span::styled("  ✓ current", Style::new().fg(Theme::GREEN)));
        }
        select_row(spans, sel, w)
    });
    if let Some(s) = p.current() {
        lines.push(picker_footer("", w));
        lines.push(picker_footer(
            &format!("cwd: {}", display_cwd(&sanitize_text(&s.cwd))),
            w,
        ));
        let clean_preview = sanitize_text(&s.preview);
        let footer = if clean_preview.is_empty() {
            "Enter open · Esc close".to_string()
        } else {
            format!("preview: {clean_preview} · Enter open")
        };
        lines.push(picker_footer(&footer, w));
    } else {
        lines.push(picker_footer("Enter open · Esc close", w));
    }
    frame.render_widget(
        Paragraph::new(Text::from(lines)).style(Theme::panel()),
        inner,
    );
}

fn render_models(frame: &mut Frame, app: &App, p: &PickerState<ModelChoice>, area: Rect) {
    let width = area.width.saturating_sub(8).clamp(46, 78);
    let height = area.height.saturating_sub(6).clamp(9, 20);
    let Some((_outer, inner)) = modal_shell(frame, area, width, height, &p.title, Theme::ACCENT)
    else {
        return;
    };
    let w = inner.width as usize;
    let mut lines = picker_lines(p, inner.height as usize, |m, sel, _| {
        let mut spans = vec![
            Span::raw(if sel { "▸ " } else { "  " }),
            Span::styled(m.provider.clone(), Style::new().fg(Theme::MUTED)),
            Span::styled("/", Theme::faint()),
            Span::styled(m.model.id.clone(), Style::new().fg(Theme::TEXT)),
            Span::styled(
                format!("  {}k ctx", m.model.context_window / 1000),
                Theme::faint(),
            ),
            Span::styled(
                m.model
                    .display_name
                    .as_ref()
                    .map(|d| format!("  {d}"))
                    .unwrap_or_default(),
                Theme::muted(),
            ),
        ];
        if m.provider == app.session.meta.provider && m.model.id == app.session.meta.model {
            spans.push(Span::styled("  ✓ active", Style::new().fg(Theme::GREEN)));
        }
        select_row(spans, sel, w)
    });
    lines.push(picker_footer(
        if !app.manages_providers {
            "Filter · Enter switch · Esc close"
        } else if w < 65 {
            "Enter switch · ^D default · ^N connect"
        } else {
            "Filter · Enter switch · Ctrl+D default · Ctrl+N connect · Esc close"
        },
        w,
    ));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).style(Theme::panel()),
        inner,
    );
}

fn render_modes(frame: &mut Frame, p: &PickerState<PermissionMode>, area: Rect) {
    let width = area.width.saturating_sub(8).clamp(50, 80);
    let height = 10.min(area.height.saturating_sub(2));
    let Some((_outer, inner)) = modal_shell(frame, area, width, height, &p.title, Theme::ACCENT)
    else {
        return;
    };
    let w = inner.width as usize;
    let mut lines = picker_lines(p, inner.height as usize, |mode, sel, _| {
        let spans = vec![
            Span::raw(if sel { "▸ " } else { "  " }),
            Span::styled(
                format!("{:<13}", Theme::mode_label(*mode)),
                Style::new()
                    .fg(Theme::mode_color(*mode))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(Theme::mode_description(*mode), Theme::muted()),
        ];
        select_row(spans, sel, w)
    });
    lines.push(picker_footer(
        "↑↓ select · Enter switch mode · Esc close",
        w,
    ));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).style(Theme::panel()),
        inner,
    );
}

fn render_rewind(frame: &mut Frame, p: &PickerState<RewindChoice>, area: Rect) {
    let width = area.width.saturating_sub(8).clamp(50, 86);
    let height = area.height.saturating_sub(6).clamp(10, 22);
    let Some((_outer, inner)) = modal_shell(frame, area, width, height, &p.title, Theme::AMBER)
    else {
        return;
    };
    let w = inner.width as usize;
    let mut lines = picker_lines(p, inner.height as usize, |r, sel, _| {
        let spans = vec![
            Span::raw(if sel { "▸ " } else { "  " }),
            Span::styled("↺ ", Style::new().fg(Theme::AMBER)),
            Span::styled(r.label.clone(), Style::new().fg(Theme::TEXT)),
            Span::styled(format!("  {}", r.preview), Theme::muted()),
        ];
        select_row(spans, sel, w)
    });
    lines.push(picker_footer("", w));
    lines.push(picker_footer(
        "Drops the chosen message and everything after it on this branch; restores tracked file edits",
        w,
    ));
    lines.push(picker_footer(
        "and foreground shell snapshots (external effects not reverted). Ctrl+P preview · Enter confirm · Esc cancel",
        w,
    ));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).style(Theme::panel()),
        inner,
    );
}

fn render_history(frame: &mut Frame, p: &PickerState<String>, area: Rect) {
    let width = area.width.saturating_sub(8).clamp(44, 82);
    let height = area.height.saturating_sub(6).clamp(9, 20);
    let Some((_outer, inner)) = modal_shell(frame, area, width, height, &p.title, Theme::ACCENT)
    else {
        return;
    };
    let w = inner.width as usize;
    let mut lines = picker_lines(p, inner.height as usize, |h, sel, _| {
        let spans = vec![
            Span::raw(if sel { "▸ " } else { "  " }),
            Span::styled(
                one_line(h, w.saturating_sub(3)),
                Style::new().fg(Theme::TEXT),
            ),
        ];
        select_row(spans, sel, w)
    });
    lines.push(picker_footer(
        "Type to filter · Enter insert into editor · Esc close",
        w,
    ));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).style(Theme::panel()),
        inner,
    );
}

fn render_queue_modal(frame: &mut Frame, m: &QueueModal, area: Rect) {
    let width = area.width.saturating_sub(8).clamp(46, 82);
    let height = area.height.saturating_sub(6).clamp(9, 20);
    let Some((_outer, inner)) =
        modal_shell(frame, area, width, height, "Queued messages", Theme::AMBER)
    else {
        return;
    };
    let w = inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    if m.items.is_empty() {
        lines.push(Line::from(Span::styled("  Queue is empty", Theme::muted())));
    }
    let rows = inner.height as usize - 2;
    let start = if m.selected >= rows {
        m.selected + 1 - rows
    } else {
        0
    };
    for (i, entry) in m.items.iter().enumerate().skip(start).take(rows) {
        let sel = i == m.selected;
        let badge_style = if entry.kind == "steer" {
            Style::new().fg(Theme::CYAN)
        } else {
            Style::new().fg(Theme::AMBER)
        };
        let spans = vec![
            Span::raw(if sel { "▸ " } else { "  " }),
            Span::styled(format!("[{}] ", entry.kind), badge_style),
            Span::styled(
                one_line(&entry.text, w.saturating_sub(14)),
                Style::new().fg(Theme::TEXT),
            ),
        ];
        lines.push(select_row(spans, sel, w));
    }
    while lines.len() < inner.height as usize - 1 {
        lines.push(Line::default());
    }
    lines.push(Line::from(Span::styled(
        truncate_width("↑↓ select · Enter send now · Delete remove · Esc close", w),
        Theme::faint(),
    )));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).style(Theme::panel()),
        inner,
    );
}

fn render_info(frame: &mut Frame, m: &mut InfoModal, area: Rect) {
    let width = area.width.saturating_sub(8).clamp(50, 88).min(area.width);
    let inner_w = width.saturating_sub(2) as usize;
    let raw_output_modal = matches!(m.title.as_str(), "Shell output" | "Workspace diff")
        || m.title.starts_with("Skill: ");
    let mut rendered: Vec<Line<'static>> = Vec::new();
    for raw in &m.lines {
        let clean = sanitize_text(raw);
        if !raw_output_modal && let Some(rest) = clean.strip_prefix("## ") {
            rendered.push(Line::from(Span::styled(
                rest.to_string(),
                Style::new().fg(Theme::ACCENT).add_modifier(Modifier::BOLD),
            )));
            continue;
        }
        if clean.trim().is_empty() {
            rendered.push(Line::default());
            continue;
        }
        let mut prefix = Vec::new();
        let mut indent = 0;
        let body: String = if !raw_output_modal && let Some((label, desc)) = clean.split_once('\t')
        {
            if inner_w >= 49 && text_width(label) <= 21 {
                prefix.push(Span::styled(format!("  {label:<22}"), Theme::base()));
                indent = 24;
            } else {
                rendered.extend(wrap_spans(
                    vec![Span::styled(label.to_string(), Theme::base())],
                    inner_w,
                    vec![],
                    vec![],
                ));
                indent = 2;
                prefix.push(Span::raw("  "));
            }
            desc.replace('\t', "    ")
        } else {
            clean.replace('\t', "    ")
        };
        rendered.extend(wrap_spans(
            vec![Span::styled(body, Theme::muted())],
            inner_w,
            prefix,
            vec![Span::raw(" ".repeat(indent))],
        ));
    }
    let max_inner = area.height.saturating_sub(4).saturating_sub(2).clamp(6, 22) as usize;
    let rows = max_inner.saturating_sub(1);
    let total = rendered.len();
    let scrollable = total > rows;
    let scroll = m.scroll.min(total.saturating_sub(rows));
    m.scroll = scroll;
    let visible: Vec<Line<'static>> = rendered.into_iter().skip(scroll).take(rows).collect();
    let mut all = visible;
    let hint = if scrollable && inner_w < 42 {
        shortcut_line(
            inner_w,
            &[
                "↑↓ scroll",
                "Esc close",
                &format!("{}/{}", scroll + 1, total),
            ],
        )
    } else if scrollable {
        format!(
            "↑↓ scroll · Esc close  (lines {}-{} of {})",
            scroll + 1,
            (scroll + rows).min(total),
            total
        )
    } else {
        "Esc close".to_string()
    };
    all.push(Line::from(Span::styled(
        truncate_width(&hint, inner_w),
        Theme::faint(),
    )));
    let height = (all.len() + 2).min(area.height as usize).max(6) as u16;
    let Some((_outer, inner)) = modal_shell(frame, area, width, height, &m.title, Theme::ACCENT)
    else {
        return;
    };
    frame.render_widget(Paragraph::new(Text::from(all)).style(Theme::panel()), inner);
}
