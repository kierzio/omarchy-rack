//! Command line definition and subcommand implementations.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::signal::unix::{SignalKind, signal};

use crate::agents::{Event, LogKind};
use crate::config::{CONFIG_FILE, Config, SAMPLE_CONFIG};
use crate::race::{self, PickOptions, Prepared, RaceOptions, RunRecord, RunStatus, Store};
use crate::tui;
use crate::util::{CancelHandle, cancel_pair, fmt_duration, sanitize, truncate};
use crate::worktree::Repo;

/// No eligible winner.
pub const EXIT_NO_WINNER: u8 = 2;
/// The race was interrupted.
pub const EXIT_ABORTED: u8 = 130;

#[derive(Debug, Parser)]
#[command(
    name = "swarm-arena",
    version,
    about = "Race AI coding agents in parallel git worktrees and merge the winner"
)]
pub struct Cli {
    /// Configuration file [default: <repo>/arena.toml]
    #[arg(long, global = true, env = "SWARM_ARENA_CONFIG")]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run several agents on one task and judge the results
    Race {
        /// What the agents should do
        #[arg(long)]
        task: String,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Comma separated, e.g. claude,qwen4,ollama:llama3.2 [default: claude,qwen4]
        #[arg(long, value_delimiter = ',')]
        agents: Vec<String>,
        /// Shell command that must pass, run inside each worktree
        #[arg(long)]
        verify: Option<String>,
        /// Plain log output instead of the pit wall
        #[arg(long)]
        no_tui: bool,
        /// Remove worktrees and losing branches when the race ends
        #[arg(long)]
        auto_clean: bool,
        /// Per-agent time limit in seconds
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Run a task suite repeatedly and compare agents
    Bench {
        /// Benchmark TOML file; omit to run the built-in shell suite
        #[arg(long)]
        spec: Option<PathBuf>,
        /// Override the agents listed in the spec
        #[arg(long, value_delimiter = ',')]
        agents: Vec<String>,
    },
    /// Merge one agent's work from a finished run into your branch
    Pick {
        /// Run id, unique prefix, or `latest`
        run_id: String,
        agent: String,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Stage the changes without committing
        #[arg(long)]
        apply: bool,
        /// Merge even if verification failed or another branch is checked out
        #[arg(long)]
        force: bool,
        /// Keep the run's worktrees and branches afterwards
        #[arg(long)]
        keep: bool,
    },
    /// List runs and leftover worktrees
    Status {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },
    /// Remove all arena worktrees, branches and run records
    Clean {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Also remove runs that are still in progress
        #[arg(long)]
        force: bool,
    },
    /// Write a sample arena.toml
    InitConfig {
        #[arg(default_value = CONFIG_FILE)]
        path: PathBuf,
        /// Overwrite an existing file
        #[arg(long)]
        force: bool,
    },
}

/// Run the parsed command and return the process exit code.
pub async fn run(cli: Cli) -> Result<u8> {
    let config = cli.config.as_deref();
    match cli.command {
        Command::Race {
            task,
            repo,
            agents,
            verify,
            no_tui,
            auto_clean,
            timeout,
        } => {
            let repo = Repo::open(&repo).await?;
            let cfg = Config::load(config, &repo.root)?;
            let tokens = select_agents(agents, &cfg.default_agents);
            let specs = cfg.resolve_all(&tokens)?;
            for token in &tokens {
                if cfg.agents.contains_key(token) {
                    eprintln!("using agent `{token}` as defined in {CONFIG_FILE}");
                }
            }
            let mut options = RaceOptions::from_config(&cfg, repo.root, task, specs, verify);
            if let Some(secs) = timeout {
                options.agent_timeout = Duration::from_secs(secs);
            }
            race_command(options, no_tui, auto_clean).await
        }
        Command::Bench { spec, agents } => crate::bench::run(spec.as_deref(), config, agents).await,
        Command::Pick {
            run_id,
            agent,
            repo,
            apply,
            force,
            keep,
        } => {
            let repo = Repo::open(&repo).await?;
            let options = PickOptions { apply, force, keep };
            println!("{}", race::pick(&repo, &run_id, &agent, options).await?);
            Ok(0)
        }
        Command::Status { repo } => {
            status(&Repo::open(&repo).await?).await?;
            Ok(0)
        }
        Command::Clean { repo, force } => {
            let report = race::clean(&Repo::open(&repo).await?, force).await?;
            println!(
                "removed {} worktrees, {} branches, {} run records",
                report.worktrees, report.branches, report.runs
            );
            for id in report.skipped_live {
                println!("left running race {id} alone (use --force to remove it)");
            }
            Ok(0)
        }
        Command::InitConfig { path, force } => {
            init_config(&path, force)?;
            println!("wrote {}", path.display());
            Ok(0)
        }
    }
}

/// `--agents`, else the configured defaults, else claude against qwen4.
pub fn select_agents(flag: Vec<String>, configured: &[String]) -> Vec<String> {
    if !flag.is_empty() {
        flag
    } else if !configured.is_empty() {
        configured.to_vec()
    } else {
        vec!["claude".into(), "qwen4".into()]
    }
}

fn init_config(path: &Path, force: bool) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    if force {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    let mut file = options.open(path).with_context(|| {
        format!(
            "cannot create {} (use --force to overwrite)",
            path.display()
        )
    })?;
    file.write_all(SAMPLE_CONFIG.as_bytes())?;
    Ok(())
}

/// Cancel on Ctrl-C, SIGTERM or a closed terminal.
pub fn cancel_on_signals(handle: CancelHandle) -> Result<tokio::task::JoinHandle<()>> {
    let mut int = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    Ok(tokio::spawn(async move {
        tokio::select! {
            _ = int.recv() => {}
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
        handle.cancel();
    }))
}

/// Drive a prepared race without the TUI, streaming agent logs to stderr.
pub async fn run_headless(
    prepared: Prepared,
    cancel: crate::util::Cancel,
    stream_logs: bool,
) -> Result<RunRecord> {
    let names: Vec<String> = prepared
        .record
        .agents
        .iter()
        .map(|a| a.name.clone())
        .collect();
    let width = names.iter().map(String::len).max().unwrap_or(0);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let printer = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            match event {
                Event::Log { agent, kind, line } if stream_logs && kind != LogKind::Think => {
                    eprintln!("[{:width$}] {}", names[agent], truncate(&line, 200));
                }
                Event::Finished { agent, record } => {
                    eprintln!(
                        "[{:width$}] {} in {}",
                        names[agent],
                        record.phase.label(),
                        fmt_duration(record.duration_secs)
                    );
                }
                _ => {}
            }
        }
    });
    let record = prepared.execute(Some(tx), cancel).await;
    let _ = printer.await;
    record
}

