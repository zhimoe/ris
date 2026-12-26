//! Shared live session state, event hub and interactive brokers.
//!
//! The session actor owns command decisions; the turn task shares `LiveState`
//! for live transcript projection and persistence. All state mutations are
//! short synchronous critical sections; disk writes happen after releasing the
//! state lock, serialized by `SharedSession::persist`.

use crate::hooks::HookEngine;
use crate::policy::PolicyEngine;
use crate::runtime::{RuntimeError, RuntimeInner};
use crate::sandbox::Sandbox;
use crate::skills::{InstructionFile, SkillRegistry};
use crate::store::{
    IdempotencyRecord, InteractionKind, InteractionStatus, PersistedInteraction, SessionEntry,
    SessionRuntimeState,
};
use crate::tools::ProgressFn;
use ris_wire::*;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex as AsyncMutex, broadcast, oneshot};
use tokio_util::sync::CancellationToken;

const BACKLOG_CAP: usize = 4096;
const BROADCAST_CAP: usize = 2048;

// ---------------------------------------------------------------------------
// Event hub
// ---------------------------------------------------------------------------

struct HubInner {
    next_seq: u64,
    backlog: VecDeque<AgentEvent>,
    /// Sequence numbers that were allocated for a durable commit that failed
    /// before publication, when a later concurrent event already advanced
    /// `next_seq`. Tracks non-existent seqs so live subscribers don't mistake
    /// rolled-back allocations for dropped broadcast events.
    aborted_seqs: BTreeSet<u64>,
}

pub struct EventHub {
    inner: Arc<StdMutex<HubInner>>,
    tx: broadcast::Sender<AgentEvent>,
}

pub struct EventSubscription {
    inner: Arc<StdMutex<HubInner>>,
    pub replay: Vec<AgentEvent>,
    receiver: broadcast::Receiver<AgentEvent>,
    pub gap: bool,
    pub last_seq: u64,
    pub oldest_seq: u64,
    cursor: u64,
    pending: VecDeque<AgentEvent>,
    session_id: Option<SessionId>,
}

impl EventSubscription {
    pub fn set_session_id(&mut self, id: SessionId) {
        self.session_id = Some(id);
    }

    pub fn next_replay(&mut self) -> Option<AgentEvent> {
        if self.replay.is_empty() {
            None
        } else {
            let ev = self.replay.remove(0);
            self.cursor = self.cursor.max(ev.seq);
            Some(ev)
        }
    }

    fn resync_event(&self, oldest_seq: u64) -> AgentEvent {
        AgentEvent {
            seq: 0,
            session_id: self.session_id.clone().unwrap_or_default(),
            turn_id: None,
            timestamp: now_ms(),
            payload: EventPayload::ResyncRequired { oldest_seq },
        }
    }

    /// Try to stage backlog events strictly between `cursor` and `until_seq`.
    /// Returns false when the retained backlog no longer covers the gap.
    fn fill_from_backlog_until(&mut self, until_seq: u64) -> bool {
        let needed_start = self.cursor + 1;
        if needed_start >= until_seq {
            return true;
        }
        let inner = self.inner.lock().unwrap();
        let oldest = inner
            .backlog
            .front()
            .map(|e| e.seq)
            .unwrap_or(inner.next_seq + 1);
        if oldest > needed_start
            && (needed_start..oldest.min(until_seq)).any(|s| !inner.aborted_seqs.contains(&s))
        {
            return false;
        }
        let missing: Vec<AgentEvent> = inner
            .backlog
            .iter()
            .filter(|e| e.seq > self.cursor && e.seq < until_seq)
            .cloned()
            .collect();
        let aborted_in_range = inner.aborted_seqs.range(needed_start..until_seq).count() as u64;
        if missing.len() as u64 + aborted_in_range != until_seq - needed_start {
            return false;
        }
        drop(inner);
        self.pending.extend(missing);
        true
    }

    /// Stage all retained backlog events after `cursor`. Returns false when an
    /// unrecoverable gap exists.
    fn fill_from_backlog(&mut self) -> bool {
        let inner = self.inner.lock().unwrap();
        let needed_start = self.cursor + 1;
        let oldest = inner
            .backlog
            .front()
            .map(|e| e.seq)
            .unwrap_or(inner.next_seq + 1);
        if oldest > needed_start && oldest > 1 {
            return false;
        }
        let missed: Vec<AgentEvent> = inner
            .backlog
            .iter()
            .filter(|e| e.seq > self.cursor)
            .cloned()
            .collect();
        drop(inner);
        self.pending.extend(missed);
        true
    }

