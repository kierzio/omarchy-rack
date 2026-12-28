//! Shared fixtures: an isolated git repository and arena home.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub struct Arena {
    _tmp: tempfile::TempDir,
    pub repo: PathBuf,
    pub home: PathBuf,
    /// Scratch space outside the repository.
    pub scratch: PathBuf,
}

fn isolate(cmd: &mut Command) {
    // Ignore the developer's git config (signing, hooks, identity).
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null");
}

impl Arena {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let (repo, home, scratch) = (base.join("repo"), base.join("home"), base.join("scratch"));
        for dir in [&repo, &home, &scratch] {
            std::fs::create_dir(dir).unwrap();
        }
        let arena = Self {
            _tmp: tmp,
            repo,
            home,
            scratch,
        };
        arena.git(&["init", "--quiet", "--initial-branch=main"]);
        arena.git(&["config", "user.name", "Arena Test"]);
        arena.git(&["config", "user.email", "test@example.invalid"]);
        arena
    }

    pub fn write(&self, path: &str, content: &str) {
        std::fs::write(self.repo.join(path), content).unwrap();
    }

    pub fn commit_all(&self, message: &str) {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "-m", message]);
    }

    pub fn git(&self, args: &[&str]) -> String {
        git_in(&self.repo, args)
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_swarm-arena"));
        cmd.args(args)
            .current_dir(&self.repo)
            .env("SWARM_ARENA_HOME", &self.home)
            .env_remove("SWARM_ARENA_CONFIG");
        isolate(&mut cmd);
        cmd
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// The record of the only run.
    pub fn record(&self) -> serde_json::Value {
        let runs = self.repo.join(".git/swarm-arena/runs");
        let entries: Vec<_> = std::fs::read_dir(runs).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1, "expected exactly one run");
        serde_json::from_slice(&std::fs::read(entries[0].path().join("run.json")).unwrap()).unwrap()
    }

    pub fn assert_no_arena_leftovers(&self) {
        assert_eq!(self.git(&["worktree", "list"]).lines().count(), 1);
        assert_eq!(self.git(&["branch", "--list", "arena/*"]), "");
        let worktrees = self.home.join("worktrees");
        let left = std::fs::read_dir(worktrees).map_or(0, |d| d.count());
        assert_eq!(left, 0, "worktree directories were left behind");
    }
}

pub fn git_in(dir: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    isolate(&mut cmd);
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

pub fn text(output: &Output) -> String {
    format!(
        "status: {}\n--- stdout\n{}\n--- stderr\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

pub fn agent<'a>(record: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    record["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == name)
        .unwrap_or_else(|| panic!("no agent {name} in {record}"))
}