async fn race_command(options: RaceOptions, no_tui: bool, auto_clean: bool) -> Result<u8> {
    let prepared = race::prepare(options).await?;
    for warning in &prepared.warnings {
        eprintln!("warning: {warning}");
    }
    let repo = prepared.repo.clone();
    let run_dir = prepared.run_dir();
    let (handle, cancel) = cancel_pair();

    let interactive = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    let (record, action) = if no_tui || !interactive {
        eprintln!(
            "run {} · {} agents",
            prepared.record.id,
            prepared.record.agents.len()
        );
        let signals = cancel_on_signals(handle)?;
        let record = run_headless(prepared, cancel, true).await?;
        signals.abort();
        let action = if record.status == RunStatus::Aborted {
            tui::Exit::Abort
        } else {
            tui::Exit::Keep
        };
        (record, action)
    } else {
        let untouched = prepared.record.clone();
        match tui::run(prepared, handle, cancel).await {
            Ok(outcome) => outcome,
            Err(e) => {
                race::cleanup_run(&repo, &untouched, true).await?;
                return Err(e.context("the pit wall failed; the race was discarded"));
            }
        }
    };

    println!("{}", leaderboard(&record));
    match action {
        tui::Exit::Abort => {
            race::discard(&repo, record).await?;
            println!(
                "aborted: worktrees and branches removed; patches remain in {}",
                run_dir.display()
            );
            Ok(EXIT_ABORTED)
        }
        tui::Exit::Merge(agent) => {
            let options = PickOptions::default();
            match race::pick(&repo, &record.id, &agent, options).await {
                Ok(message) => {
                    println!("{message}");
                    Ok(0)
                }
                Err(e) => {
                    println!(
                        "worktrees kept; after fixing the problem run: swarm-arena pick {} {agent}",
                        record.id
                    );
                    Err(e)
                }
            }
        }
        tui::Exit::Keep => {
            if auto_clean {
                race::auto_clean(&repo, &record).await?;
            }
            println!("patches and logs: {}", run_dir.display());
            match record.winner() {
                Some(w) => {
                    println!("merge with: swarm-arena pick {} {}", record.id, w.name);
                    Ok(0)
                }
                None => {
                    println!("no agent produced an eligible result");
                    Ok(EXIT_NO_WINNER)
                }
            }
        }
    }
}

