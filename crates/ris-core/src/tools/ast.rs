use super::*;
use crate::sandbox::ExecRequest;
use ris_wire::ToolKind;
use serde_json::json;

pub(super) struct AstSearch;
#[async_trait]
impl Tool for AstSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec{name:"ast_search".into(),description:"Read-only syntax search via ast-grep. Use $NAME for a node or $$$ARGS for multiple nodes. Returns JSON matches with 1-based positions.".into(),input_schema:json!({"type":"object","required":["pattern","language"],"properties":{"pattern":{"type":"string"},"language":{"type":"string"},"path":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100}}})}
    }
    fn permission(&self, a: &Value) -> PermissionDescriptor {
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("ast-grep {}", a["pattern"]),
            target: Some(a["path"].as_str().unwrap_or(".").into()),
            preview: None,
        }
    }
    fn concurrency_safe(&self, _: &Value) -> bool {
        true
    }
    async fn execute(&self, a: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let pattern = a["pattern"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ToolError::InvalidArgs("missing pattern".into()))?;
        let lang = a["language"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ToolError::InvalidArgs("missing language".into()))?;
        let limit = a["limit"].as_u64().unwrap_or(30).clamp(1, 100) as usize;
        let (path, _) =
            fs::resolve_workspace_path(&ctx.workspace, a["path"].as_str().unwrap_or("."))?;
        // A neutral cwd avoids loading custom native parsers from an untrusted sgconfig.yml.
        let cwd = ctx.workspace.ancestors().last().unwrap_or(&ctx.workspace);
        let req = ExecRequest::new("ast-grep")
            .args([
                "run",
                "--json=stream",
                &format!("--pattern={pattern}"),
                &format!("--lang={lang}"),
                "--",
                &path.to_string_lossy(),
            ])
            .cwd(cwd)
            .timeout_ms(20000)
            .max_output_bytes(512 * 1024);
        let out = ctx
            .sandbox
            .execute(req, Some(ctx.cancel.clone()))
            .await
            .map_err(|e| ToolError::Failed(format!("ast-grep CLI required on PATH: {e}")))?;
        if out.cancelled {
            return Err(ToolError::Cancelled);
        }
        if !out.success() && !(out.exit_code == Some(1) && out.stderr.is_empty() && !out.timed_out)
        {
            return Err(ToolError::Failed(format!(
                "ast-grep failed: {}",
                ris_wire::truncate_chars(&out.stderr, 512)
            )));
        }
        let mut matches = Vec::new();
        let mut truncated = out.truncated;
        for line in out.stdout.lines() {
            if matches.len() == limit {
                truncated = true;
                break;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                truncated = true;
                continue;
            };
            let file = std::path::Path::new(v["file"].as_str().unwrap_or_default());
            let pos = &v["range"]["start"];
            matches.push(json!({"path":file.strip_prefix(&ctx.workspace).unwrap_or(file),"line":pos["line"].as_u64().unwrap_or_default()+1,"column":pos["column"].as_u64().unwrap_or_default()+1,"text":ris_wire::truncate_chars(v["text"].as_str().unwrap_or_default(),256)}));
        }
        Ok(ToolOutcome::ok(
            json!({"matches":matches,"truncated":truncated}).to_string(),
            ToolPresentation::new(ToolKind::Search, "ast-grep"),
        ))
    }
}
