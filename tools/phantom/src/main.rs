mod cli;
mod daemon;
mod fast_router;
mod history;
mod hypr;
mod llm_router;
mod system;
mod tools;
mod voice;

use std::io::Write;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use clap::Parser;
use serde_json::json;

use cli::{Cli, Command};
use llm_router::LlmRouter;
use system::Config;
use tools::{ActionOutcome, PhantomAction, Status, ToolRegistry};
use voice::Voice;

const EXIT_ACTION_FAILED: u8 = 1;
const EXIT_NOT_UNDERSTOOD: u8 = 2;

struct Routed {
    actions: Vec<PhantomAction>,
    router: &'static str,
    elapsed: Duration,
}

struct App {
    cli: Cli,
    registry: ToolRegistry,
}

/// Print a line, exiting quietly if the reader has gone away (`| head`).
fn say(line: impl std::fmt::Display) {
    if writeln!(std::io::stdout(), "{line}").is_err() {
        std::process::exit(0);
    }
}

impl App {
    fn route(&self, text: &str) -> Result<Routed> {
        let start = Instant::now();
        let fast_error = match fast_router::parse(text) {
            Ok(actions) => {
                return Ok(Routed {
                    actions,
                    router: "fast",
                    elapsed: start.elapsed(),
                });
            }
            Err(e) => e,
        };
        // A model must not get a second guess at "don't ...".
        if !self.cli.llm || fast_router::has_negation(text) {
            return Err(fast_error.into());
        }
        let router = LlmRouter {
            endpoint: self.cli.endpoint.clone(),
            model: self.cli.model.clone(),
            allow_remote: std::env::var("PHANTOM_ALLOW_REMOTE_LLM").is_ok_and(|v| v == "1"),
            timeout: Duration::from_secs(self.cli.llm_timeout),
        };
        let actions = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(router.route(text))
            .map_err(|e| anyhow!("{fast_error}; LLM fallback failed: {e:#}"))?;
        Ok(Routed {
            actions,
            router: "llm",
            elapsed: start.elapsed(),
        })
    }

    /// Route and run one utterance, print the result and record history.
    fn run(&self, text: &str, source: &str, dry_run: bool) -> u8 {
        let routed = match self.route(text) {
            Ok(routed) => routed,
            Err(e) => {
                if self.cli.json {
                    say(json!({"input": text, "error": format!("{e:#}")}));
                } else {
                    eprintln!("phantom: {e:#}. Nothing was executed.");
                }
                return EXIT_NOT_UNDERSTOOD;
            }
        };
        let outcomes = self.registry.execute_all(&routed.actions, dry_run);
        self.print(text, &routed, dry_run, &outcomes);
        let failed = outcomes.iter().any(|o| o.status == Status::Failed);
        if !dry_run {
            let entry = history::Entry {
                time: history::now(),
                source: source.into(),
                input: text.into(),
                router: routed.router.into(),
                outcomes,
            };
            if let Err(e) = history::append(&self.registry.config.state_dir, &entry) {
                eprintln!("phantom: could not write history: {e:#}");
            }
        }
        if failed { EXIT_ACTION_FAILED } else { 0 }
    }

    fn print(&self, text: &str, routed: &Routed, dry_run: bool, outcomes: &[ActionOutcome]) {
        let micros = routed.elapsed.as_micros();
        if self.cli.json {
            say(json!({
                "input": text,
                "router": routed.router,
                "route_us": micros,
                "dry_run": dry_run,
                "outcomes": outcomes,
            }));
            return;
        }
        say(format_args!(
            "{}{} action(s) via {} router in {:.2} ms",
            if dry_run { "DRY RUN: " } else { "" },
            outcomes.len(),
            routed.router,
            micros as f64 / 1000.0
        ));
        for (i, o) in outcomes.iter().enumerate() {
            let status = match o.status {
                Status::Planned => "plan",
                Status::Done => "done",
                Status::Failed => "FAIL",
                Status::Skipped => "skip",
            };
            say(format_args!("  {}. [{status}] {}", i + 1, o.plan));
            say(format_args!(
                "     {}",
                serde_json::to_string(&o.action).unwrap_or_default()
            ));
            if let Some(detail) = &o.detail {
                say(format_args!("     {detail}"));
            }
        }
    }

    fn tools(&self) {
        if self.cli.json {
            say(format_args!("{:#}", ToolRegistry::schema()));
            return;
        }
        for spec in ToolRegistry::specs() {
            let required = spec.parameters["required"].as_array();
            let args: Vec<String> = spec.parameters["properties"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(name, prop)| {
                    let kind = match prop["enum"].as_array() {
                        Some(words) => words
                            .iter()
                            .filter_map(|w| w.as_str())
                            .collect::<Vec<_>>()
                            .join("|"),
                        None => prop["type"].as_str().unwrap_or("?").to_string(),
                    };
                    let optional = !required.is_some_and(|r| r.iter().any(|k| k == name.as_str()));
                    format!("{name}{}: {kind}", if optional { "?" } else { "" })
                })
                .collect();
            say(format_args!("{}({})", spec.name, args.join(", ")));
            say(format_args!("    {}", spec.description));
        }
    }

    fn history(&self, limit: usize) -> Result<()> {
        let entries = history::recent(&self.registry.config.state_dir, limit)?;
        if self.cli.json {
            say(serde_json::to_string(&entries)?);
            return Ok(());
        }
        for e in entries {
            let ok = e
                .outcomes
                .iter()
                .filter(|o| o.status == Status::Done)
                .count();
            say(format_args!(
                "{}  {:<6} {:<4} {ok}/{} ok  {:?}",
                e.time,
                e.source,
                e.router,
                e.outcomes.len(),
                e.input
            ));
        }
        Ok(())
    }

    fn main(&self) -> Result<u8> {
        match &self.cli.command {
            Command::Do { text } => Ok(self.run(&text.join(" "), "do", false)),
            Command::DryRun { text } => Ok(self.run(&text.join(" "), "dry-run", true)),
            Command::Tools => {
                self.tools();
                Ok(0)
            }
            Command::History { limit } => {
                self.history(*limit)?;
                Ok(0)
            }
            Command::Listen {
                max_seconds,
                dry_run,
            } => {
                let voice = Voice {
                    config: &self.registry.config,
                    transcript_wait: Duration::from_secs(30),
                };
                let heard = voice
                    .listen(Duration::from_secs(*max_seconds))
                    .inspect_err(|e| voice.cue("failed", &format!("{e:#}")))?;
                eprintln!("Heard: {heard}");
                let code = self.run(&heard, "listen", *dry_run);
                match code {
                    0 => voice.cue("finished", &format!("Done: {heard}")),
                    _ => voice.cue("failed", &format!("Failed: {heard}")),
                }
                std::thread::sleep(Duration::from_millis(700));
                voice.cue("idle", "");
                Ok(code)
            }
            Command::Daemon {
                dictation,
                journal,
                wake_word,
                dry_run,
            } => {
                let options = daemon::Options {
                    dictation: *dictation,
                    journal: *journal,
                    wake_word: wake_word.clone(),
                };
                daemon::watch(&self.registry.config, &options, |command| {
                    self.run(command, "daemon", *dry_run);
                })?;
                Ok(0)
            }
        }
    }
}

fn main() -> ExitCode {
    let app = App {
        cli: Cli::parse(),
        registry: ToolRegistry::new(Config::from_env()),
    };
    match app.main() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("phantom: {e:#}");
            ExitCode::from(EXIT_ACTION_FAILED)
        }
    }
}
