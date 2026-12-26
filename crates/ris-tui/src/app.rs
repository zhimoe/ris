//! The TUI application state machine. Synchronous and I/O-free: key events,
//! runtime events and action results update `App`; host calls are emitted as
//! `TuiAction`s and executed by the run loop.

use crate::command::{
    COMMANDS, ParsedGoalCommand, SlashCommand, canonical_command, filter_commands, find_command,
    parse_goal_args, parse_slash, search_commands,
};
use crate::host::{ActionResult, TuiAction};
use crate::text::{format_tokens, slice_columns, text_width};
use crate::theme::Theme;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ris_wire::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MAX_HISTORY: usize = 500;

#[derive(Clone, Debug)]
pub struct TuiOptions {
    pub history_path: Option<PathBuf>,
    pub sidebar: bool,
    pub mouse: bool,
}

impl Default for TuiOptions {
    fn default() -> Self {
        Self {
            history_path: None,
            sidebar: false,
            mouse: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SessionView {
    pub meta: SessionMeta,
    pub items: Vec<Item>,
    pub queue: QueueState,
    pub context: ContextUsage,
    pub git_branch: Option<String>,
    pub last_seq: u64,
    pub active_goal: Option<GoalState>,
}

impl SessionView {
    pub fn from_snapshot(s: SessionSnapshot) -> Self {
        Self {
            meta: s.meta,
            items: s.items,
            queue: s.queue,
            context: s.context,
            git_branch: s.git_branch,
            last_seq: s.last_seq,
            active_goal: s.active_goal,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ScrollState {
    pub follow: bool,
    pub top: usize,
    pub max: usize,
    pub new_output: bool,
}

impl Default for ScrollState {
    fn default() -> Self {
        Self {
            follow: true,
            top: 0,
            max: 0,
            new_output: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub text: String,
    pub level: NoticeLevel,
    pub until: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClickTarget {
    Turn(ItemId),
    Item(ItemId),
    Group(ItemId),
}

#[derive(Clone, Debug, Default)]
pub struct TranscriptView {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub lines: Vec<String>,
    pub click_targets: Vec<Option<ClickTarget>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionPoint {
    pub line: usize,
    pub col: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextSelection {
    pub anchor: SelectionPoint,
    pub focus: SelectionPoint,
}

impl TextSelection {
    pub fn ordered(&self) -> (SelectionPoint, SelectionPoint) {
        if (self.anchor.line, self.anchor.col) <= (self.focus.line, self.focus.col) {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }
}

#[derive(Clone, Debug)]
pub struct PickerState<T> {
    pub title: String,
    pub items: Vec<(String, T)>,
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub query: String,
    pub empty_text: String,
}

impl<T> PickerState<T> {
    pub fn new(
        title: impl Into<String>,
        items: Vec<(String, T)>,
        empty_text: impl Into<String>,
    ) -> Self {
        let mut s = Self {
            title: title.into(),
            items,
            filtered: Vec::new(),
            selected: 0,
            query: String::new(),
            empty_text: empty_text.into(),
        };
        s.refilter();
        s
    }

    pub fn set_items(&mut self, items: Vec<(String, T)>) {
        self.items = items;
        self.selected = 0;
        self.refilter();
    }

    pub fn refilter(&mut self) {
        let tokens: Vec<String> = self
            .query
            .to_lowercase()
            .split_whitespace()
            .map(String::from)
            .collect();
        self.filtered = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, (key, _))| {
                let k = key.to_lowercase();
                tokens.iter().all(|t| k.contains(t))
            })
            .map(|(i, _)| i)
            .collect();
        if self.selected >= self.filtered.len() {
            self.selected = self.filtered.len().saturating_sub(1);
        }
        if self.filtered.is_empty() {
            self.selected = 0;
        }
    }

    pub fn move_up(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
        }
    }

    pub fn move_down(&mut self) {
        if !self.filtered.is_empty() && self.selected + 1 < self.filtered.len() {
            self.selected += 1;
        }
    }

    pub fn current(&self) -> Option<&T> {
        self.filtered
            .get(self.selected)
            .and_then(|i| self.items.get(*i))
            .map(|(_, v)| v)
    }
}

#[derive(Clone, Debug)]
pub struct ModelChoice {
    pub provider: String,
    pub model: ModelInfo,
}

impl ModelChoice {
    pub fn label(&self) -> String {
        format!("{}/{}", self.provider, self.model.id)
    }
}

#[derive(Clone, Debug)]
pub struct RewindChoice {
    pub entry_id: EntryId,
    pub label: String,
    pub preview: String,
}

#[derive(Clone, Debug)]
pub struct QueueEntry {
    pub queue_id: String,
    pub kind: &'static str,
    pub text: String,
    pub has_images: bool,
    pub has_schema: bool,
}

#[derive(Clone, Debug)]
pub struct ApprovalModal {
    pub request: ApprovalRequest,
    pub selected: usize,
}

impl ApprovalModal {
    pub const OPTIONS: [(&'static str, &'static str, ApprovalChoice); 3] = [
        ("1", "Allow once", ApprovalChoice::AllowOnce),
        (
            "2",
            "Allow for session (same scope)",
            ApprovalChoice::AllowSession,
        ),
        ("3", "Deny", ApprovalChoice::Deny),
    ];
}

#[derive(Clone, Debug)]
pub struct QuestionModal {
    pub request: QuestionRequest,
    pub selected: usize,
    pub custom: bool,
    pub input: String,
}

#[derive(Clone, Debug)]
pub struct PaletteState {
    pub query: String,
    pub selected: usize,
}

#[derive(Clone, Debug)]
pub struct QueueModal {
    pub items: Vec<QueueEntry>,
    pub selected: usize,
}

#[derive(Clone, Debug)]
pub struct InfoModal {
    pub title: String,
    pub lines: Vec<String>,
    pub scroll: usize,
}

#[derive(Clone, Debug)]
pub enum Overlay {
    Approval(ApprovalModal),
    Question(QuestionModal),
    Palette(PaletteState),
    Sessions(PickerState<SessionSummary>),
    Models(PickerState<ModelChoice>),
    Modes(PickerState<PermissionMode>),
    Rewind(PickerState<RewindChoice>),
    Queue(QueueModal),
    History(PickerState<String>),
    Info(InfoModal),
}

pub enum ListNav {
    Up,
    Down,
    Enter,
    Cancel,
    Edited,
    Ignored,
}

pub fn list_nav<T>(picker: &mut PickerState<T>, key: KeyEvent) -> ListNav {
    match key.code {
        KeyCode::Up => {
            picker.move_up();
            ListNav::Edited
        }
        KeyCode::Down => {
            picker.move_down();
            ListNav::Edited
        }
        KeyCode::Enter => ListNav::Enter,
        KeyCode::Esc => ListNav::Cancel,
        KeyCode::Backspace => {
            picker.query.pop();
            picker.refilter();
            ListNav::Edited
        }
        KeyCode::Char(c)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            picker.query.push(c);
            picker.refilter();
            ListNav::Edited
        }
        _ => ListNav::Ignored,
    }
}

pub struct App {
    pub session: SessionView,
    pub input: crate::editor::EditorState,
    pub overlay: Option<Overlay>,
    /// Requests waiting to be shown (approval/question modal FIFO).
    pub pending_approvals: VecDeque<ApprovalRequest>,
    pub pending_questions: VecDeque<QuestionRequest>,
    /// Deferred info modal queued when an Approval or Question modal is open.
    pub deferred_info_modal: Option<InfoModal>,
    pub running: bool,
    pub turn_started_at: Option<Instant>,
    pub activity: String,
    pub verbose_tools: bool,
    pub show_thinking: bool,
    pub expanded_turns: HashSet<ItemId>,
    pub expanded_items: HashSet<ItemId>,
    pub sidebar: bool,
    pub providers: Vec<ProviderModels>,
    pub models: Vec<ModelChoice>,
    pub sessions: Vec<SessionSummary>,
    pub scroll: ScrollState,
    pub toast: Option<Toast>,
    pub spinner_tick: usize,
    pub revs: HashMap<ItemId, u64>,
    pub next_rev: u64,
    pub dirty: bool,
    /// Set when the next frame should render immediately (keys/modals).
    pub immediate: bool,
    pub should_quit: bool,
    pub connect_request: Option<String>,
    pub manages_providers: bool,
    pub last_ctrl_c: Option<Instant>,
    pub pending_submit_text: Option<String>,
    pub slash_selected: usize,
    pub viewport_height: usize,
    pub transcript_view: TranscriptView,
    pub selection: Option<TextSelection>,
    /// Set after a mouse selection is released; the event loop copies it to
    /// the system clipboard without coupling the reducer to system I/O.
    pub clipboard: Option<String>,
    pub server_time_offset_ms: i64,
    history_path: Option<PathBuf>,
    outbox: Vec<TuiAction>,
}

impl App {
    pub fn new(initial: SessionSnapshot, models: ModelsResponse, options: TuiOptions) -> Self {
        let mut history = Vec::new();
        if let Some(path) = &options.history_path
            && let Ok(text) = std::fs::read_to_string(path)
        {
            for line in text
                .lines()
                .rev()
                .take(MAX_HISTORY)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                if let Ok(s) = serde_json::from_str::<String>(line)
                    && !s.trim().is_empty()
                {
                    history.push(s);
                }
            }
        }
        let model_choices = flatten_models(&models);
        let providers = models.providers;
        let mut app = Self {
            session: SessionView::from_snapshot_placeholder(),
            input: crate::editor::EditorState::new(),
            overlay: None,
            pending_approvals: VecDeque::new(),
            pending_questions: VecDeque::new(),
            deferred_info_modal: None,
            running: false,
            turn_started_at: None,
            activity: String::new(),
            verbose_tools: false,
            show_thinking: false,
            expanded_turns: HashSet::new(),
            expanded_items: HashSet::new(),
            sidebar: options.sidebar,
            providers,
            models: model_choices,
            sessions: Vec::new(),
            scroll: ScrollState::default(),
            toast: None,
            spinner_tick: 0,
            revs: HashMap::new(),
            next_rev: 1,
            dirty: true,
            immediate: true,
            should_quit: false,
            connect_request: None,
            manages_providers: true,
            last_ctrl_c: None,
            pending_submit_text: None,
            slash_selected: 0,
            viewport_height: 24,
            transcript_view: TranscriptView::default(),
            selection: None,
            clipboard: None,
            server_time_offset_ms: 0,
            history_path: options.history_path,
            outbox: Vec::new(),
        };
        app.input.history = history;
        app.apply_snapshot_initial(initial);
        app
    }

    fn apply_snapshot_initial(&mut self, snap: SessionSnapshot) {
        self.session = SessionView::from_snapshot(snap.clone());
        self.running = snap.running;
        self.turn_started_at = if snap.running {
            Some(Instant::now())
        } else {
            None
        };
        self.activity = if snap.running {
            "Working…".into()
        } else {
            String::new()
        };
        self.pending_approvals = snap.pending.approvals.into_iter().collect();
        self.pending_questions = snap.pending.questions.into_iter().collect();
        self.expanded_turns.clear();
        self.expanded_items.clear();
        self.rebuild_revs();
        let id = self.session.meta.id.clone();
        let after = self.session.last_seq;
        self.outbox.push(TuiAction::Subscribe {
            session_id: id,
            after_seq: after,
        });
        self.present_next_modal();
    }

    pub fn emit(&mut self, action: TuiAction) {
        self.outbox.push(action);
    }

    pub fn take_actions(&mut self) -> Vec<TuiAction> {
        std::mem::take(&mut self.outbox)
    }

    pub fn is_animating(&self) -> bool {
        self.running || self.toast.is_some() || self.pending_submit_text.is_some() && self.running
    }

    pub fn now_ms(&self) -> i64 {
        now_ms() - self.server_time_offset_ms
    }

    pub fn session_id(&self) -> SessionId {
        self.session.meta.id.clone()
    }

    fn rebuild_revs(&mut self) {
        self.revs.clear();
        for item in &self.session.items {
            let rev = self.next_rev;
            self.next_rev += 1;
            self.revs.insert(item.id.clone(), rev);
        }
    }

    fn bump_rev(&mut self, id: &ItemId) {
        let rev = self.next_rev;
        self.next_rev += 1;
        self.revs.insert(id.clone(), rev);
    }

    pub fn item_rev(&self, id: &ItemId) -> u64 {
        self.revs.get(id).copied().unwrap_or(0)
    }

    // ---------------------------------------------------------------------
    // Feedback
    // ---------------------------------------------------------------------

    pub fn toast(&mut self, level: NoticeLevel, text: impl Into<String>) {
        let secs = match level {
            NoticeLevel::Error => 6,
            NoticeLevel::Warn => 4,
            NoticeLevel::Info => 2,
        };
        self.toast = Some(Toast {
            text: text.into(),
            level,
            until: Instant::now() + Duration::from_secs(secs),
        });
        self.dirty = true;
    }

    pub fn on_tick(&mut self) {
        self.spinner_tick = self.spinner_tick.wrapping_add(1);
        if let Some(t) = &self.toast
            && Instant::now() >= t.until
        {
            self.toast = None;
            self.dirty = true;
        }
    }

    // ---------------------------------------------------------------------
    // Slash autocomplete
    // ---------------------------------------------------------------------

    pub fn slash_suggestions(&self) -> Vec<&'static SlashCommand> {
        if self.input.slash_dismissed {
            return Vec::new();
        }
        let t = self.input.text.trim_start();
        let Some(body) = t.strip_prefix('/') else {
            return Vec::new();
        };
        if body.chars().any(|c| c.is_whitespace()) {
            return Vec::new();
        }
        self.visible_commands(filter_commands(body))
    }

    fn visible_commands(
        &self,
        mut commands: Vec<&'static SlashCommand>,
    ) -> Vec<&'static SlashCommand> {
        commands
            .retain(|c| self.manages_providers || !matches!(c.name, "connect" | "diff" | "memory"));
        commands
    }

    pub(crate) fn palette_commands(&self, query: &str) -> Vec<&'static SlashCommand> {
        self.visible_commands(search_commands(query))
    }

    pub fn slash_selected_command(&self) -> Option<&'static SlashCommand> {
        let sugg = self.slash_suggestions();
        if sugg.is_empty() {
            None
        } else {
            Some(sugg[self.slash_selected.min(sugg.len() - 1)])
        }
    }

    fn clamp_slash(&mut self) {
        let n = self.slash_suggestions().len();
        if n == 0 {
            self.slash_selected = 0;
        } else if self.slash_selected >= n {
            self.slash_selected = n - 1;
        }
    }

    // ---------------------------------------------------------------------
    // Terminal input
    // ---------------------------------------------------------------------

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.dirty = true;
        self.immediate = true;
        if key.kind == ratatui::crossterm::event::KeyEventKind::Release {
            return;
        }
        self.selection = None;
        // Ctrl+C is always global.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            self.handle_ctrl_c();
            return;
        }
        if self.overlay.is_some() {
            self.handle_overlay_key(key);
            return;
        }
        self.handle_main_key(key);
    }

    fn handle_ctrl_c(&mut self) {
        if self.running {
            self.emit(TuiAction::Cancel {
                session_id: self.session_id(),
            });
            self.activity = "Cancelling…".into();
            return;
        }
        if self.overlay.is_some() {
            self.overlay = None;
            self.present_next_modal();
            return;
        }
        if !self.input.is_empty() {
            self.input.clear();
            self.slash_selected = 0;
            return;
        }
        let now = Instant::now();
        if let Some(last) = self.last_ctrl_c {
            if now.duration_since(last) < Duration::from_millis(1500) {
                self.should_quit = true;
            } else {
                self.last_ctrl_c = Some(now);
                self.toast(NoticeLevel::Info, "Press Ctrl+C again to exit");
            }
        } else {
            self.last_ctrl_c = Some(now);
            self.toast(NoticeLevel::Info, "Press Ctrl+C again to exit");
        }
    }

    fn handle_main_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        // Ctrl+J newline (some terminals deliver it as a control char).
        if ctrl && matches!(key.code, KeyCode::Char('j') | KeyCode::Char('J')) {
            self.input.insert_newline();
            self.clamp_slash();
            return;
        }
        match key.code {
            KeyCode::F(1) => {
                self.overlay = Some(Overlay::Info(topic_help("", self.manages_providers)));
                return;
            }
            KeyCode::Char('p') | KeyCode::Char('P') if ctrl => {
                self.overlay = Some(Overlay::Palette(PaletteState {
                    query: String::new(),
                    selected: 0,
                }));
                return;
            }
            KeyCode::BackTab => {
                self.cycle_mode();
                return;
            }
            KeyCode::Tab if shift => {
                self.cycle_mode();
                return;
            }
            KeyCode::Char('m') | KeyCode::Char('M') if alt && !ctrl => {
                if let Some(q) = self.session.queue.followups.first().cloned() {
                    self.promote_queued_entry(
                        q.id,
                        q.text,
                        !q.images.is_empty(),
                        q.output_schema.is_some(),
                    );
                } else {
                    self.toast(NoticeLevel::Info, "No queued messages to send");
                }
                return;
            }
            KeyCode::Char('o') | KeyCode::Char('O') if ctrl => {
                self.verbose_tools = !self.verbose_tools;
                self.toast(
                    NoticeLevel::Info,
                    if self.verbose_tools {
                        "Tool details expanded"
                    } else {
                        "Tool details collapsed"
                    },
                );
                return;
            }
            KeyCode::Char('t') | KeyCode::Char('T') if ctrl => {
                self.show_thinking = !self.show_thinking;
                self.toast(
                    NoticeLevel::Info,
                    if self.show_thinking {
                        "Thinking expanded"
                    } else {
                        "Thinking collapsed"
                    },
                );
                return;
            }
            KeyCode::Char('b') | KeyCode::Char('B') if ctrl => {
                self.sidebar = !self.sidebar;
                return;
            }
            KeyCode::Char('r') | KeyCode::Char('R') if ctrl => {
                if self.input.history.is_empty() {
                    self.toast(NoticeLevel::Info, "No input history yet");
                } else {
                    let items: Vec<(String, String)> = self
                        .input
                        .history
                        .iter()
                        .rev()
                        .map(|h| (h.clone(), h.clone()))
                        .collect();
                    self.overlay = Some(Overlay::History(PickerState::new(
                        "History",
                        items,
                        "No matching history",
                    )));
                }
                return;
            }
            KeyCode::PageUp => {
                self.scroll_by(-((self.viewport_height.saturating_sub(2)).max(5) as isize));
                return;
            }
            KeyCode::PageDown => {
                self.scroll_by((self.viewport_height.saturating_sub(2)).max(5) as isize);
                return;
            }
            KeyCode::Up if shift => {
                self.scroll_by(-3);
                return;
            }
            KeyCode::Down if shift => {
                self.scroll_by(3);
                return;
            }
            KeyCode::Esc => {
                let goal_running = self
                    .session
                    .active_goal
                    .as_ref()
                    .is_some_and(|g| g.status == GoalStatus::Running);
                if goal_running {
                    self.emit(TuiAction::StopGoal {
                        session_id: self.session_id(),
                    });
                    self.activity = "Stopping goal…".into();
                } else if self.running {
                    self.emit(TuiAction::Cancel {
                        session_id: self.session_id(),
                    });
                    self.activity = "Cancelling…".into();
                } else if !self.input.is_empty() {
                    self.input.slash_dismissed = true;
                }
                return;
            }
            KeyCode::Enter => {
                if shift || alt || ctrl {
                    self.input.insert_newline();
                    self.clamp_slash();
                } else if self.input.cursor > 0
                    && self.input.text[..self.input.cursor].ends_with('\\')
                {
                    // Backslash + Enter line continuation (works in legacy terminals like CMD.EXE).
                    self.input.backspace();
                    self.input.insert_newline();
                    self.clamp_slash();
                } else {
                    self.handle_enter(false);
                }
                return;
            }
            KeyCode::Tab => {
                if self.running && !self.input.text.trim_start().starts_with('/') {
                    self.handle_enter(true);
                } else if let Some(cmd) = self.slash_selected_command() {
                    let completion = if cmd.args.is_empty() {
                        format!("/{}", cmd.name)
                    } else {
                        format!("/{} ", cmd.name)
                    };
                    self.input.set_text(completion);
                    self.slash_selected = 0;
                } else if self.try_complete_at_mention() {
                    // Completed an `@file` reference in place.
                }
                return;
            }
            _ => {}
        }

        // Up/Down: slash suggestions, multiline movement, or history.
        if matches!(key.code, KeyCode::Up | KeyCode::Down) {
            let sugg_len = self.slash_suggestions().len();
            if sugg_len > 0 {
                if key.code == KeyCode::Up {
                    self.slash_selected = self.slash_selected.saturating_sub(1);
                } else {
                    self.slash_selected = (self.slash_selected + 1).min(sugg_len - 1);
                }
                return;
            }
            if key.code == KeyCode::Up {
                if !self.input.move_up()
                    && (self.input.history_pos.is_some() || self.input.is_empty())
                {
                    self.input.history_prev();
                }
            } else if !self.input.move_down() && self.input.history_pos.is_some() {
                self.input.history_next();
            }
            self.clamp_slash();
            return;
        }
        // Editing keys.
        match key.code {
            KeyCode::Backspace if alt => self.input.delete_word_back(),
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left if ctrl || alt => self.input.move_word_left(),
            KeyCode::Right if ctrl || alt => self.input.move_word_right(),
            KeyCode::Left => {
                if self.input.cursor == 0
                    && self.input.history_pos.is_none()
                    && self.input.is_empty()
                {
                } else {
                    self.input.move_left();
                }
            }
            KeyCode::Right => self.input.move_right(),
            KeyCode::Home if self.input.is_empty() => {
                self.scroll.top = 0;
                self.scroll.follow = self.scroll.max == 0;
            }
            KeyCode::End if self.input.is_empty() => {
                self.scroll.top = self.scroll.max;
                self.scroll.follow = true;
                self.scroll.new_output = false;
            }
            KeyCode::Home => self.input.move_home(),
            KeyCode::End => self.input.move_end(),
            KeyCode::Char('a') | KeyCode::Char('A') if ctrl => self.input.move_home(),
            KeyCode::Char('e') | KeyCode::Char('E') if ctrl => self.input.move_end(),
            KeyCode::Char('k') | KeyCode::Char('K') if ctrl => self.input.kill_to_end(),
            KeyCode::Char('u') | KeyCode::Char('U') if ctrl => self.input.kill_to_start(),
            KeyCode::Char('w') | KeyCode::Char('W') if ctrl => self.input.delete_word_back(),
            KeyCode::Char('b') | KeyCode::Char('B') if alt => self.input.move_word_left(),
            KeyCode::Char('f') | KeyCode::Char('F') if alt => self.input.move_word_right(),
            KeyCode::Char(c) if !ctrl && !alt => {
                self.input.insert_char(c);
                self.slash_selected = 0;
                self.clamp_slash();
            }
            _ => {}
        }
    }

