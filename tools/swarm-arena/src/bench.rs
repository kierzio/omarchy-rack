//! Repeated races over a task suite with aggregated per-agent results.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cli::{EXIT_ABORTED, cancel_on_signals, leaderboard, run_headless, select_agents};
use crate::config::Config;
use crate::race::{self, RaceOptions, RunRecord, RunStatus};
use crate::util::{cancel_pair, fmt_duration};
use crate::worktree::{Repo, git};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchSpec {
    /// Repository to race in, relative to the spec file.
    pub repo: Option<PathBuf>,
    #[serde(default)]
    pub agents: Vec<String>,
    pub verify: Option<String>,
    #[serde(default = "one")]
    pub rounds: u32,
    pub agent_timeout_secs: Option<u64>,
    pub tasks: Vec<BenchTask>,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct BenchTask {
    pub name: String,
    pub prompt: String,
    pub verify: Option<String>,
}

/// Small self-contained tasks needing nothing but a POSIX shell.
pub const BUILTIN_SUITE: &str = r##"
[[tasks]]
name = "fizzbuzz"
prompt = "Create a POSIX shell script fizzbuzz.sh that takes N as its first argument and prints FizzBuzz from 1 to N, one item per line."
verify = '''test "$(sh fizzbuzz.sh 15 | tr '\n' ' ')" = "1 2 Fizz 4 Buzz Fizz 7 8 Fizz Buzz 11 Fizz 13 14 FizzBuzz "'''

[[tasks]]
name = "palindrome"
prompt = "Create a POSIX shell script palindrome.sh that exits 0 if its first argument is a palindrome, ignoring case and non-alphanumeric characters, and exits 1 otherwise."
verify = '''sh palindrome.sh "A man, a plan, a canal: Panama" && ! sh palindrome.sh "swarm arena"'''

[[tasks]]
name = "csv-sum"
prompt = "Create a POSIX shell script sum.sh that takes a CSV file path, skips the header row and prints the integer sum of the second column."
verify = '''printf 'k,v\na,2\nb,40\n' > .in.csv && test "$(sh sum.sh .in.csv)" = 42'''
"##;

#[derive(Debug, Default, Serialize, Clone)]
pub struct AgentTotals {
    pub agent: String,
    pub races: u32,
    pub passes: u32,
    pub wins: u32,
    pub score: f64,
    pub duration_secs: f64,
    pub lines_changed: u64,
    pub tokens: u64,
    pub cost_usd: f64,
}

#[derive(Debug, Serialize)]
pub struct BenchReport {
    pub totals: Vec<AgentTotals>,
    pub runs: Vec<BenchRun>,
}

#[derive(Debug, Serialize)]
pub struct BenchRun {
    pub task: String,
    pub round: u32,
    pub record: RunRecord,
}

/// Fold one race into the running totals. A pass means an eligible result.
pub fn accumulate(totals: &mut Vec<AgentTotals>, record: &RunRecord) {
    let winner = record.winner().map(|a| a.name.as_str());
    for a in &record.agents {
        let index = totals
            .iter()
            .position(|t| t.agent == a.name)
            .unwrap_or_else(|| {
                totals.push(AgentTotals {
                    agent: a.name.clone(),
                    ..Default::default()
                });
                totals.len() - 1
            });
        let t = &mut totals[index];
        t.races += 1;
        t.passes += u32::from(a.eligible);
        t.wins += u32::from(winner == Some(a.name.as_str()));
        t.score += a.score;
        t.duration_secs += a.duration_secs;
        t.lines_changed += a.diff.lines_changed();
        t.tokens += a.stats.input_tokens + a.stats.output_tokens;
        t.cost_usd += a.stats.cost_usd.unwrap_or(0.0);
    }
}

pub fn format_totals(totals: &[AgentTotals]) -> String {
    let mut sorted = totals.to_vec();
    sorted.sort_by(|a, b| b.wins.cmp(&a.wins).then(b.score.total_cmp(&a.score)));
    let mut out = format!(
        "{:<20} {:>5} {:>6} {:>5} {:>9} {:>9} {:>9} {:>10} {:>9}\n",
        "AGENT", "RACES", "PASS", "WINS", "AVG SCORE", "AVG TIME", "AVG DIFF", "TOKENS", "COST"
    );
    for t in sorted {
        let n = f64::from(t.races.max(1));
        out.push_str(&format!(
            "{:<20} {:>5} {:>5.0}% {:>5} {:>9.1} {:>9} {:>9.1} {:>10} {:>9}\n",
            t.agent,
            t.races,
            100.0 * f64::from(t.passes) / n,
            t.wins,
            t.score / n,
            fmt_duration(t.duration_secs / n),
            t.lines_changed as f64 / n,
            t.tokens,
            format!("${:.4}", t.cost_usd),
        ));
    }
    out
}

/// Throwaway repository for the built-in suite.
struct Fixture(PathBuf);

impl Fixture {
    async fn create() -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("swarm-arena-bench-{}", std::process::id()));
        std::fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let fixture = Self(dir);
        let dir = &fixture.0;
        std::fs::write(dir.join("README.md"), "# swarm-arena benchmark fixture\n")?;
        git(dir, &["init", "--quiet"]).await?;
        git(dir, &["add", "README.md"]).await?;
        git(
            dir,
            &[
                "-c",
                "user.name=swarm-arena",
                "-c",
                "user.email=swarm-arena@localhost",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                "fixture",
            ],
        )
        .await?;
        Ok(fixture)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub async fn run(
    spec_path: Option<&Path>,
    config: Option<&Path>,
    agents: Vec<String>,
) -> Result<u8> {
    let text = match spec_path {
        Some(p) => {
            std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?
        }
        None => BUILTIN_SUITE.to_string(),
    };
    let spec: BenchSpec = toml::from_str(&text).context("parsing benchmark spec")?;
    if spec.tasks.is_empty() || spec.rounds == 0 {
        bail!("the benchmark needs at least one task and one round");
    }

    let spec_dir = spec_path
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut _fixture = None;
    let repo_path = match (&spec.repo, spec_path) {
        (Some(repo), _) => spec_dir.join(repo),
        (None, Some(_)) => spec_dir.to_path_buf(),
        (None, None) => {
            let fixture = Fixture::create().await?;
            let path = fixture.0.clone();
            _fixture = Some(fixture);
            path
        }
    };
    let repo = Repo::open(&repo_path).await?;
    // The built-in suite still honours an arena.toml where the command was run.
    let config_dir = if spec_path.is_some() {
        repo.root.clone()
    } else {
        PathBuf::from(".")
    };
    let cfg = Config::load(config, &config_dir)?;
    let tokens = select_agents(
        if agents.is_empty() {
            spec.agents.clone()
        } else {
            agents
        },
        &cfg.default_agents,
    );
    let specs = cfg.resolve_all(&tokens)?;

    let (handle, cancel) = cancel_pair();
    let signals = cancel_on_signals(handle)?;
    let mut report = BenchReport {
        totals: Vec::new(),
        runs: Vec::new(),
    };
    'rounds: for round in 1..=spec.rounds {
        for task in &spec.tasks {
            eprintln!("== {} (round {round}/{})", task.name, spec.rounds);
            let mut options = RaceOptions::from_config(
                &cfg,
                repo.root.clone(),
                task.prompt.clone(),
                specs.clone(),
                task.verify.clone().or_else(|| spec.verify.clone()),
            );
            if let Some(secs) = spec.agent_timeout_secs {
                options.agent_timeout = Duration::from_secs(secs);
            }
            let prepared = race::prepare(options).await?;
            let record = run_headless(prepared, cancel.clone(), false).await?;
            race::cleanup_run(&repo, &record, true).await?;
            if record.status == RunStatus::Aborted {
                break 'rounds;
            }
            eprintln!("{}", leaderboard(&record));
            accumulate(&mut report.totals, &record);
            report.runs.push(BenchRun {
                task: task.name.clone(),
                round,
                record,
            });
        }
    }
    signals.abort();

    println!("{}", format_totals(&report.totals));
    let dir = race::cache_root(cfg.worktree_root.as_deref())?.join("bench");
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(format!(
        "{}-{}.json",
        chrono::Local::now().format("%Y%m%d-%H%M%S"),
        std::process::id()
    ));
    std::fs::write(&file, serde_json::to_vec_pretty(&report)?)?;
    println!("report: {}", file.display());
    Ok(if cancel.is_cancelled() {
        EXIT_ABORTED
    } else {
        0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_suite_parses() {
        let spec: BenchSpec = toml::from_str(BUILTIN_SUITE).unwrap();
        assert_eq!((spec.tasks.len(), spec.rounds), (3, 1));
        assert!(spec.tasks.iter().all(|t| t.verify.is_some()));
    }
}
