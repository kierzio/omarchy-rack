//! Race orchestration, persisted run records, picking winners and cleanup.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinSet;

use crate::agents::{AgentJob, AgentStats, Event, LogKind, Phase, Sink, run_agent};
use crate::config::{AgentSpec, Config};
use crate::judge::{self, Candidate, VerifyResult};
use crate::util::Cancel;
use crate::worktree::{BRANCH_PREFIX, DiffSummary, Repo};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatus {
    Running,
    Finished,
    Aborted,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AgentRecord {
    pub name: String,
    pub label: String,
    pub branch: String,
    pub worktree: PathBuf,
    pub phase: Phase,
    pub completed: bool,
    pub error: Option<String>,
    pub summary: Option<String>,
    pub stats: AgentStats,
    /// Agent wall-clock time, excluding verification.
    pub duration_secs: f64,
    pub diff: DiffSummary,
    pub commit: Option<String>,
    pub verify: Option<VerifyResult>,
    pub score: f64,
    pub rank: Option<usize>,
    pub eligible: bool,
}

impl AgentRecord {
    pub fn candidate(&self) -> Candidate<'_> {
        Candidate {
            completed: self.completed,
            duration_secs: self.duration_secs,
            lines_changed: self.diff.lines_changed(),
            has_changes: self.commit.is_some(),
            verify: self.verify.as_ref(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: String,
    pub created_at: String,
    pub task: String,
    pub verify: Option<String>,
    pub repo: PathBuf,
    pub base_branch: Option<String>,
    pub base_commit: String,
    pub status: RunStatus,
    pub pid: u32,
    pub agents: Vec<AgentRecord>,
    /// Name of the agent whose work was picked.
    pub merged: Option<String>,
}

impl RunRecord {
    pub fn agent(&self, name: &str) -> Result<&AgentRecord> {
        self.agents
            .iter()
            .find(|a| a.name == name)
            .with_context(|| {
                let names: Vec<_> = self.agents.iter().map(|a| a.name.as_str()).collect();
                format!(
                    "run {} has no agent `{name}` (agents: {})",
                    self.id,
                    names.join(", ")
                )
            })
    }

    pub fn winner(&self) -> Option<&AgentRecord> {
        self.agents.iter().find(|a| a.rank == Some(1) && a.eligible)
    }

    /// Whether the process that owns this run is still working on it.
    pub fn is_live(&self) -> bool {
        self.status == RunStatus::Running && Path::new(&format!("/proc/{}", self.pid)).exists()
    }

    /// Score every agent and assign ranks.
    pub fn rank(&mut self) {
        let candidates: Vec<_> = self.agents.iter().map(AgentRecord::candidate).collect();
        let scores = judge::score(&candidates);
        let eligible: Vec<_> = candidates.iter().map(Candidate::eligible).collect();
        for ((agent, score), ok) in self.agents.iter_mut().zip(scores).zip(eligible) {
            agent.score = score;
            agent.eligible = ok;
        }
        let mut order: Vec<usize> = (0..self.agents.len()).collect();
        order.sort_by(|&a, &b| {
            let (a, b) = (&self.agents[a], &self.agents[b]);
            b.eligible
                .cmp(&a.eligible)
                .then(b.score.total_cmp(&a.score))
                .then(a.duration_secs.total_cmp(&b.duration_secs))
        });
        for (rank, i) in order.into_iter().enumerate() {
            self.agents[i].rank = Some(rank + 1);
        }
    }
}

/// Run records live under the shared git directory, so they are never committed.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(repo: &Repo) -> Self {
        Self {
            dir: repo.common_dir.join("swarm-arena").join("runs"),
        }
    }

    pub fn run_dir(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }

    pub fn save(&self, record: &RunRecord) -> Result<()> {
        let dir = self.run_dir(&record.id);
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join("run.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(record)?)?;
        std::fs::rename(tmp, dir.join("run.json"))?;
        Ok(())
    }

    fn read(&self, id: &str) -> Result<RunRecord> {
        let path = self.run_dir(id).join("run.json");
        let data = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_slice(&data).with_context(|| format!("parsing {}", path.display()))
    }

    /// Run ids, oldest first.
    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().join("run.json").exists())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        ids.sort();
        ids
    }

    /// Accepts a full id, a unique prefix or `latest`.
    pub fn load(&self, query: &str) -> Result<RunRecord> {
        let ids = self.ids();
        let id = if query == "latest" {
            ids.last().context("there are no runs yet")?
        } else if let Some(exact) = ids.iter().find(|i| *i == query) {
            exact
        } else {
            let matches: Vec<_> = ids.iter().filter(|i| i.starts_with(query)).collect();
            match matches.as_slice() {
                [one] if !query.is_empty() => *one,
                [] => bail!("no run matches `{query}`"),
                _ => bail!("`{query}` is ambiguous ({} runs)", matches.len()),
            }
        };
        self.read(id)
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        let dir = self.run_dir(id);
        if dir.exists() {
            std::fs::remove_dir_all(dir)?;
        }
        Ok(())
    }
}

