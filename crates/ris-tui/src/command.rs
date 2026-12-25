#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlashCommand {
    pub group: &'static str,
    pub name: &'static str,
    pub args: &'static str,
    pub description: &'static str,
}

impl SlashCommand {
    pub fn usage(&self) -> String {
        if self.args.is_empty() {
            format!("/{}", self.name)
        } else {
            format!("/{} {}", self.name, self.args)
        }
    }
}

pub const COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        group: "System",
        name: "help",
        args: "[topic]",
        description: "Browse commands and keyboard shortcuts",
    },
    SlashCommand {
        group: "Sessions",
        name: "new",
        args: "",
        description: "Start a new session",
    },
    SlashCommand {
        group: "Sessions",
        name: "clear",
        args: "",
        description: "Clear conversation and start a new session",
    },
    SlashCommand {
        group: "Sessions",
        name: "resume",
        args: "[session]",
        description: "Resume a previous session",
    },
    SlashCommand {
        group: "Sessions",
        name: "sessions",
        args: "",
        description: "Browse and switch sessions",
    },
    SlashCommand {
        group: "Models",
        name: "model",
        args: "[model | default [model]]",
        description: "Choose a model, switch with provider/model, or save default",
    },
    SlashCommand {
        group: "Controls",
        name: "mode",
        args: "[mode]",
        description: "Set auto, yolo, accept-edits, or plan mode",
    },
    SlashCommand {
        group: "Controls",
        name: "plan",
        args: "",
        description: "Enter read-only Plan mode",
    },
    SlashCommand {
        group: "Models",
        name: "effort",
        args: "[level]",
        description: "Set reasoning effort (low, medium, high, max, off, default)",
    },
    SlashCommand {
        group: "Workflow",
        name: "goal",
        args: "[--verify cmd] <goal> | status | stop",
        description: "Run an autonomous goal loop with verification",
    },
    SlashCommand {
        group: "Workflow",
        name: "changes",
        args: "",
        description: "List files changed in this session",
    },
    SlashCommand {
        group: "Workflow",
        name: "diff",
        args: "[staged|path]",
        description: "Show workspace git diff",
    },
    SlashCommand {
        group: "Workflow",
        name: "review",
        args: "[staged|path]",
        description: "Ask the agent to review current changes",
    },
    SlashCommand {
        group: "Sessions",
        name: "compact",
        args: "",
        description: "Summarize and compact the conversation",
    },
    SlashCommand {
        group: "Models",
        name: "connect",
        args: "[provider]",
        description: "Connect a provider on this computer",
    },
    SlashCommand {
        group: "Sessions",
        name: "rewind",
        args: "[preview]",
        description: "Restore files and chat to a previous message",
    },
    SlashCommand {
        group: "Sessions",
        name: "fork",
        args: "",
        description: "Fork this session into a new branch",
    },
    SlashCommand {
        group: "Sessions",
        name: "rename",
        args: "<title>",
        description: "Rename the current session",
    },
    SlashCommand {
        group: "Sessions",
        name: "search",
        args: "<query>",
        description: "Search sessions by title or content",
    },
    SlashCommand {
        group: "Controls",
        name: "queue",
        args: "",
        description: "View or remove queued messages",
    },
    SlashCommand {
        group: "Controls",
        name: "expand",
        args: "[all|collapse]",
        description: "Expand or collapse all turns and tool groups",
    },
    SlashCommand {
        group: "Controls",
        name: "copy",
        args: "[last|code]",
        description: "Copy last assistant reply or code block",
    },
    SlashCommand {
        group: "Extensions",
        name: "memory",
        args: "[list|add|delete]",
        description: "Inspect or manage cross-session personal memory",
    },
    SlashCommand {
        group: "Extensions",
        name: "skills",
        args: "",
        description: "List discovered skills",
    },
    SlashCommand {
        group: "Extensions",
        name: "mcp",
        args: "",
        description: "List configured MCP servers",
    },
    SlashCommand {
        group: "System",
        name: "usage",
        args: "",
        description: "Show token usage and session cost",
    },
    SlashCommand {
        group: "System",
        name: "doctor",
        args: "",
        description: "Show runtime, sandbox, and provider diagnostics",
    },
    SlashCommand {
        group: "System",
        name: "status",
        args: "",
        description: "Show session and context status",
    },
    SlashCommand {
        group: "System",
        name: "quit",
        args: "",
        description: "Exit Ris",
    },
];

