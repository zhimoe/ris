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
        args: "[model]",
        description: "Choose a model or use provider/model",
    },
    SlashCommand {
        group: "Controls",
        name: "mode",
        args: "[mode]",
        description: "Set auto or yolo mode",
    },
    SlashCommand {
        group: "Controls",
        name: "plan",
        args: "",
        description: "Enter read-only Plan mode",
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
        args: "",
        description: "Restore files and chat to a previous message",
    },
    SlashCommand {
        group: "Sessions",
        name: "fork",
        args: "",
        description: "Fork this session into a new branch",
    },
    SlashCommand {
        group: "Controls",
        name: "queue",
        args: "",
        description: "View or remove queued messages",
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
        _ => name,
    }
}

pub fn find_command(name: &str) -> Option<&'static SlashCommand> {
    COMMANDS.iter().find(|c| c.name == canonical_command(name))
}

/// Commands whose name starts with `prefix` (in table order).
pub fn filter_commands(prefix: &str) -> Vec<&'static SlashCommand> {
    let p = prefix.to_ascii_lowercase();
    if let Some(cmd) = find_command(&p) {
        return vec![cmd];
    }
    let mut starts: Vec<&'static SlashCommand> =
        COMMANDS.iter().filter(|c| c.name.starts_with(&p)).collect();
    if starts.is_empty() {
        starts = COMMANDS.iter().filter(|c| c.name.contains(&p)).collect();
    }
    starts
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
}
