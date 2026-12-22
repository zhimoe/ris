use super::{Tool, ToolContext, ToolError, ToolOutcome, parse_args};
use async_trait::async_trait;
use regex::Regex;
use ris_protocol::{PermissionDescriptor, ToolEffect, ToolKind, ToolPresentation, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::IpAddr;
use std::time::Duration;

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
            description: "Fetch a known public URL, or race multiple candidate URLs via `urls` and return the first valid 2xx response. Prefer official APIs over guessed mirrors. For JSON select just the requested fields. Stop once fresh evidence is sufficient.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "Absolute http:// or https:// URL."},
                    "urls": {"type": "array", "items": {"type": "string"}, "description": "Optional list of candidate URLs to fetch concurrently; returns the first valid 2xx response."},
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
            let parsed = url::Url::parse(raw_u)
                .map_err(|e| ToolError::InvalidArgs(format!("invalid URL `{raw_u}`: {e}")))?;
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
            if !ctx.allow_private_network && is_private_host(&host) {
                return Err(ToolError::Failed(format!(
                    "refusing to fetch local/private address `{host}` (private network access is disabled)"
                )));
            }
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
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .redirect(reqwest::redirect::Policy::limited(5))
            .user_agent(format!("ris/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ToolError::Failed(format!("http client error: {e}")))?;
        let accept = if response_type == "json" || !select_expr.is_empty() {
            "application/json,text/plain;q=0.8,*/*;q=0.5"
        } else {
            "text/html,application/xhtml+xml,text/plain,application/json;q=0.9,*/*;q=0.5"
        };

        if parsed_urls.len() == 1 {
            let (parsed, host) = parsed_urls.into_iter().next().unwrap();
            return fetch_one_url(
                &client,
                parsed,
                host,
                accept,
                &response_type,
                &select_expr,
                max_chars,
                &ctx.cancel,
            )
            .await;
        }

        let mut join_set = tokio::task::JoinSet::new();
        for (parsed, host) in parsed_urls {
            let client = client.clone();
            let accept = accept.to_string();
            let response_type = response_type.clone();
            let select_expr = select_expr.clone();
            let cancel = ctx.cancel.clone();
            join_set.spawn(async move {
                let url_str = parsed.to_string();
                let res = fetch_one_url(
                    &client,
                    parsed,
                    host,
                    &accept,
                    &response_type,
                    &select_expr,
                    max_chars,
                    &cancel,
                )
                .await;
                (url_str, res)
            });
        }
        let mut errors: Vec<String> = Vec::new();
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((url_str, Ok(outcome))) => {
                    if !outcome.output.is_error {
                        join_set.abort_all();
                        return Ok(outcome);
                    }
                    errors.push(format!(
                        "{url_str}: {}",
                        ris_protocol::truncate_chars(&outcome.output.content, 160)
                    ));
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
        let presentation = ToolPresentation::new(ToolKind::Fetch, "Fetch candidate URLs");
        Ok(ToolOutcome::error(
            format!("all candidate URLs failed:\n- {}", errors.join("\n- ")),
            presentation,
        ))
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_one_url(
    client: &reqwest::Client,
    parsed: url::Url,
    host: String,
    accept: &str,
    response_type: &str,
    select_expr: &str,
    max_chars: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ToolOutcome, ToolError> {
    let req = client.get(parsed.clone()).header("accept", accept);
    let resp = tokio::select! {
        r = req.send() => r.map_err(|e| ToolError::Failed(format!("request failed: {e}")))?,
        _ = cancel.cancelled() => return Err(ToolError::Cancelled),
    };
    let status = resp.status();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let presentation = ToolPresentation::new(ToolKind::Fetch, format!("Fetch {host}"))
        .with_summary(ris_protocol::truncate_chars(parsed.as_str(), 90));
    if let Some(len) = resp.content_length()
        && len > 5 * 1024 * 1024
    {
        return Ok(ToolOutcome::error(
            format!("response too large ({len} bytes; limit 5 MB)"),
            presentation,
        ));
    }
    let bytes = tokio::select! {
        b = resp.bytes() => b.map_err(|e| ToolError::Failed(format!("failed reading body: {e}")))?,
        _ = cancel.cancelled() => return Err(ToolError::Cancelled),
    };
    if bytes.len() > 5 * 1024 * 1024 {
        return Ok(ToolOutcome::error(
            "response body exceeds 5 MB limit",
            presentation,
        ));
    }
    let raw = String::from_utf8_lossy(&bytes);
    let fetched_at = chrono::Utc::now().to_rfc3339();
    Ok(format_fetch_response(
        parsed.as_str(),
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
    let ct_label = if content_type.is_empty() {
        "(unknown)"
    } else {
        content_type
    };
    if !is_success {
        let hint = match status_code {
            401 | 403 => {
                "This URL requires access. For live data, prefer a distinct public first-party API or public web feed over third-party mirrors. Do not retry this URL via shell or change credentials."
            }
            404 | 410 => {
                "Path unavailable. A missing API path does not prove absence; verify via an alternative official page, feed, or search before asserting non-existence."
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
        return ToolOutcome::error(content, presentation);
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
                            return ToolOutcome::ok(content, presentation);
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
                    if is_empty_array {
                        envelope["hint"] = json!(
                            "Endpoint returned an empty list []. Do not treat an empty API response alone as proof of absence; verify against an alternative official page, feed, or search before asserting non-existence."
                        );
                    }
                    return ToolOutcome::ok(
                        serde_json::to_string(&envelope).unwrap_or(data_str),
                        presentation,
                    );
                }
                let shown = ris_protocol::truncate_chars(&data_str, max_chars);
                let content = format!(
                    "URL: {}\nStatus: {}\nFetched-At: {}\nTruncated: true\n\n{}\n[hint] JSON response was truncated at {} chars; pass a narrower `select` (e.g. \"data[0:5].[a,b]\") or higher `max_chars` to retrieve complete fields.",
                    url, status_code, fetched_at, shown, max_chars
                );
                return ToolOutcome::ok(content, presentation);
            }
            Err(e) if response_type == "json" => {
                return ToolOutcome::error(
                    format!(
                        "response from {url} is not valid JSON (Content-Type: {ct_label}): {e}"
                    ),
                    presentation,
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
    ToolOutcome::ok(content, presentation)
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

pub fn is_private_host(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_broadcast()
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_unique_local()
                    || v6.is_unicast_link_local()
            }
        };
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
        .replace("&apos;", "'")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&hellip;", "…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_private_hosts() {
        for h in [
            "localhost",
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.1",
            "172.16.0.1",
            "169.254.1.1",
            "::1",
            "foo.internal",
            "printer.local",
        ] {
            assert!(is_private_host(h), "{h}");
        }
        for h in ["example.com", "8.8.8.8", "172.32.0.1"] {
            assert!(!is_private_host(h), "{h}");
        }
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