fn new_run_id() -> String {
    let now = chrono::Local::now();
    let mut hasher = DefaultHasher::new();
    (now.timestamp_nanos_opt(), std::process::id()).hash(&mut hasher);
    format!(
        "{}-{:04x}",
        now.format("%Y%m%d-%H%M%S"),
        hasher.finish() & 0xffff
    )
}

/// `$SWARM_ARENA_HOME`, else the configured directory, else the user cache.
pub fn cache_root(configured: Option<&Path>) -> Result<PathBuf> {
    let root = if let Some(p) = std::env::var_os("SWARM_ARENA_HOME") {
        PathBuf::from(p)
    } else if let Some(p) = configured {
        p.to_path_buf()
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .context("neither HOME nor XDG_CACHE_HOME is set")?
            .join("swarm-arena")
    };
    Ok(std::path::absolute(root)?)
}

/// Worktrees are kept outside the repository so that build tools and agents do
/// not see the parent project.
fn worktree_base(repo: &Repo, configured: Option<&Path>) -> Result<PathBuf> {
    let configured = configured.map(|p| repo.root.join(p));
    let mut hasher = DefaultHasher::new();
    repo.common_dir.hash(&mut hasher);
    let name = repo
        .root
        .file_name()
        .map_or_else(|| "repo".into(), |n| n.to_string_lossy().into_owned());
    Ok(cache_root(configured.as_deref())?
        .join("worktrees")
        .join(format!("{name}-{:08x}", hasher.finish() as u32)))
}

#[derive(Debug, Clone)]
pub struct RaceOptions {
    pub repo: PathBuf,
    pub task: String,
    pub agents: Vec<AgentSpec>,
    pub verify: Option<String>,
    pub agent_timeout: Duration,
    pub verify_timeout: Duration,
    pub worktree_root: Option<PathBuf>,
}

impl RaceOptions {
    pub fn from_config(
        config: &Config,
        repo: PathBuf,
        task: String,
        agents: Vec<AgentSpec>,
        verify: Option<String>,
    ) -> Self {
        Self {
            repo,
            task,
            agents,
            verify: verify
                .or_else(|| config.verify.clone())
                .filter(|v| !v.trim().is_empty()),
            agent_timeout: Duration::from_secs(config.agent_timeout_secs.unwrap_or(900)),
            verify_timeout: Duration::from_secs(config.verify_timeout_secs.unwrap_or(600)),
            worktree_root: config.worktree_root.clone(),
        }
    }
}

/// A race whose worktrees exist but whose agents have not started.
pub struct Prepared {
    pub repo: Repo,
    pub record: RunRecord,
    /// Non-fatal things the user should know before the lights go out.
    pub warnings: Vec<String>,
    options: RaceOptions,
}

