//! Narrow, session-scoped adapter to agent-browser. No raw argv, JS, profile,
//! remote CDP, file access or arbitrary screenshot destination.
use super::*;
use crate::safe_fs::{FileOps, SafeWorkspace};
use crate::sandbox::ExecRequest;
use ris_wire::ToolKind;
use serde_json::json;

pub(super) struct Browser;
const ACTIONS: &[&str] = &[
    "open",
    "snapshot",
    "click",
    "fill",
    "press",
    "scroll",
    "wait",
    "screenshot",
    "console",
    "errors",
    "network",
    "close",
];

fn operand(a: &Value, key: &str) -> Result<String, ToolError> {
    a[key]
        .as_str()
        .filter(|s| !s.is_empty() && !s.starts_with('-') && !s.contains('\0') && s.len() <= 8192)
        .map(str::to_owned)
        .ok_or_else(|| ToolError::InvalidArgs(format!("missing or invalid {key}")))
}
fn text_operand(a: &Value, key: &str) -> Result<String, ToolError> {
    let s = a[key]
        .as_str()
        .filter(|s| !s.is_empty() && !s.contains('\0') && s.len() <= 8192)
        .ok_or_else(|| ToolError::InvalidArgs(format!("missing or invalid {key}")))?;
    // Allow negative numbers (e.g. "-100") and single "-" key without permitting CLI flags.
    if s.starts_with('-')
        && s != "-"
        && !s[1..].starts_with(|c: char| c.is_ascii_digit() || c == '.')
    {
        return Err(ToolError::InvalidArgs(format!(
            "{key} must not look like a CLI flag"
        )));
    }
    Ok(s.to_owned())
}
fn command(a: &Value, domains: &[&str]) -> Result<Vec<String>, ToolError> {
    let action = operand(a, "action")?;
    let mut cmd = vec![action.clone()];
    match action.as_str() {
        "open" => {
            let (url, host) = web::validate_url_syntax(&operand(a, "url")?, true)?;
            if !domains.iter().any(|d| d.eq_ignore_ascii_case(&host)) {
                return Err(ToolError::Failed(
                    "host not in configured browser domains (sandbox.browser_domains / RIS_BROWSER_DOMAINS)".into(),
                ));
            }
            cmd.push(url.to_string());
        }
        "click" | "fill" => {
            cmd.push(operand(a, "selector")?);
            if action == "fill" {
                cmd.push(text_operand(a, "text")?)
            }
        }
        "press" => cmd.push(text_operand(a, "key")?),
        "scroll" => cmd.push(if a["direction"] == "up" { "up" } else { "down" }.into()),
        "wait" => cmd.push(a["ms"].as_u64().unwrap_or(500).clamp(1, 10000).to_string()),
        "network" => cmd.push("requests".into()),
        "snapshot" | "screenshot" | "console" | "errors" | "close" => {}
        _ => return Err(ToolError::InvalidArgs("unsupported browser action".into())),
    }
    Ok(cmd)
}
pub(crate) fn session_name(session_id: &SessionId) -> String {
    format!(
        "ris-{}",
        &crate::store::sha256_hex(session_id.as_str().as_bytes())[..24]
    )
}
#[async_trait]
impl Tool for Browser {
    fn spec(&self) -> ToolSpec {
        ToolSpec{name:"browser".into(),description:"Use agent-browser in an isolated Ris session. Open an allowed URL, snapshot for @eN refs, interact, inspect and close. Screenshots return images. Do not enter secrets. Requires network and configured browser_domains (sandbox.browser_domains or RIS_BROWSER_DOMAINS).".into(),input_schema:json!({"type":"object","required":["action"],"properties":{"action":{"type":"string","enum":ACTIONS},"url":{"type":"string"},"selector":{"type":"string"},"text":{"type":"string"},"key":{"type":"string"},"direction":{"type":"string","enum":["up","down"]},"ms":{"type":"integer"}}})}
    }
    fn permission(&self, a: &Value) -> PermissionDescriptor {
        let action = a["action"].as_str().unwrap_or("unknown");
        let url = a["url"].as_str().unwrap_or_default();
        let target = if action == "open" && !url.is_empty() {
            if let Ok((_, host)) = web::validate_url_syntax(url, true) {
                format!("open:{host}")
            } else {
                format!("open:{url}")
            }
        } else {
            action.to_string()
        };
        PermissionDescriptor {
            effect: ToolEffect::External,
            summary: if url.is_empty() {
                format!("browser {action}")
            } else {
                format!("browser {action} {url}")
            },
            target: Some(target),
            preview: Some(crate::redact::redact_secrets(&a.to_string())),
        }
    }
    async fn execute(&self, a: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        if !ctx.sandbox.policy().network {
            return Err(ToolError::Failed("sandbox network disabled".into()));
        }
        let domains: Vec<&str> = ctx
            .browser_domains
            .iter()
            .map(|d| d.trim())
            .filter(|d| !d.is_empty())
            .collect();
        if domains.is_empty()
            || domains.iter().any(|d| {
                d.starts_with('-')
                    || !d
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
            })
        {
            return Err(ToolError::Failed(
                "configure sandbox.browser_domains or RIS_BROWSER_DOMAINS with trusted comma-separated host names".into(),
            ));
        }
        let mut action = command(&a, &domains)?;
        let action_label = a["action"].as_str().unwrap_or("action");
        let shot = action[0] == "screenshot";
        let scratch_root = ctx.sandbox.scratch_dir().unwrap_or_else(std::env::temp_dir);
        let dir = tempfile::Builder::new()
            .prefix("ris-browser-")
            .tempdir_in(&scratch_root)
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let scratch = SafeWorkspace::new(dir.path()).map_err(ToolError::Failed)?;
        scratch
            .write("config.json", b"{}")
            .map_err(ToolError::Failed)?;
        let config_path =
            crate::sandbox::strip_windows_verbatim_path(&dir.path().join("config.json"));
        let screen_path =
            crate::sandbox::strip_windows_verbatim_path(&dir.path().join("screen.png"));
        if shot {
            action.push(screen_path.display().to_string());
        }
        let session = session_name(&ctx.session_id);
        let mut req = ExecRequest::new("agent-browser")
            .args([
                "--session",
                &session,
                "--config",
                &config_path.to_string_lossy(),
                "--idle-timeout",
                "3m",
                "--allowed-domains",
                &domains.join(","),
            ])
            .args(action)
            .cwd(&ctx.workspace)
            .timeout_ms(45000)
            .max_output_bytes(32000);
        req.clear_env = true;
        for k in [
            "HOME",
            "PATH",
            "LANG",
            "USER",
            "SystemRoot",
            "LOCALAPPDATA",
            "USERPROFILE",
        ] {
            if let Ok(v) = std::env::var(k) {
                req = req.env(k, v)
            }
        }
        let out = ctx
            .sandbox
            .execute(req, Some(ctx.cancel.clone()))
            .await
            .map_err(|e| ToolError::Failed(format!("agent-browser CLI required on PATH: {e}")))?;
        if out.cancelled {
            return Err(ToolError::Cancelled);
        }
        if let Some(bg) = &ctx.bg_shells {
            if action_label == "close" {
                bg.clear_browser_session();
            } else if out.success() {
                bg.mark_browser_session(&session);
            }
        }
        let pres = ToolPresentation::new(ToolKind::Fetch, format!("Browser {action_label}"));
        if !out.success() {
            return Ok(ToolOutcome::error(
                format!(
                    "agent-browser failed (exit {:?}, timeout {}): {} {}",
                    out.exit_code, out.timed_out, out.stderr, out.stdout
                ),
                pres,
            ));
        }
        if shot {
            let bytes = scratch
                .read("screen.png")
                .map_err(ToolError::Failed)?
                .filter(|b| b.starts_with(b"\x89PNG\r\n\x1a\n") && b.len() <= 10 * 1024 * 1024)
                .ok_or_else(|| ToolError::Failed("missing or invalid browser screenshot".into()))?;
            return Ok(ToolOutcome::ok("Browser screenshot", pres)
                .with_images(vec![InputImage::from_bytes("image/png", &bytes)]));
        }
        Ok(ToolOutcome::ok(out.stdout, pres))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_untrusted_domains_and_options() {
        for a in [
            json!({"action":"open","url":"file:///etc/hosts"}),
            json!({"action":"open","url":"https://example.com.evil"}),
            json!({"action":"click","selector":"--cdp"}),
            json!({"action":"eval"}),
        ] {
            assert!(command(&a, &["example.com"]).is_err());
        }
    }
}
