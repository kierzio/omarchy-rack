//! Command-line interface.

use clap::{Parser, Subcommand};

use crate::llm_router::DEFAULT_ENDPOINT;

#[derive(Debug, Parser)]
#[command(
    name = "phantom",
    version,
    about = "Sub-second, 100% local voice-to-action copilot"
)]
pub struct Cli {
    /// Machine-readable output.
    #[arg(long, global = true)]
    pub json: bool,

    /// Fall back to a local LLM when the deterministic parser does not match.
    #[arg(long, global = true)]
    pub llm: bool,

    /// OpenAI-compatible base URL for --llm.
    #[arg(long, global = true, env = "PHANTOM_ENDPOINT", default_value = DEFAULT_ENDPOINT)]
    pub endpoint: String,

    /// Model name for --llm (default: the server's first model).
    #[arg(long, global = true, env = "PHANTOM_MODEL")]
    pub model: Option<String>,

    /// Seconds to wait for the LLM.
    #[arg(long, global = true, default_value_t = 60)]
    pub llm_timeout: u64,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Parse a command and execute it.
    Do {
        #[arg(required = true, allow_negative_numbers = true)]
        text: Vec<String>,
    },
    /// Show what a command would do, without changing anything.
    DryRun {
        #[arg(required = true, allow_negative_numbers = true)]
        text: Vec<String>,
    },
    /// Print the typed tool allowlist (JSON Schema with --json).
    Tools,
    /// Capture one utterance with Superwhisper, then execute it.
    Listen {
        /// Maximum recording length.
        #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(1..=120))]
        max_seconds: u64,
        /// Show the plan for what was heard instead of executing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Watch for triggers and execute them.
    Daemon {
        /// Also act on Superwhisper dictations that start with the wake word.
        #[arg(long)]
        dictation: bool,
        /// Also act on journal lines tagged `phantom-trigger`.
        #[arg(long)]
        journal: bool,
        #[arg(long, default_value = "phantom")]
        wake_word: String,
        /// Plan and log each trigger without executing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show recently executed commands.
    History {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
        let cli = Cli::parse_from(["phantom", "dry-run", "set volume to", "-24", "--json"]);
        assert!(cli.json);
    }
}
