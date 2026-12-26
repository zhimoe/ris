use super::{
    PermissionDescriptor, SubagentRequest, Tool, ToolContext, ToolError, ToolOutcome, parse_args,
};
use crate::provider::ToolSpec;
use async_trait::async_trait;
use ris_wire::{TodoItem, TodoStatus, ToolEffect, ToolKind, ToolPresentation};
use serde::Deserialize;
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// update_plan
// ---------------------------------------------------------------------------

pub struct UpdatePlanTool;

#[derive(Deserialize)]
struct PlanTodoInput {
    content: String,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Deserialize)]
struct UpdatePlanArgs {
    todos: Vec<PlanTodoInput>,
}

#[async_trait]
impl Tool for UpdatePlanTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "update_plan".into(),
            description: "Create or replace the visible task plan. Use for multi-step work: keep 2-8 concise tasks and update statuses as you progress (only one task in_progress at a time).".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {"type": "string"},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]}
                            },
                            "required": ["content", "status"]
                        }
                    }
                },
                "required": ["todos"]
            }),
        }
    }

    fn permission(&self, _args: &Value) -> PermissionDescriptor {
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: "Update plan".into(),
            target: None,
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: UpdatePlanArgs = parse_args(&args)?;
        if args.todos.len() > 50 {
            return Err(ToolError::InvalidArgs(
                "at most 50 todos are allowed".into(),
            ));
        }
        let mut todos = Vec::new();
        for t in args.todos {
            let content = t.content.trim().to_string();
            if content.is_empty() {
                continue;
            }
            let status = match t.status.as_deref().unwrap_or("pending") {
                "pending" | "todo" => TodoStatus::Pending,
                "in_progress" | "doing" | "active" => TodoStatus::InProgress,
                "completed" | "done" => TodoStatus::Completed,
                other => {
                    return Err(ToolError::InvalidArgs(format!(
                        "invalid todo status `{other}` (use pending, in_progress, completed)"
                    )));
                }
            };
            todos.push(TodoItem { content, status });
        }
        ctx.host
            .set_todos(todos.clone())
            .await
            .map_err(ToolError::Failed)?;
        let completed = todos
            .iter()
            .filter(|t| t.status == TodoStatus::Completed)
            .count();
        let pres = ToolPresentation::new(ToolKind::Plan, "Update plan")
            .with_summary(format!("{completed}/{} done", todos.len()));
        Ok(ToolOutcome::ok(
            format!(
                "Plan updated: {} tasks, {completed} completed.",
                todos.len()
            ),
            pres,
        ))
    }
}

// ---------------------------------------------------------------------------
// use_skill
// ---------------------------------------------------------------------------

pub struct UseSkillTool;

#[derive(Deserialize)]
struct UseSkillArgs {
    name: String,
    #[serde(default)]
    args: Option<String>,
}

#[async_trait]
impl Tool for UseSkillTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "use_skill".into(),
            description: "Load the full instructions of a skill listed in the Available skills section. Call this before doing work the skill covers. `args` is substituted into the skill's $ARGUMENTS / $1 placeholders.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Skill name from the catalog."},
                    "args": {"type": "string", "description": "Optional arguments for the skill."}
                },
                "required": ["name"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let name = args
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("?")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("Load skill: {name}"),
            target: Some(name),
            preview: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: UseSkillArgs = parse_args(&args)?;
        if ctx
            .skills
            .get(&args.name)
            .is_some_and(|s| s.disable_model_invocation)
        {
            return Err(ToolError::Failed(
                "This skill requires explicit user invocation.".into(),
            ));
        }
        let expansion = match ctx
            .skills
            .expand(&args.name, args.args.as_deref().unwrap_or(""))
        {
            Ok(e) => e,
            Err(e) => {
                let available: Vec<&str> = ctx
                    .skills
                    .skills()
                    .iter()
                    .filter(|s| !s.disable_model_invocation)
                    .map(|s| s.name.as_str())
                    .collect();
                return Err(ToolError::Failed(format!(
                    "{e}. Available skills: {}",
                    if available.is_empty() {
                        "(none)".to_string()
                    } else {
                        available.join(", ")
                    }
                )));
            }
        };
        let mut out = format!("# Skill: {}\n\n{}", expansion.skill.name, expansion.content);
        if let Some(tools) = &expansion.skill.allowed_tools {
            out.push_str(&format!(
                "\nSkill requested tools (subject to current permissions): {}\n",
                tools.join(", ")
            ));
        }
        if !expansion.resources.is_empty() {
            let dir = expansion
                .skill
                .path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            out.push_str(&format!("\n\n## Bundled resources ({dir})\n"));
            for r in &expansion.resources {
                out.push_str(&format!("- {r}\n"));
            }
        }
        let pres =
            ToolPresentation::new(ToolKind::Skill, format!("Skill: {}", expansion.skill.name))
                .with_summary(ris_wire::truncate_chars(&expansion.skill.description, 80));
        Ok(ToolOutcome::ok(out, pres))
    }
}

