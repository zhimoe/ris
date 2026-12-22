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
    url: String,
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
            description: "Fetch a known public URL. Prefer official APIs over guessed mirrors. For JSON select just the requested fields. Stop once fresh evidence is sufficient.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "Absolute http:// or https:// URL."},
                    "response_type": {"type": "string", "enum": ["auto", "json", "text", "html"], "description": "Expected response handling (default auto)."},
                    "select": {"type": "string", "description": "Optional JSON path/slice selector such as 'data[0:5]' or 'data[0:5].title'."},
                    "timeout_ms": {"type": "integer", "description": "Request timeout in milliseconds (default 25000, range 1000-60000).", "minimum": 1000, "maximum": 60000},
                    "max_chars": {"type": "integer", "description": "Maximum characters to return (default 20000).", "minimum": 500, "maximum": 100000}
                },
                "required": ["url"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let url = args
            .get("url")
            .and_then(|u| u.as_str())
            .unwrap_or("?")
            .to_string();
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
        let parsed = url::Url::parse(args.url.trim())
            .map_err(|e| ToolError::InvalidArgs(format!("invalid URL: {e}")))?;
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
        let max_chars = args.max_chars.unwrap_or(20_000).clamp(500, 100_000);
        let timeout_ms = args.timeout_ms.unwrap_or(25_000).clamp(1_000, 60_000);
        let response_type = args
            .response_type
            .as_deref()
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase();
        let select_expr = args.select.as_deref().unwrap_or("").trim();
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
        let req = client.get(parsed.clone()).header("accept", accept);
        let resp = tokio::select! {
            r = req.send() => r.map_err(|e| ToolError::Failed(format!("request failed: {e}")))?,
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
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
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
        };
        if bytes.len() > 5 * 1024 * 1024 {
            return Ok(ToolOutcome::error(
                "response body exceeds 5 MB limit",
                presentation,
            ));
        }
        let raw = String::from_utf8_lossy(&bytes);
        let fetched_at = chrono::Utc::now().to_rfc3339();
        if !status.is_success() {
            let hint = match status.as_u16() {
                401 | 403 => {
                    "This URL requires access. For live data, prefer a distinct public first-party API or public web feed over third-party mirrors. Do not retry this URL via shell or change credentials."
                }
                404 | 410 => {
                    "Path unavailable. Discover a published endpoint before trying another URL."
                }
                429 => "Rate limited. Respect Retry-After and avoid parallel retries.",
                500..=599 => "Upstream failure. Prefer an independent verified source.",
                _ => "Check the URL and response status before retrying.",
            };
            let content = format!(
                "URL: {}\nStatus: {}\nContent-Type: {}\n\n{}\n[hint] {}",
                parsed,
                status.as_u16(),
                if content_type.is_empty() {
                    "(unknown)"
                } else {
                    &content_type
                },
                ris_protocol::truncate_chars(raw.trim(), max_chars.min(512)),
                hint
            );
            return Ok(ToolOutcome::error(content, presentation));
        }

        let looks_json = response_type == "json"
            || !select_expr.is_empty()
            || content_type.to_ascii_lowercase().contains("json");
        if status.is_success() && looks_json && response_type != "html" && response_type != "text" {
            match serde_json::from_str::<Value>(&raw) {
                Ok(parsed_json) => {
                    let selected = if select_expr.is_empty() {
                        parsed_json
                    } else {
                        match select_json_path(&parsed_json, select_expr) {
                            Some(v) => v,
                            None => {
                                return Ok(ToolOutcome::error(
                                    format!(
                                        "JSON selector `{select_expr}` did not match response from {parsed} (HTTP {})",
                                        status.as_u16()
                                    ),
                                    presentation,
                                ));
                            }
                        }
                    };
                    let data_str = serde_json::to_string(&selected).unwrap_or_default();
                    let is_truncated = data_str.chars().count() > max_chars;
                    if !is_truncated {
                        let envelope = json!({
                            "status": status.as_u16(),
                            "truncated": false,
                            "source": parsed.as_str(),
                            "fetched_at": fetched_at,
                            "data": selected,
                        });
                        return Ok(ToolOutcome::ok(
                            serde_json::to_string(&envelope).unwrap_or(data_str),
                            presentation,
                        ));
                    }
                    let shown = ris_protocol::truncate_chars(&data_str, max_chars);
                    let content = format!(
                        "URL: {}\nStatus: {}\nFetched-At: {}\nTruncated: true\n\n{}\n[hint] JSON response was truncated at {} chars; pass a narrower `select` (e.g. \"data[0:5]\") or higher `max_chars` to retrieve complete fields.",
                        parsed,
                        status.as_u16(),
                        fetched_at,
                        shown,
                        max_chars
                    );
                    return Ok(ToolOutcome::ok(content, presentation));
                }
                Err(e) if response_type == "json" || !select_expr.is_empty() => {
                    return Ok(ToolOutcome::error(
                        format!(
                            "response from {parsed} is not valid JSON (Content-Type: {}): {e}",
                            if content_type.is_empty() {
                                "(unknown)"
                            } else {
                                &content_type
                            }
                        ),
                        presentation,
                    ));
                }
                Err(_) => {}
            }
        }

        let is_html = response_type == "html"
            || (response_type == "auto"
                && (content_type.contains("html")
                    || raw
                        .trim_start()
                        .to_ascii_lowercase()
                        .starts_with("<!doctype html")
                    || raw.trim_start().starts_with("<html")));
        let text_body = if is_html {
            html_to_text(&raw)
        } else {
            raw.trim().to_string()
        };
        let is_truncated = text_body.chars().count() > max_chars;
        let truncated = ris_protocol::truncate_chars(&text_body, max_chars);
        let mut content = format!(
            "URL: {}\nStatus: {}\nContent-Type: {}\nFetched-At: {}\nTruncated: {}\n\n{}",
            parsed,
            status.as_u16(),
            if content_type.is_empty() {
                "(unknown)"
            } else {
                &content_type
            },
            fetched_at,
            is_truncated,
            truncated
        );
        if is_truncated {
            content.push_str(
                "\n[hint] Response was truncated; increase `max_chars` if more content is needed.",
            );
        }
        if status.is_success() {
            Ok(ToolOutcome::ok(content, presentation))
        } else {
            Ok(ToolOutcome::error(content, presentation))
        }
    }
}

