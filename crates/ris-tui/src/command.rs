#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: &'static str,
    pub args: &'static str,
    pub description: &'static str,
}

pub const COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "help",
        args: "",
        description: "Show keybindings and commands",
    },
    SlashCommand {
        name: "new",
        args: "",
        description: "Start a new session",
    },
    SlashCommand {
        name: "sessions",
        args: "",
        description: "Browse and switch sessions",
    },
    SlashCommand {
        name: "provider",
        args: "[name] [model]",
        description: "Switch the active provider (and optional model)",
    },
    SlashCommand {
        name: "model",
        args: "[provider/model | model]",
        description: "Switch the active model",
    },
    SlashCommand {
        name: "mode",
        args: "[plan|default|accept-edits|yolo]",
        description: "Switch permission mode",
    },
    SlashCommand {
        name: "plan",
        args: "",
        description: "Enter read-only Plan mode",
    },
    SlashCommand {
        name: "compact",
        args: "",
        description: "Summarize and compact the conversation",
    },
    SlashCommand {
        name: "rewind",
        args: "",
        description: "Restore conversation and files to an earlier message",
    },
    SlashCommand {
        name: "fork",
        args: "",
        description: "Fork this session into a new branch",
    },
    SlashCommand {
        name: "queue",
        args: "",
        description: "View or remove queued messages",
    },
    SlashCommand {
        name: "status",
        args: "",
        description: "Show session and context status",
    },
    SlashCommand {
        name: "quit",
        args: "",
        description: "Exit Ris",
    },
];

pub fn find_command(name: &str) -> Option<&'static SlashCommand> {
    COMMANDS.iter().find(|c| c.name == name)
}

/// Commands whose name starts with `prefix` (in table order).
pub fn filter_commands(prefix: &str) -> Vec<&'static SlashCommand> {
    let p = prefix.to_ascii_lowercase();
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
    let tokens: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(String::from)
        .collect();
    let mut matched: Vec<(u8, usize, &'static SlashCommand)> = COMMANDS
        .iter()
        .enumerate()
        .filter_map(|(idx, c)| {
            let hay = format!("{} {}", c.name, c.description).to_lowercase();
            if !tokens.iter().all(|t| hay.contains(t)) {
                return None;
            }
            let rank = if tokens.is_empty() || c.name.starts_with(&tokens[0]) {
                0
            } else if c.name.contains(&tokens[0]) {
                1
            } else {
                2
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