// ---------------------------------------------------------------------------
// task (subagent)
// ---------------------------------------------------------------------------

pub struct TaskTool;

#[derive(Deserialize)]
struct TaskArgs {
    description: String,
    prompt: String,
    #[serde(default, alias = "readOnly")]
    read_only: Option<bool>,
}

#[async_trait]
impl Tool for TaskTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "task".into(),
            description: "Delegate a focused subtask to a subagent in an isolated child session and receive its final report. Subagents inherit the workspace and model, cannot ask the user questions, and start with ZERO history from this conversation (prevent handoff loss: pass exact file paths, constraints, and required evidence). Frame prompts neutrally to avoid confirmation bias (ask what the code/data shows rather than asking to confirm a guess), and do NOT duplicate searches/reads you already delegated. Pass `read_only: true` to run multiple exploration/research `task` subagents concurrently in the same turn.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "description": {"type": "string", "description": "Short 3-6 word label for the subtask."},
                    "prompt": {"type": "string", "description": "Complete, self-contained, neutral instructions for the subagent, including exact context and what factual evidence to report back."},
                    "read_only": {"type": "boolean", "description": "Force the subagent to run read-only; enables concurrent parallel `task` execution."}
                },
                "required": ["description", "prompt"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let description = args
            .get("description")
            .and_then(|d| d.as_str())
            .unwrap_or("subtask")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("Subagent: {description}"),
            target: Some(description),
            preview: None,
        }
    }

    fn concurrency_safe(&self, args: &Value) -> bool {
        args.get("read_only")
            .or_else(|| args.get("readOnly"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: TaskArgs = parse_args(&args)?;
        let description = args.description.trim().to_string();
        let prompt = args.prompt.trim().to_string();
        if prompt.is_empty() {
            return Err(ToolError::InvalidArgs("prompt must not be empty".into()));
        }
        let req = SubagentRequest {
            description: description.clone(),
            prompt,
            read_only: args.read_only.unwrap_or(false),
            depth: ctx.depth,
        };
        let result = ctx
            .host
            .spawn_subagent(req, ctx.progress.clone(), ctx.cancel.clone())
            .await
            .map_err(ToolError::Failed)?;
        let pres = ToolPresentation::new(ToolKind::Task, format!("Subagent: {description}"))
            .with_summary("completed");
        Ok(ToolOutcome::ok(format!("Subagent report:\n{result}"), pres))
    }
}

// ---------------------------------------------------------------------------
// ask_user
// ---------------------------------------------------------------------------

pub struct AskUserTool;

#[derive(Deserialize)]
struct AskUserArgs {
    question: String,
    #[serde(default)]
    options: Option<Vec<String>>,
}

#[async_trait]
impl Tool for AskUserTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ask_user".into(),
            description: "Ask the user a clarifying question when you are blocked on a decision that only they can make. Prefer making reasonable assumptions and proceeding when the question is not blocking. Provide 2-4 short options when the answer is a choice.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "question": {"type": "string", "description": "The question to show the user."},
                    "options": {"type": "array", "items": {"type": "string"}, "description": "Optional suggested answers."}
                },
                "required": ["question"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let q = args
            .get("question")
            .and_then(|q| q.as_str())
            .unwrap_or("?")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("Ask user: {q}"),
            target: None,
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: AskUserArgs = parse_args(&args)?;
        let question = args.question.trim().to_string();
        if question.is_empty() {
            return Err(ToolError::InvalidArgs("question must not be empty".into()));
        }
        let options = args.options.unwrap_or_default();
        let answer = ctx
            .host
            .ask_user(question.clone(), options)
            .await
            .map_err(ToolError::Failed)?;
        let pres = ToolPresentation::new(ToolKind::Other, "Ask user")
            .with_summary(ris_wire::truncate_chars(&question, 70));
        Ok(ToolOutcome::ok(format!("User answered: {answer}"), pres))
    }
}

