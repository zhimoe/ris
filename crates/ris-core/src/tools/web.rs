use super::{Tool, ToolContext, ToolError, ToolOutcome, parse_args};
use async_trait::async_trait;
use regex::Regex;
use ris_protocol::{PermissionDescriptor, ToolEffect, ToolKind, ToolPresentation, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

const MAX_REDIRECT_HOPS: usize = 5;

pub struct WebFetchTool;

#[derive(Deserialize)]
struct WebFetchArgs {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    urls: Option<Vec<String>>,
    #[serde(default, alias = "responseType")]
    response_type: Option<String>,
    #[serde(default)]
    select: Option<String>,
    #[serde(default, alias = "timeoutMs")]
    timeout_ms: Option<u64>,
    #[serde(default, alias = "maxChars")]
    max_chars: Option<usize>,
}

#[async_trait]
impl Tool for WebFetchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_fetch".into(),
            description: "Fetch a known public URL, or pass `urls` to race fallback mirrors/candidate endpoints for a SINGLE query and return the first valid 2xx response (to fetch multiple independent URLs, issue multiple parallel `web_fetch` calls in the same turn). Prefer official APIs over guessed mirrors. For JSON, pass `select` to extract just the needed fields.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "Absolute http:// or https:// URL."},
                    "urls": {"type": "array", "items": {"type": "string"}, "description": "Fallback mirrors or candidate endpoints for a SINGLE query raced concurrently (returns the first valid matching 2xx response). For multiple independent URLs, make separate parallel `web_fetch` tool calls instead."},
                    "response_type": {"type": "string", "enum": ["auto", "json", "text", "html"], "description": "Expected response handling (default auto, detects JSON/HTML/text from Content-Type)."},
                    "select": {"type": "string", "description": "Optional JSON selector: path ('a.b'), multi-field ('a,b' or '[a,b]'), array slice ('items[0:5].[a,b]'), or object projection ('items[0:5].{alias:path}')."},
                    "timeout_ms": {"type": "integer", "description": "Request timeout in milliseconds (default 25000, range 1000-60000).", "minimum": 1000, "maximum": 60000},
                    "max_chars": {"type": "integer", "description": "Maximum characters to return (default 20000).", "minimum": 500, "maximum": 100000}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let url = args
            .get("url")
            .and_then(|u| u.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                args.get("urls")
                    .and_then(|u| u.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|u| u.as_str())
                    .map(|first| {
                        let count = args
                            .get("urls")
                            .and_then(|u| u.as_array())
                            .map(|a| a.len())
                            .unwrap_or(1);
                        if count > 1 {
                            format!("{first} (+{} more)", count - 1)
                        } else {
                            first.to_string()
                        }
                    })
            })
            .unwrap_or_else(|| "?".into());
        PermissionDescriptor {
            effect: ToolEffect::Network,
            summary: format!("Fetch {url}"),
            target: Some(url),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        if !ctx.sandbox.policy().network {
            return Err(ToolError::Failed(
                "network access is disabled by sandbox policy (sandbox.network = false)".into(),
            ));
        }
        let args: WebFetchArgs = parse_args(&args)?;
        let mut raw_urls: Vec<String> = Vec::new();
        if let Some(u) = args.url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            raw_urls.push(u.to_string());
        }
        if let Some(list) = args.urls {
            for u in list {
                let t = u.trim();
                if !t.is_empty() && !raw_urls.iter().any(|existing| existing == t) {
                    raw_urls.push(t.to_string());
                }
            }
        }
        if raw_urls.is_empty() {
            return Err(ToolError::InvalidArgs("url or urls is required".into()));
        }
        let mut parsed_urls = Vec::with_capacity(raw_urls.len());
        for raw_u in &raw_urls {
            let (parsed, host) = validate_url_syntax(raw_u, ctx.allow_private_network)?;
            parsed_urls.push((parsed, host));
        }
        let max_chars = args.max_chars.unwrap_or(20_000).clamp(500, 100_000);
        let timeout_ms = args.timeout_ms.unwrap_or(25_000).clamp(1_000, 60_000);
        let response_type = args
            .response_type
            .as_deref()
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase();
        let select_expr = args.select.as_deref().unwrap_or("").trim().to_string();
        let accept = if response_type == "json" || !select_expr.is_empty() {
            "application/json,text/plain;q=0.8,*/*;q=0.5"
        } else {
            "text/html,application/xhtml+xml,text/plain,application/json;q=0.9,*/*;q=0.5"
        };

        if parsed_urls.len() == 1 {
            let (parsed, host) = parsed_urls.into_iter().next().unwrap();
            let (outcome, _) = fetch_one_url(
                parsed,
                host,
                accept,
                &response_type,
                &select_expr,
                max_chars,
                timeout_ms,
                ctx.allow_private_network,
                &ctx.cancel,
            )
            .await?;
            return Ok(outcome);
        }

        let mut join_set = tokio::task::JoinSet::new();
        let allow_private = ctx.allow_private_network;
        for (parsed, host) in parsed_urls {
            let accept = accept.to_string();
            let response_type = response_type.clone();
            let select_expr = select_expr.clone();
            let cancel = ctx.cancel.clone();
            join_set.spawn(async move {
                let url_str = parsed.to_string();
                let res = fetch_one_url(
                    parsed,
                    host,
                    &accept,
                    &response_type,
                    &select_expr,
                    max_chars,
                    timeout_ms,
                    allow_private,
                    &cancel,
                )
                .await;
                (url_str, res)
            });
        }
        let mut errors: Vec<String> = Vec::new();
        let mut first_selector_miss_2xx: Option<ToolOutcome> = None;
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((url_str, Ok((outcome, selector_matched)))) => {
                    if !outcome.output.is_error {
                        if selector_matched {
                            join_set.abort_all();
                            return Ok(outcome);
                        }
                        // A 2xx response whose `select` expression missed must NOT
                        // prematurely abort remaining candidates; keep as fallback.
                        if first_selector_miss_2xx.is_none() {
                            first_selector_miss_2xx = Some(outcome);
                        }
                    } else {
                        errors.push(format!(
                            "{url_str}: {}",
                            ris_protocol::truncate_chars(&outcome.output.content, 160)
                        ));
                    }
                }
                Ok((_url_str, Err(ToolError::Cancelled))) => {
                    join_set.abort_all();
                    return Err(ToolError::Cancelled);
                }
                Ok((url_str, Err(e))) => {
                    errors.push(format!("{url_str}: {e}"));
                }
                Err(e) => {
                    errors.push(format!("task failed: {e}"));
                }
            }
        }
        if let Some(fallback) = first_selector_miss_2xx {
            return Ok(fallback);
        }
        let presentation = ToolPresentation::new(ToolKind::Fetch, "Fetch candidate URLs");
        Ok(ToolOutcome::error(
            format!("all candidate URLs failed:\n- {}", errors.join("\n- ")),
            presentation,
        ))
    }
}

// ---------------------------------------------------------------------------
// SSRF-hardened HTTP client + hop-by-hop redirect & DNS validation
// ---------------------------------------------------------------------------

fn validate_url_syntax(
    raw_u: &str,
    allow_private_network: bool,
) -> Result<(url::Url, String), ToolError> {
    let parsed = url::Url::parse(raw_u)
        .map_err(|e| ToolError::InvalidArgs(format!("invalid URL `{raw_u}`: {e}")))?;
    validate_parsed_url(&parsed, allow_private_network).map(|host| (parsed, host))
}

