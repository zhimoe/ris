//! Shared live session state, event hub and interactive brokers.
//!
//! The session actor owns command decisions; the turn task shares `LiveState`
//! for live transcript projection and persistence. All state mutations are
//! short synchronous critical sections; disk writes happen after releasing the
//! state lock, serialized by `SharedSession::persist`.

use crate::hooks::HookEngine;
use crate::policy::PolicyEngine;
use crate::runtime::{RuntimeError, RuntimeInner};
use crate::tools::ProgressFn;
use ris_protocol::*;
use ris_sandbox::Sandbox;
use ris_skills::{InstructionFile, SkillRegistry};
use std::collections::{HashMap, HashSet, VecDeque};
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
}

pub struct EventHub {
    inner: StdMutex<HubInner>,
    tx: broadcast::Sender<AgentEvent>,
}

pub struct EventSubscription {
    pub replay: Vec<AgentEvent>,
    pub receiver: broadcast::Receiver<AgentEvent>,
    pub gap: bool,
    pub last_seq: u64,
    pub oldest_seq: u64,
    cursor: u64,
}

impl EventSubscription {
    pub fn next_replay(&mut self) -> Option<AgentEvent> {
        if self.replay.is_empty() {
            None
        } else {
            let ev = self.replay.remove(0);
            self.cursor = self.cursor.max(ev.seq);
            Some(ev)
        }
    }