    fn cycle_mode(&mut self) {
        let next = self.session.meta.mode.next();
        self.emit(TuiAction::SetMode {
            session_id: self.session_id(),
            mode: next,
        });
    }

    fn handle_enter(&mut self, queue: bool) {
        if self.input.text.trim().is_empty() {
            return;
        }
        let session_id = self.session_id();
        if queue && !self.input.text.trim_start().starts_with('/') {
            if !self.running {
                return;
            }
            let text = self.input.take_text();
            self.input.push_history(&text, MAX_HISTORY);
            self.write_history_line(&text);
            self.pending_submit_text = Some(text.clone());
            self.emit(TuiAction::Submit {
                session_id,
                req: SubmitRequest {
                    text,
                    images: vec![],
                    mode: SubmitMode::StartOrQueue,
                    client_id: None,
                    idempotency_key: None,
                    output_schema: None,
                },
            });
            return;
        }
        let trimmed = self.input.text.trim().to_string();
        // Local `!cmd` shell escape (does not invoke the model; blocked in Plan mode).
        if let Some(shell_cmd) = trimmed.strip_prefix('!') {
            let shell_cmd = shell_cmd.trim();
            if shell_cmd.is_empty() {
                self.toast(NoticeLevel::Error, "Usage: !<shell command>");
                return;
            }
            if self.session.meta.mode == PermissionMode::Plan {
                self.toast(
                    NoticeLevel::Warn,
                    "Local `!cmd` shell escape is blocked in Plan mode.",
                );
                return;
            }
            let full = self.input.take_text();
            self.input.push_history(&full, MAX_HISTORY);
            self.write_history_line(&full);
            self.toast(NoticeLevel::Info, format!("Running: {shell_cmd}"));
            self.emit(TuiAction::ShellEscape {
                session_id,
                command: shell_cmd.to_string(),
            });
            return;
        }
        // Slash commands run locally.
        if trimmed.starts_with('/') {
            let suggestions = self.slash_suggestions();
            let (name, args) = if !suggestions.is_empty() {
                let cmd = suggestions[self.slash_selected.min(suggestions.len() - 1)];
                (cmd.name.to_string(), String::new())
            } else {
                match parse_slash(&trimmed) {
                    Some((n, a)) => (n.to_ascii_lowercase(), a.to_string()),
                    None => {
                        self.toast(NoticeLevel::Error, "Empty command");
                        return;
                    }
                }
            };
            if find_command(&name).is_none() {
                self.toast(
                    NoticeLevel::Error,
                    format!("Unknown command `/{name}`. Type /help for the list."),
                );
                return;
            }
            let full = if args.is_empty() {
                format!("/{name}")
            } else {
                format!("/{name} {args}")
            };
            self.input.clear();
            if canonical_command(&name) != "connect" {
                self.input.push_history(&full, MAX_HISTORY);
                self.write_history_line(&full);
            }
            self.run_command(&name, &args);
            return;
        }
        let text = self.input.take_text();
        self.input.push_history(&text, MAX_HISTORY);
        self.write_history_line(&text);
        self.pending_submit_text = Some(text.clone());
        if self.running {
            self.activity = "Steering…".into();
        } else {
            self.activity = "Starting…".into();
        }
        self.emit(TuiAction::Submit {
            session_id,
            req: SubmitRequest {
                text,
                images: vec![],
                mode: SubmitMode::StartOrSteer,
                client_id: None,
                idempotency_key: None,
                output_schema: None,
            },
        });
    }

