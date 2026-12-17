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
    #[serde(default, alias = "maxChars")]
    max_chars: Option<usize>,
}

#[async_trait]
impl Tool for WebFetchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_fetch".into(),
            description: "Fetch a public HTTP(S) URL and return its content as plain text (HTML is converted to readable text). Use for documentation, release notes, issues and other web references.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "Absolute http:// or https:// URL."},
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
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(25))
            .redirect(reqwest::redirect::Policy::limited(5))
            .user_agent(format!("ris/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ToolError::Failed(format!("http client error: {e}")))?;
        let req = client.get(parsed.clone()).header(
            "accept",
            "text/html,application/xhtml+xml,text/plain,application/json;q=0.9,*/*;q=0.5",
        );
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
        let text_body = if content_type.contains("html")
            || raw
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("<!doctype html")
            || raw.trim_start().starts_with("<html")
        {
            html_to_text(&raw)
        } else {
            raw.trim().to_string()
        };
        let truncated = ris_protocol::truncate_chars(&text_body, max_chars);
        let content = format!(
            "URL: {}\nStatus: {}\nContent-Type: {}\n\n{}",
            parsed,
            status.as_u16(),
            if content_type.is_empty() {
                "(unknown)"
            } else {
                &content_type
            },
            truncated
        );
        if status.is_success() {
            Ok(ToolOutcome::ok(content, presentation))
        } else {
            Ok(ToolOutcome::error(content, presentation))
        }
    }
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
}