    /// Receive the next live event, skipping anything already replayed.
    pub async fn recv(&mut self) -> Option<AgentEvent> {
        loop {
            match self.receiver.recv().await {
                Ok(ev) => {
                    if ev.seq > self.cursor {
                        self.cursor = ev.seq;
                        return Some(ev);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // ItemCompleted events are authoritative; skipping deltas is recoverable.
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

impl EventHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAP);
        Self {
            inner: StdMutex::new(HubInner {
                next_seq: 0,
                backlog: VecDeque::new(),
            }),
            tx,
        }
    }

    pub fn emit(
        &self,
        session_id: &SessionId,
        turn_id: Option<TurnId>,
        mut payload: EventPayload,
    ) -> AgentEvent {
        crate::redact::redact_event_payload(&mut payload);
        let ev = {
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
            ev
        };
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
        let gap = after_seq.is_some() && after < oldest.saturating_sub(1) && oldest > 1;
        let replay: Vec<AgentEvent> = inner
            .backlog
            .iter()
            .filter(|e| e.seq > after)
            .cloned()
            .collect();
        let last_seq = inner.next_seq;
        drop(inner);
        EventSubscription {
            replay,
            receiver,
            gap,
            last_seq,
            oldest_seq: oldest,
            cursor: after,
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
}

pub struct SharedSession {
    pub inner: Arc<RuntimeInner>,
    pub hub: Arc<EventHub>,
    pub state: StdMutex<LiveState>,
    pub persist: AsyncMutex<()>,
    pub skills: Arc<SkillRegistry>,
    pub instructions: Vec<InstructionFile>,
    pub policy: PolicyEngine,
    pub sandbox: Arc<dyn Sandbox>,
    pub hooks: HookEngine,
    pub git_branch: Option<String>,
    /// Subagents cannot prompt the user; Ask becomes Deny.
    pub auto_deny_approvals: bool,
}

impl SharedSession {
    pub fn session_id(&self) -> SessionId {
        self.state.lock().unwrap().meta.id.clone()
    }

    pub fn workspace(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(&self.state.lock().unwrap().meta.cwd)
    }

    pub fn emit(&self, turn_id: Option<TurnId>, payload: EventPayload) -> AgentEvent {
        let sid = self.session_id();
        let ev = self.hub.emit(&sid, turn_id.clone(), payload);
        self.inner
            .audit
            .record_event(&sid, turn_id.as_ref(), &ev.payload);
        ev
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        let st = self.state.lock().unwrap();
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
    pub fn replace_item_local(&self, item: &Item) {
        let mut st = self.state.lock().unwrap();
        if let Some(pos) = st.items.iter().position(|i| i.id == item.id) {
            st.items[pos] = item.clone();
        } else {
            st.items.push(item.clone());
        }
    }

    /// Persist a finished item (entry ID == item ID) and publish `ItemCompleted`.
    pub async fn finish_item(&self, mut item: Item) -> Item {
        if !item.status.is_terminal() {
            item.status = ItemStatus::Completed;
        }
        if item.completed_at.is_none() {
            item.completed_at = Some(now_ms());
        }
        crate::redact::redact_item(&mut item);
        let _guard = self.persist.lock().await;
        let (sid, entry, meta) = {
            let mut st = self.state.lock().unwrap();
            let entry_id = EntryId::from(item.id.0.clone());
            let parent = st.meta.leaf.clone();
            let entry = SessionEntry::item(entry_id.clone(), parent, item.clone());
            st.entries.push(entry.clone());
            st.meta.leaf = Some(entry_id);
            st.meta.updated_at = now_ms();
            if let Some(pos) = st.items.iter().position(|i| i.id == item.id) {
                st.items[pos] = item.clone();
            } else {
                st.items.push(item.clone());
            }
            (st.meta.id.clone(), entry, st.meta.clone())
        };
        if let Err(e) = self.inner.store.append_entry(&sid, entry, &meta).await {
            tracing::error!(session = %sid, "failed to persist item: {e}");
            self.emit(
                item.turn_id.clone(),
                EventPayload::Notice {
                    level: NoticeLevel::Error,
                    message: format!("Failed to save transcript to disk: {e}"),
                },
            );
        }
        self.emit(
            item.turn_id.clone(),
            EventPayload::ItemCompleted { item: item.clone() },
        );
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
        let (sid, entry, meta) = {
            let mut st = self.state.lock().unwrap();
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
            st.entries.push(entry.clone());
            st.meta.leaf = Some(entry_id);
            st.meta.updated_at = now_ms();
            if let Some(pos) = st.items.iter().position(|i| i.id == item.id) {
                st.items[pos] = item.clone();
            } else {
                st.items.push(item.clone());
            }
            (st.meta.id.clone(), entry, st.meta.clone())
        };
        if let Err(e) = self.inner.store.append_entry(&sid, entry, &meta).await {
            tracing::error!(session = %sid, "failed to persist compaction: {e}");
            self.emit(
                item.turn_id.clone(),
                EventPayload::Notice {
                    level: NoticeLevel::Error,
                    message: format!("Failed to save compaction checkpoint: {e}"),
                },
            );
        }
        self.emit(
            item.turn_id.clone(),
            EventPayload::ItemCompleted { item: item.clone() },
        );
        item
    }

    // ---- metadata --------------------------------------------------------

    /// Mutate and persist session metadata under the persistence lock.
    pub async fn update_meta<F: FnOnce(&mut SessionMeta)>(
        &self,
        f: F,
    ) -> Result<SessionMeta, RuntimeError> {
        let _guard = self.persist.lock().await;
        let meta = {
            let mut st = self.state.lock().unwrap();
            f(&mut st.meta);
            st.meta.updated_at = now_ms();
            st.meta.clone()
        };
        self.inner.store.update_meta(&meta).await?;
        Ok(meta)
    }

    pub fn has_grant(&self, sig: &str) -> bool {
        self.state.lock().unwrap().grants.contains(sig)
    }

    pub fn add_grant(&self, sig: String) {
        self.state.lock().unwrap().grants.insert(sig);
    }

    // ---- queues ----------------------------------------------------------

    pub fn push_followup(&self, text: String, images: Vec<InputImage>) -> QueuedInput {
        let input = QueuedInput {
            id: QueueId::new().0,
            text,
            images,
            created_at: now_ms(),
        };
        let queue = {
            let mut st = self.state.lock().unwrap();
            st.queue.followups.push(input.clone());
            st.queue.revision += 1;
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
        let input = QueuedInput {
            id: QueueId::new().0,
            text,
            images: vec![],
            created_at: now_ms(),
        };
        steering.lock().unwrap().push_back(input.clone());
        let queue = {
            let mut st = self.state.lock().unwrap();
            st.queue.steering.push(input.clone());
            st.queue.revision += 1;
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
        let queue = {
            let mut st = self.state.lock().unwrap();
            if st.queue.followups.is_empty() {
                return None;
            }
            let q = st.queue.followups.remove(0);
            st.queue.revision += 1;
            (q, st.queue.clone())
        };
        self.emit(None, EventPayload::QueueUpdated { queue: queue.1 });
        Some(queue.0)
    }

    pub fn remove_queued(
        &self,
        queue_id: &str,
        steering: Option<&Arc<StdMutex<VecDeque<QueuedInput>>>>,
    ) -> bool {
        let mut removed = false;
        if let Some(s) = steering {
            let mut q = s.lock().unwrap();
            let before = q.len();
            q.retain(|x| x.id != queue_id);
            removed = q.len() != before;
        }
        let queue = {
            let mut st = self.state.lock().unwrap();
            let b1 = st.queue.steering.len();
            let b2 = st.queue.followups.len();
            st.queue.steering.retain(|x| x.id != queue_id);
            st.queue.followups.retain(|x| x.id != queue_id);
            if st.queue.steering.len() != b1 || st.queue.followups.len() != b2 {
                removed = true;
            }
            if removed {
                st.queue.revision += 1;
            }
            st.queue.clone()
        };
        if removed {
            self.emit(None, EventPayload::QueueUpdated { queue });
        }
        removed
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

    #[allow(clippy::too_many_arguments)]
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
        let req = ApprovalRequest {
            request_id: RequestId::new(),
            call_id,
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
        {
            let mut st = self.shared.state.lock().unwrap();
            st.pending_approvals.push(req.clone());
        }
        self.shared.emit(
            Some(self.turn_id.clone()),
            EventPayload::ApprovalRequested {
                request: req.clone(),
            },
        );
        match rx.await {
            Ok(choice) => ApprovalOutcome::Choice(choice),
            Err(_) => ApprovalOutcome::Cancelled,
        }
    }

    /// Resolve a pending approval. Returns true if the request existed.
    pub fn resolve(&self, request_id: &RequestId, choice: ApprovalChoice) -> bool {
        let sender = self.pending.lock().unwrap().remove(request_id);
        {
            let mut st = self.shared.state.lock().unwrap();
            st.pending_approvals.retain(|r| &r.request_id != request_id);
        }
        if sender.is_some() {
            self.shared.emit(
                Some(self.turn_id.clone()),
                EventPayload::ApprovalResolved {
                    request_id: request_id.clone(),
                    choice: Some(choice),
                    cancelled: false,
                },
            );
            if let Some(tx) = sender {
                let _ = tx.send(choice);
            }
            true
        } else {
            false
        }
    }

    pub fn cancel_all(&self) {
        let drained: Vec<(RequestId, oneshot::Sender<ApprovalChoice>)> =
            self.pending.lock().unwrap().drain().collect();
        if drained.is_empty() {
            return;
        }
        {
            let mut st = self.shared.state.lock().unwrap();
            let ids: HashSet<&RequestId> = drained.iter().map(|(id, _)| id).collect();
            st.pending_approvals
                .retain(|r| !ids.contains(&r.request_id));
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
        {
            let mut st = self.shared.state.lock().unwrap();
            st.pending_questions.push(req.clone());
        }
        self.shared.emit(
            Some(self.turn_id.clone()),
            EventPayload::QuestionRequested { request: req },
        );
        rx.await.ok()
    }

    pub fn resolve(&self, request_id: &RequestId, answer: String) -> bool {
        let sender = self.pending.lock().unwrap().remove(request_id);
        {
            let mut st = self.shared.state.lock().unwrap();
            st.pending_questions.retain(|r| &r.request_id != request_id);
        }
        if let Some(tx) = sender {
            self.shared.emit(
                Some(self.turn_id.clone()),
                EventPayload::QuestionResolved {
                    request_id: request_id.clone(),
                    answer: Some(answer.clone()),
                    cancelled: false,
                },
            );
            let _ = tx.send(answer);
            true
        } else {
            false
        }
    }

    pub fn cancel_all(&self) {
        let drained: Vec<(RequestId, oneshot::Sender<String>)> =
            self.pending.lock().unwrap().drain().collect();
        if drained.is_empty() {
            return;
        }
        {
            let mut st = self.shared.state.lock().unwrap();
            let ids: HashSet<&RequestId> = drained.iter().map(|(id, _)| id).collect();
            st.pending_questions
                .retain(|r| !ids.contains(&r.request_id));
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
        let sid = SessionId::from("sess_hub");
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
}
