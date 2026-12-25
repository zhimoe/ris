//! Model providers: a normalized streaming contract plus Anthropic, OpenAI
//! Chat Completions (and compatible endpoints), Google Gemini API, and a
//! scriptable mock.

pub mod anthropic;
pub mod error;
pub mod gemini;
pub mod mock;
pub mod openai_chat;
pub mod sse;
pub mod types;

pub use anthropic::{AnthropicAuth, AnthropicConfig, AnthropicProvider};
pub use error::ProviderError;
pub use gemini::{GeminiConfig, GeminiProvider};
pub use mock::{MockProvider, ScriptItem, ScriptedTurn};
pub use openai_chat::{MaxTokensField, OpenAiChatConfig, OpenAiChatProvider};
pub use sse::{SseDecoder, SseFrame};
pub use types::{
    ContentBlock, Message, ModelRequest, Role, StopReason, StreamEvent, ToolSpec,
    estimate_tokens_messages, estimate_tokens_text, estimate_tokens_tools,
};

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use ris_wire::{ModelInfo, ProviderModels, Usage};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;

pub type ModelStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>;

#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn id(&self) -> &str;
    /// Adapter kind shown in diagnostics ("anthropic", "openai_chat", "mock").
    fn kind(&self) -> &str;
    fn models(&self) -> Vec<ModelInfo>;
    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        self.models().into_iter().find(|m| m.id == model)
    }
    /// Fetch the live model list from the provider's `/models` API.
    /// Providers without a remote discovery endpoint return their static list.
    async fn fetch_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(self.models())
    }
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError>;
}

/// Shared HTTP client reused by all network providers so TLS root
/// certificates and connection pools are initialized at most once per process.
pub fn default_http_client() -> reqwest::Client {
    static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(20))
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .user_agent(format!("ris/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    });
    CLIENT.clone()
}

#[derive(Clone, Default)]
pub struct ProviderRegistry {
    providers: HashMap<String, Arc<dyn ModelProvider>>,
    order: Vec<String>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, provider: Arc<dyn ModelProvider>) {
        let id = provider.id().to_string();
        if !self.order.contains(&id) {
            self.order.push(id.clone());
        }
        self.providers.insert(id, provider);
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn ModelProvider>> {
        self.providers.get(id).cloned()
    }

    pub fn ids(&self) -> Vec<String> {
        self.order.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    pub fn model_info(&self, provider: &str, model: &str) -> Option<ModelInfo> {
        self.get(provider).and_then(|p| p.model_info(model))
    }

    /// Model catalog for the HTTP API and TUI model picker.
    pub fn catalog(&self) -> Vec<ProviderModels> {
        self.order
            .iter()
            .filter_map(|id| self.providers.get(id))
            .map(|p| ProviderModels {
                default_model: None,
                id: p.id().to_string(),
                kind: p.kind().to_string(),
                models: p.models(),
            })
            .collect()
    }

    /// Fetch live model catalogs from each registered provider's `/models` API
    /// concurrently, falling back to the static catalog on timeout or error.
    pub async fn catalog_live(&self) -> Vec<ProviderModels> {
        let timeout = std::time::Duration::from_secs(6);
        let providers: Vec<Arc<dyn ModelProvider>> = self
            .order
            .iter()
            .filter_map(|id| self.providers.get(id).cloned())
            .collect();
        let futs = providers.into_iter().map(|p| async move {
            let models = match tokio::time::timeout(timeout, p.fetch_models()).await {
                Ok(Ok(list)) if !list.is_empty() => list,
                _ => p.models(),
            };
            ProviderModels {
                default_model: None,
                id: p.id().to_string(),
                kind: p.kind().to_string(),
                models,
            }
        });
        futures::future::join_all(futs).await
    }
}

/// Collect a completion, returning concatenated text and the latest usage.
/// Used for compaction and other tool-free helper calls.
pub async fn collect_completion(
    mut stream: ModelStream,
) -> Result<(String, Usage, StopReason), ProviderError> {
    let mut text = String::new();
    let mut usage = Usage::default();
    let mut stop = StopReason::EndTurn;
    while let Some(ev) = stream.next().await {
        match ev? {
            StreamEvent::TextDelta { text: t } => text.push_str(&t),
            StreamEvent::Usage { usage: u } => usage = u,
            StreamEvent::Finished { stop_reason } => {
                stop = stop_reason;
                break;
            }
            _ => {}
        }
    }
    Ok((text, usage, stop))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ris_wire::ModelInfo;

    struct Dummy;
    #[async_trait]
    impl ModelProvider for Dummy {
        fn id(&self) -> &str {
            "dummy"
        }
        fn kind(&self) -> &str {
            "dummy"
        }
        fn models(&self) -> Vec<ModelInfo> {
            vec![ModelInfo::simple("d1", 1000)]
        }
        async fn stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
            let _ = Message::user("x");
            Ok(Box::pin(futures::stream::empty()))
        }
    }

    #[tokio::test]
    async fn registry_lists_and_resolves_models() {
        let mut reg = ProviderRegistry::new();
        reg.register(Arc::new(Dummy));
        assert_eq!(reg.ids(), vec!["dummy".to_string()]);
        assert_eq!(reg.model_info("dummy", "d1").unwrap().context_window, 1000);
        assert_eq!(reg.catalog()[0].models.len(), 1);
    }
}