/// Evaluate a lightweight JSON path/slice selector such as `data[0:5]` or `data.items[0:5].title`.
pub fn select_json_path(root: &Value, expr: &str) -> Option<Value> {
    let expr = expr.trim();
    if expr.is_empty() {
        return Some(root.clone());
    }
    let bytes = expr.as_bytes();
    let mut cur = root.clone();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'.' {
            i += 1;
            continue;
        }
        if bytes[i] == b'[' {
            let close = expr[i + 1..].find(']')? + i + 1;
            let inner = expr[i + 1..close].trim();
            let arr = cur.as_array()?;
            if let Some((left, right)) = inner.split_once(':') {
                let start = if left.trim().is_empty() {
                    0
                } else {
                    left.trim().parse::<usize>().ok()?
                };
                let end = if right.trim().is_empty() {
                    arr.len()
                } else {
                    right.trim().parse::<usize>().ok()?
                };
                let lo = start.min(arr.len());
                let hi = end.min(arr.len());
                cur = Value::Array(if lo < hi {
                    arr[lo..hi].to_vec()
                } else {
                    Vec::new()
                });
            } else {
                let idx = inner.parse::<usize>().ok()?;
                cur = arr.get(idx)?.clone();
            }
            i = close + 1;
            continue;
        }
        let mut end = i;
        while end < bytes.len() && bytes[end] != b'.' && bytes[end] != b'[' {
            end += 1;
        }
        let key = &expr[i..end];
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
    }
}