/// Fixed-width standings table.
pub fn leaderboard(record: &RunRecord) -> String {
    let mut agents: Vec<_> = record.agents.iter().collect();
    agents.sort_by_key(|a| a.rank.unwrap_or(usize::MAX));
    let width = agents
        .iter()
        .map(|a| a.name.len())
        .max()
        .unwrap_or(5)
        .max(5);
    let mut out = format!(
        "\nRun {}\n{:<3} {:<width$} {:<9} {:<10} {:<8} {:<9} {:<12} {:>5}\n",
        record.id, "POS", "AGENT", "STATE", "VERIFY", "TIME", "TESTS", "DIFF", "SCORE"
    );
    for a in &agents {
        let verify = match &a.verify {
            Some(v) if v.passed => "PASS",
            Some(v) if v.timed_out => "TIMEOUT",
            Some(_) => "FAIL",
            None => "-",
        };
        let tests = a.verify.as_ref().and_then(|v| {
            Some(format!(
                "{}/{}",
                v.tests_passed?,
                v.tests_passed? + v.tests_failed?
            ))
        });
        out.push_str(&format!(
            "{:<3} {:<width$} {:<9} {:<10} {:<8} {:<9} {:<12} {:>5.1}\n",
            a.rank.map_or_else(|| "-".into(), |r| format!("P{r}")),
            a.name,
            a.phase.label(),
            verify,
            fmt_duration(a.duration_secs),
            tests.unwrap_or_else(|| "-".into()),
            format!("+{} -{}", a.diff.insertions, a.diff.deletions),
            a.score,
        ));
    }
    for a in &agents {
        if let Some(error) = &a.error {
            out.push_str(&format!(
                "{}: {}\n",
                a.name,
                truncate(&sanitize(error), 200)
            ));
        }
    }
    out
}

async fn status(repo: &Repo) -> Result<()> {
    let store = Store::new(repo);
    let ids = store.ids();
    if ids.is_empty() {
        println!("no runs recorded");
    }
    for id in ids {
        let record = match store.load(&id) {
            Ok(r) => r,
            Err(e) => {
                println!("{id}: unreadable ({e:#})");
                continue;
            }
        };
        let state = match (record.status, &record.merged) {
            (_, Some(agent)) => format!("merged {agent}"),
            (RunStatus::Running, _) if record.is_live() => "running".into(),
            (RunStatus::Running, _) => "interrupted".into(),
            (RunStatus::Finished, _) => "finished".into(),
            (RunStatus::Aborted, _) => "aborted".into(),
        };
        println!(
            "{}  [{state}]  {}",
            record.id,
            truncate(&sanitize(record.task.lines().next().unwrap_or("")), 60)
        );
        for a in &record.agents {
            println!(
                "    {:<14} {:<13} score {:>5.1}  +{} -{}{}",
                a.name,
                a.phase.label(),
                a.score,
                a.diff.insertions,
                a.diff.deletions,
                if a.worktree.exists() {
                    format!("  {}", a.worktree.display())
                } else {
                    String::new()
                }
            );
        }
    }
    let worktrees = repo.arena_worktrees().await?;
    let branches = repo.arena_branches().await?;
    println!(
        "{} arena worktrees, {} arena branches",
        worktrees.len(),
        branches.len()
    );
    Ok(())
}
