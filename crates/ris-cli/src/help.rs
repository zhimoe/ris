//! Keep clap's parser and usage generation. Scope inherited help to the
//! operations that consume each flag, without changing accepted flag order.
use super::Cli;
use clap::builder::styling::{AnsiColor, Styles};
use clap::{Arg, Command, CommandFactory};

pub(super) fn command() -> Command {
    let heading = AnsiColor::Magenta.on_default().bold();
    let style = Styles::styled()
        .header(heading)
        .usage(heading)
        .literal(AnsiColor::Cyan.on_default().bold());
    let root = Cli::command()
        .styles(style)
        .mut_args(|arg| match arg.get_id().as_str() {
            "model" | "effort" | "api_key" | "base_url" => arg.help_heading("Model"),
            "mode" | "yolo" | "sandbox" | "trust_project" => arg.help_heading("Permissions"),
            "cwd" | "config" | "data_dir" => arg.help_heading("Workspace"),
            "continue_" | "resume" => arg.help_heading("Sessions"),
            _ => arg,
        });
    let globals: Vec<_> = root
        .get_arguments()
        .filter(|a| a.is_global_set())
        .cloned()
        .collect();
    let mut root = root.mut_subcommands(|cmd| scope(cmd, &globals));
    if let Some((terminal_size::Width(width), _)) = terminal_size::terminal_size()
        && (20..60).contains(&width)
    {
        root.build();
        root = wrap_usage(root, width.into());
    }
    root
}

// Clap wraps descriptions, but its generated Usage line is unbreakable.
// Keep complete arguments together on small terminals.
fn wrap_usage(mut cmd: Command, width: usize) -> Command {
    if cmd.get_name() == "help" {
        return cmd;
    }
    let usage = cmd.render_usage().to_string();
    if usage.lines().any(|line| line.len() > width) {
        let mut lines = Vec::new();
        for line in usage.trim_start_matches("Usage: ").lines() {
            let mut row = String::new();
            for word in line.split_whitespace() {
                if !row.is_empty() && row.len() + word.len() >= width - 7 {
                    lines.push(std::mem::take(&mut row));
                }
                if !row.is_empty() {
                    row.push(' ');
                }
                row.push_str(word);
            }
            lines.push(row);
        }
        cmd = cmd.override_usage(lines.join("\n       "));
    }
    cmd.mut_subcommands(|c| wrap_usage(c, width))
}

fn scope(cmd: Command, globals: &[Arg]) -> Command {
    let name = cmd.get_name();
    let mut local = Vec::new();
    for arg in globals {
        let flag = arg.get_id().as_str();
        let visible = match name {
            "run" => true,
            "serve" | "acp" | "doctor" => !matches!(flag, "continue_" | "resume"),
            "login" => matches!(flag, "config" | "api_key" | "base_url" | "model" | "effort"),
            "auth" | "status" | "logout" | "default" => flag == "config",
            "init" => flag == "cwd",
            "models" => matches!(flag, "config" | "cwd" | "model" | "base_url" | "verbose"),
            "mcp" | "test" => matches!(
                flag,
                "config" | "cwd" | "data_dir" | "trust_project" | "verbose"
            ),
            _ => matches!(flag, "config" | "cwd" | "data_dir" | "verbose"),
        };
        let mut inherited = arg.clone().hide(!visible);
        if name == "login" {
            inherited = match flag {
                "api_key" => inherited.help("Save a key (prefer --api-key-stdin)"),
                "base_url" => inherited.help("Set the provider endpoint"),
                "model" => inherited.help("Set this provider's default model ID"),
                "effort" => {
                    inherited.help("Set thinking effort (off, low, medium, high, xhigh, max)")
                }
                _ => inherited,
            };
        }
        local.push(inherited);
    }
    let cmd = match name {
        "auth" => cmd.after_help(
            "Examples:\n  ris auth login openai\n  ris auth status --json\n  ris auth logout openai",
        ),
        "login" => {
            let ids = ris_core::catalog::PRESETS
                .iter()
                .map(|p| p.id)
                .collect::<Vec<_>>()
                .join(", ");
            cmd.after_help(format!(
                "Built-ins: {ids}\nCustom providers need --base-url and --model on first login."
            ))
        }
        "models" => cmd
            .override_usage("ris models [OPTIONS] [PROVIDER]\n       ris models default [PROVIDER/MODEL] [--json]")
            .after_help(
            "Examples:\n  ris models openai\n  ris models --all --json\n  ris models default openai/gpt-5",
        ),
        "run" => cmd.after_help(
            "Examples:\n  ris run -m mock/mock \"Hello\"\n  ris run --mode plan --json \"Review README.md\"",
        ),
        _ => cmd,
    };
    let is_run = cmd.get_name() == "run";
    cmd.mut_args(|a| match a.get_id().as_str() {
        "remote" | "token" if is_run => a.help_heading("Connection"),
        "format" | "output_schema" | "output_file" | "quiet" | "final_json" | "json" if is_run => {
            a.help_heading("Output")
        }
        "goal" | "verify" | "cycles" | "budget" if is_run => a.help_heading("Goal Loop"),
        _ => a,
    })
    .args(local)
    .mut_subcommands(|child| scope(child, globals))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_help_has_usage_descriptions_and_fits_small_terminals() {
        fn check(cmd: &mut Command) {
            for arg in cmd.get_arguments().filter(|a| !a.is_hide_set()) {
                assert!(
                    arg.get_help().is_some(),
                    "{}: {}",
                    cmd.get_name(),
                    arg.get_id()
                );
            }
            let help = cmd.render_long_help().to_string();
            assert!(help.contains("Usage: ris"), "{help}");
            assert!(!help.contains("debug-mcp-server"));
            for line in help.lines() {
                assert!(line.chars().count() <= 40, "{line:?} in {help}");
            }
            for child in cmd
                .get_subcommands_mut()
                .filter(|c| !c.is_hide_set() && c.get_name() != "help")
            {
                check(child);
            }
        }
        let mut root = command().term_width(40);
        root.build();
        check(&mut wrap_usage(root, 40));
    }
}