pub fn canonical_command(name: &str) -> &str {
    match name {
        "models" | "provider" | "providers" => "model",
        "login" => "connect",
        "thinking" => "effort",
        "name" => "rename",
        "cost" => "usage",
        "exit" => "quit",
        _ => name,
    }
}

pub fn find_command(name: &str) -> Option<&'static SlashCommand> {
    COMMANDS.iter().find(|c| c.name == canonical_command(name))
}

/// Commands matching `prefix`: exact match first (never hijacked by a longer
/// command like `/model` when typing `/mode`), followed by remaining prefix
/// matches, falling back to substring matches.
pub fn filter_commands(prefix: &str) -> Vec<&'static SlashCommand> {
    let p = prefix.to_ascii_lowercase();
    let mut exact = Vec::new();
    let mut starts = Vec::new();
    let canon = canonical_command(&p);
    for c in COMMANDS {
        if c.name == p || c.name == canon {
            exact.push(c);
        } else if c.name.starts_with(&p) {
            starts.push(c);
        }
    }
    if !exact.is_empty() || !starts.is_empty() {
        exact.extend(starts);
        return exact;
    }
    COMMANDS.iter().filter(|c| c.name.contains(&p)).collect()
}

/// Fuzzy-ish search used by the command palette: all query tokens must match
/// name or description; name-prefix matches come first.
pub fn search_commands(query: &str) -> Vec<&'static SlashCommand> {
    let query = query.trim_start().trim_start_matches('/');
    let tokens: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(String::from)
        .collect();
    let mut matched: Vec<(u8, usize, &'static SlashCommand)> = COMMANDS
        .iter()
        .enumerate()
        .filter_map(|(idx, c)| {
            let hay = format!("{} {} {}", c.group, c.usage(), c.description).to_lowercase();
            if !tokens.iter().all(|t| hay.contains(t)) {
                return None;
            }
            let rank = if tokens.is_empty() || c.name == tokens[0] {
                0
            } else if c.name.starts_with(&tokens[0]) {
                1
            } else if c.name.contains(&tokens[0]) {
                2
            } else {
                3
            };
            Some((rank, idx, c))
        })
        .collect();
    matched.sort_by_key(|(rank, idx, _)| (*rank, *idx));
    matched.into_iter().map(|(_, _, c)| c).collect()
}