fn validate_parsed_url(
    parsed: &url::Url,
    allow_private_network: bool,
) -> Result<String, ToolError> {
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ToolError::InvalidArgs(
            "only http:// and https:// URLs are supported".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ToolError::InvalidArgs(
            "URLs with embedded credentials are not allowed".into(),
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| ToolError::InvalidArgs("URL has no host".into()))?
        .to_string();
    if !allow_private_network && is_private_host(&host) {
        return Err(ToolError::Failed(format!(
            "refusing to fetch local/private address `{host}` (private network access is disabled)"
        )));
    }
    Ok(host)
}

/// Custom `reqwest` redirect policy validating every redirect target's scheme,
/// credentials, hop count, and host privacy before stopping so the async driver
/// can also resolve and pin DNS IPs on each hop.
pub fn build_redirect_policy(allow_private_network: bool) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECT_HOPS {
            return attempt.error(format!(
                "too many redirects (limit {MAX_REDIRECT_HOPS})"
            ));
        }
        let (scheme, has_creds, host) = {
            let target = attempt.url();
            (
                target.scheme().to_string(),
                !target.username().is_empty() || target.password().is_some(),
                target.host_str().map(str::to_string),
            )
        };
        if !matches!(scheme.as_str(), "http" | "https") {
            return attempt.error(format!(
                "redirect to unsupported scheme `{scheme}` blocked"
            ));
        }
        if has_creds {
            return attempt.error("redirect to URL with embedded credentials blocked");
        }
        let Some(host) = host else {
            return attempt.error("redirect target has no host");
        };
        if !allow_private_network && is_private_host(&host) {
            return attempt.error(format!(
                "redirect to local/private address `{host}` blocked"
            ));
        }
        // Stop auto-following so `send_with_ssrf_guard` can resolve & verify
        // DNS IPs via `tokio::net::lookup_host` before connecting to the next hop.
        attempt.stop()
    })
}

async fn resolve_and_validate_addrs(
    parsed: &url::Url,
    host: &str,
    allow_private_network: bool,
) -> Result<Option<Vec<SocketAddr>>, ToolError> {
    if allow_private_network {
        return Ok(None);
    }
    let clean_host = host.trim_matches(['[', ']']);
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        if is_private_ip(ip) {
            return Err(ToolError::Failed(format!(
                "refusing to connect to private/reserved IP `{ip}`"
            )));
        }
        return Ok(None);
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((clean_host, port))
        .await
        .map_err(|e| ToolError::Failed(format!("DNS lookup failed for `{clean_host}`: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(ToolError::Failed(format!(
            "DNS lookup returned no addresses for `{clean_host}`"
        )));
    }
    for addr in &addrs {
        if is_private_ip(addr.ip()) {
            return Err(ToolError::Failed(format!(
                "refusing to fetch `{clean_host}`: resolved to private/reserved IP `{}`",
                addr.ip()
            )));
        }
    }
    Ok(Some(addrs))
}

async fn send_with_ssrf_guard(
    initial_url: url::Url,
    accept: &str,
    timeout_ms: u64,
    allow_private_network: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(url::Url, reqwest::Response), ToolError> {
    let mut current_url = initial_url;
    for hop in 0..=MAX_REDIRECT_HOPS {
        let host = validate_parsed_url(&current_url, allow_private_network)?;
        let pinned = tokio::select! {
            r = resolve_and_validate_addrs(&current_url, &host, allow_private_network) => r?,
            _ = cancel.cancelled() => return Err(ToolError::Cancelled),
        };
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .redirect(build_redirect_policy(allow_private_network))
            .user_agent(format!("ris/{}", env!("CARGO_PKG_VERSION")));
        if let Some(addrs) = pinned {
            let clean_host = host.trim_matches(['[', ']']);
            builder = builder.resolve_to_addrs(clean_host, &addrs);
        }
        let client = builder
            .build()
            .map_err(|e| ToolError::Failed(format!("http client error: {e}")))?;
        let req = client.get(current_url.clone()).header("accept", accept);
        let resp = tokio::select! {
            r = req.send() => r.map_err(|e| ToolError::Failed(format!("request failed: {e}")))?,
            _ = cancel.cancelled() => return Err(ToolError::Cancelled),
        };
        if resp.status().is_redirection() {
            if hop >= MAX_REDIRECT_HOPS {
                return Err(ToolError::Failed(format!(
                    "too many redirects (limit {MAX_REDIRECT_HOPS})"
                )));
            }
            let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return Ok((current_url, resp));
            };
            let next_url = current_url.join(loc.trim()).map_err(|e| {
                ToolError::Failed(format!("invalid redirect Location `{loc}`: {e}"))
            })?;
            // Validate redirect target immediately before next hop's DNS check.
            validate_parsed_url(&next_url, allow_private_network).map_err(|e| match e {
                ToolError::InvalidArgs(msg) => {
                    ToolError::Failed(format!("blocked unsafe redirect: {msg}"))
                }
                other => other,
            })?;
            current_url = next_url;
            continue;
        }
        return Ok((current_url, resp));
    }
    Err(ToolError::Failed(format!(
        "too many redirects (limit {MAX_REDIRECT_HOPS})"
    )))
}