pub async fn prepare(options: RaceOptions) -> Result<Prepared> {
    if options.task.trim().is_empty() {
        bail!("the task is empty");
    }
    let repo = Repo::open(&options.repo).await?;
    let base_commit = repo.head_commit().await?;
    let mut warnings = Vec::new();
    if !repo.status_porcelain(true).await?.is_empty() {
        warnings.push(
            "working tree has uncommitted changes; agents start from HEAD and will not see them"
                .to_string(),
        );
    }
    let id = new_run_id();
    let base = worktree_base(&repo, options.worktree_root.as_deref())?.join(&id);
    let mut record = RunRecord {
        id: id.clone(),
        created_at: chrono::Local::now().to_rfc3339(),
        task: options.task.clone(),
        verify: options.verify.clone(),
        repo: repo.root.clone(),
        base_branch: repo.current_branch().await,
        base_commit: base_commit.clone(),
        status: RunStatus::Running,
        pid: std::process::id(),
        agents: Vec::new(),
        merged: None,
    };
    for spec in &options.agents {
        let agent = AgentRecord {
            name: spec.name.clone(),
            label: spec.kind.label(),
            branch: format!("{BRANCH_PREFIX}{id}/{}", spec.name),
            worktree: base.join(&spec.name),
            ..Default::default()
        };
        let added = repo
            .add_worktree(&agent.worktree, &agent.branch, &base_commit)
            .await;
        record.agents.push(agent);
        if let Err(e) = added {
            cleanup_run(&repo, &record, true).await?;
            return Err(e);
        }
    }
    Store::new(&repo).save(&record)?;
    Ok(Prepared {
        repo,
        record,
        warnings,
        options,
    })
}

struct Lane {
    spec: AgentSpec,
    record: AgentRecord,
    repo: Repo,
    task: String,
    base_commit: String,
    verify: Option<String>,
    agent_timeout: Duration,
    verify_timeout: Duration,
    run_dir: PathBuf,
    cancel: Cancel,
    sink: Sink,
}

impl Lane {
    /// Agent, snapshot, then verification.
    async fn run(mut self) -> AgentRecord {
        self.sink.phase(Phase::Running);
        let start = Instant::now();
        let outcome = run_agent(AgentJob {
            spec: self.spec.clone(),
            prompt: self.task.clone(),
            workdir: self.record.worktree.clone(),
            git_dir: self.repo.common_dir.clone(),
            timeout: self.agent_timeout,
            cancel: self.cancel.clone(),
            sink: self.sink.clone(),
        })
        .await;
        self.record.duration_secs = start.elapsed().as_secs_f64();
        self.record.completed = outcome.completed;
        self.record.error = outcome.error;
        self.record.summary = outcome.summary;
        self.record.stats = self.sink.stats();

        if self.cancel.is_cancelled() {
            return self.finish(Phase::Cancelled);
        }

        // Snapshot before verifying so build artefacts never enter the diff.
        let message = format!("swarm-arena: {} run", self.record.name);
        match self
            .repo
            .snapshot(
                &self.record.worktree,
                &self.record.branch,
                &self.base_commit,
                &message,
            )
            .await
        {
            Ok(snapshot) => {
                let patch = self.run_dir.join(format!("{}.patch", self.record.name));
                if let Err(e) = std::fs::write(&patch, &snapshot.patch) {
                    self.sink
                        .log(LogKind::Error, &format!("could not save patch: {e}"));
                }
                self.sink.log(
                    LogKind::Info,
                    &format!(
                        "diff: {} files, +{} -{}",
                        snapshot.diff.files.len(),
                        snapshot.diff.insertions,
                        snapshot.diff.deletions
                    ),
                );
                self.record.commit = snapshot.commit;
                self.record.diff = snapshot.diff;
            }
            Err(e) => {
                let text = format!("could not capture changes: {e:#}");
                self.sink.log(LogKind::Error, &text);
                self.record.completed = false;
                self.record.error = Some(text);
                return self.finish(Phase::Failed);
            }
        }

        if let Some(command) = &self.verify {
            self.sink.phase(Phase::Verifying);
            let result = judge::verify(
                command,
                &self.record.worktree,
                &self.record.name,
                self.verify_timeout,
                self.cancel.clone(),
                &self.sink,
            )
            .await;
            self.record.verify = Some(result);
        }
        let phase = if self.cancel.is_cancelled() {
            Phase::Cancelled
        } else if self.record.completed {
            Phase::Done
        } else {
            Phase::Failed
        };
        self.finish(phase)
    }

