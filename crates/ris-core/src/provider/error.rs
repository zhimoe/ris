use serde_json::Value;

#[derive(Debug, Clone, thiserror::Error)]
pub enum ProviderError {
    #[error("authentication error: {0}")]
    Authentication(String),
    #[error("rate limited: {message}")]
    RateLimited {
        message: String,
        retry_after_ms: Option<u64>,
    },
    #[error("context length exceeded: {0}")]
    ContextLengthExceeded(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("server error ({status}): {message}")]
    Server { status: u16, message: String },
    #[error("network error: {0}")]
    Network(String),
    #[error("model refused the request: {0}")]
    Refused(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("provider error: {0}")]
    Other(String),
}

impl ProviderError {
    pub fn is_retryable(&self) -> bool {
        match self {
            ProviderError::RateLimited { .. } | ProviderError::Network(_) => true,
            ProviderError::Server { status, .. } => *status >= 500,
            _ => false,
        }
    }

    pub fn is_context_length(&self) -> bool {
        matches!(self, ProviderError::ContextLengthExceeded(_))
    }

    pub fn retry_after_ms(&self) -> Option<u64> {
        match self {
            ProviderError::RateLimited { retry_after_ms, .. } => *retry_after_ms,
            _ => None,
        }
    }

    pub fn from_http_status(status: u16, body: &str, retry_after_ms: Option<u64>) -> Self {
        let message = extract_error_message(body);
        let lower = message.to_ascii_lowercase();
        if lower.contains("context length")
            || lower.contains("context_length_exceeded")
            || lower.contains("prompt is too long")
            || lower.contains("maximum context")
            || lower.contains("too many tokens")
            || lower.contains("input is too long")
        {
            return ProviderError::ContextLengthExceeded(message);
        }
        match status {
            401 | 403 => ProviderError::Authentication(message),
            413 => ProviderError::ContextLengthExceeded(format!("HTTP 413: {message}")),
            429 => ProviderError::RateLimited {
                message,
                retry_after_ms,
            },
            400 | 404 | 409 | 422 => {
                ProviderError::InvalidRequest(format!("HTTP {status}: {message}"))
            }
            s if s >= 500 => ProviderError::Server { status: s, message },
            s => ProviderError::InvalidRequest(format!("HTTP {s}: {message}")),
        }
    }
}

/// Pull a human-readable message out of the common error envelopes used by
/// Anthropic, OpenAI and compatible providers.
pub fn extract_error_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(msg) = v.pointer("/error/message").and_then(|m| m.as_str()) {
            return msg.to_string();
        }
        if let Some(msg) = v.get("message").and_then(|m| m.as_str()) {
            return msg.to_string();
        }
        if let Some(msg) = v.get("error").and_then(|m| m.as_str()) {
            return msg.to_string();
        }
        if let Some(detail) = v.get("detail") {
            if let Some(s) = detail.as_str() {
                return s.to_string();
            }
            return detail.to_string();
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "empty error body".to_string()
    } else {
        trimmed.chars().take(600).collect()
    }
}

/// Parse a Retry-After header in seconds (or HTTP date, best effort).
pub fn parse_retry_after(value: Option<&str>) -> Option<u64> {
    let v = value?.trim();
    if let Ok(secs) = v.parse::<f64>() {
        return Some((secs.max(0.0) * 1000.0) as u64);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_status_codes() {
        assert!(matches!(
            ProviderError::from_http_status(401, r#"{"error":{"message":"bad key"}}"#, None),
            ProviderError::Authentication(_)
        ));
        let rl = ProviderError::from_http_status(429, "slow down", Some(1500));
        assert!(rl.is_retryable());
        assert_eq!(rl.retry_after_ms(), Some(1500));
        assert!(matches!(
            ProviderError::from_http_status(
                400,
                r#"{"error":{"message":"maximum context length exceeded"}}"#,
                None
            ),
            ProviderError::ContextLengthExceeded(_)
        ));
        assert!(matches!(
            ProviderError::from_http_status(503, "down", None),
            ProviderError::Server { status: 503, .. }
        ));
    }
}