#[allow(clippy::too_many_arguments)]
async fn fetch_one_url(
    parsed: url::Url,
    host: String,
    accept: &str,
    response_type: &str,
    select_expr: &str,
    max_chars: usize,
    timeout_ms: u64,
    allow_private_network: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(ToolOutcome, bool), ToolError> {
    let (final_url, resp) = send_with_ssrf_guard(
        parsed,
        accept,
        timeout_ms,
        allow_private_network,
        cancel,
    )
    .await?;
    let status = resp.status();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let final_host = final_url.host_str().unwrap_or(host.as_str());
    let presentation = ToolPresentation::new(ToolKind::Fetch, format!("Fetch {final_host}"))
        .with_summary(ris_protocol::truncate_chars(final_url.as_str(), 90));
    if let Some(len) = resp.content_length()
        && len > 5 * 1024 * 1024
    {
        return Ok((
            ToolOutcome::error(
                format!("response too large ({len} bytes; limit 5 MB)"),
                presentation,
            ),
            false,
        ));
    }
    let bytes = tokio::select! {
        b = resp.bytes() => b.map_err(|e| ToolError::Failed(format!("failed reading body: {e}")))?,
        _ = cancel.cancelled() => return Err(ToolError::Cancelled),
    };
    if bytes.len() > 5 * 1024 * 1024 {
        return Ok((
            ToolOutcome::error("response body exceeds 5 MB limit", presentation),
            false,
        ));
    }
    let raw = String::from_utf8_lossy(&bytes);
    let fetched_at = chrono::Utc::now().to_rfc3339();
    Ok(format_fetch_response_classified(
        final_url.as_str(),
        status.as_u16(),
        status.is_success(),
        &content_type,
        &raw,
        response_type,
        select_expr,
        max_chars,
        &fetched_at,
        presentation,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetectedFormat {
    Json,
    Html,
    Text,
}

fn detect_response_format(response_type: &str, content_type: &str, body: &str) -> DetectedFormat {
    match response_type {
        "json" => return DetectedFormat::Json,
        "html" => return DetectedFormat::Html,
        "text" => return DetectedFormat::Text,
        _ => {}
    }
    let media = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if media.contains("json") {
        return DetectedFormat::Json;
    }
    if media.contains("html") {
        return DetectedFormat::Html;
    }
    if media.contains("xml") || (media.starts_with("text/") && media != "text/plain") {
        return DetectedFormat::Text;
    }
    let trimmed = body.trim_start();
    let prefix: String = trimmed
        .chars()
        .take(32)
        .collect::<String>()
        .to_ascii_lowercase();
    if prefix.starts_with("<!doctype html")
        || prefix.starts_with("<html")
        || prefix.starts_with("<head")
        || prefix.starts_with("<body")
    {
        return DetectedFormat::Html;
    }
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && serde_json::from_str::<Value>(trimmed).is_ok()
    {
        return DetectedFormat::Json;
    }
    DetectedFormat::Text
}

fn is_github_releases_api(raw_url: &str) -> bool {
    let Ok(u) = url::Url::parse(raw_url) else {
        return false;
    };
    if !u
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("api.github.com"))
    {
        return false;
    }
    let segs: Vec<&str> = u.path().trim_matches('/').split('/').collect();
    matches!(segs.as_slice(), ["repos", _, _, "releases"] | ["repos", _, _, "releases", "latest"])
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn format_fetch_response(
    url: &str,
    status_code: u16,
    is_success: bool,
    content_type: &str,
    raw: &str,
    response_type: &str,
    select_expr: &str,
    max_chars: usize,
    fetched_at: &str,
    presentation: ToolPresentation,
) -> ToolOutcome {
    format_fetch_response_classified(
        url,
        status_code,
        is_success,
        content_type,
        raw,
        response_type,
        select_expr,
        max_chars,
        fetched_at,
        presentation,
    )
    .0
}

#[allow(clippy::too_many_arguments)]
fn format_fetch_response_classified(
    url: &str,
    status_code: u16,
    is_success: bool,
    content_type: &str,
    raw: &str,
    response_type: &str,
    select_expr: &str,
    max_chars: usize,
    fetched_at: &str,
    presentation: ToolPresentation,
) -> (ToolOutcome, bool) {
    let ct_label = if content_type.is_empty() {
        "(unknown)"
    } else {
        content_type
    };
    if !is_success {
        let hint = match status_code {
            401 | 403 => {
                "This URL requires access. Prefer a public first-party API or official page over third-party mirrors. Do not retry this URL via shell or change credentials."
            }
            404 if is_github_releases_api(url) => {
                "No published GitHub Releases found at this endpoint; version tags may still exist under `/repos/{owner}/{repo}/tags`."
            }
            404 | 410 => {
                "Resource not found (HTTP 404/410). Verify the URL path or use `web_search` to locate the current URL instead of retrying unchanged."
            }
            429 => "Rate limited. Respect Retry-After and avoid parallel retries.",
            500..=599 => "Upstream failure. Prefer an independent verified source.",
            _ => "Check the URL and response status before retrying.",
        };
        let content = format!(
            "URL: {}\nStatus: {}\nContent-Type: {}\n\n{}\n[hint] {}",
            url,
            status_code,
            ct_label,
            ris_protocol::truncate_chars(raw.trim(), max_chars.min(512)),
            hint
        );
        return (ToolOutcome::error(content, presentation), false);
    }

    let format = detect_response_format(response_type, content_type, raw);
    if format == DetectedFormat::Json {
        match serde_json::from_str::<Value>(raw) {
            Ok(parsed_json) => {
                let selected = if select_expr.is_empty() {
                    parsed_json
                } else {
                    match select_json_path(&parsed_json, select_expr) {
                        Some(v) => v,
                        None => {
                            let structure = describe_json_structure(&parsed_json);
                            let compact = serde_json::to_string(&parsed_json).unwrap_or_default();
                            let preview_limit = max_chars.min(4_000);
                            let is_truncated = compact.chars().count() > preview_limit;
                            let preview = ris_protocol::truncate_chars(&compact, preview_limit);
                            let content = format!(
                                "URL: {}\nStatus: {}\nFetched-At: {}\nSelector-Miss: `{}` did not match\nStructure: {}\nTruncated: {}\n\n{}\n[hint] Selector `{}` did not match. Supported syntax: `a.b`, `a,b`, `[a,b]`, `items[0:5].[a,b]`, `items[0:5].{{alias:path}}`. Use the preview above directly or refine `select`.",
                                url,
                                status_code,
                                fetched_at,
                                select_expr,
                                structure,
                                is_truncated,
                                preview,
                                select_expr,
                            );
                            return (ToolOutcome::ok(content, presentation), false);
                        }
                    }
                };
                let data_str = serde_json::to_string(&selected).unwrap_or_default();
                let is_truncated = data_str.chars().count() > max_chars;
                let is_empty_array = selected.as_array().is_some_and(|a| a.is_empty());
                if !is_truncated {
                    let mut envelope = json!({
                        "status": status_code,
                        "truncated": false,
                        "source": url,
                        "fetched_at": fetched_at,
                        "data": selected,
                    });
                    if is_empty_array && is_github_releases_api(url) {
                        envelope["hint"] = json!(
                            "Repository has no published GitHub Releases ([]); version tags may still exist under /tags."
                        );
                    }
                    return (
                        ToolOutcome::ok(
                            serde_json::to_string(&envelope).unwrap_or(data_str),
                            presentation,
                        ),
                        true,
                    );
                }
                let structure = describe_json_structure(&selected);
                let shown = ris_protocol::truncate_chars(&data_str, max_chars);
                let content = format!(
                    "URL: {}\nStatus: {}\nFetched-At: {}\nStructure: {}\nTruncated: true\n\n{}\n[hint] JSON response was truncated at {} chars; pass a narrower `select` (e.g. \"data[0:5].[a,b]\") or higher `max_chars` to retrieve complete fields.",
                    url, status_code, fetched_at, structure, shown, max_chars
                );
                return (ToolOutcome::ok(content, presentation), true);
            }
            Err(e) if response_type == "json" => {
                return (
                    ToolOutcome::error(
                        format!(
                            "response from {url} is not valid JSON (Content-Type: {ct_label}): {e}"
                        ),
                        presentation,
                    ),
                    false,
                );
            }
            Err(_) => {}
        }
    }

    let is_html = format == DetectedFormat::Html;
    let text_body = if is_html {
        html_to_text(raw)
    } else {
        raw.trim().to_string()
    };
    let is_truncated = text_body.chars().count() > max_chars;
    let truncated = ris_protocol::truncate_chars(&text_body, max_chars);
    let mut content = format!(
        "URL: {}\nStatus: {}\nContent-Type: {}\nFetched-At: {}\nTruncated: {}\n\n{}",
        url, status_code, ct_label, fetched_at, is_truncated, truncated
    );
    let selector_matched = select_expr.is_empty();
    if !select_expr.is_empty() {
        let kind = if is_html { "HTML" } else { "text" };
        content.push_str(&format!(
            "\n[note] Ignored JSON selector `{select_expr}` because response is {kind} (Content-Type: {ct_label}), not JSON."
        ));
    }
    if is_truncated {
        content.push_str(
            "\n[hint] Response was truncated; increase `max_chars` if more content is needed.",
        );
    }
    (ToolOutcome::ok(content, presentation), selector_matched)
}

// ---------------------------------------------------------------------------
// web_search
// ---------------------------------------------------------------------------

pub struct WebSearchTool;

#[derive(Deserialize)]
struct WebSearchArgs {
    query: String,
    #[serde(default, alias = "maxResults")]
    max_results: Option<usize>,
    #[serde(default, alias = "timeoutMs")]
    timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchResultItem {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[async_trait]
impl Tool for WebSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_search".into(),
            description: "Search the public web by keywords and return ranked titles, URLs, and snippets. Use `web_search` when you do not know the exact URL, then use `web_fetch` to read specific pages or APIs.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query keywords."},
                    "max_results": {"type": "integer", "description": "Maximum search results to return (default 8, range 1-20).", "minimum": 1, "maximum": 20},
                    "timeout_ms": {"type": "integer", "description": "Search timeout in milliseconds (default 20000, range 1000-60000).", "minimum": 1000, "maximum": 60000}
                },
                "required": ["query"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let query = args
            .get("query")
            .and_then(|q| q.as_str())
            .unwrap_or("?")
            .trim()
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::Network,
            summary: format!("Search web: {query}"),
            target: Some(query),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        if !ctx.sandbox.policy().network {
            return Err(ToolError::Failed(
                "network access is disabled by sandbox policy (sandbox.network = false)".into(),
            ));
        }
        let args: WebSearchArgs = parse_args(&args)?;
        let query = args.query.trim();
        if query.is_empty() {
            return Err(ToolError::InvalidArgs("query must not be empty".into()));
        }
        let max_results = args.max_results.unwrap_or(8).clamp(1, 20);
        let timeout_ms = args.timeout_ms.unwrap_or(20_000).clamp(1_000, 60_000);
        let configured_endpoint = std::env::var("RIS_SEARCH_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        execute_search_with_endpoint(
            query,
            max_results,
            timeout_ms,
            configured_endpoint.as_deref(),
            ctx.allow_private_network,
            &ctx.cancel,
        )
        .await
    }
}

fn build_search_url(query: &str, custom_endpoint: Option<&str>) -> Result<url::Url, ToolError> {
    if let Some(template) = custom_endpoint {
        if template.contains("{query}") {
            let encoded: String =
                url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
            let raw = template.replace("{query}", &encoded);
            return url::Url::parse(&raw)
                .map_err(|e| ToolError::InvalidArgs(format!("invalid RIS_SEARCH_URL: {e}")));
        }
        let mut parsed = url::Url::parse(template)
            .map_err(|e| ToolError::InvalidArgs(format!("invalid RIS_SEARCH_URL: {e}")))?;
        parsed.query_pairs_mut().append_pair("q", query);
        return Ok(parsed);
    }
    let mut ddg = url::Url::parse("https://html.duckduckgo.com/html/")
        .expect("static DuckDuckGo URL is valid");
    ddg.query_pairs_mut().append_pair("q", query);
    Ok(ddg)
}

async fn execute_search_with_endpoint(
    query: &str,
    max_results: usize,
    timeout_ms: u64,
    custom_endpoint: Option<&str>,
    allow_private_network: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ToolOutcome, ToolError> {
    let search_url = build_search_url(query, custom_endpoint)?;
    let (final_url, resp) = send_with_ssrf_guard(
        search_url,
        "application/json,text/html;q=0.9,*/*;q=0.8",
        timeout_ms,
        allow_private_network,
        cancel,
    )
    .await?;
    let status = resp.status();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let pres = ToolPresentation::new(ToolKind::Search, format!("Web search: {query}"));
    if !status.is_success() {
        return Ok(ToolOutcome::error(
            format!(
                "Search request to `{}` failed with HTTP {}",
                final_url,
                status.as_u16()
            ),
            pres,
        ));
    }
    let bytes = tokio::select! {
        b = resp.bytes() => b.map_err(|e| ToolError::Failed(format!("failed reading search body: {e}")))?,
        _ = cancel.cancelled() => return Err(ToolError::Cancelled),
    };
    if bytes.len() > 5 * 1024 * 1024 {
        return Ok(ToolOutcome::error(
            "search response exceeded 5 MB limit",
            pres,
        ));
    }
    let body = String::from_utf8_lossy(&bytes);
    let results = parse_search_results(&content_type, &body, max_results);
    if results.is_empty() {
        return Ok(ToolOutcome::ok(
            format!("No web search results found for `{query}`."),
            pres.with_summary("0 results"),
        ));
    }
    let mut out = format!("Web search results for `{query}`:\n");
    for (idx, item) in results.iter().enumerate() {
        out.push_str(&format!("\n{}. [{}]({})", idx + 1, item.title, item.url));
        if !item.snippet.is_empty() {
            out.push_str(&format!("\n   {}", item.snippet));
        }
    }
    Ok(ToolOutcome::ok(
        out,
        pres.with_summary(format!("{} results", results.len())),
    ))
}

pub(crate) fn parse_search_results(
    content_type: &str,
    body: &str,
    max_results: usize,
) -> Vec<SearchResultItem> {
    let trimmed = body.trim();
    if (content_type.to_ascii_lowercase().contains("json")
        || trimmed.starts_with('{')
        || trimmed.starts_with('['))
        && let Ok(val) = serde_json::from_str::<Value>(trimmed)
    {
        let items = parse_json_search_results(&val, max_results);
        if !items.is_empty() {
            return items;
        }
    }
    parse_html_search_results(body, max_results)
}

fn parse_json_search_results(val: &Value, max_results: usize) -> Vec<SearchResultItem> {
    let arr = val
        .as_array()
        .or_else(|| val.get("results").and_then(|v| v.as_array()))
        .or_else(|| {
            val.get("web")
                .and_then(|w| w.get("results"))
                .and_then(|v| v.as_array())
        })
        .or_else(|| val.get("organic").and_then(|v| v.as_array()))
        .or_else(|| val.get("items").and_then(|v| v.as_array()));
    let Some(list) = arr else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in list {
        if out.len() >= max_results {
            break;
        }
        let url = entry
            .get("url")
            .or_else(|| entry.get("link"))
            .or_else(|| entry.get("href"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if url.is_empty() {
            continue;
        }
        let title = entry
            .get("title")
            .or_else(|| entry.get("name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(url);
        let snippet = entry
            .get("content")
            .or_else(|| entry.get("snippet"))
            .or_else(|| entry.get("description"))
            .or_else(|| entry.get("body"))
            .and_then(|v| v.as_str())
            .map(|s| ris_protocol::truncate_chars(&clean_inline_html(s), 280))
            .unwrap_or_default();
        out.push(SearchResultItem {
            title: clean_inline_html(title),
            url: url.to_string(),
            snippet,
        });
    }
    out
}

fn unwrap_ddg_url(raw_href: &str) -> Option<String> {
    let decoded = decode_entities(raw_href.trim());
    let full = if let Some(rest) = decoded.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        decoded
    };
    if let Ok(parsed) = url::Url::parse(&full) {
        if parsed
            .host_str()
            .is_some_and(|h| h.contains("duckduckgo.com"))
            && let Some((_, target)) = parsed.query_pairs().find(|(k, _)| k == "uddg")
        {
            let t = target.trim().to_string();
            if t.starts_with("http://") || t.starts_with("https://") {
                return Some(t);
            }
        }
        if matches!(parsed.scheme(), "http" | "https") {
            return Some(parsed.to_string());
        }
    }
    None
}

fn clean_inline_html(fragment: &str) -> String {
    let stripped = Regex::new(r"(?is)<[^>]+>")
        .map(|re| re.replace_all(fragment, " ").into_owned())
        .unwrap_or_else(|_| fragment.to_string());
    let decoded = decode_entities(&stripped);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_html_search_results(html: &str, max_results: usize) -> Vec<SearchResultItem> {
    let mut out: Vec<SearchResultItem> = Vec::new();
    // Primary: DuckDuckGo HTML result anchors (`class="result__a"`).
    if let Ok(link_re) = Regex::new(
        r#"(?is)<a\b[^>]*class="[^"]*\bresult__a\b[^"]*"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#,
    ) {
        let snippet_re = Regex::new(
            r#"(?is)<(?:a|div|span)\b[^>]*class="[^"]*\bresult__snippet\b[^"]*"[^>]*>(.*?)</(?:a|div|span)>"#,
        )
        .ok();
        let snippets: Vec<(usize, String)> = snippet_re
            .as_ref()
            .map(|re| {
                re.captures_iter(html)
                    .filter_map(|cap| {
                        let m = cap.get(0)?;
                        let text = clean_inline_html(cap.get(1)?.as_str());
                        Some((m.start(), text))
                    })
                    .collect()
            })
            .unwrap_or_default();

        let matches: Vec<(usize, usize, String, String)> = link_re
            .captures_iter(html)
            .filter_map(|cap| {
                let m = cap.get(0)?;
                let url = unwrap_ddg_url(cap.get(1)?.as_str())?;
                let title = clean_inline_html(cap.get(2)?.as_str());
                if title.is_empty() {
                    return None;
                }
                Some((m.start(), m.end(), url, title))
            })
            .collect();

        for (i, (_start, end, url, title)) in matches.iter().enumerate() {
            if out.len() >= max_results {
                break;
            }
            if out.iter().any(|existing| existing.url == *url) {
                continue;
            }
            let next_start = matches.get(i + 1).map(|m| m.0).unwrap_or(html.len());
            let snippet = snippets
                .iter()
                .find(|(pos, _)| *pos >= *end && *pos < next_start)
                .map(|(_, s)| ris_protocol::truncate_chars(s, 280))
                .unwrap_or_default();
            out.push(SearchResultItem {
                title: title.clone(),
                url: url.clone(),
                snippet,
            });
        }
        if !out.is_empty() {
            return out;
        }
    }

    // Fallback: generic HTML external links (`<a href="https://...">Title</a>`).
    if let Ok(generic_re) = Regex::new(r#"(?is)<a\b[^>]*href="(https?://[^"]+)"[^>]*>(.*?)</a>"#) {
        for cap in generic_re.captures_iter(html) {
            if out.len() >= max_results {
                break;
            }
            let Some(url) = unwrap_ddg_url(&cap[1]) else {
                continue;
            };
            let title = clean_inline_html(&cap[2]);
            if title.is_empty() || out.iter().any(|e| e.url == url) {
                continue;
            }
            out.push(SearchResultItem {
                title,
                url,
                snippet: String::new(),
            });
        }
    }
    out
}

pub(super) fn describe_json_structure(val: &Value) -> String {
    fn short_type(v: &Value) -> String {
        match v {
            Value::Null => "null".into(),
            Value::Bool(_) => "bool".into(),
            Value::Number(_) => "number".into(),
            Value::String(_) => "string".into(),
            Value::Object(m) => format!("object[{}]", m.len()),
            Value::Array(arr) => {
                if let Some(Value::Object(first)) = arr.first()
                    && !first.is_empty()
                {
                    let keys: Vec<&str> = first.keys().take(6).map(|k| k.as_str()).collect();
                    let suffix = if first.len() > 6 { ", ..." } else { "" };
                    format!("array[{}] of {{{}{}}}", arr.len(), keys.join(", "), suffix)
                } else {
                    format!("array[{}]", arr.len())
                }
            }
        }
    }

    match val {
        Value::Object(map) => {
            if map.is_empty() {
                return "object {}".into();
            }
            let parts: Vec<String> = map
                .iter()
                .take(16)
                .map(|(k, v)| format!("{k} ({})", short_type(v)))
                .collect();
            let extra = if map.len() > 16 {
                format!(", ... (+{} more)", map.len() - 16)
            } else {
                String::new()
            };
            format!("object {{{}{}}}", parts.join(", "), extra)
        }
        Value::Array(arr) => {
            if let Some(Value::Object(first)) = arr.first() {
                let keys: Vec<&str> = first.keys().take(12).map(|k| k.as_str()).collect();
                let extra = if first.len() > 12 {
                    format!(", ... (+{} more)", first.len() - 12)
                } else {
                    String::new()
                };
                format!(
                    "array[{}] of object {{{}{}}}",
                    arr.len(),
                    keys.join(", "),
                    extra
                )
            } else if let Some(first) = arr.first() {
                format!("array[{}] of {}", arr.len(), short_type(first))
            } else {
                "array[0]".into()
            }
        }
        other => short_type(other),
    }
}

/// Evaluate a lightweight JSON selector supporting paths (`a.b`), slices (`items[0:5]`),
/// comma-separated paths (`a, b`), bracket field lists (`[a, b]`, `items[0:5].[a, b]`),
/// and object projections (`items[0:5].{alias:path, ...}`).
pub fn select_json_path(root: &Value, expr: &str) -> Option<Value> {
    let mut expr = expr.trim();
    if expr.is_empty() || expr == "$" {
        return Some(root.clone());
    }
    let parts = split_top_level(expr, ',')?;
    if parts.len() > 1 {
        let specs: Vec<(String, &str)> = parts
            .into_iter()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| (unquote(p).to_string(), p))
            .collect();
        if specs.is_empty() {
            return None;
        }
        let any_root_indexed = specs
            .iter()
            .any(|(_, p)| p.starts_with('[') || p.starts_with('$'));
        if root.is_array() && !any_root_indexed {
            return project_fields(root, &specs);
        }
        return project_object_fields(root, &specs);
    }
    if let Some(rest) = expr.strip_prefix("$.") {
        expr = rest;
    } else if let Some(rest) = expr.strip_prefix('$')
        && rest.starts_with('[')
    {
        expr = rest;
    }
    eval_single_path(root, expr)
}

fn eval_single_path(root: &Value, expr: &str) -> Option<Value> {
    let expr = expr.trim();
    if expr.is_empty() {
        return Some(root.clone());
    }
    let bytes = expr.as_bytes();
    let mut cur = root.clone();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'.' || bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] == b'[' {
            let close = find_matching_close(expr, i, '[', ']')?;
            let inner = expr[i + 1..close].trim();
            if inner.is_empty() {
                return None;
            }
            if let Ok(idx) = inner.parse::<usize>() {
                let arr = cur.as_array()?;
                cur = arr.get(idx)?.clone();
            } else if let Some((lo, hi)) = parse_slice_bounds(inner) {
                let arr = cur.as_array()?;
                let start = lo.unwrap_or(0).min(arr.len());
                let end = hi.unwrap_or(arr.len()).min(arr.len());
                cur = Value::Array(if start < end {
                    arr[start..end].to_vec()
                } else {
                    Vec::new()
                });
            } else {
                // Bracket field list: [a, b] or [a.x, b.y]
                let items = split_top_level(inner, ',')?;
                let specs: Vec<(String, &str)> = items
                    .into_iter()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(|p| {
                        let clean = unquote(p);
                        (clean.to_string(), clean)
                    })
                    .collect();
                if specs.is_empty() {
                    return None;
                }
                cur = project_fields(&cur, &specs)?;
            }
            i = close + 1;
            continue;
        }
        if bytes[i] == b'{' {
            let close = find_matching_close(expr, i, '{', '}')?;
            let inner = expr[i + 1..close].trim();
            let items = split_top_level(inner, ',')?;
            let mut specs = Vec::new();
            for raw_item in items {
                let item = raw_item.trim();
                if item.is_empty() {
                    continue;
                }
                if let Some(colon) = find_top_level_char(item, ':') {
                    let alias = unquote(item[..colon].trim());
                    let path = item[colon + 1..].trim();
                    if alias.is_empty() || path.is_empty() {
                        return None;
                    }
                    specs.push((alias.to_string(), path));
                } else {
                    let key = unquote(item);
                    if key.is_empty() {
                        return None;
                    }
                    specs.push((key.to_string(), key));
                }
            }
            if specs.is_empty() {
                return None;
            }
            cur = project_fields(&cur, &specs)?;
            i = close + 1;
            continue;
        }
        let mut end = i;
        while end < bytes.len() && bytes[end] != b'.' && bytes[end] != b'[' && bytes[end] != b'{' {
            end += 1;
        }
        let key = unquote(expr[i..end].trim());
        if key.is_empty() {
            return None;
        }
        match cur {
            Value::Object(map) => {
                cur = map.get(key)?.clone();
            }
            Value::Array(arr) => {
                let mut projected = Vec::new();
                for elem in &arr {
                    if let Some(v) = elem.get(key) {
                        projected.push(v.clone());
                    }
                }
                if !arr.is_empty() && projected.is_empty() {
                    return None;
                }
                cur = Value::Array(projected);
            }
            _ => return None,
        }
        i = end;
    }
    Some(cur)
}

fn parse_slice_bounds(inner: &str) -> Option<(Option<usize>, Option<usize>)> {
    let (left, right) = inner.split_once(':')?;
    // Ensure there isn't a second colon or comma.
    if right.contains(':') || inner.contains(',') {
        return None;
    }
    let start = if left.trim().is_empty() {
        None
    } else {
        Some(left.trim().parse::<usize>().ok()?)
    };
    let end = if right.trim().is_empty() {
        None
    } else {
        Some(right.trim().parse::<usize>().ok()?)
    };
    Some((start, end))
}

fn project_object_fields(val: &Value, specs: &[(String, &str)]) -> Option<Value> {
    let mut map = serde_json::Map::new();
    for (alias, path) in specs {
        if let Some(v) = select_json_path(val, path) {
            map.insert(alias.clone(), v);
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

fn project_fields(val: &Value, specs: &[(String, &str)]) -> Option<Value> {
    match val {
        Value::Array(arr) => {
            if arr.is_empty() {
                return Some(Value::Array(Vec::new()));
            }
            let mut projected = Vec::new();
            for elem in arr {
                if let Some(obj) = project_object_fields(elem, specs) {
                    projected.push(obj);
                }
            }
            if projected.is_empty() {
                None
            } else {
                Some(Value::Array(projected))
            }
        }
        _ => project_object_fields(val, specs),
    }
}

fn unquote(s: &str) -> &str {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn split_top_level(s: &str, delim: char) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' => bracket_depth += 1,
            ']' => {
                bracket_depth = bracket_depth.checked_sub(1)?;
            }
            '{' => brace_depth += 1,
            '}' => {
                brace_depth = brace_depth.checked_sub(1)?;
            }
            c if c == delim && bracket_depth == 0 && brace_depth == 0 => {
                parts.push(&s[start..idx]);
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    if quote.is_some() || bracket_depth != 0 || brace_depth != 0 {
        return None;
    }
    parts.push(&s[start..]);
    Some(parts)
}

fn find_top_level_char(s: &str, target: char) -> Option<usize> {
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.checked_sub(1)?,
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.checked_sub(1)?,
            c if c == target && bracket_depth == 0 && brace_depth == 0 => return Some(idx),
            _ => {}
        }
    }
    None
}

fn find_matching_close(s: &str, open_idx: usize, open_ch: char, close_ch: char) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (offset, ch) in s[open_idx..].char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            c if c == open_ch => depth += 1,
            c if c == close_ch => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open_idx + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_private_ipv4(v4: Ipv4Addr) -> bool {
    let oct = v4.octets();
    let is_cgnat = oct[0] == 100 && (oct[1] & 0b1100_0000) == 0b0100_0000; // 100.64.0.0/10
    let is_benchmark = oct[0] == 198 && (oct[1] == 18 || oct[1] == 19); // 198.18.0.0/15
    let is_ietf_protocol = oct[0] == 192 && oct[1] == 0 && oct[2] == 0; // 192.0.0.0/24
    let is_reserved = oct[0] >= 240; // 240.0.0.0/4
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || oct[0] == 0
        || is_cgnat
        || is_benchmark
        || is_ietf_protocol
        || is_reserved
}

pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_private_ipv4(mapped);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
        }
    }
}

pub fn is_private_host(host: &str) -> bool {
    let h = host
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
        || h == "metadata"
        || h == "instance-data"
    {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return is_private_ip(ip);
    }
    false
}

/// Very small HTML-to-text conversion. Good enough for docs and articles.
pub fn html_to_text(html: &str) -> String {
    let mut s = html.to_string();
    // Drop script/style/noscript/svg blocks.
    for tag in ["script", "style", "noscript", "svg", "template"] {
        if let Ok(re) = Regex::new(&format!(r"(?is)<{tag}\b[^>]*>.*?</{tag}\s*>")) {
            s = re.replace_all(&s, " ").into_owned();
        }
    }
    if let Ok(re) = Regex::new(r"(?is)<!--.*?-->") {
        s = re.replace_all(&s, " ").into_owned();
    }
    // Preserve structure with newlines for common block elements.
    if let Ok(re) = Regex::new(
        r"(?i)</?(p|div|br|li|ul|ol|tr|table|section|article|header|footer|h[1-6]|pre|blockquote|hr)[^>]*>",
    ) {
        s = re.replace_all(&s, "\n").into_owned();
    }
    if let Ok(re) = Regex::new(r"(?is)<[^>]+>") {
        s = re.replace_all(&s, " ").into_owned();
    }
    s = decode_entities(&s);
    // Collapse whitespace per line, drop empty runs.
    let mut lines: Vec<String> = Vec::new();
    for line in s.lines() {
        let cleaned: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if cleaned.is_empty() {
            if !lines.last().map(|l| l.is_empty()).unwrap_or(true) {
                lines.push(String::new());
            }
        } else {
            lines.push(cleaned);
        }
    }
    while lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines.join("\n")
}

fn decode_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&hellip;", "…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ProgressFn, SubagentRequest, ToolHost};
    use ris_protocol::{CallId, SessionId, TodoItem, TurnId};
    use ris_sandbox::{SandboxPolicy, create_sandbox};
    use ris_skills::SkillRegistry;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    struct NullHost;
    #[async_trait]
    impl ToolHost for NullHost {
        async fn set_todos(&self, _: Vec<TodoItem>) -> Result<(), String> {
            Ok(())
        }
        async fn spawn_subagent(
            &self,
            _: SubagentRequest,
            _: ProgressFn,
            _: CancellationToken,
        ) -> Result<String, String> {
            Ok(String::new())
        }
        async fn ask_user(&self, _: String, _: Vec<String>) -> Result<String, String> {
            Ok(String::new())
        }
        async fn spill(&self, _: &str, _: &[u8]) -> Result<String, String> {
            Ok(String::new())
        }
    }

    fn test_ctx(ws: &std::path::Path, allow_private: bool, network: bool) -> ToolContext {
        ToolContext {
            workspace: ws.to_path_buf(),
            cwd: ws.to_path_buf(),
            session_id: SessionId::parse("sess_web").unwrap(),
            call_id: CallId::from("call_web"),
            turn_id: TurnId::from("turn_web"),
            cancel: CancellationToken::new(),
            sandbox: create_sandbox(SandboxPolicy::workspace_write(ws).with_network(network)),
            skills: Arc::new(SkillRegistry::default()),
            host: Arc::new(NullHost),
            progress: Arc::new(|_| {}),
            depth: 0,
            allow_private_network: allow_private,
            spill_dir: None,
            file_state_cache: None,
            bg_shells: None,
        }
    }

    async fn spawn_one_shot_http(
        delay_ms: u64,
        status: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_string();
        let hdrs: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let body = body.to_string();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut req_buf = [0u8; 2048];
                let _ = sock.read(&mut req_buf).await;
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let mut resp = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
                for (k, v) in hdrs {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str("Connection: close\r\n\r\n");
                resp.push_str(&body);
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn detects_private_hosts_cgnat_and_ipv4_mapped_ipv6() {
        for h in [
            "localhost",
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.1",
            "172.16.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "::1",
            "::ffff:127.0.0.1",
            "[::ffff:169.254.169.254]",
            "metadata.google.internal",
            "foo.internal",
            "printer.local",
        ] {
            assert!(is_private_host(h), "expected private: {h}");
        }
        for h in ["example.com", "8.8.8.8", "172.32.0.1", "100.128.0.1"] {
            assert!(!is_private_host(h), "expected public: {h}");
        }
    }

    #[tokio::test]
    async fn redirect_policy_blocks_ssrf_to_private_and_metadata_targets() {
        // Test `build_redirect_policy(false)` directly against a local redirector
        // pointing at cloud metadata (169.254.169.254) and localhost.
        let redirect_to_metadata = spawn_one_shot_http(
            0,
            "302 Found",
            &[("Location", "http://169.254.169.254/latest/meta-data/")],
            "",
        )
        .await;
        let client = reqwest::Client::builder()
            .redirect(build_redirect_policy(false))
            .build()
            .unwrap();
        let err = client
            .get(&redirect_to_metadata)
            .send()
            .await
            .expect_err("redirect to 169.254.169.254 must be blocked by Policy::custom");
        assert!(
            err.to_string().contains("169.254.169.254") || err.is_redirect(),
            "unexpected error: {err}"
        );

        // Unsupported scheme redirect (file://) is blocked even when allow_private_network = true.
        let ws = tempfile::tempdir().unwrap();
        let ctx = test_ctx(ws.path(), true, true);
        let redirect_to_file = spawn_one_shot_http(
            0,
            "302 Found",
            &[("Location", "file:///etc/passwd")],
            "",
        )
        .await;
        let err = WebFetchTool
            .execute(json!({"url": redirect_to_file}), &ctx)
            .await
            .expect_err("redirect to file:// must fail");
        assert!(err.to_string().contains("scheme") || err.to_string().contains("redirect"), "{err}");

        // Disabling sandbox network blocks both web_fetch and web_search immediately.
        let no_net_ctx = test_ctx(ws.path(), true, false);
        let err = WebFetchTool
            .execute(json!({"url": "https://example.com"}), &no_net_ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("disabled by sandbox"), "{err}");
        let err = WebSearchTool
            .execute(json!({"query": "rust"}), &no_net_ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("disabled by sandbox"), "{err}");
    }

    #[tokio::test]
    async fn urls_race_waits_for_selector_match_instead_of_premature_selector_miss_win() {
        let ws = tempfile::tempdir().unwrap();
        let ctx = test_ctx(ws.path(), true, true);

        // Fast candidate (0ms) returns 200 OK JSON where `select="release.version"` MISSES.
        let fast_miss = spawn_one_shot_http(
            0,
            "200 OK",
            &[("Content-Type", "application/json")],
            r#"{"other": "wrong schema"}"#,
        )
        .await;
        // Slightly slower candidate (80ms) returns 200 OK JSON where `select="release.version"` MATCHES!
        let slower_match = spawn_one_shot_http(
            80,
            "200 OK",
            &[("Content-Type", "application/json")],
            r#"{"release": {"version": "2.4.0"}}"#,
        )
        .await;

        let out = WebFetchTool
            .execute(
                json!({
                    "urls": [fast_miss, slower_match],
                    "select": "release.version"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.output.is_error);
        assert!(
            out.output.content.contains("2.4.0"),
            "expected matching candidate to win over fast selector-miss: {}",
            out.output.content
        );
        assert!(!out.output.content.contains("Selector-Miss"));

        // When ALL candidates miss `select`, fall back gracefully to the first 2xx structure summary.
        let miss_a = spawn_one_shot_http(
            0,
            "200 OK",
            &[("Content-Type", "application/json")],
            r#"{"alpha": [1, 2]}"#,
        )
        .await;
        let miss_b = spawn_one_shot_http(
            30,
            "200 OK",
            &[("Content-Type", "application/json")],
            r#"{"beta": true}"#,
        )
        .await;
        let fallback = WebFetchTool
            .execute(
                json!({
                    "urls": [miss_a, miss_b],
                    "select": "missing.field"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!fallback.output.is_error);
        assert!(fallback.output.content.contains("Selector-Miss: `missing.field`"));
    }

    #[tokio::test]
    async fn web_search_parses_ddg_html_and_custom_json_endpoint() {
        let ddg_html = r#"
            <div class="result">
              <h2 class="result__title">
                <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fwww.rust-lang.org%2Flearn&amp;rut=abc">Learn <b>Rust</b></a>
              </h2>
              <a class="result__snippet">Official Rust documentation &amp; book.</a>
            </div>
        "#;
        let parsed = parse_search_results("text/html", ddg_html, 5);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].title, "Learn Rust");
        assert_eq!(parsed[0].url, "https://www.rust-lang.org/learn");
        assert_eq!(parsed[0].snippet, "Official Rust documentation & book.");

        // Mock JSON search endpoint (SearXNG-style `{"results": [...]}`).
        let search_srv = spawn_one_shot_http(
            0,
            "200 OK",
            &[("Content-Type", "application/json")],
            r#"{"results": [{"title": "Tokio Async Runtime", "url": "https://tokio.rs", "content": "Asynchronous Rust runtime."}]}"#,
        )
        .await;
        let cancel = CancellationToken::new();
        let out = execute_search_with_endpoint(
            "tokio rust",
            5,
            5000,
            Some(&format!("{search_srv}/search")),
            true,
            &cancel,
        )
        .await
        .unwrap();
        assert!(!out.output.is_error);
        assert!(out.output.content.contains("[Tokio Async Runtime](https://tokio.rs)"));
        assert!(out.output.content.contains("Asynchronous Rust runtime."));
    }

    #[test]
    fn empty_array_hint_is_scoped_only_to_github_releases_api() {
        let pres = ToolPresentation::new(ToolKind::Fetch, "Fetch api");
        let normal_empty = format_fetch_response(
            "https://api.example.com/items",
            200,
            true,
            "application/json",
            "[]",
            "auto",
            "",
            10_000,
            "2026-01-01T00:00:00Z",
            pres.clone(),
        );
        let parsed_normal: Value = serde_json::from_str(&normal_empty.output.content).unwrap();
        assert!(
            parsed_normal.get("hint").is_none(),
            "generic 200 [] must not emit overfitting absence hint: {parsed_normal}"
        );

        let gh_releases_empty = format_fetch_response(
            "https://api.github.com/repos/tokio-rs/tokio/releases",
            200,
            true,
            "application/json",
            "[]",
            "auto",
            "",
            10_000,
            "2026-01-01T00:00:00Z",
            pres,
        );
        let parsed_gh: Value = serde_json::from_str(&gh_releases_empty.output.content).unwrap();
        assert!(
            parsed_gh["hint"]
                .as_str()
                .unwrap_or("")
                .contains("/tags"),
            "{parsed_gh}"
        );
    }

    #[test]
    fn html_to_text_strips_scripts_and_formats_blocks() {
        let html = r#"<html><head><style>body{color:red}</style><script>alert(1)</script></head><body><h1>Title &amp; More</h1><p>Hello   <b>world</b></p><ul><li>one</li><li>two</li></ul></body></html>"#;
        let text = html_to_text(html);
        assert!(!text.contains("alert"));
        assert!(!text.contains("color:red"));
        assert!(text.contains("Title & More"));
        assert!(text.contains("Hello world"));
        assert!(text.contains("one"));
        assert!(text.contains("two"));
        assert!(!text.contains('<'));
    }

    #[test]
    fn select_json_path_slices_and_projects_fields() {
        let doc = json!({
            "data": [
                {"title": "A", "heat": 100},
                {"title": "B", "heat": 90},
                {"title": "C", "heat": 80}
            ]
        });
        assert_eq!(
            select_json_path(&doc, "data[0:2].title"),
            Some(json!(["A", "B"]))
        );
        assert_eq!(select_json_path(&doc, "data[1].heat"), Some(json!(90)));
        assert_eq!(select_json_path(&doc, "data[9].title"), None);
        assert_eq!(
            select_json_path(&doc, "$.data[0:2].title"),
            Some(json!(["A", "B"]))
        );
    }

    #[test]
    fn select_json_path_multi_field_comma_and_bracket_lists() {
        let doc = json!({
            "a": 1,
            "b": 2,
            "c": 3,
            "meta": {"total": 3, "page": 1},
            "items": [
                {"id": 10, "title": "First", "owner": {"login": "alice"}},
                {"id": 20, "title": "Second", "owner": {"login": "bob"}},
                {"id": 30, "title": "Third", "owner": {"login": "carol"}}
            ]
        });
        assert_eq!(
            select_json_path(&doc, "a, b"),
            Some(json!({"a": 1, "b": 2}))
        );
        assert_eq!(
            select_json_path(&doc, "[a, b]"),
            Some(json!({"a": 1, "b": 2}))
        );
        assert_eq!(
            select_json_path(&doc, "meta.total, items[0].title"),
            Some(json!({"meta.total": 3, "items[0].title": "First"}))
        );
        assert_eq!(
            select_json_path(&doc, "items[0:2].[id, title]"),
            Some(json!([
                {"id": 10, "title": "First"},
                {"id": 20, "title": "Second"}
            ]))
        );
        assert_eq!(
            select_json_path(&doc, "items[0:2].[title, owner.login]"),
            Some(json!([
                {"title": "First", "owner.login": "alice"},
                {"title": "Second", "owner.login": "bob"}
            ]))
        );
        // Comma-separated fields directly on a root array project each element.
        let arr = json!([
            {"x": 1, "y": 2, "z": 3},
            {"x": 4, "y": 5, "z": 6}
        ]);
        assert_eq!(
            select_json_path(&arr, "x, y"),
            Some(json!([{"x": 1, "y": 2}, {"x": 4, "y": 5}]))
        );
    }

    #[test]
    fn select_json_path_object_projection_and_edge_cases() {
        let doc = json!({
            "meta": {"total": 2},
            "items": [
                {"id": 1, "name": "Alpha", "stats": {"score": 95}, "tags": ["rust", "cli"]},
                {"id": 2, "name": "Beta", "stats": {"score": 88}, "tags": ["web"]}
            ]
        });
        assert_eq!(
            select_json_path(
                &doc,
                "items[0:2].{title:name, score:stats.score, top_tag:tags[0]}"
            ),
            Some(json!([
                {"title": "Alpha", "score": 95, "top_tag": "rust"},
                {"title": "Beta", "score": 88, "top_tag": "web"}
            ]))
        );
        // Slice inside object projection value must not confuse colon parsing.
        assert_eq!(
            select_json_path(&doc, "{total:meta.total, first:items[0:1].name}"),
            Some(json!({"total": 2, "first": ["Alpha"]}))
        );
        // Shorthand object projection without alias.
        assert_eq!(
            select_json_path(&doc, "items[0:1].{id, name}"),
            Some(json!([{"id": 1, "name": "Alpha"}]))
        );
        // Partial match keeps present optional fields; complete miss returns None.
        assert_eq!(
            select_json_path(&doc, "items[0:1].{name:name, missing:nope}"),
            Some(json!([{"name": "Alpha"}]))
        );
        assert_eq!(
            select_json_path(&doc, "items[0:2].{a:nope, b:also_nope}"),
            None
        );
        assert_eq!(select_json_path(&doc, "items[0:2].[nope]"), None);
        // Unbalanced delimiters return None safely.
        assert_eq!(select_json_path(&doc, "items[0:2"), None);
        assert_eq!(select_json_path(&doc, "items[0:2].{a:name"), None);
    }

    #[test]
    fn detects_response_format_from_content_type_and_body() {
        assert_eq!(
            detect_response_format("auto", "application/json; charset=utf-8", "{}"),
            DetectedFormat::Json
        );
        assert_eq!(
            detect_response_format("auto", "application/vnd.api+json", "{}"),
            DetectedFormat::Json
        );
        assert_eq!(
            detect_response_format("auto", "Text/HTML; charset=UTF-8", "<html></html>"),
            DetectedFormat::Html
        );
        assert_eq!(
            detect_response_format("auto", "application/xhtml+xml", "<html/>"),
            DetectedFormat::Html
        );
        assert_eq!(
            detect_response_format("auto", "application/xml", "<rss><item/></rss>"),
            DetectedFormat::Text
        );
        assert_eq!(
            detect_response_format("auto", "text/plain", "hello world"),
            DetectedFormat::Text
        );
        assert_eq!(
            detect_response_format("auto", "text/plain", r#"{"ok": true}"#),
            DetectedFormat::Json
        );
        assert_eq!(
            detect_response_format("auto", "", "<!DOCTYPE HTML><html><body>Hi</body></html>"),
            DetectedFormat::Html
        );
        // Explicit overrides take precedence.
        assert_eq!(
            detect_response_format("text", "text/html", "<html>hi</html>"),
            DetectedFormat::Text
        );
        assert_eq!(
            detect_response_format("json", "text/html", "<html>hi</html>"),
            DetectedFormat::Json
        );
    }

    #[test]
    fn format_fetch_response_auto_detects_html_and_xml_without_json_error() {
        let pres = ToolPresentation::new(ToolKind::Fetch, "Fetch example.com");
        let html_out = format_fetch_response(
            "https://example.com/page",
            200,
            true,
            "text/html; charset=utf-8",
            "<html><body><h1>Hello</h1><p>World</p></body></html>",
            "auto",
            "",
            10_000,
            "2026-01-01T00:00:00Z",
            pres.clone(),
        );
        assert!(!html_out.output.is_error);
        assert!(html_out.output.content.contains("Hello"));
        assert!(html_out.output.content.contains("World"));
        assert!(!html_out.output.content.contains("<h1>"));

        // Even if select was accidentally supplied with auto on an HTML page,
        // return extracted HTML text with a note instead of discarding the page.
        let html_with_select = format_fetch_response(
            "https://example.com/page",
            200,
            true,
            "text/html",
            "<html><body><p>Useful content</p></body></html>",
            "auto",
            "items[0:5]",
            10_000,
            "2026-01-01T00:00:00Z",
            pres.clone(),
        );
        assert!(!html_with_select.output.is_error);
        assert!(html_with_select.output.content.contains("Useful content"));
        assert!(
            html_with_select
                .output
                .content
                .contains("Ignored JSON selector")
        );

        let xml_out = format_fetch_response(
            "https://example.com/feed.xml",
            200,
            true,
            "application/xml",
            "<feed><title>News</title></feed>",
            "auto",
            "",
            10_000,
            "2026-01-01T00:00:00Z",
            pres,
        );
        assert!(!xml_out.output.is_error);
        assert!(
            xml_out
                .output
                .content
                .contains("<feed><title>News</title></feed>")
        );
    }

    #[test]
    fn format_fetch_response_graceful_fallback_on_selector_miss() {
        let pres = ToolPresentation::new(ToolKind::Fetch, "Fetch api.example.com");
        let body = json!({
            "results": [
                {"id": 1, "name": "Item One"},
                {"id": 2, "name": "Item Two"}
            ],
            "count": 2
        })
        .to_string();

        let out = format_fetch_response(
            "https://api.example.com/items",
            200,
            true,
            "application/json",
            &body,
            "auto",
            "data[0:5].title",
            20_000,
            "2026-01-01T00:00:00Z",
            pres,
        );
        assert!(!out.output.is_error);
        assert!(
            out.output
                .content
                .contains("Selector-Miss: `data[0:5].title`")
        );
        assert!(out.output.content.contains("Structure: object"));
        assert!(out.output.content.contains("results (array[2]"));
        assert!(out.output.content.contains("Item One"));
        assert!(out.output.content.contains("Supported syntax:"));
    }

    #[test]
    fn format_fetch_response_explicit_json_errors_on_html() {
        let pres = ToolPresentation::new(ToolKind::Fetch, "Fetch example.com");
        let out = format_fetch_response(
            "https://example.com/page",
            200,
            true,
            "text/html",
            "<html><body>Not JSON</body></html>",
            "json",
            "",
            10_000,
            "2026-01-01T00:00:00Z",
            pres,
        );
        assert!(out.output.is_error);
        assert!(out.output.content.contains("not valid JSON"));
    }
}