    fn finish(mut self, phase: Phase) -> AgentRecord {
        self.record.phase = phase;
        self.sink.finished(self.record.clone());
        self.record
    }
}

impl Prepared {
    pub fn run_dir(&self) -> PathBuf {
        Store::new(&self.repo).run_dir(&self.record.id)
    }

    /// Run every agent concurrently, then judge. On cancellation the record is
    /// marked aborted and the caller decides what to clean.
    pub async fn execute(
        self,
        events: Option<UnboundedSender<Event>>,
        cancel: Cancel,
    ) -> Result<RunRecord> {
        let run_dir = self.run_dir();
        let Self {
            repo,
            mut record,
            options,
            ..
        } = self;
        let store = Store::new(&repo);
        let before = repo.status_porcelain(true).await?;

        let mut set = JoinSet::new();
        for (index, (spec, agent)) in options.agents.iter().zip(&record.agents).enumerate() {
            let log = run_dir.join(format!("{}.log", agent.name));
            let lane = Lane {
                spec: spec.clone(),
                record: agent.clone(),
                repo: repo.clone(),
                task: options.task.clone(),
                base_commit: record.base_commit.clone(),
                verify: options.verify.clone(),
                agent_timeout: options.agent_timeout,
                verify_timeout: options.verify_timeout,
                run_dir: run_dir.clone(),
                cancel: cancel.clone(),
                sink: Sink::new(index, events.clone(), Some(&log)),
            };
            set.spawn(async move { (index, lane.run().await) });
        }
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((index, agent)) => record.agents[index] = agent,
                Err(e) => eprintln!("swarm-arena: an agent task crashed: {e}"),
            }
            store.save(&record)?;
        }
        for agent in &mut record.agents {
            if !agent.phase.is_final() {
                agent.phase = Phase::Failed;
                agent.error = Some("agent task crashed".into());
            }
        }
        record.rank();
        record.status = if cancel.is_cancelled() {
            RunStatus::Aborted
        } else {
            RunStatus::Finished
        };
        store.save(&record)?;

        if repo.status_porcelain(true).await? != before {
            eprintln!(
                "swarm-arena: warning: {} changed during the race; an agent may have written \
                 outside its worktree. Check `git status`.",
                repo.root.display()
            );
        }
        Ok(record)
    }
}