// ---------------------------------------------------------------------------
// mcp_search_tools (deferred MCP discovery)
// ---------------------------------------------------------------------------

pub struct McpSearchToolsTool;

#[derive(Deserialize)]
struct McpSearchToolsArgs {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    server: Option<String>,
}

#[async_trait]
impl Tool for McpSearchToolsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp_search_tools".into(),
            description: "Some MCP tools are deferred to save context. Search them by keyword (matched against name, description and server; empty query lists all) and load their schemas into this session's tool list. The matched tools become callable by their `mcp__<server>__<tool>` names on the next step.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Keywords to search for (empty lists all deferred tools)."},
                    "server": {"type": "string", "description": "Optional MCP server name filter."}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let query = args
            .get("query")
            .and_then(|q| q.as_str())
            .unwrap_or("")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("Search MCP tools: {query}"),
            target: Some(query),
            preview: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: McpSearchToolsArgs = parse_args(&args)?;
        let query = args.query.unwrap_or_default();
        let server = args.server;
        let output = ctx
            .host
            .search_deferred_tools(&query, server.as_deref())
            .await
            .map_err(ToolError::Failed)?;
        let summary = if query.trim().is_empty() {
            "all deferred".to_string()
        } else {
            ris_wire::truncate_chars(query.trim(), 60)
        };
        let pres = ToolPresentation::new(ToolKind::Mcp, "Search MCP tools").with_summary(summary);
        Ok(ToolOutcome::ok(output, pres))
    }
}

// ---------------------------------------------------------------------------
// search_sessions (cross-session transcript search)
// ---------------------------------------------------------------------------

pub struct SearchSessionsTool;

#[derive(Deserialize)]
struct SearchSessionsArgs {
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for SearchSessionsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "search_sessions".into(),
            description: "Search past sessions in this workspace by title or message content. Useful for recalling prior decisions, commands, or fixes.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query string."},
                    "limit": {"type": "integer", "description": "Maximum sessions to return (default 10, max 30)."}
                },
                "required": ["query"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let q = args
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("Search sessions: {q}"),
            target: Some(q),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: SearchSessionsArgs = parse_args(&args)?;
        let q = args.query.trim();
        if q.is_empty() {
            return Err(ToolError::InvalidArgs("query must not be empty".into()));
        }
        let limit = args.limit.unwrap_or(10).clamp(1, 30);
        let result = ctx
            .host
            .search_sessions(q, limit)
            .await
            .map_err(ToolError::Failed)?;
        let pres = ToolPresentation::new(ToolKind::Search, "Search sessions")
            .with_summary(ris_wire::truncate_chars(q, 50));
        Ok(ToolOutcome::ok(result, pres))
    }
}

// ---------------------------------------------------------------------------
// publish_artifact (publish workspace file as downloadable session output)
// ---------------------------------------------------------------------------

pub struct PublishArtifactTool;

#[derive(Deserialize)]
struct PublishArtifactArgs {
    path: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    content_type: Option<String>,
}

#[async_trait]
impl Tool for PublishArtifactTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "publish_artifact".into(),
            description: "Publish a generated workspace file as a downloadable output artifact for the current session (reports, charts, CSV/PDF/JSON deliverables).".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative path to the file to publish."},
                    "name": {"type": "string", "description": "Optional display filename (defaults to path basename)."},
                    "content_type": {"type": "string", "description": "Optional MIME type (e.g. text/markdown, application/pdf)."}
                },
                "required": ["path"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("?")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("Publish artifact: {path}"),
            target: Some(path),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: PublishArtifactArgs = parse_args(&args)?;
        let path = args.path.trim();
        if path.is_empty() {
            return Err(ToolError::InvalidArgs("path must not be empty".into()));
        }
        let result = ctx
            .host
            .publish_artifact(path, args.name.as_deref(), args.content_type.as_deref())
            .await
            .map_err(ToolError::Failed)?;
        let pres = ToolPresentation::new(ToolKind::Other, format!("Publish {path}"))
            .with_summary("published");
        Ok(ToolOutcome::ok(result, pres))
    }
}