/// Parse `/name args...` (input is trimmed). Returns `(name, args)`.
pub fn parse_slash(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix('/')?;
    let (name, args) = match rest.find(char::is_whitespace) {
        Some(pos) => (&rest[..pos], rest[pos..].trim()),
        None => (rest, ""),
    };
    if name.is_empty() {
        None
    } else {
        Some((name, args))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ParsedGoalCommand {
    Status,
    Stop,
    Start(ris_wire::GoalSpec),
}

/// Split shell-like quoted arguments for `/goal` flags (`--verify "cargo test"`).
fn split_quoted_args(input: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_token = false;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double => {
                in_single = !in_single;
                has_token = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                has_token = true;
            }
            '\\' if in_double => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
                has_token = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if has_token {
                    out.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            _ => {
                cur.push(c);
                has_token = true;
            }
        }
    }
    if in_single || in_double {
        return Err("unterminated quote in /goal arguments".into());
    }
    if has_token {
        out.push(cur);
    }
    Ok(out)
}

/// Parse `/goal` arguments:
/// - `/goal status`
/// - `/goal stop`
/// - `/goal [--verify "<cmd>"] [--cycles N] [--budget X] <goal description>`
pub fn parse_goal_args(raw: &str) -> Result<ParsedGoalCommand, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("status") {
        return Ok(ParsedGoalCommand::Status);
    }
    if trimmed.eq_ignore_ascii_case("stop") || trimmed.eq_ignore_ascii_case("cancel") {
        return Ok(ParsedGoalCommand::Stop);
    }
    let tokens = split_quoted_args(trimmed)?;
    let mut verify_command: Option<String> = None;
    let mut max_cycles: u32 = 8;
    let mut max_cost_usd: Option<f64> = None;
    let mut goal_parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i].as_str() {
            "--verify" => {
                let val = tokens
                    .get(i + 1)
                    .ok_or_else(|| "`--verify` requires a command argument".to_string())?;
                verify_command = Some(val.clone());
                i += 2;
            }
            "--cycles" => {
                let val = tokens
                    .get(i + 1)
                    .ok_or_else(|| "`--cycles` requires a positive integer".to_string())?;
                let n: u32 = val
                    .parse()
                    .map_err(|_| format!("invalid `--cycles` value `{val}`"))?;
                max_cycles = n.clamp(1, 30);
                i += 2;
            }
            "--budget" => {
                let val = tokens
                    .get(i + 1)
                    .ok_or_else(|| "`--budget` requires a USD amount".to_string())?;
                let b: f64 = val
                    .parse()
                    .map_err(|_| format!("invalid `--budget` value `{val}`"))?;
                if b <= 0.0 || !b.is_finite() {
                    return Err("`--budget` must be positive".into());
                }
                max_cost_usd = Some(b);
                i += 2;
            }
            other => {
                goal_parts.push(other.to_string());
                i += 1;
            }
        }
    }
    let goal = goal_parts.join(" ").trim().to_string();
    if goal.is_empty() {
        return Err(
            "provide a goal description (e.g. `/goal --verify \"cargo test\" Fix auth`)".into(),
        );
    }
    Ok(ParsedGoalCommand::Start(ris_wire::GoalSpec {
        goal,
        verify_command,
        max_cycles,
        max_steps_per_turn: None,
        max_cost_usd,
        no_progress_limit: 2,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_and_searches_commands() {
        assert_eq!(filter_commands("co")[0].name, "compact");
        assert!(filter_commands("zzz").is_empty());
        assert_eq!(filter_commands("")[0].name, "help");
        let res = search_commands("session");
        assert!(res.iter().any(|c| c.name == "sessions"));
        let res = search_commands("mod");
        assert_eq!(res[0].name, "model");
        assert!(res.iter().any(|c| c.name == "mode"));
    }

    #[test]
    fn parses_slash_with_optional_args() {
        assert_eq!(
            parse_slash("/model openai/gpt-5"),
            Some(("model", "openai/gpt-5"))
        );
        assert_eq!(parse_slash("  /compact  "), Some(("compact", "")));
        assert_eq!(parse_slash("hello"), None);
        assert_eq!(parse_slash("/"), None);
    }

    #[test]
    fn exact_match_ranks_first_and_goal_parser_handles_flags() {
        let matches = filter_commands("mode");
        assert_eq!(matches[0].name, "mode");
        assert!(matches.iter().any(|c| c.name == "model"));

        assert_eq!(parse_goal_args("").unwrap(), ParsedGoalCommand::Status);
        assert_eq!(parse_goal_args("stop").unwrap(), ParsedGoalCommand::Stop);
        let ParsedGoalCommand::Start(spec) = parse_goal_args(
            "--verify \"cargo test --workspace\" --cycles 5 --budget 1.5 Refactor auth",
        )
        .unwrap() else {
            panic!("expected start");
        };
        assert_eq!(
            spec.verify_command.as_deref(),
            Some("cargo test --workspace")
        );
        assert_eq!(spec.max_cycles, 5);
        assert_eq!(spec.max_cost_usd, Some(1.5));
        assert_eq!(spec.goal, "Refactor auth");
    }
}