/// Remove a run's worktrees, and optionally its branches.
pub async fn cleanup_run(repo: &Repo, record: &RunRecord, delete_branches: bool) -> Result<()> {
    for agent in &record.agents {
        repo.remove_worktree(&agent.worktree).await?;
        if delete_branches {
            repo.delete_branch(&agent.branch).await?;
        }
    }
    // Drop the now-empty per-run and per-repository directories.
    if let Some(run) = record.agents.first().and_then(|a| a.worktree.parent()) {
        let _ = std::fs::remove_dir(run);
        if let Some(parent) = run.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
    Ok(())
}

/// Throw a run away: mark it aborted and remove its worktrees and branches.
pub async fn discard(repo: &Repo, mut record: RunRecord) -> Result<()> {
    record.status = RunStatus::Aborted;
    Store::new(repo).save(&record)?;
    cleanup_run(repo, &record, true).await
}

/// Remove every worktree and the losing branches; the winner's branch stays.
pub async fn auto_clean(repo: &Repo, record: &RunRecord) -> Result<()> {
    cleanup_run(repo, record, false).await?;
    let winner = record.winner().map(|a| a.name.clone());
    for agent in &record.agents {
        if Some(&agent.name) != winner.as_ref() {
            repo.delete_branch(&agent.branch).await?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PickOptions {
    /// Stage the changes instead of creating a merge commit.
    pub apply: bool,
    /// Allow a failed agent or a different target branch.
    pub force: bool,
    /// Leave worktrees and branches in place afterwards.
    pub keep: bool,
}

/// Why `agent` should not be merged without `--force`, if there is a reason.
pub fn pick_blocker(agent: &AgentRecord) -> Option<String> {
    match &agent.verify {
        Some(v) if !v.passed => Some(format!("{} failed verification", agent.name)),
        None if !agent.completed => Some(format!("{} did not finish", agent.name)),
        _ => None,
    }
}

/// Merge (or apply) one agent's work into the user's branch.
pub async fn pick(repo: &Repo, run: &str, agent: &str, options: PickOptions) -> Result<String> {
    let store = Store::new(repo);
    let mut record = store.load(run)?;
    if record.is_live() && record.pid != std::process::id() {
        bail!("run {} is still in progress", record.id);
    }
    if let Some(done) = &record.merged {
        bail!("run {} was already merged ({done})", record.id);
    }
    if record.status == RunStatus::Aborted && !options.force {
        bail!(
            "run {} was aborted; pass --force to merge from it anyway",
            record.id
        );
    }
    let chosen = record.agent(agent)?;
    let commit = chosen
        .commit
        .clone()
        .with_context(|| format!("{agent} produced no changes"))?;
    if !options.force {
        if let Some(reason) = pick_blocker(chosen) {
            bail!("{reason}; pass --force to merge it anyway");
        }
        let current = repo.current_branch().await;
        if record.base_branch.is_some() && current != record.base_branch {
            bail!(
                "the race started on `{}` but `{}` is checked out; switch back or pass --force",
                record.base_branch.as_deref().unwrap_or_default(),
                current.as_deref().unwrap_or("a detached HEAD")
            );
        }
    }

    let message = if options.apply {
        repo.apply(&record.base_commit, &commit).await?;
        format!("applied {agent}'s changes to the index (uncommitted)")
    } else {
        let title = crate::util::truncate(record.task.lines().next().unwrap_or("task"), 60);
        let text = format!(
            "Merge {agent} from swarm-arena run {}\n\n{title}",
            record.id
        );
        let head = repo.merge(&commit, &text).await?;
        format!(
            "merged {agent} as {}",
            head.get(..10).unwrap_or(head.as_str())
        )
    };
    record.merged = Some(agent.to_string());
    store.save(&record)?;
    if !options.keep {
        cleanup_run(repo, &record, true).await?;
    }
    Ok(message)
}

#[derive(Debug, Default)]
pub struct CleanReport {
    pub runs: usize,
    pub worktrees: usize,
    pub branches: usize,
    pub skipped_live: Vec<String>,
}

/// Delete all arena worktrees, branches and records of `repo`. Runs owned by a
/// live process are left alone unless `force` is set.
pub async fn clean(repo: &Repo, force: bool) -> Result<CleanReport> {
    let store = Store::new(repo);
    let mut report = CleanReport::default();
    for id in store.ids() {
        if !force && store.load(&id).is_ok_and(|r| r.is_live()) {
            report.skipped_live.push(id);
        }
    }
    let protected = |branch: &str| {
        report
            .skipped_live
            .iter()
            .any(|id| branch.starts_with(&format!("{BRANCH_PREFIX}{id}/")))
    };
    for (path, branch) in repo.arena_worktrees().await? {
        if !protected(&branch) {
            repo.remove_worktree(&path).await?;
            if let Some(run) = path.parent() {
                let _ = std::fs::remove_dir(run);
                if let Some(parent) = run.parent() {
                    let _ = std::fs::remove_dir(parent);
                }
            }
            report.worktrees += 1;
        }
    }
    for branch in repo.arena_branches().await? {
        if !protected(&branch) {
            repo.delete_branch(&branch).await?;
            report.branches += 1;
        }
    }
    for id in store.ids() {
        if !report.skipped_live.contains(&id) {
            store.remove(&id)?;
            report.runs += 1;
        }
    }
    Ok(report)
}