    fn write_history_line(&self, text: &str) {
        let Some(path) = &self.history_path else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            && let Ok(line) = serde_json::to_string(text)
        {
            let _ = writeln!(f, "{line}");
        }
    }

    // ---------------------------------------------------------------------
    // Slash commands
    // ---------------------------------------------------------------------

    pub fn run_command(&mut self, name: &str, args: &str) {
        let session_id = self.session_id();
        if let Some(cmd) = find_command(name)
            && cmd.args.is_empty()
            && !args.trim().is_empty()
        {
            self.toast(NoticeLevel::Error, format!("Usage: {}", cmd.usage()));
            return;
        }
        match name {
            "help" => self.open_info_modal(topic_help(args, self.manages_providers)),
            "new" | "clear" => {
                if self.running {
                    self.toast(
                        NoticeLevel::Warn,
                        "Stop the current turn (Esc) before starting a new session.",
                    );
                } else {
                    self.emit(TuiAction::CreateSession);
                }
            }
            "sessions" | "resume" | "search" => {
                if self.running {
                    self.toast(
                        NoticeLevel::Warn,
                        "Stop the current turn (Esc) before switching sessions.",
                    );
                    return;
                }
                let query = args.trim();
                if name == "search" && !query.is_empty() {
                    self.emit(TuiAction::SearchSessions {
                        query: query.to_string(),
                    });
                    return;
                }
                if !query.is_empty() {
                    let matches: Vec<&SessionSummary> = self
                        .sessions
                        .iter()
                        .filter(|s| {
                            s.id.as_str() == query
                                || s.id.as_str().starts_with(query)
                                || s.id.short() == query
                        })
                        .collect();
                    if matches.len() == 1 {
                        self.emit(TuiAction::LoadSnapshot {
                            session_id: matches[0].id.clone(),
                            switch: true,
                        });
                        return;
                    }
                }
                let items: Vec<(String, SessionSummary)> = self
                    .sessions
                    .iter()
                    .map(|s| {
                        (
                            format!(
                                "{} {} {} {} {} {}",
                                s.title,
                                s.cwd,
                                s.provider,
                                s.model,
                                s.id.short(),
                                s.id.as_str()
                            ),
                            s.clone(),
                        )
                    })
                    .collect();
                let mut picker = PickerState::new("Sessions", items, "No sessions yet");
                if !query.is_empty() {
                    picker.query = query.to_string();
                    picker.refilter();
                }
                self.overlay = Some(Overlay::Sessions(picker));
                self.emit(TuiAction::ListSessions);
            }
            "connect" | "login" if !self.manages_providers => self.toast(
                NoticeLevel::Info,
                "Connections are managed on the server. Use /model.",
            ),
            "connect" | "login" => {
                if args.split_whitespace().count() > 1
                    || args
                        .chars()
                        .any(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
                {
                    self.toast(
                        NoticeLevel::Error,
                        "Use /connect [provider]. Enter keys only in the secure prompt.",
                    );
                } else if self.running {
                    self.toast(
                        NoticeLevel::Warn,
                        "Wait for the current turn before connecting.",
                    );
                } else {
                    self.connect_request = Some(args.to_owned());
                }
            }
            "model" | "models" | "provider" | "providers" => {
                let trimmed = args.trim();
                if trimmed.is_empty() {
                    let mut picker = PickerState::new(
                        "Models",
                        model_items(&self.models),
                        if self.manages_providers {
                            "Use /connect to add a provider"
                        } else {
                            "No models on this server"
                        },
                    );
                    if let Some(idx) = picker.items.iter().position(|(_, m)| {
                        m.provider == self.session.meta.provider
                            && m.model.id == self.session.meta.model
                    }) {
                        picker.selected = idx;
                    }
                    self.overlay = Some(Overlay::Models(picker));
                    self.emit(TuiAction::ListModels);
                } else if matches!(name, "model" | "models")
                    && let Some(default_arg) = parse_model_default_arg(trimmed)
                {
                    if !self.manages_providers {
                        self.toast(
                            NoticeLevel::Info,
                            "Default model is managed on the server. Use /model for this session.",
                        );
                    } else if default_arg.is_empty() {
                        let provider = self.session.meta.provider.clone();
                        let model = self.session.meta.model.clone();
                        if provider.is_empty() || model.is_empty() {
                            self.toast(NoticeLevel::Error, "No active model to save as default.");
                        } else {
                            self.toast(
                                NoticeLevel::Info,
                                format!("Saving {provider}/{model} as default"),
                            );
                            self.emit(TuiAction::SaveDefault { provider, model });
                        }
                    } else {
                        match self.model_target("model", default_arg) {
                            Ok((provider, model)) => {
                                let changed = provider != self.session.meta.provider
                                    || model != self.session.meta.model;
                                if changed {
                                    self.toast(
                                        NoticeLevel::Info,
                                        format!(
                                            "Switching to {provider}/{model} and saving as default"
                                        ),
                                    );
                                    self.emit(TuiAction::SetModel {
                                        session_id,
                                        provider: provider.clone(),
                                        model: model.clone(),
                                    });
                                } else {
                                    self.toast(
                                        NoticeLevel::Info,
                                        format!("Saving {provider}/{model} as default"),
                                    );
                                }
                                self.emit(TuiAction::SaveDefault { provider, model });
                            }
                            Err(e) => self.toast(NoticeLevel::Error, e),
                        }
                    }
                } else {
                    match self.model_target(name, trimmed) {
                        Ok((provider, model)) => {
                            self.toast(
                                NoticeLevel::Info,
                                format!("Switching to {provider}/{model}"),
                            );
                            self.emit(TuiAction::SetModel {
                                session_id,
                                provider,
                                model,
                            });
                        }
                        Err(e) => self.toast(NoticeLevel::Error, e),
                    }
                }
            }
            "mode" => {
                if args.trim().is_empty() {
                    let items: Vec<(String, PermissionMode)> = [
                        PermissionMode::Default,
                        PermissionMode::Yolo,
                        PermissionMode::AcceptEdits,
                        PermissionMode::Plan,
                    ]
                    .into_iter()
                    .map(|m| {
                        (
                            format!("{} — {}", Theme::mode_label(m), Theme::mode_description(m)),
                            m,
                        )
                    })
                    .collect();
                    self.overlay = Some(Overlay::Modes(PickerState::new(
                        "Permission mode",
                        items,
                        "No modes",
                    )));
                } else {
                    match PermissionMode::parse(args.trim()) {
                        Some(mode) => self.emit(TuiAction::SetMode { session_id, mode }),
                        None => self.toast(
                            NoticeLevel::Error,
                            format!(
                                "Unknown mode `{}`. Use auto, yolo, accept-edits, or plan.",
                                args.trim()
                            ),
                        ),
                    }
                }
            }
            "plan" => self.emit(TuiAction::SetMode {
                session_id,
                mode: PermissionMode::Plan,
            }),
            "effort" | "thinking" => {
                let raw = args.trim();
                if raw.is_empty() {
                    let cur = self.session.meta.effort.as_deref().unwrap_or("default");
                    self.toast(
                        NoticeLevel::Info,
                        format!(
                            "Current effort: {cur}. Use /effort low|medium|high|max|off|default"
                        ),
                    );
                } else {
                    let effort = if matches!(
                        raw.to_ascii_lowercase().as_str(),
                        "default" | "auto" | "reset"
                    ) {
                        None
                    } else {
                        Some(raw.to_ascii_lowercase())
                    };
                    self.emit(TuiAction::SetEffort { session_id, effort });
                }
            }
            "goal" => match parse_goal_args(args) {
                Ok(ParsedGoalCommand::Status) => {
                    if let Some(g) = self.session.active_goal.clone() {
                        self.show_goal_modal(&g);
                    } else {
                        self.emit(TuiAction::GoalStatus { session_id });
                    }
                }
                Ok(ParsedGoalCommand::Stop) => {
                    self.emit(TuiAction::StopGoal { session_id });
                }
                Ok(ParsedGoalCommand::Start(spec)) => {
                    self.emit(TuiAction::StartGoal { session_id, spec });
                }
                Err(msg) => self.toast(NoticeLevel::Error, msg),
            },
            "changes" => {
                self.emit(TuiAction::SessionChanges { session_id });
            }
            "diff" => {
                self.emit(TuiAction::InspectInfo {
                    session_id,
                    topic: "diff".into(),
                    arg: args.trim().to_string(),
                });
            }
            "review" => {
                if self.running {
                    self.toast(
                        NoticeLevel::Warn,
                        "Wait for the current turn before starting /review.",
                    );
                    return;
                }
                let scope = args.trim();
                let prompt = if scope.is_empty() {
                    "Review the current working tree changes (`git_status` and `git_diff`). Focus on bugs, security issues, missing edge cases, and test gaps. Keep findings concise and actionable.".to_string()
                } else {
                    format!(
                        "Review the current changes scoped to `{scope}` (`git_diff`). Focus on bugs, security issues, missing edge cases, and test gaps. Keep findings concise and actionable."
                    )
                };
                self.activity = "Starting review…".into();
                self.emit(TuiAction::Submit {
                    session_id,
                    req: SubmitRequest {
                        text: prompt,
                        images: vec![],
                        mode: SubmitMode::StartOrReject,
                        client_id: None,
                        idempotency_key: None,
                        output_schema: None,
                    },
                });
            }
            "rename" | "name" => {
                let title = args.trim();
                if title.is_empty() {
                    self.toast(NoticeLevel::Error, "Usage: /rename <title>");
                } else {
                    self.emit(TuiAction::RenameSession {
                        session_id,
                        title: title.to_string(),
                    });
                }
            }
            "expand" => match args.trim().to_ascii_lowercase().as_str() {
                "all" | "open" | "" => {
                    self.verbose_tools = true;
                    self.show_thinking = true;
                    for it in &self.session.items {
                        if matches!(it.kind, ItemKind::UserMessage { .. }) {
                            self.expanded_turns.insert(it.id.clone());
                        } else {
                            self.expanded_items.insert(it.id.clone());
                        }
                    }
                    self.toast(NoticeLevel::Info, "Expanded all turns and details");
                }
                "collapse" | "close" | "none" => {
                    self.verbose_tools = false;
                    self.show_thinking = false;
                    self.expanded_turns.clear();
                    self.expanded_items.clear();
                    self.toast(NoticeLevel::Info, "Collapsed all turns and details");
                }
                other => self.toast(
                    NoticeLevel::Error,
                    format!("Unknown /expand arg `{other}`; use `all` or `collapse`."),
                ),
            },
            "copy" => {
                let last_reply = self
                    .session
                    .items
                    .iter()
                    .rev()
                    .find_map(|it| match &it.kind {
                        ItemKind::AgentMessage { text } if !text.trim().is_empty() => {
                            Some(text.as_str())
                        }
                        _ => None,
                    });
                let Some(reply) = last_reply else {
                    self.toast(NoticeLevel::Info, "No assistant reply to copy yet.");
                    return;
                };
                let target = if args.trim().eq_ignore_ascii_case("code") {
                    extract_last_code_block(reply).unwrap_or_else(|| reply.to_string())
                } else {
                    reply.to_string()
                };
                let chars = target.chars().count();
                self.clipboard = Some(target);
                self.toast(
                    NoticeLevel::Info,
                    format!("Copied {chars} chars to clipboard"),
                );
            }
            "memory" | "skills" | "mcp" | "doctor" => {
                self.emit(TuiAction::InspectInfo {
                    session_id,
                    topic: name.to_string(),
                    arg: args.trim().to_string(),
                });
            }
            "usage" | "cost" => {
                let m = &self.session.meta;
                let lines = vec![
                    format!("Model: {}/{}", m.provider, m.model),
                    format!("Effort: {}", m.effort.as_deref().unwrap_or("default")),
                    format!(
                        "Context: {} / {} tokens ({}%)",
                        format_tokens(self.session.context.used_tokens),
                        format_tokens(self.session.context.context_window as u64),
                        self.session.context.percent()
                    ),
                    format!("Input tokens: {}", format_tokens(m.usage.input_tokens)),
                    format!("Output tokens: {}", format_tokens(m.usage.output_tokens)),
                    format!(
                        "Cache read tokens: {}",
                        format_tokens(m.usage.cache_read_tokens)
                    ),
                    format!(
                        "Estimated cost: ${:.4}",
                        self.session.context.cost_usd.max(m.cost_usd)
                    ),
                ];
                self.overlay = Some(Overlay::Info(InfoModal {
                    title: "Usage & Cost".into(),
                    lines,
                    scroll: 0,
                }));
            }
            "compact" => {
                if self.running {
                    self.toast(NoticeLevel::Warn, "Cannot compact while a turn is running");
                } else {
                    self.emit(TuiAction::Compact { session_id });
                }
            }
            "rewind" => {
                if self.running {
                    self.toast(NoticeLevel::Warn, "Stop the current turn before rewinding");
                    return;
                }
                if args.trim().eq_ignore_ascii_case("preview") {
                    if let Some(last_user) = self
                        .session
                        .items
                        .iter()
                        .rev()
                        .find(|it| matches!(it.kind, ItemKind::UserMessage { .. }))
                    {
                        self.emit(TuiAction::RewindPreview {
                            session_id,
                            entry_id: EntryId::from(last_user.id.0.clone()),
                        });
                    } else {
                        self.toast(NoticeLevel::Info, "Nothing to rewind yet");
                    }
                    return;
                }
                let items: Vec<(String, RewindChoice)> = self
                    .session
                    .items
                    .iter()
                    .filter_map(|item| match &item.kind {
                        ItemKind::UserMessage { text, .. } => {
                            let preview = preview_text(text, 70);
                            let label = preview_text(text, 50);
                            Some((
                                format!("{label} {preview}"),
                                RewindChoice {
                                    entry_id: EntryId::from(item.id.0.clone()),
                                    label,
                                    preview,
                                },
                            ))
                        }
                        _ => None,
                    })
                    .collect();
                if items.is_empty() {
                    self.toast(NoticeLevel::Info, "Nothing to rewind yet");
                } else {
                    let mut p =
                        PickerState::new("Rewind to before a message", items, "No user messages");
                    // Start at the latest message for convenience.
                    if !p.filtered.is_empty() {
                        p.selected = p.filtered.len() - 1;
                    }
                    self.overlay = Some(Overlay::Rewind(p));
                }
            }
            "fork" => {
                if self.running {
                    self.toast(NoticeLevel::Warn, "Stop the current turn before forking");
                } else {
                    self.emit(TuiAction::Fork { session_id });
                }
            }
            "queue" => {
                let items = self.queue_entries();
                if items.is_empty() {
                    self.toast(NoticeLevel::Info, "No queued messages");
                } else {
                    self.overlay = Some(Overlay::Queue(QueueModal { items, selected: 0 }));
                }
            }
            "status" => {
                let m = &self.session.meta;
                let lines = vec![
                    format!(
                        "Session: {}  ({})",
                        if m.title.is_empty() {
                            "untitled"
                        } else {
                            &m.title
                        },
                        m.id
                    ),
                    format!("Model: {}/{}", m.provider, m.model),
                    format!(
                        "Provider: {}",
                        self.providers
                            .iter()
                            .find(|p| p.id == m.provider)
                            .map(|p| format!("{} · configured", p.kind))
                            .unwrap_or_else(|| "unavailable".into())
                    ),
                    format!(
                        "Mode: {} — {}",
                        Theme::mode_label(m.mode),
                        Theme::mode_description(m.mode)
                    ),
                    format!(
                        "Workspace: {}{}",
                        m.cwd,
                        self.session
                            .git_branch
                            .as_ref()
                            .map(|b| format!("  (git: {b})"))
                            .unwrap_or_default()
                    ),
                    format!(
                        "Context: {} / {} tokens ({}%){}",
                        format_tokens(self.session.context.used_tokens),
                        format_tokens(self.session.context.context_window as u64),
                        self.session.context.percent(),
                        if self.session.context.estimated {
                            " estimated"
                        } else {
                            ""
                        }
                    ),
                    format!(
                        "Usage: {} input, {} output, {} cache-read · ${:.4}",
                        format_tokens(m.usage.input_tokens),
                        format_tokens(m.usage.output_tokens),
                        format_tokens(m.usage.cache_read_tokens),
                        self.session.context.cost_usd.max(m.cost_usd)
                    ),
                    format!(
                        "Transcript: {} items · queued: {} steer, {} follow-up",
                        self.session.items.len(),
                        self.session.queue.steering.len(),
                        self.session.queue.followups.len()
                    ),
                ];
                self.overlay = Some(Overlay::Info(InfoModal {
                    title: "Session status".into(),
                    lines,
                    scroll: 0,
                }));
            }
            "quit" | "exit" => self.should_quit = true,
            other => self.toast(NoticeLevel::Error, format!("Unknown command `/{other}`")),
        }
    }

    fn queue_entries(&self) -> Vec<QueueEntry> {
        let mut out = Vec::new();
        for q in &self.session.queue.steering {
            out.push(QueueEntry {
                queue_id: q.id.clone(),
                kind: "steer",
                text: q.text.clone(),
                has_images: !q.images.is_empty(),
                has_schema: q.output_schema.is_some(),
            });
        }
        for q in &self.session.queue.followups {
            out.push(QueueEntry {
                queue_id: q.id.clone(),
                kind: "queued",
                text: q.text.clone(),
                has_images: !q.images.is_empty(),
                has_schema: q.output_schema.is_some(),
            });
        }
        out
    }

    fn promote_queued_entry(
        &mut self,
        queue_id: String,
        text: String,
        has_images: bool,
        has_schema: bool,
    ) -> bool {
        if has_images {
            self.toast(
                NoticeLevel::Warn,
                "Steering accepts text only; keep image messages queued",
            );
            return false;
        }
        if has_schema {
            self.toast(
                NoticeLevel::Warn,
                "Steering does not support output_schema; keep schema messages queued",
            );
            return false;
        }
        self.pending_submit_text = Some(text.clone());
        self.toast(NoticeLevel::Info, "Sending queued message immediately");
        self.emit(TuiAction::PromoteQueued {
            session_id: self.session_id(),
            queue_id,
            text,
        });
        true
    }

    // ---------------------------------------------------------------------
    // Overlays
    // ---------------------------------------------------------------------

    fn open_info_modal(&mut self, modal: InfoModal) {
        // Never overwrite an active interactive Approval or Question modal:
        // discarding a popped request would deadlock the running turn.
        if matches!(
            self.overlay,
            Some(Overlay::Approval(_) | Overlay::Question(_))
        ) {
            self.deferred_info_modal = Some(modal);
            self.toast(
                NoticeLevel::Info,
                "Answer the active prompt first; details will open next.",
            );
        } else {
            self.overlay = Some(Overlay::Info(modal));
        }
    }

    pub fn present_next_modal(&mut self) {
        if self.overlay.is_some() {
            return;
        }
        if let Some(req) = self.pending_approvals.pop_front() {
            self.overlay = Some(Overlay::Approval(ApprovalModal {
                request: req,
                selected: 0,
            }));
        } else if let Some(q) = self.pending_questions.pop_front() {
            let custom = q.options.is_empty();
            self.overlay = Some(Overlay::Question(QuestionModal {
                request: q,
                selected: 0,
                custom,
                input: String::new(),
            }));
        } else if let Some(info) = self.deferred_info_modal.take() {
            self.overlay = Some(Overlay::Info(info));
        }
    }

    fn handle_overlay_key(&mut self, key: KeyEvent) {
        let Some(overlay) = self.overlay.take() else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match overlay {
            Overlay::Approval(mut modal) => {
                let n = ApprovalModal::OPTIONS.len();
                let mut choice: Option<ApprovalChoice> = None;
                match key.code {
                    KeyCode::Up | KeyCode::Left => modal.selected = (modal.selected + n - 1) % n,
                    KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
                        modal.selected = (modal.selected + 1) % n
                    }
                    KeyCode::Char('1') | KeyCode::Char('y') | KeyCode::Char('Y') => {
                        choice = Some(ApprovalChoice::AllowOnce)
                    }
                    KeyCode::Char('2') | KeyCode::Char('s') | KeyCode::Char('S') => {
                        choice = Some(ApprovalChoice::AllowSession)
                    }
                    KeyCode::Char('3') | KeyCode::Char('n') | KeyCode::Char('N') => {
                        choice = Some(ApprovalChoice::Deny)
                    }
                    KeyCode::Esc => choice = Some(ApprovalChoice::Deny),
                    KeyCode::Enter => choice = Some(ApprovalModal::OPTIONS[modal.selected].2),
                    _ => {}
                }
                if let Some(choice) = choice {
                    self.emit(TuiAction::Approve {
                        session_id: self.session_id(),
                        request_id: modal.request.request_id.clone(),
                        choice,
                    });
                    self.present_next_modal();
                } else {
                    self.overlay = Some(Overlay::Approval(modal));
                }
            }
            Overlay::Question(mut modal) => {
                let has_options = !modal.request.options.is_empty();
                if modal.custom {
                    match key.code {
                        KeyCode::Enter => {
                            let answer = modal.input.trim().to_string();
                            if !answer.is_empty() {
                                self.emit(TuiAction::Answer {
                                    session_id: self.session_id(),
                                    request_id: modal.request.request_id.clone(),
                                    answer,
                                });
                                self.present_next_modal();
                            } else {
                                self.overlay = Some(Overlay::Question(modal));
                            }
                        }
                        KeyCode::Esc => {
                            if has_options {
                                modal.custom = false;
                                modal.input.clear();
                                self.overlay = Some(Overlay::Question(modal));
                            } else {
                                self.emit(TuiAction::Answer {
                                    session_id: self.session_id(),
                                    request_id: modal.request.request_id.clone(),
                                    answer: "User dismissed the question without answering.".into(),
                                });
                            }
                        }
                        KeyCode::Backspace => {
                            modal.input.pop();
                            self.overlay = Some(Overlay::Question(modal));
                        }
                        KeyCode::Char(c) if !ctrl && !alt => {
                            modal.input.push(c);
                            self.overlay = Some(Overlay::Question(modal));
                        }
                        _ => self.overlay = Some(Overlay::Question(modal)),
                    }
                } else {
                    let total =
                        modal.request.options.len() + usize::from(modal.request.allow_free_text);
                    match key.code {
                        KeyCode::Up => {
                            if total > 0 {
                                modal.selected = (modal.selected + total - 1) % total;
                            }
                            self.overlay = Some(Overlay::Question(modal));
                        }
                        KeyCode::Down => {
                            if total > 0 {
                                modal.selected = (modal.selected + 1) % total;
                            }
                            self.overlay = Some(Overlay::Question(modal));
                        }
                        KeyCode::Char(c) if c.is_ascii_digit() && !ctrl && !alt => {
                            let idx = c.to_digit(10).unwrap_or(0) as usize;
                            if idx >= 1 && idx <= modal.request.options.len() {
                                self.emit(TuiAction::Answer {
                                    session_id: self.session_id(),
                                    request_id: modal.request.request_id.clone(),
                                    answer: modal.request.options[idx - 1].clone(),
                                });
                            } else {
                                self.overlay = Some(Overlay::Question(modal));
                            }
                        }
                        KeyCode::Enter => {
                            if modal.selected < modal.request.options.len() {
                                self.emit(TuiAction::Answer {
                                    session_id: self.session_id(),
                                    request_id: modal.request.request_id.clone(),
                                    answer: modal.request.options[modal.selected].clone(),
                                });
                            } else if modal.request.allow_free_text {
                                modal.custom = true;
                                modal.input.clear();
                                self.overlay = Some(Overlay::Question(modal));
                            }
                        }
                        KeyCode::Esc => {
                            self.emit(TuiAction::Answer {
                                session_id: self.session_id(),
                                request_id: modal.request.request_id.clone(),
                                answer: "User dismissed the question without answering.".into(),
                            });
                        }
                        _ => self.overlay = Some(Overlay::Question(modal)),
                    }
                }
            }
            Overlay::Palette(mut p) => {
                let mut open = true;
                let mut execute: Option<String> = None;
                match key.code {
                    KeyCode::Esc => open = false,
                    KeyCode::Up => p.selected = p.selected.saturating_sub(1),
                    KeyCode::Down => {
                        let n = self.palette_commands(&p.query).len();
                        if p.selected + 1 < n {
                            p.selected += 1;
                        }
                    }
                    KeyCode::Backspace => {
                        p.query.pop();
                        p.selected = 0;
                    }
                    KeyCode::Char(c) if !ctrl && !alt => {
                        p.query.push(c);
                        p.selected = 0;
                    }
                    KeyCode::Enter => {
                        let results = self.palette_commands(&p.query);
                        if let Some(cmd) =
                            results.get(p.selected.min(results.len().saturating_sub(1)))
                        {
                            execute = Some(cmd.name.to_string());
                            open = false;
                        }
                    }
                    _ => {}
                }
                if let Some(name) = execute {
                    self.run_command(&name, "");
                } else if open {
                    self.overlay = Some(Overlay::Palette(p));
                }
            }
            Overlay::Sessions(mut p) => match list_nav(&mut p, key) {
                ListNav::Cancel => {}
                ListNav::Enter => {
                    if self.running {
                        self.toast(
                            NoticeLevel::Warn,
                            "Stop the current turn (Esc) before switching sessions.",
                        );
                        self.overlay = Some(Overlay::Sessions(p));
                    } else if let Some(s) = p.current().cloned() {
                        self.input.clear();
                        self.emit(TuiAction::LoadSnapshot {
                            session_id: s.id.clone(),
                            switch: true,
                        });
                    } else {
                        self.overlay = Some(Overlay::Sessions(p));
                    }
                }
                ListNav::Ignored => self.overlay = Some(Overlay::Sessions(p)),
                ListNav::Up | ListNav::Down | ListNav::Edited => {
                    self.overlay = Some(Overlay::Sessions(p))
                }
            },
            Overlay::Models(p)
                if self.manages_providers && ctrl && key.code == KeyCode::Char('d') =>
            {
                if let Some(m) = p.current() {
                    self.emit(TuiAction::SaveDefault {
                        provider: m.provider.clone(),
                        model: m.model.id.clone(),
                    });
                }
            }
            Overlay::Models(_)
                if self.manages_providers && ctrl && key.code == KeyCode::Char('n') =>
            {
                self.run_command("connect", "")
            }
            Overlay::Models(mut p) => match list_nav(&mut p, key) {
                ListNav::Cancel => {}
                ListNav::Enter => {
                    if let Some(m) = p.current().cloned() {
                        self.emit(TuiAction::SetModel {
                            session_id: self.session_id(),
                            provider: m.provider.clone(),
                            model: m.model.id.clone(),
                        });
                    } else {
                        self.overlay = Some(Overlay::Models(p));
                    }
                }
                _ => self.overlay = Some(Overlay::Models(p)),
            },
            Overlay::Modes(mut p) => match list_nav(&mut p, key) {
                ListNav::Cancel => {}
                ListNav::Enter => {
                    if let Some(mode) = p.current().copied() {
                        self.emit(TuiAction::SetMode {
                            session_id: self.session_id(),
                            mode,
                        });
                    } else {
                        self.overlay = Some(Overlay::Modes(p));
                    }
                }
                _ => self.overlay = Some(Overlay::Modes(p)),
            },
            Overlay::Rewind(p) if key.code == KeyCode::Char('p') && ctrl => {
                if let Some(choice) = p.current().cloned() {
                    self.emit(TuiAction::RewindPreview {
                        session_id: self.session_id(),
                        entry_id: choice.entry_id,
                    });
                } else {
                    self.overlay = Some(Overlay::Rewind(p));
                }
            }
            Overlay::Rewind(mut p) => match list_nav(&mut p, key) {
                ListNav::Cancel => {}
                ListNav::Enter => {
                    if let Some(choice) = p.current().cloned() {
                        self.emit(TuiAction::Rewind {
                            session_id: self.session_id(),
                            entry_id: choice.entry_id,
                        });
                    } else {
                        self.overlay = Some(Overlay::Rewind(p));
                    }
                }
                _ => self.overlay = Some(Overlay::Rewind(p)),
            },
            Overlay::History(mut p) => match list_nav(&mut p, key) {
                ListNav::Cancel => {}
                ListNav::Enter => {
                    if let Some(text) = p.current().cloned() {
                        self.input.set_text(text);
                    } else {
                        self.overlay = Some(Overlay::History(p));
                    }
                }
                _ => self.overlay = Some(Overlay::History(p)),
            },
            Overlay::Queue(mut modal) => {
                let n = modal.items.len();
                let mut open = true;
                match key.code {
                    KeyCode::Esc => open = false,
                    KeyCode::Enter => {
                        if let Some(entry) = modal.items.get(modal.selected).cloned() {
                            if entry.kind == "queued" {
                                if self.promote_queued_entry(
                                    entry.queue_id,
                                    entry.text,
                                    entry.has_images,
                                    entry.has_schema,
                                ) {
                                    open = false;
                                }
                            } else {
                                open = false;
                            }
                        } else {
                            open = false;
                        }
                    }
                    KeyCode::Char('m') | KeyCode::Char('M') if alt => {
                        if let Some(entry) = modal.items.get(modal.selected).cloned()
                            && entry.kind == "queued"
                            && self.promote_queued_entry(
                                entry.queue_id,
                                entry.text,
                                entry.has_images,
                                entry.has_schema,
                            )
                        {
                            open = false;
                        }
                    }
                    KeyCode::Up => modal.selected = modal.selected.saturating_sub(1),
                    KeyCode::Down => {
                        if n > 0 {
                            modal.selected = (modal.selected + 1).min(n - 1);
                        }
                    }
                    KeyCode::Delete
                    | KeyCode::Backspace
                    | KeyCode::Char('x')
                    | KeyCode::Char('d') => {
                        if let Some(entry) = modal.items.get(modal.selected) {
                            self.emit(TuiAction::RemoveQueued {
                                session_id: self.session_id(),
                                queue_id: entry.queue_id.clone(),
                            });
                        }
                    }
                    _ => {}
                }
                if open {
                    self.overlay = Some(Overlay::Queue(modal));
                }
            }
            Overlay::Info(mut modal) => {
                let mut open = true;
                match key.code {
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => open = false,
                    KeyCode::Up | KeyCode::Char('k') => {
                        modal.scroll = modal.scroll.saturating_sub(1)
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        modal.scroll = modal.scroll.saturating_add(1)
                    }
                    KeyCode::Home => modal.scroll = 0,
                    KeyCode::End => modal.scroll = usize::MAX,
                    KeyCode::PageUp => modal.scroll = modal.scroll.saturating_sub(10),
                    KeyCode::PageDown => modal.scroll = modal.scroll.saturating_add(10),
                    _ => {}
                }
                if open {
                    self.overlay = Some(Overlay::Info(modal));
                }
            }
        }
        if self.overlay.is_none()
            && (!self.pending_approvals.is_empty() || !self.pending_questions.is_empty())
        {
            self.present_next_modal();
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        // Paste into overlays that have text inputs.
        match self.overlay.as_mut() {
            Some(Overlay::Palette(p)) => {
                let flat = preview_text(text, 200);
                p.query.push_str(&flat);
                return;
            }
            Some(Overlay::Sessions(p)) => {
                p.query.push_str(&preview_text(text, 200));
                p.refilter();
                return;
            }
            Some(Overlay::Models(p)) => {
                p.query.push_str(&preview_text(text, 200));
                p.refilter();
                return;
            }
            Some(Overlay::Rewind(p)) => {
                p.query.push_str(&preview_text(text, 200));
                p.refilter();
                return;
            }
            Some(Overlay::History(p)) => {
                p.query.push_str(&preview_text(text, 200));
                p.refilter();
                return;
            }
            Some(Overlay::Question(q)) if q.custom => {
                let clean = crate::text::sanitize_text(text).replace('\n', " ");
                q.input.push_str(&clean);
                return;
            }
            Some(_) => return,
            None => {}
        }
        let mut clean = crate::text::sanitize_text(text);
        if clean.chars().count() > 50_000 {
            clean = clean.chars().take(50_000).collect();
            self.toast(
                NoticeLevel::Warn,
                "Pasted text was truncated to 50,000 characters",
            );
        }
        self.input.insert(&clean);
        self.slash_selected = 0;
        self.clamp_slash();
        self.dirty = true;
        self.immediate = true;
    }

    // ---------------------------------------------------------------------
    // Scrolling
    // ---------------------------------------------------------------------

    pub fn scroll_by(&mut self, delta: isize) {
        if self.scroll.max == 0 && delta < 0 {
            return;
        }
        let mut top = self.scroll.top as isize + delta;
        if top < 0 {
            top = 0;
        }
        let max = self.scroll.max as isize;
        if top >= max {
            self.scroll.top = self.scroll.max;
            self.scroll.follow = true;
            self.scroll.new_output = false;
        } else {
            self.scroll.top = top as usize;
            self.scroll.follow = false;
        }
        self.dirty = true;
        self.immediate = true;
    }

    /// Called by the renderer after laying out the transcript.
    pub fn transcript_metrics(&mut self, total_lines: usize, viewport_height: usize) {
        let max = total_lines.saturating_sub(viewport_height);
        self.scroll.max = max;
        self.viewport_height = viewport_height;
        if self.scroll.follow {
            self.scroll.top = max;
            self.scroll.new_output = false;
        } else if self.scroll.top >= max {
            self.scroll.top = max;
            self.scroll.follow = true;
            self.scroll.new_output = false;
        } else if self.scroll.top > max {
            self.scroll.top = max;
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll_by(-3),
            MouseEventKind::ScrollDown => self.scroll_by(3),
            MouseEventKind::Down(MouseButton::Left) => {
                if self.overlay.is_none() && self.point_in_transcript(mouse.column, mouse.row) {
                    let point = self.transcript_point(mouse.column, mouse.row, false);
                    self.selection = Some(TextSelection {
                        anchor: point,
                        focus: point,
                    });
                    self.dirty = true;
                    self.immediate = true;
                } else {
                    self.selection = None;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.overlay.is_none() && self.selection.is_some() {
                    let focus = self.transcript_point(mouse.column, mouse.row, true);
                    if let Some(selection) = &mut self.selection {
                        selection.focus = focus;
                    }
                    self.dirty = true;
                    self.immediate = true;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(selection) = self.selection.take() {
                    if selection.anchor != selection.focus {
                        let text = self.selected_transcript_text(&selection);
                        if !text.trim().is_empty() {
                            self.clipboard = Some(text);
                            self.toast(NoticeLevel::Info, "Copied selection");
                        }
                    } else if let Some(target) = self
                        .transcript_view
                        .click_targets
                        .get(selection.anchor.line)
                        .and_then(|t| t.clone())
                    {
                        self.toggle_click_target(target);
                    }
                    self.dirty = true;
                    self.immediate = true;
                }
            }
            _ => {}
        }
    }

    pub fn toggle_click_target(&mut self, target: ClickTarget) {
        match target {
            ClickTarget::Turn(id) => {
                if !self.expanded_turns.remove(&id) {
                    self.expanded_turns.insert(id);
                }
            }
            ClickTarget::Item(id) | ClickTarget::Group(id) => {
                if !self.expanded_items.remove(&id) {
                    self.expanded_items.insert(id);
                }
            }
        }
        self.dirty = true;
        self.immediate = true;
    }

    fn point_in_transcript(&self, column: u16, row: u16) -> bool {
        let view = &self.transcript_view;
        view.width > 0
            && view.height > 0
            && column >= view.x
            && column < view.x.saturating_add(view.width)
            && row >= view.y
            && row < view.y.saturating_add(view.height)
            && ((row - view.y) as usize) < view.lines.len()
    }

    fn transcript_point(&self, column: u16, row: u16, clamp: bool) -> SelectionPoint {
        let view = &self.transcript_view;
        if view.lines.is_empty() {
            return SelectionPoint { line: 0, col: 0 };
        }
        let last_line = view.lines.len() - 1;
        let line = if clamp && row < view.y {
            0
        } else {
            (row.saturating_sub(view.y) as usize).min(last_line)
        };
        let max_col = view
            .lines
            .get(line)
            .map(|s| text_width(s))
            .unwrap_or(0)
            .min(view.width as usize);
        let col = if clamp && row < view.y {
            0
        } else if clamp && row >= view.y.saturating_add(view.height) {
            max_col
        } else {
            (column.saturating_sub(view.x) as usize).min(max_col)
        };
        SelectionPoint { line, col }
    }

    /// Plain text covered by a mouse selection in the visible transcript.
    pub fn selected_transcript_text(&self, selection: &TextSelection) -> String {
        let view = &self.transcript_view;
        if view.lines.is_empty() {
            return String::new();
        }
        let (start, end) = selection.ordered();
        let last = end.line.min(view.lines.len() - 1);
        let mut rows = Vec::new();
        for (idx, line) in view
            .lines
            .iter()
            .enumerate()
            .take(last + 1)
            .skip(start.line)
        {
            let width = text_width(line);
            let from = if idx == start.line {
                start.col.min(width)
            } else {
                0
            };
            let to = if idx == end.line {
                end.col.min(width)
            } else {
                width
            };
            rows.push(slice_columns(line, from, to).trim_end().to_string());
        }
        if rows.len() > 1 && rows.last().is_some_and(|row| row.is_empty()) {
            rows.pop();
        }
        rows.join("\n")
    }

    // ---------------------------------------------------------------------
    // Runtime events and action results
    // ---------------------------------------------------------------------

    pub fn handle_event(&mut self, ev: AgentEvent) {
        if ev.session_id != self.session.meta.id {
            return;
        }
        self.session.last_seq = self.session.last_seq.max(ev.seq);
        let turn_id = ev.turn_id.clone();
        let _ = turn_id;
        match ev.payload {
            EventPayload::TurnStarted { .. } => {
                self.running = true;
                self.turn_started_at = Some(Instant::now());
                self.activity = "Thinking".into();
            }
            EventPayload::TurnCompleted(info) => {
                self.running = false;
                self.turn_started_at = None;
                self.activity.clear();
                self.pending_submit_text = None;
                self.session.meta.usage += info.usage;
                self.session.meta.cost_usd = self
                    .session
                    .meta
                    .cost_usd
                    .max(self.session.context.cost_usd);
                match info.status {
                    TurnStatus::Completed => {}
                    TurnStatus::Cancelled => self.toast(NoticeLevel::Info, "Turn cancelled"),
                    other => {
                        let msg = info
                            .error
                            .clone()
                            .unwrap_or_else(|| format!("turn ended: {}", status_label(other)));
                        self.toast(NoticeLevel::Error, msg);
                    }
                }
            }
            EventPayload::ItemStarted { item } => {
                self.activity_for_item(&item, true);
                let id = item.id.clone();
                if !self.session.items.iter().any(|i| i.id == id) {
                    self.session.items.push(item);
                } else if let Some(pos) = self.session.items.iter().position(|i| i.id == id) {
                    self.session.items[pos] = self.session.items[pos].clone();
                }
                self.bump_rev(&id);
                if !self.scroll.follow {
                    self.scroll.new_output = true;
                }
            }
            EventPayload::ItemDelta { item_id, delta } => {
                if let Some(item) = self.session.items.iter_mut().find(|i| i.id == item_id) {
                    match (&delta, &mut item.kind) {
                        (ItemDelta::Text { delta }, ItemKind::AgentMessage { text }) => {
                            text.push_str(delta);
                            self.activity = "Writing".into();
                        }
                        (ItemDelta::Thinking { delta }, ItemKind::Reasoning { text, .. }) => {
                            text.push_str(delta);
                            if self.running {
                                self.activity = "Thinking".into();
                            }
                        }
                        _ => {}
                    }
                }
                self.bump_rev(&item_id);
                if !self.scroll.follow {
                    self.scroll.new_output = true;
                }
            }
            EventPayload::ItemProgress { item_id, message } => {
                if let Some(item) = self.session.items.iter_mut().find(|i| i.id == item_id)
                    && let ItemKind::ToolCall { progress, .. } = &mut item.kind
                {
                    *progress = Some(message);
                }
                self.bump_rev(&item_id);
            }
            EventPayload::ItemCompleted { item } => {
                self.activity_for_item(&item, false);
                let id = item.id.clone();
                if let Some(pos) = self.session.items.iter().position(|i| i.id == id) {
                    self.session.items[pos] = item;
                } else {
                    self.session.items.push(item);
                }
                self.bump_rev(&id);
                if !self.scroll.follow {
                    self.scroll.new_output = true;
                }
            }
            EventPayload::QueueUpdated { queue } => {
                self.session.queue = queue;
                if let Some(Overlay::Queue(modal)) = self.overlay.as_mut() {
                    let mut items = Vec::new();
                    for q in &self.session.queue.steering {
                        items.push(QueueEntry {
                            queue_id: q.id.clone(),
                            kind: "steer",
                            text: q.text.clone(),
                            has_images: !q.images.is_empty(),
                            has_schema: q.output_schema.is_some(),
                        });
                    }
                    for q in &self.session.queue.followups {
                        items.push(QueueEntry {
                            queue_id: q.id.clone(),
                            kind: "queued",
                            text: q.text.clone(),
                            has_images: !q.images.is_empty(),
                            has_schema: q.output_schema.is_some(),
                        });
                    }
                    let was_empty = items.is_empty();
                    modal.items = items;
                    if modal.selected >= modal.items.len() {
                        modal.selected = modal.items.len().saturating_sub(1);
                    }
                    if was_empty {
                        self.overlay = None;
                        self.present_next_modal();
                    }
                }
            }
            EventPayload::ApprovalRequested { request } => {
                self.pending_approvals.push_back(request);
                self.present_next_modal();
                self.immediate = true;
            }
            EventPayload::ApprovalResolved {
                request_id,
                choice,
                cancelled,
            } => {
                self.pending_approvals
                    .retain(|r| r.request_id != request_id);
                if let Some(Overlay::Approval(m)) = &self.overlay
                    && m.request.request_id == request_id
                {
                    self.overlay = None;
                }
                if cancelled {
                    self.toast(NoticeLevel::Info, "Approval cancelled");
                } else if let Some(c) = choice
                    && c == ApprovalChoice::Deny
                {
                    self.toast(NoticeLevel::Info, "Tool call denied");
                }
                self.present_next_modal();
                self.immediate = true;
            }
            EventPayload::QuestionRequested { request } => {
                self.pending_questions.push_back(request);
                self.present_next_modal();
                self.immediate = true;
            }
            EventPayload::QuestionResolved { request_id, .. } => {
                self.pending_questions
                    .retain(|r| r.request_id != request_id);
                if let Some(Overlay::Question(m)) = &self.overlay
                    && m.request.request_id == request_id
                {
                    self.overlay = None;
                }
                self.present_next_modal();
                self.immediate = true;
            }
            EventPayload::ContextUsage { usage } => {
                self.session.context = usage;
            }
            EventPayload::ModeChanged { mode } => {
                self.session.meta.mode = mode;
                self.toast(
                    NoticeLevel::Info,
                    format!(
                        "Mode: {} — {}",
                        Theme::mode_label(mode),
                        Theme::mode_description(mode)
                    ),
                );
            }
            EventPayload::ModelChanged { provider, model } => {
                self.session.meta.provider = provider.clone();
                self.session.meta.model = model.clone();
                self.toast(NoticeLevel::Info, format!("Model: {provider}/{model}"));
            }
            EventPayload::EffortChanged { effort } => {
                self.session.meta.effort = effort.clone();
                let label = effort.as_deref().unwrap_or("default");
                self.toast(NoticeLevel::Info, format!("Effort: {label}"));
            }
            EventPayload::GoalUpdated { goal } => {
                self.session.active_goal = Some(goal);
            }
            EventPayload::TitleChanged { title } => {
                self.session.meta.title = title;
            }
            EventPayload::SessionUpdated { meta } => {
                let items = std::mem::take(&mut self.session.items);
                let queue = self.session.queue.clone();
                let context = self.session.context.clone();
                let branch = self.session.git_branch.clone();
                let last_seq = self.session.last_seq;
                let active_goal = self.session.active_goal.clone();
                self.session = SessionView {
                    meta,
                    items,
                    queue,
                    context,
                    git_branch: branch,
                    last_seq,
                    active_goal,
                };
            }
            EventPayload::PlanUpdated { todos } => {
                self.session.meta.todos = todos;
            }
            EventPayload::Notice { level, message } => {
                self.toast(level, message);
                if level != NoticeLevel::Info {
                    self.immediate = true;
                }
            }
            EventPayload::ResyncRequired { .. } => {
                self.emit(TuiAction::LoadSnapshot {
                    session_id: self.session_id(),
                    switch: false,
                });
            }
            EventPayload::InputSteered { .. }
            | EventPayload::InputInjected { .. }
            | EventPayload::TurnStatusHint { .. } => {}
        }
        self.dirty = true;
    }

    fn activity_for_item(&mut self, item: &Item, started: bool) {
        if !started {
            if self.running && matches!(item.kind, ItemKind::ToolCall { .. }) {
                self.activity = "Thinking".into();
            }
            return;
        }
        if let ItemKind::ToolCall {
            name, presentation, ..
        } = &item.kind
        {
            let label = presentation
                .as_ref()
                .and_then(|p| {
                    if p.summary.is_some() {
                        p.summary.clone()
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| name.clone());
            self.activity = format!("Running {}", ris_wire::truncate_chars(&label, 48));
        }
    }

    pub fn handle_result(&mut self, result: ActionResult) {
        match result {
            ActionResult::Submit(res) => match res {
                Ok(outcome) => match outcome.result() {
                    SubmitResult::Started | SubmitResult::Steered | SubmitResult::Queued => {
                        self.pending_submit_text = None;
                    }
                    SubmitResult::Rejected => {
                        let reason = outcome
                            .reason()
                            .unwrap_or("submission rejected")
                            .to_string();
                        self.restore_pending_submit();
                        self.toast(NoticeLevel::Warn, reason);
                    }
                },
                Err(e) => {
                    self.restore_pending_submit();
                    self.toast(NoticeLevel::Error, format!("Submit failed: {e}"));
                    if !self.running {
                        self.activity.clear();
                    }
                }
            },
            ActionResult::Snapshot { snapshot, switch } => {
                self.apply_snapshot(*snapshot, switch);
            }
            ActionResult::Sessions(res) => match res {
                Ok(list) => {
                    self.sessions = list;
                    if let Some(Overlay::Sessions(p)) = &mut self.overlay {
                        let items: Vec<(String, SessionSummary)> = self
                            .sessions
                            .iter()
                            .map(|s| {
                                (
                                    format!(
                                        "{} {} {} {} {} {}",
                                        s.title,
                                        s.cwd,
                                        s.provider,
                                        s.model,
                                        s.id.short(),
                                        s.id.as_str()
                                    ),
                                    s.clone(),
                                )
                            })
                            .collect();
                        p.set_items(items);
                    }
                }
                Err(e) => self.toast(NoticeLevel::Error, format!("Could not list sessions: {e}")),
            },
            ActionResult::SearchSessions { query, results } => match results {
                Ok(list) => {
                    if list.is_empty() {
                        self.toast(NoticeLevel::Info, format!("No sessions matched `{query}`."));
                    } else {
                        let items: Vec<(String, SessionSummary)> = list
                            .into_iter()
                            .map(|s| {
                                (
                                    format!(
                                        "{} {} {} {} {} {} {}",
                                        s.title,
                                        s.preview,
                                        s.cwd,
                                        s.provider,
                                        s.model,
                                        s.id.short(),
                                        s.id.as_str()
                                    ),
                                    s,
                                )
                            })
                            .collect();
                        let picker = PickerState::new(
                            format!("Search: {query}"),
                            items,
                            "No matching sessions",
                        );
                        if matches!(
                            self.overlay,
                            Some(Overlay::Approval(_) | Overlay::Question(_))
                        ) {
                            self.toast(
                                NoticeLevel::Info,
                                "Answer the active prompt before switching sessions.",
                            );
                        } else {
                            self.overlay = Some(Overlay::Sessions(picker));
                        }
                    }
                }
                Err(e) => self.toast(NoticeLevel::Error, format!("Search failed: {e}")),
            },
            ActionResult::MentionCompletions {
                at_pos,
                cursor,
                prefix,
                candidates,
            } => {
                if self.input.cursor == cursor
                    && self.input.text.len() >= cursor
                    && self.input.text.is_char_boundary(at_pos)
                    && self.input.text.is_char_boundary(cursor)
                    && self.input.text.get(at_pos..cursor) == Some(&format!("@{prefix}"))
                    && let Some(first) = candidates.first()
                {
                    let replacement = if first.contains(' ') {
                        format!("@\"{first}\" ")
                    } else {
                        format!("@{first} ")
                    };
                    let after = self.input.text[cursor..].to_string();
                    let mut next = String::with_capacity(at_pos + replacement.len() + after.len());
                    next.push_str(&self.input.text[..at_pos]);
                    next.push_str(&replacement);
                    let new_cursor = next.len();
                    next.push_str(&after);
                    self.input.text = next;
                    self.input.cursor = new_cursor;
                    if candidates.len() > 1 {
                        let others: Vec<&str> = candidates
                            .iter()
                            .skip(1)
                            .take(4)
                            .map(String::as_str)
                            .collect();
                        self.toast(
                            NoticeLevel::Info,
                            format!("Completed @{first} (also: {})", others.join(", ")),
                        );
                    }
                }
            }
            ActionResult::Models(res) => match res {
                Ok(resp) => {
                    self.models = flatten_models(&resp);
                    self.providers = resp.providers;
                    if let Some(Overlay::Models(p)) = &mut self.overlay {
                        let current = p.current().map(ModelChoice::label);
                        p.set_items(model_items(&self.models));
                        if let Some(label) = current
                            && let Some(idx) = p
                                .filtered
                                .iter()
                                .position(|i| p.items[*i].1.label() == label)
                        {
                            p.selected = idx;
                        }
                    }
                }
                Err(e) => self.toast(NoticeLevel::Error, format!("Could not list models: {e}")),
            },
            ActionResult::SavedDefault(result) => match result {
                Ok(()) => self.toast(NoticeLevel::Info, "Default saved for future launches"),
                Err(e) => self.toast(NoticeLevel::Error, e),
            },
            ActionResult::InfoModal { title, lines } => {
                self.open_info_modal(InfoModal {
                    title,
                    lines,
                    scroll: 0,
                });
            }
            ActionResult::GoalState(res) => match res {
                Ok(Some(goal)) => {
                    let is_terminal = goal.status.is_terminal();
                    self.session.active_goal = Some(goal.clone());
                    if is_terminal || !self.running {
                        self.show_goal_modal(&goal);
                    } else {
                        self.toast(
                            NoticeLevel::Info,
                            format!(
                                "Goal {} (cycle {}/{})",
                                goal.status.as_str(),
                                goal.cycle.max(1),
                                goal.max_cycles
                            ),
                        );
                    }
                }
                Ok(None) => self.toast(
                    NoticeLevel::Info,
                    "No active or recent goal in this session.",
                ),
                Err(e) => self.toast(NoticeLevel::Error, format!("Goal error: {e}")),
            },
            ActionResult::Unit(label, res) => {
                if let Err(e) = res {
                    let prefix = label.unwrap_or_else(|| "Action failed".into());
                    self.toast(NoticeLevel::Error, format!("{prefix}: {e}"));
                }
            }
        }
        self.dirty = true;
    }

    fn model_target(&self, command: &str, raw: &str) -> Result<(String, String), String> {
        let find = |id: &str| {
            self.providers
                .iter()
                .find(|p| p.id.eq_ignore_ascii_case(id))
        };
        let current = &self.session.meta.provider;
        let (id, model) = if matches!(command, "provider" | "providers") {
            let mut words = raw.split_whitespace();
            let first = words.next().unwrap_or_default();
            let (id, model) = match first.split_once('/') {
                Some((id, model)) => (id, Some(model)),
                None => (first, words.next()),
            };
            if words.next().is_some() {
                return Err("Use /model provider/model".into());
            }
            let p = find(id)
                .or_else(|| find(provider_alias(&id.to_ascii_lowercase())))
                .ok_or("Unknown provider. Use /connect.")?;
            (
                p.id.as_str(),
                model.or_else(|| p.preferred_model()).unwrap_or_default(),
            )
        } else {
            let (prefix, model) = split_model_ref(raw, |id| find(id).is_some());
            let mut matches = self.models.iter().filter(|m| m.model.id == model);
            let id = if let Some(id) = prefix {
                id
            } else if self
                .models
                .iter()
                .any(|m| m.provider == *current && m.model.id == model)
            {
                current
            } else if let Some(m) = matches.next() {
                if matches.next().is_some() {
                    return Err("Ambiguous model. Specify provider/model.".into());
                }
                &m.provider
            } else {
                current
            };
            (id, model)
        };
        let p = find(id).ok_or("Provider unavailable. Use /connect.")?;
        if model.is_empty()
            || model.contains(char::is_whitespace)
            || (p.kind == "mock" && !p.models.iter().any(|m| m.id == model))
        {
            return Err("Invalid model. Use /model to select one.".into());
        }
        Ok((p.id.clone(), model.to_string()))
    }

    fn restore_pending_submit(&mut self) {
        if let Some(text) = self.pending_submit_text.take()
            && self.input.is_empty()
        {
            self.input.set_text(text);
        }
    }

    fn apply_snapshot(&mut self, snap: SessionSnapshot, switch: bool) {
        let same_session = snap.meta.id == self.session.meta.id;
        let new_view = SessionView::from_snapshot(snap.clone());
        if switch || !same_session {
            self.session = new_view;
            self.input.clear();
            self.overlay = None;
            self.pending_approvals.clear();
            self.pending_questions.clear();
            self.deferred_info_modal = None;
            self.pending_submit_text = None;
            self.slash_selected = 0;
            self.expanded_turns.clear();
            self.expanded_items.clear();
            self.scroll = ScrollState::default();
            self.toast = None;
            self.running = snap.running;
            self.turn_started_at = if snap.running {
                Some(Instant::now())
            } else {
                None
            };
            self.activity = if snap.running {
                "Working…".into()
            } else {
                String::new()
            };
            self.rebuild_revs();
            self.pending_approvals = snap.pending.approvals.into_iter().collect();
            self.pending_questions = snap.pending.questions.into_iter().collect();
            self.present_next_modal();
            let id = self.session.meta.id.clone();
            let after = self.session.last_seq;
            self.emit(TuiAction::Subscribe {
                session_id: id,
                after_seq: after,
            });
        } else {
            self.session = new_view;
            self.pending_approvals = snap.pending.approvals.into_iter().collect();
            self.pending_questions = snap.pending.questions.into_iter().collect();
            if matches!(
                self.overlay,
                Some(Overlay::Approval(_)) | Some(Overlay::Question(_))
            ) {
                self.overlay = None;
            }
            self.present_next_modal();
            self.running = snap.running;
            if self.running && self.turn_started_at.is_none() {
                self.turn_started_at = Some(Instant::now());
            }
            if !self.running {
                self.turn_started_at = None;
                self.activity.clear();
            }
            // Preserve the user's scroll position across same-session resyncs;
            // `transcript_metrics` clamps `scroll.top` on the next draw.
            self.rebuild_revs();
            // Re-subscribe from the snapshot cursor: the old stream may have
            // been closed by a resync signal or a server-side gap.
            let id = self.session.meta.id.clone();
            let after = self.session.last_seq;
            self.emit(TuiAction::Subscribe {
                session_id: id,
                after_seq: after,
            });
        }
        self.dirty = true;
        self.immediate = true;
    }
}

impl SessionView {
    fn from_snapshot_placeholder() -> Self {
        let now = now_ms();
        Self {
            meta: SessionMeta {
                id: SessionId::new(),
                title: String::new(),
                cwd: String::new(),
                created_at: now,
                updated_at: now,
                parent: None,
                provider: String::new(),
                model: String::new(),
                effort: None,
                mode: PermissionMode::Default,
                leaf: None,
                leaf_authoritative: true,
                todos: Vec::new(),
                usage: Usage::default(),
                cost_usd: 0.0,
            },
            items: Vec::new(),
            queue: QueueState::default(),
            context: ContextUsage::default(),
            git_branch: None,
            last_seq: 0,
            active_goal: None,
        }
    }
}

fn model_items(models: &[ModelChoice]) -> Vec<(String, ModelChoice)> {
    models
        .iter()
        .map(|m| {
            (
                format!(
                    "{} {} {}k",
                    m.label(),
                    m.model.display_name.as_deref().unwrap_or(""),
                    m.model.context_window / 1000
                ),
                m.clone(),
            )
        })
        .collect()
}

fn flatten_models(resp: &ModelsResponse) -> Vec<ModelChoice> {
    let mut out = Vec::new();
    for p in &resp.providers {
        for m in &p.models {
            out.push(ModelChoice {
                provider: p.id.clone(),
                model: m.clone(),
            });
        }
    }
    out
}

fn status_label(s: TurnStatus) -> &'static str {
    match s {
        TurnStatus::Completed => "completed",
        TurnStatus::Cancelled => "cancelled",
        TurnStatus::Failed => "failed",
        TurnStatus::Interrupted => "interrupted",
        TurnStatus::MaxSteps => "max steps reached",
        TurnStatus::BudgetExceeded => "token budget exceeded",
    }
}

pub fn help_modal() -> InfoModal {
    topic_help("", true)
}

fn topic_help(topic: &str, local: bool) -> InfoModal {
    let topic = topic.trim().trim_start_matches('/').to_ascii_lowercase();
    let mut lines = Vec::new();
    let mut groups = Vec::new();
    for cmd in COMMANDS {
        if !groups.contains(&cmd.group) {
            groups.push(cmd.group);
        }
    }
    let group = groups.iter().any(|g| g.eq_ignore_ascii_case(&topic));
    let command = if group { None } else { find_command(&topic) };
    if topic.is_empty() {
        lines.push("Try /help model, /help sessions or /help shortcuts".into());
    }
    for group in groups {
        let mut heading = false;
        for cmd in COMMANDS.iter().filter(|c| c.group == group) {
            if !local && cmd.name == "connect" {
                continue;
            }
            if !topic.is_empty()
                && !group.eq_ignore_ascii_case(&topic)
                && command.is_none_or(|c| c.name != cmd.name)
            {
                continue;
            }
            if !heading {
                if !lines.is_empty() {
                    lines.push(String::new());
                }
                lines.push(format!("## {group}"));
                heading = true;
            }
            lines.push(format!("{}\t{}", cmd.usage(), cmd.description));
        }
    }
    if let Some(cmd) = command {
        let detail = match cmd.name {
            "model" if !local => "/model\tChoose a model offered by the server",
            "connect" if !local => "Connections are managed on the server.",
            "model" => {
                "/model openai/gpt-5\tSwitch this session only\n/model default [provider/model]\tSave current or given model for future launches\nCtrl+D\tSave the selected model in picker for future launches\nCtrl+N\tConnect another provider locally"
            }
            "connect" => {
                "/connect openai\tEnter a key in the hidden field. Remote connections are managed on the server."
            }
            "mode" => {
                "/mode auto\tAllow edits, shell and network automatically; ask on destructive git commands\n/mode yolo\tBypass all approval prompts except hard safety blocks"
            }
            "help" => "/help shortcuts\tShow all keyboard shortcuts",
            "queue" => {
                "Tab\tQueue a message during a turn\nAlt+M\tSend the first queued message immediately\nEnter\tSend the selected queued message immediately (in /queue)\nDelete\tRemove the selected message"
            }
            _ => "",
        };
        lines.extend(detail.lines().map(String::from));
    }
    if matches!(topic.as_str(), "" | "keys" | "shortcuts") {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push("## Shortcuts".into());
        for (key, description) in [
            ("Enter", "Send a message or steer a running turn"),
            (
                "Tab",
                "Complete `/cmd` or `@file`, or queue a follow-up during a turn",
            ),
            ("Alt+M", "Send the first queued message immediately"),
            ("!cmd", "Run a local workspace shell command directly"),
            ("Shift+Enter / Ctrl+J", "Insert a newline"),
            ("Esc", "Dismiss menu, stop a turn, or stop an active /goal"),
            ("Ctrl+C", "Cancel, clear input or press twice to exit"),
            ("Ctrl+P", "Open the command palette"),
            ("Shift+Tab", "Cycle auto ↔ yolo"),
            ("Ctrl+O / Ctrl+T", "Toggle tool output / thinking"),
            ("Ctrl+B", "Toggle the sidebar"),
            ("Ctrl+R", "Search input history"),
            ("PgUp / PgDn", "Scroll the transcript"),
            ("Drag / release", "Select transcript text and copy it"),
            ("F1", "Open help"),
        ] {
            lines.push(format!("{key}\t{description}"));
        }
        if local {
            lines.push("## Model picker".into());
            lines.push("Ctrl+D / Ctrl+N\tSave default / connect a provider locally".into());
        }
        lines.push("## Approval".into());
        lines.push("1 / y\tAllow once".into());
        lines.push("2 / s\tAllow this scope for the session".into());
        lines.push("3 / n / Esc\tDeny".into());
    }
    if lines.is_empty() {
        lines.push("Unknown topic. Use /help for all commands.".into());
    }
    InfoModal {
        title: "Help".into(),
        lines,
        scroll: 0,
    }
}

fn extract_last_code_block(markdown: &str) -> Option<String> {
    let mut blocks: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut cur = Vec::new();
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            if in_fence {
                blocks.push(cur.join("\n"));
                cur.clear();
                in_fence = false;
            } else {
                in_fence = true;
            }
        } else if in_fence {
            cur.push(line);
        }
    }
    blocks.into_iter().rev().find(|b| !b.trim().is_empty())
}

impl App {
    fn show_goal_modal(&mut self, goal: &GoalState) {
        let mut lines = vec![
            format!("Status:\t{}", goal.status.as_str()),
            format!("Cycle:\t{} / {}", goal.cycle.max(1), goal.max_cycles),
            format!("Goal:\t{}", goal.goal),
            format!(
                "Stats:\t{} steps · {} tools · ${:.4}",
                goal.total_steps, goal.total_tool_calls, goal.total_cost_usd
            ),
        ];
        if let Some(cmd) = &goal.verify_command {
            let state = match &goal.last_verify_summary {
                Some(s) if goal.last_verify_ok => format!("PASS ({s})"),
                Some(s) => format!("FAIL ({s})"),
                None => "pending".into(),
            };
            lines.push(format!("Verify:\t`{cmd}` — {state}"));
        }
        if let Some(err) = &goal.last_error {
            lines.push(format!("Last error:\t{err}"));
        }
        if !goal.milestones.is_empty() {
            lines.push(String::new());
            lines.push("## Milestones".into());
            for m in &goal.milestones {
                lines.push(format!("  - {m}"));
            }
        }
        if !goal.dead_ends.is_empty() {
            lines.push(String::new());
            lines.push("## Dead ends".into());
            for d in &goal.dead_ends {
                lines.push(format!("  - {d}"));
            }
        }
        self.open_info_modal(InfoModal {
            title: "Goal Status".into(),
            lines,
            scroll: 0,
        });
    }

    /// Delegate `@path` Tab completion to `TuiHost` so `ris-tui` never performs
    /// direct local filesystem I/O (which would leak client paths in `ris attach`).
    fn try_complete_at_mention(&mut self) -> bool {
        let cursor = self.input.cursor.min(self.input.text.len());
        let before = &self.input.text[..cursor];
        let Some(at_pos) = before.rfind('@') else {
            return false;
        };
        if at_pos > 0 {
            let prev = before[..at_pos].chars().next_back().unwrap_or(' ');
            if !prev.is_whitespace() && !matches!(prev, '(' | '[' | '{' | ',') {
                return false;
            }
        }
        let prefix = &before[at_pos + 1..];
        if prefix.chars().any(char::is_whitespace) {
            return false;
        }
        self.emit(TuiAction::CompleteMention {
            session_id: self.session_id(),
            at_pos,
            cursor,
            prefix: prefix.to_string(),
        });
        true
    }
}

fn parse_model_default_arg(trimmed: &str) -> Option<&str> {
    if trimmed.eq_ignore_ascii_case("default") {
        return Some("");
    }
    let (head, rest) = trimmed.split_once(char::is_whitespace)?;
    head.eq_ignore_ascii_case("default").then_some(rest.trim())
}
