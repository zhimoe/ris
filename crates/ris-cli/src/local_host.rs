use async_trait::async_trait;
use ris_core::AgentRuntime;
use ris_protocol::*;
use ris_tui::TuiHost;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// In-process host that binds the TUI directly to `AgentRuntime`.
pub(crate) struct LocalHost {
    config: Option<String>,
    pub runtime: Arc<AgentRuntime>,
    subs: Mutex<HashMap<SessionId, CancellationToken>>,
}

impl LocalHost {
    pub(crate) fn new(runtime: Arc<AgentRuntime>, config: Option<String>) -> Self {
        Self {
            config,
            runtime,
            subs: Mutex::new(HashMap::new()),
        }
    }
}

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

#[async_trait]
impl TuiHost for LocalHost {
    fn manages_providers(&self) -> bool {
        true
    }

    fn connect(
        &self,
        target: Option<String>,
        ask: &mut ris_tui::Prompt<'_>,
    ) -> Result<String, String> {
        let cli = super::Cli {
            config: self.config.clone(),
            ..Default::default()
        };
        let (id, _) = super::login::wizard(
            &cli,
            super::LoginArgs {
                target,
                no_default: true,
                ..Default::default()
            },
            false,
            true,
            ask,
            &mut std::io::sink(),
        )?;
        let user = ris_core::config::RuntimeConfig::load_user(
            self.config.as_deref().map(std::path::Path::new),
        )
        .map_err(e)?;
        self.runtime.refresh_provider(user, &id).map_err(e)?;
        Ok(id)
    }

    fn save_default(&self, provider: &str, model: &str) -> Result<(), String> {
        use ris_core::config::{RuntimeConfig, set_user_default, user_config_path};
        let path = self.config.as_deref().map(std::path::Path::new);
        if !RuntimeConfig::load_user(path)
            .map_err(e)?
            .providers
            .contains_key(provider)
        {
            return Err("Connect this provider in user settings first".into());
        }
        set_user_default(&user_config_path(path), provider, model).map_err(e)
    }

    async fn list_sessions(&self) -> Result<Vec<SessionSummary>, String> {
        self.runtime.list_sessions().await.map_err(e)
    }

    async fn load_snapshot(&self, id: &SessionId) -> Result<SessionSnapshot, String> {
        self.runtime.snapshot(id).await.map_err(e)
    }

    async fn create_session(&self) -> Result<SessionSnapshot, String> {
        self.runtime
            .create_session(CreateSessionRequest::default())
            .await
            .map_err(e)
    }

    async fn submit(&self, id: &SessionId, req: SubmitRequest) -> Result<SubmitOutcome, String> {
        self.runtime.submit(id, req).await.map_err(e)
    }

    async fn cancel(&self, id: &SessionId) -> Result<(), String> {
        self.runtime.cancel(id).await.map_err(e)
    }

    async fn approve(
        &self,
        id: &SessionId,
        request_id: &RequestId,
        choice: ApprovalChoice,
    ) -> Result<(), String> {
        self.runtime
            .approve(id, request_id.clone(), choice)
            .await
            .map_err(e)
    }

    async fn answer_question(
        &self,
        id: &SessionId,
        request_id: &RequestId,
        answer: String,
    ) -> Result<(), String> {
        self.runtime
            .answer_question(id, request_id.clone(), answer)
            .await
            .map_err(e)
    }

    async fn set_mode(&self, id: &SessionId, mode: PermissionMode) -> Result<(), String> {
        self.runtime.set_mode(id, mode).await.map_err(e)
    }

    async fn set_model(&self, id: &SessionId, provider: &str, model: &str) -> Result<(), String> {
        self.runtime.set_model(id, provider, model).await.map_err(e)
    }

    async fn compact(&self, id: &SessionId) -> Result<(), String> {
        self.runtime.compact(id).await.map_err(e)
    }

    async fn rewind(&self, id: &SessionId, entry_id: &EntryId) -> Result<SessionSnapshot, String> {
        self.runtime.rewind(id, entry_id.clone()).await.map_err(e)
    }

    async fn fork(&self, id: &SessionId) -> Result<SessionSnapshot, String> {
        self.runtime.fork_session(id).await.map_err(e)
    }

    async fn remove_queued(&self, id: &SessionId, queue_id: &str) -> Result<(), String> {
        self.runtime.remove_queued(id, queue_id).await.map_err(e)
    }

    async fn list_models(&self) -> Result<ModelsResponse, String> {
        let cfg = self.runtime.config();
        Ok(ModelsResponse {
            providers: self.runtime.model_catalog_live().await,
            default_provider: Some(cfg.model.provider.clone()),
            default_model: Some(cfg.model.name.clone()),
        })
    }

    async fn subscribe(
        &self,
        id: &SessionId,
        after_seq: u64,
        sink: tokio::sync::mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<(), String> {
        // Replace any previous forwarder for this session (session switches,
        // resync after rewind/fork) so events are never delivered twice.
        let token = CancellationToken::new();
        {
            let mut subs = self.subs.lock().await;
            if let Some(old) = subs.insert(id.clone(), token.clone()) {
                old.cancel();
            }
        }
        let mut sub = self
            .runtime
            .subscribe(id, Some(after_seq))
            .await
            .map_err(e)?;
        let token2 = token.clone();
        tokio::spawn(async move {
            for ev in std::iter::from_fn(|| sub.next_replay()) {
                if sink.send(ev).is_err() {
                    return;
                }
            }
            loop {
                tokio::select! {
                    _ = token2.cancelled() => return,
                    ev = sub.recv() => match ev {
                        Some(ev) => {
                            if sink.send(ev).is_err() {
                                return;
                            }
                        }
                        None => return,
                    }
                }
            }
        });
        Ok(())
    }
}
