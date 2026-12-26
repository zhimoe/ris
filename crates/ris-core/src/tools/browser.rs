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
fn command(a: &Value, domains: &[&str]) -> Result<Vec<String>, ToolError> {
    let action = operand(a, "action")?;
    let mut cmd = vec![action.clone()];
    match action.as_str() {
        "open" => {
            let (url, host) = web::validate_url_syntax(&operand(a, "url")?, true)?;
            if !domains.iter().any(|d| d.eq_ignore_ascii_case(&host)) {
                return Err(ToolError::Failed("host not in RIS_BROWSER_DOMAINS".into()));
            }
            cmd.push(url.to_string());
        }
        "click" | "fill" => {
            cmd.push(operand(a, "selector")?);
            if action == "fill" {
                cmd.push(operand(a, "text")?)
            }
        }
        "press" => cmd.push(operand(a, "key")?),
        "scroll" => cmd.push(if a["direction"] == "up" { "up" } else { "down" }.into()),
        "wait" => cmd.push(a["ms"].as_u64().unwrap_or(500).clamp(1, 10000).to_string()),
        "network" => cmd.push("requests".into()),
        "snapshot" | "screenshot" | "console" | "errors" | "close" => {}
        _ => return Err(ToolError::InvalidArgs("unsupported browser action".into())),
    }
    Ok(cmd)
}
#[async_trait]
impl Tool for Browser {
    fn spec(&self) -> ToolSpec {
        ToolSpec{name:"browser".into(),description:"Use agent-browser in an isolated Ris session. Open an allowed URL, snapshot for @eN refs, interact, inspect and close. Screenshots return images. Do not enter secrets. Requires network and RIS_BROWSER_DOMAINS.".into(),input_schema:json!({"type":"object","required":["action"],"properties":{"action":{"type":"string","enum":ACTIONS},"url":{"type":"string"},"selector":{"type":"string"},"text":{"type":"string"},"key":{"type":"string"},"direction":{"type":"string","enum":["up","down"]},"ms":{"type":"integer"}}})}
    }
    fn permission(&self, a: &Value) -> PermissionDescriptor {
        PermissionDescriptor {
            effect: ToolEffect::External,
            summary: format!(
                "browser {} {}",
                a["action"],
                a["url"].as_str().unwrap_or_default()
            ),
            target: Some("browser".into()),
            preview: Some(crate::redact::redact_secrets(&a.to_string())),
        }
    }
    async fn execute(&self, a: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        if !ctx.sandbox.policy().network {
            return Err(ToolError::Failed("sandbox network disabled".into()));
        }
        let list = std::env::var("RIS_BROWSER_DOMAINS").unwrap_or_default();
        let domains: Vec<_> = list
            .split(',')
            .map(str::trim)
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
                "set RIS_BROWSER_DOMAINS to trusted comma-separated host names".into(),
            ));
        }
        let mut action = command(&a, &domains)?;
        let shot = action[0] == "screenshot";
        let dir = tempfile::Builder::new()
            .prefix(".ris-browser-")
            .tempdir_in(&ctx.workspace)
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let scratch = SafeWorkspace::new(dir.path()).map_err(ToolError::Failed)?;
        scratch
            .write("config.json", b"{}")
            .map_err(ToolError::Failed)?;
        if shot {
            action.push(dir.path().join("screen.png").display().to_string());
        }
        let session = format!(
            "ris-{}",
            &crate::store::sha256_hex(ctx.session_id.as_str().as_bytes())[..24]
        );
        let mut req = ExecRequest::new("agent-browser")
            .args([
                "--session",
                &session,
                "--config",
                &dir.path().join("config.json").to_string_lossy(),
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
        let pres = ToolPresentation::new(ToolKind::Fetch, format!("Browser {}", a["action"]));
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