    /// Receive the next live event, skipping anything already replayed.
    ///
    /// Broadcast lag and sequence gaps are recovered by replaying the hub's
    /// retained backlog. When the gap predates the retained backlog a synthetic
    /// `ResyncRequired` event is returned so consumers can refetch a snapshot
    /// and resubscribe instead of silently missing approvals or terminal states.
    pub async fn recv(&mut self) -> Option<AgentEvent> {
        loop {
            if let Some(ev) = self.pending.pop_front() {
                if ev.seq <= self.cursor {
                    continue;
                }
                self.cursor = ev.seq;
                return Some(ev);
            }
            match self.receiver.recv().await {
                Ok(ev) => {
                    if ev.seq <= self.cursor {
                        continue;
                    }
                    if ev.seq > self.cursor + 1 {
                        if self.fill_from_backlog_until(ev.seq) {
                            self.pending.push_back(ev);
                            continue;
                        }
                        let oldest = {
                            let inner = self.inner.lock().unwrap();
                            inner
                                .backlog
                                .front()
                                .map(|e| e.seq)
                                .unwrap_or(inner.next_seq + 1)
                        };
                        self.cursor = self.cursor.max(ev.seq);
                        self.oldest_seq = oldest;
                        self.gap = true;
                        return Some(self.resync_event(oldest));
                    }
                    self.cursor = ev.seq;
                    return Some(ev);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if self.fill_from_backlog() {
                        continue;
                    }
                    let (oldest, next_seq) = {
                        let inner = self.inner.lock().unwrap();
                        (
                            inner
                                .backlog
                                .front()
                                .map(|e| e.seq)
                                .unwrap_or(inner.next_seq + 1),
                            inner.next_seq,
                        )
                    };
                    self.cursor = self.cursor.max(next_seq);
                    self.oldest_seq = oldest;
                    self.gap = true;
                    return Some(self.resync_event(oldest));
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

impl EventHub {
    pub fn new() -> Self {
        Self::with_initial(0, Vec::new())
    }

    /// Hydrate an event hub from persisted sequence state and recent events
    /// after a process restart or actor reload.
    pub fn with_initial(initial_seq: u64, initial_backlog: Vec<AgentEvent>) -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAP);
        let mut next_seq = initial_seq;
        let mut backlog = VecDeque::new();
        for ev in initial_backlog {
            if ev.seq > next_seq {
                next_seq = ev.seq;
            }
            backlog.push_back(ev);
            while backlog.len() > BACKLOG_CAP {
                backlog.pop_front();
            }
        }
        Self {
            inner: Arc::new(StdMutex::new(HubInner {
                next_seq,
                backlog,
                aborted_seqs: BTreeSet::new(),
            })),
            tx,
        }
    }

    /// Allocate the next sequence number and construct an event without
    /// publishing it yet (used for commit-before-broadcast durable writes).
    pub fn allocate(
        &self,
        session_id: &SessionId,
        turn_id: Option<TurnId>,
        mut payload: EventPayload,
    ) -> AgentEvent {
        crate::redact::redact_event_payload(&mut payload);
        let mut inner = self.inner.lock().unwrap();
        inner.next_seq += 1;
        AgentEvent {
            seq: inner.next_seq,
            session_id: session_id.clone(),
            turn_id,
            timestamp: now_ms(),
            payload,
        }
    }

    /// Reclaim or mark sequence numbers from an uncommitted `allocate()` whose
    /// durable storage write failed before publication.
    pub fn discard_allocated(&self, seqs: &[u64]) {
        if seqs.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        // Fast path: if these seqs are contiguous at the tip of `next_seq`
        // (nothing interleaved), roll `next_seq` back cleanly.
        let mut sorted = seqs.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let first = sorted[0];
        let last = *sorted.last().unwrap();
        if last == inner.next_seq && (last - first + 1) as usize == sorted.len() {
            inner.next_seq = first.saturating_sub(1);
            // Also trim any trailing aborted seqs that now sit at the tip.
            while inner.next_seq > 0 {
                let cur = inner.next_seq;
                if !inner.aborted_seqs.remove(&cur) {
                    break;
                }
                inner.next_seq -= 1;
            }
            return;
        }
        for s in sorted {
            inner.aborted_seqs.insert(s);
        }
        if let Some(oldest) = inner.backlog.front().map(|e| e.seq) {
            inner.aborted_seqs.retain(|&s| s >= oldest);
        }
    }

    /// Publish a previously allocated event after durable storage commit.
    pub fn publish_allocated(&self, ev: AgentEvent) -> AgentEvent {
        let mut inner = self.inner.lock().unwrap();
        if ev.seq > inner.next_seq {
            inner.next_seq = ev.seq;
        }
        inner.backlog.push_back(ev.clone());
        while inner.backlog.len() > BACKLOG_CAP {
            inner.backlog.pop_front();
        }
        if let Some(oldest) = inner.backlog.front().map(|e| e.seq) {
            inner.aborted_seqs.retain(|&s| s >= oldest);
        }
        let _ = self.tx.send(ev.clone());
        ev
    }

    /// Sequence assignment, backlog insertion and broadcast happen in one
    /// critical section so broadcast order always matches sequence order.
    pub fn emit(
        &self,
        session_id: &SessionId,
        turn_id: Option<TurnId>,
        mut payload: EventPayload,
    ) -> AgentEvent {
        crate::redact::redact_event_payload(&mut payload);
        let mut inner = self.inner.lock().unwrap();
        inner.next_seq += 1;
        let seq = inner.next_seq;
        let ev = AgentEvent {
            seq,
            session_id: session_id.clone(),
            turn_id,
            timestamp: now_ms(),
            payload,
        };
        inner.backlog.push_back(ev.clone());
        while inner.backlog.len() > BACKLOG_CAP {
            inner.backlog.pop_front();
        }
        let _ = self.tx.send(ev.clone());
        ev
    }

    pub fn subscribe(&self, after_seq: Option<u64>) -> EventSubscription {
        // Subscribe before reading the backlog so no event between the two is lost.
        let receiver = self.tx.subscribe();
        let inner = self.inner.lock().unwrap();
        let oldest = inner
            .backlog
            .front()
            .map(|e| e.seq)
            .unwrap_or(inner.next_seq + 1);
        let after = after_seq.unwrap_or(0);
        let last_seq = inner.next_seq;
        let behind_gap = after_seq.is_some() && after < oldest.saturating_sub(1) && oldest > 1;
        let ahead_gap = after_seq.is_some() && after > last_seq;
        let gap = behind_gap || ahead_gap;
        let replay: Vec<AgentEvent> = inner
            .backlog
            .iter()
            .filter(|e| e.seq > after)
            .cloned()
            .collect();
        drop(inner);
        EventSubscription {
            inner: self.inner.clone(),
            replay,
            receiver,
            gap,
            last_seq,
            oldest_seq: oldest,
            cursor: after,
            pending: VecDeque::new(),
            session_id: None,
        }
    }

    pub fn last_seq(&self) -> u64 {
        self.inner.lock().unwrap().next_seq
    }

    pub fn oldest_seq(&self) -> u64 {
        let inner = self.inner.lock().unwrap();
        inner
            .backlog
            .front()
            .map(|e| e.seq)
            .unwrap_or(inner.next_seq + 1)
    }
}

impl Default for EventHub {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Live state and shared session
// ---------------------------------------------------------------------------

pub struct LiveState {
    pub meta: SessionMeta,
    pub entries: Vec<SessionEntry>,
    pub items: Vec<Item>,
    pub queue: QueueState,
    pub pending_approvals: Vec<ApprovalRequest>,
    pub pending_questions: Vec<QuestionRequest>,
    pub running: bool,
    pub context: ContextUsage,
    /// Last provider-reported context size (tokens) for the current conversation.
    pub reported_context_tokens: u64,
    /// True when `reported_context_tokens` reflects the current context.
    pub context_from_provider: bool,
    /// Exact-call session approvals: sha256(tool + canonical args).
    pub grants: HashSet<String>,
    /// Deferred tool names discovered in this session.
    pub discovered_tools: HashSet<String>,
    /// Durable runtime state fields synchronized with `runtime.json`.
    pub generation: u64,
    pub idempotency: HashMap<String, IdempotencyRecord>,
    pub runs: Vec<RunRecord>,
    pub interactions: Vec<PersistedInteraction>,
    pub last_activity_ms: i64,
}

pub struct SharedSession {
    pub(crate) parent_changes: Option<Arc<StdMutex<Vec<crate::tools::FileMutationData>>>>,
    pub inner: Arc<RuntimeInner>,
    pub hub: Arc<EventHub>,
    pub state: StdMutex<LiveState>,
    pub persist: AsyncMutex<()>,
    pub skills: Arc<SkillRegistry>,
    pub instructions: Vec<InstructionFile>,
    /// Directory-scoped instruction files discovered lazily as paths are read/edited,
    /// persisted across turns in insertion order so the prompt KV cache prefix stays stable.
    pub(crate) scoped_instructions: StdMutex<Vec<InstructionFile>>,
    pub policy: PolicyEngine,
    pub sandbox: Arc<dyn Sandbox>,
    pub hooks: HookEngine,
    pub git_branch: Option<String>,
    pub file_state_cache: Arc<crate::tools::fs::FileStateCache>,
    pub bg_shells: Arc<crate::tools::shell::BackgroundShellManager>,
    /// Subagents cannot prompt the user; Ask becomes Deny.
    pub auto_deny_approvals: bool,
    /// Serializes permission-mode changes with authorization and tool launch.
    pub mode_gate: AsyncMutex<()>,
    pub(crate) policy_version: AtomicU64,
    pub(crate) issued_approvals: StdMutex<HashSet<RequestId>>,
    pub(crate) issued_questions: StdMutex<HashSet<RequestId>>,
    /// Set after a persistence failure; further mutations are paused until restart.
    pub(crate) persist_failure: StdMutex<Option<String>>,
}

impl SharedSession {
    pub fn session_id(&self) -> SessionId {
        self.state.lock().unwrap().meta.id.clone()
    }

    pub fn touch_activity(&self) {
        self.state.lock().unwrap().last_activity_ms = now_ms();
    }

    pub fn last_activity_ms(&self) -> i64 {
        self.state.lock().unwrap().last_activity_ms
    }

    /// True when the session has no active turn, no pending approvals/questions,
    /// and no queued inputs, making it safe to evict from resident memory.
    pub fn is_idle(&self) -> bool {
        let st = self.state.lock().unwrap();
        !st.running
            && !self.inner.goals.is_running(&st.meta.id)
            && st.pending_approvals.is_empty()
            && st.pending_questions.is_empty()
            && st.queue.followups.is_empty()
            && st.queue.steering.is_empty()
    }

    pub fn snapshot_runtime_state(&self) -> SessionRuntimeState {
        let st = self.state.lock().unwrap();
        SessionRuntimeState {
            goal: self.inner.goals.status(&st.meta.id),
            generation: st.generation,
            last_seq: self.hub.last_seq(),
            idempotency: st.idempotency.clone(),
            runs: st.runs.clone(),
            queue: st.queue.clone(),
            interactions: st.interactions.clone(),
        }
    }

    pub async fn persist_runtime_state(&self) -> Result<(), RuntimeError> {
        let _guard = self.persist.lock().await;
        if let Some(err) = self.persist_failure() {
            return Err(RuntimeError::Internal(format!(
                "session persistence failed earlier: {err}"
            )));
        }
        let sid = self.session_id();
        let rt = self.snapshot_runtime_state();
        if let Err(e) = self.inner.store.save_runtime_state(&sid, &rt).await {
            self.record_persist_failure(format!("failed to persist runtime state: {e}"));
            return Err(e.into());
        }
        Ok(())
    }

    /// Persist a durable event and the current runtime state before broadcasting.
    pub async fn emit_durable(
        &self,
        turn_id: Option<TurnId>,
        payload: EventPayload,
    ) -> Result<AgentEvent, RuntimeError> {
        let _guard = self.persist.lock().await;
        if let Some(err) = self.persist_failure() {
            return Err(RuntimeError::Internal(format!(
                "session persistence failed earlier: {err}"
            )));
        }
        let sid = self.session_id();
        let ev = self.hub.allocate(&sid, turn_id.clone(), payload);
        let mut rt = self.snapshot_runtime_state();
        rt.last_seq = rt.last_seq.max(ev.seq);
        if let Err(e) = self
            .inner
            .store
            .commit_submission(&sid, &rt, std::slice::from_ref(&ev))
            .await
        {
            self.hub.discard_allocated(&[ev.seq]);
            self.record_persist_failure(format!("failed to persist durable event: {e}"));
            return Err(e.into());
        }
        let published = self.hub.publish_allocated(ev);
        if let Some(hook) = &self.inner.host.event_hook {
            hook(&published);
        }
        self.inner
            .audit
            .record_event(&sid, turn_id.as_ref(), &published.payload);
        Ok(published)
    }

    pub fn record_run_status(&self, turn_id: &TurnId, status: RunStatus, error: Option<String>) {
        let now = now_ms();
        let mut st = self.state.lock().unwrap();
        if let Some(run) = st.runs.iter_mut().find(|r| &r.turn_id == turn_id) {
            run.status = status;
            run.updated_at = now;
            if error.is_some() {
                run.error = error;
            }
            if status.is_terminal() {
                run.completed_at = Some(now);
            }
        }
    }

    pub fn record_tool_intent_start(
        &self,
        turn_id: &TurnId,
        call_id: CallId,
        tool: &str,
        args_digest: String,
        side_effecting: bool,
    ) {
        let now = now_ms();
        let mut st = self.state.lock().unwrap();
        if let Some(run) = st.runs.iter_mut().find(|r| &r.turn_id == turn_id) {
            run.pending_tool_intents.push(ToolIntent {
                call_id,
                tool: tool.to_string(),
                args_digest,
                side_effecting,
                started_at: now,
                completed_at: None,
            });
            run.updated_at = now;
        }
    }

    pub fn record_tool_intent_finish(&self, turn_id: &TurnId, call_id: &CallId) {
        let now = now_ms();
        let mut st = self.state.lock().unwrap();
        if let Some(run) = st.runs.iter_mut().find(|r| &r.turn_id == turn_id) {
            if let Some(intent) = run
                .pending_tool_intents
                .iter_mut()
                .rev()
                .find(|i| &i.call_id == call_id)
            {
                intent.completed_at = Some(now);
            }
            run.updated_at = now;
        }
    }

    pub fn discovered_tools(&self) -> HashSet<String> {
        self.state.lock().unwrap().discovered_tools.clone()
    }

    /// Mark deferred tools as discovered so their schemas are offered next step.
    pub fn discover_tools(&self, names: &[String]) {
        let tools = self.inner.tools.read().unwrap();
        let mut st = self.state.lock().unwrap();
        for name in names {
            if tools.is_deferred(name) {
                st.discovered_tools.insert(name.clone());
            }
        }
    }

    pub fn active_mode(&self) -> PermissionMode {
        self.state.lock().unwrap().meta.mode
    }

    /// Current policy evaluated against the live permission mode.
    pub fn current_policy(&self) -> PolicyEngine {
        self.policy.with_mode(self.active_mode())
    }

    pub fn policy_version(&self) -> u64 {
        self.policy_version.load(Ordering::SeqCst)
    }

    pub fn bump_policy_version(&self) -> u64 {
        self.policy_version.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn issue_approval(&self, id: &RequestId) {
        self.issued_approvals.lock().unwrap().insert(id.clone());
    }

    pub fn approval_was_issued(&self, id: &RequestId) -> bool {
        self.issued_approvals.lock().unwrap().contains(id)
    }

    pub fn issue_question(&self, id: &RequestId) {
        self.issued_questions.lock().unwrap().insert(id.clone());
    }

    pub fn question_was_issued(&self, id: &RequestId) -> bool {
        self.issued_questions.lock().unwrap().contains(id)
    }

    pub fn persist_failure(&self) -> Option<String> {
        self.persist_failure.lock().unwrap().clone()
    }

    pub(crate) fn record_persist_failure(&self, message: impl Into<String>) {
        let message = message.into();
        tracing::error!(session = %self.session_id(), "{message}");
        let mut slot = self.persist_failure.lock().unwrap();
        if slot.is_none() {
            *slot = Some(message);
        }
    }

    pub fn workspace(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(&self.state.lock().unwrap().meta.cwd)
    }

    pub fn emit(&self, turn_id: Option<TurnId>, payload: EventPayload) -> AgentEvent {
        let sid = self.session_id();
        let ev = self.hub.emit(&sid, turn_id.clone(), payload);
        if let Some(hook) = &self.inner.host.event_hook {
            hook(&ev);
        }
        self.inner
            .audit
            .record_event(&sid, turn_id.as_ref(), &ev.payload);
        ev
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        let st = self.state.lock().unwrap();
        let active_goal = self.inner.goals.status(&st.meta.id);
        SessionSnapshot {
            meta: st.meta.clone(),
            items: st.items.clone(),
            queue: st.queue.clone(),
            running: st.running,
            last_seq: self.hub.last_seq(),
            context: st.context.clone(),
            git_branch: self.git_branch.clone(),
            pending: PendingRequests {
                approvals: st.pending_approvals.clone(),
                questions: st.pending_questions.clone(),
            },
            active_goal,
        }
    }

    // ---- item projection -------------------------------------------------

    pub fn item_started(&self, item: &Item) {
        let mut view = item.clone();
        crate::redact::redact_item(&mut view);
        {
            let mut st = self.state.lock().unwrap();
            if !st.items.iter().any(|i| i.id == item.id) {
                st.items.push(view.clone());
            }
        }
        self.emit(
            view.turn_id.clone(),
            EventPayload::ItemStarted { item: view },
        );
    }

    /// Append a delta to the item's text/thinking and emit it.
    pub fn item_delta(&self, item_id: &ItemId, delta: ItemDelta, turn_id: Option<TurnId>) {
        let delta = crate::redact::redact_item_delta(delta);
        {
            let mut st = self.state.lock().unwrap();
            if let Some(item) = st.items.iter_mut().find(|i| &i.id == item_id) {
                match (&delta, &mut item.kind) {
                    (ItemDelta::Text { delta }, ItemKind::AgentMessage { text }) => {
                        text.push_str(delta)
                    }
                    (ItemDelta::Thinking { delta }, ItemKind::Reasoning { text, .. }) => {
                        text.push_str(delta)
                    }
                    _ => {}
                }
            }
        }
        self.emit(
            turn_id,
            EventPayload::ItemDelta {
                item_id: item_id.clone(),
                delta,
            },
        );
    }

    pub fn item_progress(&self, item_id: &ItemId, message: &str, turn_id: Option<TurnId>) {
        let message = crate::redact::redact_secrets(message);
        {
            let mut st = self.state.lock().unwrap();
            if let Some(item) = st.items.iter_mut().find(|i| &i.id == item_id)
                && let ItemKind::ToolCall { progress, .. } = &mut item.kind
            {
                *progress = Some(message.clone());
            }
        }
        self.emit(
            turn_id,
            EventPayload::ItemProgress {
                item_id: item_id.clone(),
                message,
            },
        );
    }

    /// Replace the live item without persisting (used for errors/compaction pre-persist).
    pub(crate) fn replace_item_local(&self, item: &Item) {
        let mut st = self.state.lock().unwrap();
        if let Some(pos) = st.items.iter().position(|i| i.id == item.id) {
            st.items[pos] = item.clone();
        } else {
            st.items.push(item.clone());
        }
    }

    /// Persist a finished item (entry ID == item ID) and publish `ItemCompleted`.
    ///
    /// The state transition is staged as a candidate and committed only after
    /// `append_entry` succeeds. On failure the item is marked failed in the
    /// live view, no transcript entry is committed, and persistence is paused so
    /// no later write can pretend to succeed.
    pub async fn finish_item(&self, mut item: Item) -> Item {
        if !item.status.is_terminal() {
            item.status = ItemStatus::Completed;
        }
        if item.completed_at.is_none() {
            item.completed_at = Some(now_ms());
        }
        crate::redact::redact_item(&mut item);
        let _guard = self.persist.lock().await;
        if let Some(err) = self.persist_failure() {
            item.status = ItemStatus::Failed;
            self.replace_item_local(&item);
            self.emit(
                item.turn_id.clone(),
                EventPayload::Notice {
                    level: NoticeLevel::Error,
                    message: format!(
                        "Not saved: persistence is paused after an earlier failure ({err}). Restart or repair storage before continuing."
                    ),
                },
            );
            return item;
        }
        let (sid, entry, meta) = {
            let st = self.state.lock().unwrap();
            let entry_id = EntryId::from(item.id.0.clone());
            let parent = st.meta.leaf.clone();
            let entry = SessionEntry::item(entry_id.clone(), parent, item.clone());
            let mut meta = st.meta.clone();
            meta.leaf = Some(entry_id);
            meta.leaf_authoritative = true;
            meta.updated_at = now_ms();
            (meta.id.clone(), entry, meta)
        };
        match self
            .inner
            .store
            .append_entry(&sid, entry.clone(), &meta)
            .await
        {
            Ok(()) => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.entries.push(entry);
                    st.meta = meta;
                    if let Some(pos) = st.items.iter().position(|i| i.id == item.id) {
                        st.items[pos] = item.clone();
                    } else {
                        st.items.push(item.clone());
                    }
                }
                let ev = self.emit(
                    item.turn_id.clone(),
                    EventPayload::ItemCompleted { item: item.clone() },
                );
                let rt = self.snapshot_runtime_state();
                let _ = self
                    .inner
                    .store
                    .commit_submission(&sid, &rt, std::slice::from_ref(&ev))
                    .await;
            }
            Err(e) => {
                item.status = ItemStatus::Failed;
                self.replace_item_local(&item);
                self.emit(
                    item.turn_id.clone(),
                    EventPayload::Notice {
                        level: NoticeLevel::Error,
                        message: format!("Failed to save transcript to disk: {e}"),
                    },
                );
                self.record_persist_failure(format!("failed to save transcript to disk: {e}"));
                let ev = self.emit(
                    item.turn_id.clone(),
                    EventPayload::ItemCompleted { item: item.clone() },
                );
                let rt = self.snapshot_runtime_state();
                let _ = self
                    .inner
                    .store
                    .commit_submission(&sid, &rt, std::slice::from_ref(&ev))
                    .await;
            }
        }
        item
    }

    /// Persist a compaction entry and publish the finalized compaction item.
    pub async fn finish_compaction(
        &self,
        mut item: Item,
        summary: String,
        first_kept: Option<EntryId>,
        tokens_before: u32,
        tokens_after: u32,
    ) -> Item {
        let summary = crate::redact::redact_secrets(&summary);
        item.kind = ItemKind::Compaction {
            summary: summary.clone(),
            tokens_before,
            tokens_after,
        };
        item.status = ItemStatus::Completed;
        item.completed_at = Some(now_ms());
        let _guard = self.persist.lock().await;
        if let Some(err) = self.persist_failure() {
            item.status = ItemStatus::Failed;
            self.replace_item_local(&item);
            self.emit(
                item.turn_id.clone(),
                EventPayload::Notice {
                    level: NoticeLevel::Error,
                    message: format!(
                        "Not saved: persistence is paused after an earlier failure ({err})."
                    ),
                },
            );
            return item;
        }
        let (sid, entry, meta) = {
            let st = self.state.lock().unwrap();
            let entry_id = EntryId::from(item.id.0.clone());
            let parent = st.meta.leaf.clone();
            let entry = SessionEntry::from_compaction(
                entry_id.clone(),
                parent,
                item.id.clone(),
                summary,
                first_kept,
                tokens_before,
                tokens_after,
            );
            let mut meta = st.meta.clone();
            meta.leaf = Some(entry_id);
            meta.leaf_authoritative = true;
            meta.updated_at = now_ms();
            (meta.id.clone(), entry, meta)
        };
        match self
            .inner
            .store
            .append_entry(&sid, entry.clone(), &meta)
            .await
        {
            Ok(()) => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.entries.push(entry);
                    st.meta = meta;
                    if let Some(pos) = st.items.iter().position(|i| i.id == item.id) {
                        st.items[pos] = item.clone();
                    } else {
                        st.items.push(item.clone());
                    }
                }
                let ev = self.emit(
                    item.turn_id.clone(),
                    EventPayload::ItemCompleted { item: item.clone() },
                );
                let rt = self.snapshot_runtime_state();
                let _ = self
                    .inner
                    .store
                    .commit_submission(&sid, &rt, std::slice::from_ref(&ev))
                    .await;
            }
            Err(e) => {
                item.status = ItemStatus::Failed;
                self.replace_item_local(&item);
                self.emit(
                    item.turn_id.clone(),
                    EventPayload::Notice {
                        level: NoticeLevel::Error,
                        message: format!("Failed to save compaction checkpoint: {e}"),
                    },
                );
                self.record_persist_failure(format!("failed to save compaction checkpoint: {e}"));
                let ev = self.emit(
                    item.turn_id.clone(),
                    EventPayload::ItemCompleted { item: item.clone() },
                );
                let rt = self.snapshot_runtime_state();
                let _ = self
                    .inner
                    .store
                    .commit_submission(&sid, &rt, std::slice::from_ref(&ev))
                    .await;
            }
        }
        item
    }

    // ---- metadata --------------------------------------------------------

    /// Mutate and persist session metadata under the persistence lock.
    /// The in-memory metadata is only updated after the store write succeeds.
    pub async fn update_meta<F: FnOnce(&mut SessionMeta)>(
        &self,
        f: F,
    ) -> Result<SessionMeta, RuntimeError> {
        let _guard = self.persist.lock().await;
        if let Some(err) = self.persist_failure() {
            return Err(RuntimeError::Internal(format!(
                "session persistence failed earlier: {err}"
            )));
        }
        let candidate = {
            let st = self.state.lock().unwrap();
            let mut meta = st.meta.clone();
            f(&mut meta);
            meta.updated_at = now_ms();
            meta
        };
        if let Err(e) = self.inner.store.update_meta(&candidate).await {
            self.record_persist_failure(format!("failed to persist session metadata: {e}"));
            return Err(e.into());
        }
        let mut st = self.state.lock().unwrap();
        st.meta = candidate.clone();
        Ok(candidate)
    }

    pub fn has_grant(&self, sig: &str) -> bool {
        self.state.lock().unwrap().grants.contains(sig)
    }

    pub fn add_grant(&self, sig: String) {
        self.state.lock().unwrap().grants.insert(sig);
    }

    // ---- queues ----------------------------------------------------------

    pub fn push_followup(&self, text: String, images: Vec<InputImage>) -> QueuedInput {
        self.push_queue_item(text, images, false, None)
    }

    pub fn push_queue_item(
        &self,
        text: String,
        images: Vec<InputImage>,
        durable: bool,
        idempotency_key: Option<String>,
    ) -> QueuedInput {
        let input = QueuedInput {
            id: QueueId::new().0,
            text,
            images,
            created_at: now_ms(),
            durable,
            idempotency_key,
            output_schema: None,
        };
        let queue = {
            let mut st = self.state.lock().unwrap();
            st.queue.followups.push(input.clone());
            st.queue.revision += 1;
            st.last_activity_ms = now_ms();
            st.queue.clone()
        };
        self.emit(None, EventPayload::QueueUpdated { queue });
        input
    }

    pub fn push_steer(
        &self,
        steering: &Arc<StdMutex<VecDeque<QueuedInput>>>,
        text: String,
    ) -> QueuedInput {
        self.push_steer_with_key(steering, text, None)
    }

    pub fn push_steer_with_key(
        &self,
        steering: &Arc<StdMutex<VecDeque<QueuedInput>>>,
        text: String,
        idempotency_key: Option<String>,
    ) -> QueuedInput {
        let input = QueuedInput {
            id: QueueId::new().0,
            text,
            images: vec![],
            created_at: now_ms(),
            durable: false,
            idempotency_key,
            output_schema: None,
        };
        steering.lock().unwrap().push_back(input.clone());
        let queue = {
            let mut st = self.state.lock().unwrap();
            st.queue.steering.push(input.clone());
            st.queue.revision += 1;
            st.last_activity_ms = now_ms();
            st.queue.clone()
        };
        self.emit(
            None,
            EventPayload::InputSteered {
                queue_id: input.id.clone(),
                text: input.text.clone(),
            },
        );
        self.emit(None, EventPayload::QueueUpdated { queue });
        input
    }

    pub fn take_steering(
        &self,
        steering: &Arc<StdMutex<VecDeque<QueuedInput>>>,
    ) -> Vec<QueuedInput> {
        let drained: Vec<QueuedInput> = steering.lock().unwrap().drain(..).collect();
        if drained.is_empty() {
            return drained;
        }
        let ids: HashSet<&str> = drained.iter().map(|q| q.id.as_str()).collect();
        let queue = {
            let mut st = self.state.lock().unwrap();
            st.queue.steering.retain(|q| !ids.contains(q.id.as_str()));
            st.queue.revision += 1;
            st.queue.clone()
        };
        self.emit(None, EventPayload::QueueUpdated { queue });
        drained
    }

    pub fn has_steering(&self, steering: &Arc<StdMutex<VecDeque<QueuedInput>>>) -> bool {
        !steering.lock().unwrap().is_empty()
    }

    pub fn pop_followup(&self) -> Option<QueuedInput> {
        self.pop_next_queued(false)
    }

    /// Pop the next queued input. When `only_durable` is true, only durable
    /// (`SubmitMode::Enqueue`) items are eligible (used after Cancelled/Failed
    /// turns or crash recovery so standard follow-ups are not silently consumed).
    pub fn pop_next_queued(&self, only_durable: bool) -> Option<QueuedInput> {
        let popped = {
            let mut st = self.state.lock().unwrap();
            let pos = if only_durable {
                st.queue.followups.iter().position(|q| q.durable)
            } else if !st.queue.followups.is_empty() {
                Some(0)
            } else {
                None
            };
            let idx = pos?;
            let q = st.queue.followups.remove(idx);
            st.queue.revision += 1;
            st.last_activity_ms = now_ms();
            (q, st.queue.clone())
        };
        self.emit(None, EventPayload::QueueUpdated { queue: popped.1 });
        Some(popped.0)
    }

    pub fn edit_queued(
        &self,
        queue_id: &str,
        text: String,
        expected_revision: Option<u64>,
        steering: Option<&Arc<StdMutex<VecDeque<QueuedInput>>>>,
    ) -> Result<QueueState, RuntimeError> {
        if text.trim().is_empty() {
            return Err(RuntimeError::InvalidInput(
                "queued message text cannot be empty".into(),
            ));
        }
        let queue = {
            let mut st = self.state.lock().unwrap();
            if let Some(exp) = expected_revision
                && st.queue.revision != exp
            {
                return Err(RuntimeError::Conflict(format!(
                    "queue revision mismatch: expected {exp}, actual {}",
                    st.queue.revision
                )));
            }
            let mut found = false;
            for item in &mut st.queue.followups {
                if item.id == queue_id {
                    item.text = text.clone();
                    found = true;
                    break;
                }
            }
            if !found {
                for item in &mut st.queue.steering {
                    if item.id == queue_id {
                        item.text = text.clone();
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                return Err(RuntimeError::NotFound(format!("queue item {queue_id}")));
            }
            if let Some(s) = steering {
                let mut q = s.lock().unwrap();
                for item in q.iter_mut() {
                    if item.id == queue_id {
                        item.text = text.clone();
                        break;
                    }
                }
            }
            st.queue.revision += 1;
            st.last_activity_ms = now_ms();
            st.queue.clone()
        };
        self.emit(
            None,
            EventPayload::QueueUpdated {
                queue: queue.clone(),
            },
        );
        Ok(queue)
    }

    pub fn remove_queued_checked(
        &self,
        queue_id: &str,
        expected_revision: Option<u64>,
        steering: Option<&Arc<StdMutex<VecDeque<QueuedInput>>>>,
    ) -> Result<QueueState, RuntimeError> {
        let queue = {
            let mut st = self.state.lock().unwrap();
            if let Some(exp) = expected_revision
                && st.queue.revision != exp
            {
                return Err(RuntimeError::Conflict(format!(
                    "queue revision mismatch: expected {exp}, actual {}",
                    st.queue.revision
                )));
            }
            let b1 = st.queue.steering.len();
            let b2 = st.queue.followups.len();
            st.queue.steering.retain(|x| x.id != queue_id);
            st.queue.followups.retain(|x| x.id != queue_id);
            let mut removed = st.queue.steering.len() != b1 || st.queue.followups.len() != b2;
            if let Some(s) = steering {
                let mut q = s.lock().unwrap();
                let before = q.len();
                q.retain(|x| x.id != queue_id);
                if q.len() != before {
                    removed = true;
                }
            }
            if !removed {
                return Err(RuntimeError::NotFound(format!("queue item {queue_id}")));
            }
            st.queue.revision += 1;
            st.last_activity_ms = now_ms();
            st.queue.clone()
        };
        self.emit(
            None,
            EventPayload::QueueUpdated {
                queue: queue.clone(),
            },
        );
        Ok(queue)
    }

    pub fn clear_queue(
        &self,
        expected_revision: Option<u64>,
        steering: Option<&Arc<StdMutex<VecDeque<QueuedInput>>>>,
    ) -> Result<QueueState, RuntimeError> {
        let queue = {
            let mut st = self.state.lock().unwrap();
            if let Some(exp) = expected_revision
                && st.queue.revision != exp
            {
                return Err(RuntimeError::Conflict(format!(
                    "queue revision mismatch: expected {exp}, actual {}",
                    st.queue.revision
                )));
            }
            if let Some(s) = steering {
                s.lock().unwrap().clear();
            }
            st.queue.steering.clear();
            st.queue.followups.clear();
            st.queue.revision += 1;
            st.last_activity_ms = now_ms();
            st.queue.clone()
        };
        self.emit(
            None,
            EventPayload::QueueUpdated {
                queue: queue.clone(),
            },
        );
        Ok(queue)
    }

    pub fn remove_queued(
        &self,
        queue_id: &str,
        steering: Option<&Arc<StdMutex<VecDeque<QueuedInput>>>>,
    ) -> bool {
        self.remove_queued_checked(queue_id, None, steering).is_ok()
    }

    /// Convert unconsumed steering items into follow-ups at the front of the queue.
    pub fn demote_leftover_steering(&self, steering: &Arc<StdMutex<VecDeque<QueuedInput>>>) {
        let leftover: Vec<QueuedInput> = steering.lock().unwrap().drain(..).collect();
        if leftover.is_empty() {
            return;
        }
        let ids: HashSet<&str> = leftover.iter().map(|q| q.id.as_str()).collect();
        let queue = {
            let mut st = self.state.lock().unwrap();
            st.queue.steering.retain(|q| !ids.contains(q.id.as_str()));
            for (i, item) in leftover.into_iter().enumerate() {
                st.queue.followups.insert(i, item);
            }
            st.queue.revision += 1;
            st.queue.clone()
        };
        self.emit(None, EventPayload::QueueUpdated { queue });
    }
}

// ---------------------------------------------------------------------------
// Interactive brokers
// ---------------------------------------------------------------------------

pub enum ApprovalOutcome {
    Choice(ApprovalChoice),
    Cancelled,
}

pub struct ApprovalBroker {
    shared: Arc<SharedSession>,
    turn_id: TurnId,
    pending: StdMutex<HashMap<RequestId, oneshot::Sender<ApprovalChoice>>>,
    auto_deny: bool,
}

impl ApprovalBroker {
    pub fn new(shared: Arc<SharedSession>, turn_id: TurnId) -> Self {
        let auto_deny = shared.auto_deny_approvals;
        Self {
            shared,
            turn_id,
            pending: StdMutex::new(HashMap::new()),
            auto_deny,
        }
    }

    #[allow(clippy::too_many_arguments)] // approval request carries all UI fields
    pub async fn request(
        &self,
        call_id: CallId,
        tool: &str,
        arguments: serde_json::Value,
        summary: String,
        preview: Option<String>,
        provenance: PermissionProvenance,
    ) -> ApprovalOutcome {
        if self.auto_deny {
            return ApprovalOutcome::Choice(ApprovalChoice::Deny);
        }
        let args_digest = crate::store::sha256_hex(
            serde_json::to_string(&arguments)
                .unwrap_or_default()
                .as_bytes(),
        );
        let req = ApprovalRequest {
            request_id: RequestId::new(),
            call_id: call_id.clone(),
            tool: tool.to_string(),
            arguments,
            summary,
            preview,
            provenance,
        };
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap()
            .insert(req.request_id.clone(), tx);
        self.shared.issue_approval(&req.request_id);
        let now = now_ms();
        let policy_ver = self.shared.policy_version();
        let sid = self.shared.session_id();
        {
            let mut st = self.shared.state.lock().unwrap();
            st.pending_approvals.push(req.clone());
            st.interactions.push(PersistedInteraction {
                request_id: req.request_id.clone(),
                session_id: sid,
                turn_id: self.turn_id.clone(),
                call_id: Some(call_id),
                tool: Some(tool.to_string()),
                args_digest: Some(args_digest),
                policy_version: policy_ver,
                kind: InteractionKind::Approval,
                status: InteractionStatus::Pending,
                created_at: now,
                resolved_at: None,
            });
            if let Some(run) = st.runs.iter_mut().find(|r| r.turn_id == self.turn_id) {
                run.status = RunStatus::Waiting;
                run.updated_at = now;
            }
            st.last_activity_ms = now;
        }
        let _ = self
            .shared
            .emit_durable(
                Some(self.turn_id.clone()),
                EventPayload::ApprovalRequested {
                    request: req.clone(),
                },
            )
            .await;
        match rx.await {
            Ok(choice) => ApprovalOutcome::Choice(choice),
            Err(_) => ApprovalOutcome::Cancelled,
        }
    }

    /// Resolve a pending approval exactly once. Unknown ids are
    /// `RuntimeError::NotFound`; ids that were already resolved, cancelled or
    /// expired are `RuntimeError::Conflict`.
    pub fn resolve(
        &self,
        request_id: &RequestId,
        choice: ApprovalChoice,
    ) -> Result<(), RuntimeError> {
        let sender = self.pending.lock().unwrap().remove(request_id);
        let Some(tx) = sender else {
            return Err(if self.shared.approval_was_issued(request_id) {
                RuntimeError::Conflict(format!(
                    "approval request {request_id} is no longer pending (already resolved, cancelled or expired)"
                ))
            } else {
                RuntimeError::NotFound(format!("approval request {request_id}"))
            });
        };
        let now = now_ms();
        {
            let mut st = self.shared.state.lock().unwrap();
            st.pending_approvals.retain(|r| &r.request_id != request_id);
            if let Some(inter) = st
                .interactions
                .iter_mut()
                .rev()
                .find(|i| &i.request_id == request_id)
            {
                inter.status = InteractionStatus::Resolved;
                inter.resolved_at = Some(now);
            }
            if st.pending_approvals.is_empty()
                && st.pending_questions.is_empty()
                && let Some(run) = st.runs.iter_mut().find(|r| r.turn_id == self.turn_id)
                && run.status == RunStatus::Waiting
            {
                run.status = RunStatus::Running;
                run.updated_at = now;
            }
            st.last_activity_ms = now;
        }
        self.shared.emit(
            Some(self.turn_id.clone()),
            EventPayload::ApprovalResolved {
                request_id: request_id.clone(),
                choice: Some(choice),
                cancelled: false,
            },
        );
        let _ = tx.send(choice);
        Ok(())
    }

    pub fn cancel_all(&self) {
        let drained: Vec<(RequestId, oneshot::Sender<ApprovalChoice>)> =
            self.pending.lock().unwrap().drain().collect();
        if drained.is_empty() {
            return;
        }
        let now = now_ms();
        {
            let mut st = self.shared.state.lock().unwrap();
            let ids: HashSet<&RequestId> = drained.iter().map(|(id, _)| id).collect();
            st.pending_approvals
                .retain(|r| !ids.contains(&r.request_id));
            for inter in &mut st.interactions {
                if ids.contains(&inter.request_id) && inter.status == InteractionStatus::Pending {
                    inter.status = InteractionStatus::Cancelled;
                    inter.resolved_at = Some(now);
                }
            }
        }
        for (id, tx) in drained {
            self.shared.emit(
                Some(self.turn_id.clone()),
                EventPayload::ApprovalResolved {
                    request_id: id,
                    choice: None,
                    cancelled: true,
                },
            );
            drop(tx);
        }
    }
}

pub struct QuestionBroker {
    shared: Arc<SharedSession>,
    turn_id: TurnId,
    pending: StdMutex<HashMap<RequestId, oneshot::Sender<String>>>,
    auto_deny: bool,
}

impl QuestionBroker {
    pub fn new(shared: Arc<SharedSession>, turn_id: TurnId) -> Self {
        let auto_deny = shared.auto_deny_approvals;
        Self {
            shared,
            turn_id,
            pending: StdMutex::new(HashMap::new()),
            auto_deny,
        }
    }

    pub async fn request(&self, question: String, options: Vec<String>) -> Option<String> {
        if self.auto_deny {
            return None;
        }
        let req = QuestionRequest {
            request_id: RequestId::new(),
            question,
            options,
            allow_free_text: true,
        };
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap()
            .insert(req.request_id.clone(), tx);
        self.shared.issue_question(&req.request_id);
        let now = now_ms();
        let policy_ver = self.shared.policy_version();
        let sid = self.shared.session_id();
        {
            let mut st = self.shared.state.lock().unwrap();
            st.pending_questions.push(req.clone());
            st.interactions.push(PersistedInteraction {
                request_id: req.request_id.clone(),
                session_id: sid,
                turn_id: self.turn_id.clone(),
                call_id: None,
                tool: Some("ask_user".to_string()),
                args_digest: None,
                policy_version: policy_ver,
                kind: InteractionKind::Question,
                status: InteractionStatus::Pending,
                created_at: now,
                resolved_at: None,
            });
            if let Some(run) = st.runs.iter_mut().find(|r| r.turn_id == self.turn_id) {
                run.status = RunStatus::Waiting;
                run.updated_at = now;
            }
            st.last_activity_ms = now;
        }
        let _ = self
            .shared
            .emit_durable(
                Some(self.turn_id.clone()),
                EventPayload::QuestionRequested { request: req },
            )
            .await;
        rx.await.ok()
    }

    pub fn resolve(&self, request_id: &RequestId, answer: String) -> Result<(), RuntimeError> {
        let sender = self.pending.lock().unwrap().remove(request_id);
        let Some(tx) = sender else {
            return Err(if self.shared.question_was_issued(request_id) {
                RuntimeError::Conflict(format!(
                    "question request {request_id} is no longer pending (already answered, cancelled or expired)"
                ))
            } else {
                RuntimeError::NotFound(format!("question request {request_id}"))
            });
        };
        let now = now_ms();
        {
            let mut st = self.shared.state.lock().unwrap();
            st.pending_questions.retain(|r| &r.request_id != request_id);
            if let Some(inter) = st
                .interactions
                .iter_mut()
                .rev()
                .find(|i| &i.request_id == request_id)
            {
                inter.status = InteractionStatus::Resolved;
                inter.resolved_at = Some(now);
            }
            if st.pending_approvals.is_empty()
                && st.pending_questions.is_empty()
                && let Some(run) = st.runs.iter_mut().find(|r| r.turn_id == self.turn_id)
                && run.status == RunStatus::Waiting
            {
                run.status = RunStatus::Running;
                run.updated_at = now;
            }
            st.last_activity_ms = now;
        }
        self.shared.emit(
            Some(self.turn_id.clone()),
            EventPayload::QuestionResolved {
                request_id: request_id.clone(),
                answer: Some(answer.clone()),
                cancelled: false,
            },
        );
        let _ = tx.send(answer);
        Ok(())
    }

    pub fn cancel_all(&self) {
        let drained: Vec<(RequestId, oneshot::Sender<String>)> =
            self.pending.lock().unwrap().drain().collect();
        if drained.is_empty() {
            return;
        }
        let now = now_ms();
        {
            let mut st = self.shared.state.lock().unwrap();
            let ids: HashSet<&RequestId> = drained.iter().map(|(id, _)| id).collect();
            st.pending_questions
                .retain(|r| !ids.contains(&r.request_id));
            for inter in &mut st.interactions {
                if ids.contains(&inter.request_id) && inter.status == InteractionStatus::Pending {
                    inter.status = InteractionStatus::Cancelled;
                    inter.resolved_at = Some(now);
                }
            }
        }
        for (id, tx) in drained {
            self.shared.emit(
                Some(self.turn_id.clone()),
                EventPayload::QuestionResolved {
                    request_id: id,
                    answer: None,
                    cancelled: true,
                },
            );
            drop(tx);
        }
    }
}

// ---------------------------------------------------------------------------
// Turn control
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct TurnControl {
    pub(crate) child_changes: Arc<StdMutex<Vec<crate::tools::FileMutationData>>>,
    pub shared: Arc<SharedSession>,
    pub turn_id: TurnId,
    pub cancel: CancellationToken,
    pub steering: Arc<StdMutex<VecDeque<QueuedInput>>>,
    pub approvals: Arc<ApprovalBroker>,
    pub questions: Arc<QuestionBroker>,
    /// Depth of this agent in the subagent tree (0 = main agent).
    pub depth: u32,
    /// Extra system section (e.g. subagent role note).
    pub system_note: Option<String>,
    /// Progress callback into the parent tool item (subagents only).
    pub external_progress: Option<ProgressFn>,
}

impl TurnControl {
    pub fn new(
        shared: Arc<SharedSession>,
        turn_id: TurnId,
        cancel: CancellationToken,
        depth: u32,
    ) -> Self {
        let steering = Arc::new(StdMutex::new(VecDeque::new()));
        let approvals = Arc::new(ApprovalBroker::new(shared.clone(), turn_id.clone()));
        let questions = Arc::new(QuestionBroker::new(shared.clone(), turn_id.clone()));
        Self {
            shared,
            turn_id,
            cancel,
            steering,
            approvals,
            questions,
            depth,
            child_changes: Default::default(),
            system_note: None,
            external_progress: None,
        }
    }

    pub fn emit_progress(&self, message: &str) {
        if let Some(p) = &self.external_progress {
            p(message);
        }
    }

    pub fn cancel_brokers(&self) {
        self.approvals.cancel_all();
        self.questions.cancel_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_hub_backlog_gap_replay_and_dedupe_cursor() {
        let hub = EventHub::new();
        let sid = SessionId::parse("sess_hub").unwrap();
        for i in 0..4100u32 {
            hub.emit(
                &sid,
                None,
                EventPayload::Notice {
                    level: NoticeLevel::Info,
                    message: i.to_string(),
                },
            );
        }
        assert_eq!(hub.last_seq(), 4100);
        assert_eq!(hub.oldest_seq(), 5);
        let mut gap = hub.subscribe(Some(1));
        assert!(gap.gap, "after_seq=1 is older than the retained backlog");
        assert_eq!(gap.oldest_seq, 5);
        assert_eq!(gap.replay.len(), 4096);
        assert_eq!(gap.next_replay().unwrap().seq, 5);
        assert_eq!(gap.next_replay().unwrap().seq, 6);

        let ok = hub.subscribe(Some(4));
        assert!(!ok.gap);
        assert_eq!(ok.replay.len(), 4096);
        assert_eq!(ok.replay[0].seq, 5);

        let all = hub.subscribe(None);
        assert!(!all.gap);
        assert_eq!(all.replay.len(), 4096);
        assert!(hub.subscribe(Some(4100)).replay.is_empty());
    }

    #[tokio::test]
    async fn multi_producer_emits_are_strictly_ordered_and_replay_matches() {
        let hub = Arc::new(EventHub::new());
        let sid = SessionId::parse("sess_order").unwrap();
        let mut sub = hub.subscribe(Some(0));
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let hub = hub.clone();
                let sid = sid.clone();
                std::thread::spawn(move || {
                    for i in 0..100 {
                        hub.emit(
                            &sid,
                            None,
                            EventPayload::Notice {
                                level: NoticeLevel::Info,
                                message: format!("{t}:{i}"),
                            },
                        );
                    }
                })
            })
            .collect();
        for th in threads {
            th.join().unwrap();
        }
        let mut live = Vec::new();
        for _ in 0..800 {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), sub.recv())
                .await
                .expect("recv timed out")
                .expect("closed");
            live.push(ev);
        }
        let seqs: Vec<u64> = live.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (1..=800).collect::<Vec<_>>());
        let replay: Vec<u64> = hub
            .subscribe(Some(0))
            .replay
            .iter()
            .map(|e| e.seq)
            .collect();
        assert_eq!(seqs, replay);
    }

    #[tokio::test]
    async fn lagged_consumer_recovers_from_backlog_or_receives_resync() {
        let hub = Arc::new(EventHub::new());
        let sid = SessionId::parse("sess_lag").unwrap();
        let mut sub = hub.subscribe(None);
        for i in 0..50 {
            hub.emit(
                &sid,
                None,
                EventPayload::Notice {
                    level: NoticeLevel::Info,
                    message: i.to_string(),
                },
            );
        }
        assert_eq!(sub.recv().await.unwrap().seq, 1);
        for _ in 0..49 {
            sub.recv().await.unwrap();
        }
        // Overflow the broadcast buffer while the consumer sleeps; the retained
        // backlog (4096) still covers the gap.
        for i in 0..2500 {
            hub.emit(
                &sid,
                None,
                EventPayload::Notice {
                    level: NoticeLevel::Info,
                    message: i.to_string(),
                },
            );
        }
        let mut expected = 51u64;
        loop {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), sub.recv())
                .await
                .expect("recv timed out")
                .expect("closed");
            assert_eq!(ev.seq, expected, "recovered events must be contiguous");
            if expected == 2550 {
                break;
            }
            expected += 1;
        }

        // An unrecoverable gap beyond the backlog produces an explicit
        // synthetic ResyncRequired event instead of silently skipping.
        let hub2 = Arc::new(EventHub::new());
        let mut behind = hub2.subscribe(None);
        behind.set_session_id(sid.clone());
        for i in 0..4300 {
            hub2.emit(
                &sid,
                None,
                EventPayload::Notice {
                    level: NoticeLevel::Info,
                    message: i.to_string(),
                },
            );
        }
        // The lagged receiver reports the gap explicitly instead of skipping.
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), behind.recv())
            .await
            .expect("recv timed out")
            .expect("closed");
        assert_eq!(first.seq, 0);
        assert!(matches!(
            first.payload,
            EventPayload::ResyncRequired { oldest_seq } if oldest_seq == 205
        ));
        assert!(behind.gap);
    }
}
