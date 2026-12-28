//! Git worktree orchestration: create, snapshot, diff, merge and destroy.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::util::scrub_env;

/// Overrides for every git call. Stable diff output whatever the user's config,
/// and nothing an agent left in its worktree may make our git run a program:
/// no fsmonitor, and no recursing into nested repositories.
const SAFE_CONFIG: &[&str] = &[
    "core.quotepath=false",
    "core.fsmonitor=false",
    "diff.noprefix=false",
    "diff.mnemonicPrefix=false",
    "diff.ignoreSubmodules=all",
];

/// All branches created by the arena live under this prefix.
pub const BRANCH_PREFIX: &str = "arena/";

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct FileStat {
    pub path: String,
    /// `None` for binary files.
    pub added: Option<u64>,
    pub removed: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiffSummary {
    pub files: Vec<FileStat>,
    /// `git status --short` as the agent left the worktree.
    pub status: String,
    pub insertions: u64,
    pub deletions: u64,
}

impl DiffSummary {
    pub fn lines_changed(&self) -> u64 {
        self.insertions + self.deletions
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// The committed result of an agent's work.
pub struct Snapshot {
    /// `None` when the agent changed nothing.
    pub commit: Option<String>,
    pub diff: DiffSummary,
    pub patch: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Repo {
    /// Top level of the user's working tree.
    pub root: PathBuf,
    /// Shared `.git` directory, the same for every linked worktree.
    pub common_dir: PathBuf,
}

async fn git_raw(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    for setting in SAFE_CONFIG {
        cmd.args(["-c", setting]);
    }
    cmd.args(args).stdin(Stdio::null());
    scrub_env(&mut cmd);
    cmd.output().await.context("failed to run git")
}

async fn git_bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = git_raw(dir, args).await?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim(),
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    Ok(out.stdout)
}

/// Run git in `dir` and return trimmed stdout.
pub async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_bytes(dir, args).await?)
        .trim_end()
        .to_string())
}

async fn git_ok(dir: &Path, args: &[&str]) -> bool {
    git_raw(dir, args).await.is_ok_and(|o| o.status.success())
}

/// `-c` overrides supplying an identity when the user has not configured one.
async fn identity_args(dir: &Path) -> Vec<&'static str> {
    let mut args = Vec::new();
    if !git_ok(dir, &["config", "user.name"]).await {
        args.extend(["-c", "user.name=swarm-arena"]);
    }
    if !git_ok(dir, &["config", "user.email"]).await {
        args.extend(["-c", "user.email=swarm-arena@localhost"]);
    }
    args
}

impl Repo {
    pub async fn open(path: &Path) -> Result<Self> {
        let root = git(path, &["rev-parse", "--show-toplevel"])
            .await
            .with_context(|| format!("{} is not inside a git working tree", path.display()))?;
        let root = PathBuf::from(root);
        let common = git(&root, &["rev-parse", "--git-common-dir"]).await?;
        let common_dir = root
            .join(common)
            .canonicalize()
            .context("resolving git directory")?;
        Ok(Self { root, common_dir })
    }

    pub async fn head_commit(&self) -> Result<String> {
        git(&self.root, &["rev-parse", "--verify", "HEAD^{commit}"])
            .await
            .context("repository has no commits yet; make an initial commit first")
    }

    /// Current branch name, or `None` when HEAD is detached.
    pub async fn current_branch(&self) -> Option<String> {
        git(&self.root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .await
            .ok()
    }

    pub async fn status_porcelain(&self, include_untracked: bool) -> Result<String> {
        let untracked = if include_untracked {
            "--untracked-files=normal"
        } else {
            "--untracked-files=no"
        };
        git(&self.root, &["status", "--porcelain", untracked]).await
    }

    /// `git worktree add -b <branch> <path> <commit>`
    pub async fn add_worktree(&self, path: &Path, branch: &str, commit: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let path = path.to_str().context("worktree path is not valid UTF-8")?;
        git(
            &self.root,
            &["worktree", "add", "--quiet", "-b", branch, path, commit],
        )
        .await?;
        Ok(())
    }

    /// Stage everything in the worktree, capture the diff against `base` and
    /// record it as a commit on `branch`. Hooks are not run, and commits the
    /// agent made itself (or a branch it switched to) are folded in.
    pub async fn snapshot(
        &self,
        worktree: &Path,
        branch: &str,
        base: &str,
        message: &str,
    ) -> Result<Snapshot> {
        self.check_link(worktree)?;
        let status = git(worktree, &["status", "--short", "--untracked-files=all"]).await?;
        git(worktree, &["add", "--all"]).await?;

        let numstat = git(
            worktree,
            &["diff", "--cached", "--numstat", "--no-renames", base],
        )
        .await?;
        let files = parse_numstat(&numstat);
        let diff = DiffSummary {
            insertions: files.iter().filter_map(|f| f.added).sum(),
            deletions: files.iter().filter_map(|f| f.removed).sum(),
            files,
            status,
        };
        if diff.is_empty() {
            return Ok(Snapshot {
                commit: None,
                diff,
                patch: Vec::new(),
            });
        }
        let patch = git_bytes(
            worktree,
            &[
                "diff",
                "--cached",
                "--binary",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                base,
            ],
        )
        .await?;

        let tree = git(worktree, &["write-tree"]).await?;
        let head = git(worktree, &["rev-parse", "HEAD"]).await?;
        let head_tree = git(worktree, &["rev-parse", "HEAD^{tree}"]).await?;
        // Parent on HEAD to keep the agent's own commits, unless it moved to
        // history unrelated to the base.
        let parent = if git_ok(worktree, &["merge-base", "--is-ancestor", base, &head]).await {
            head.clone()
        } else {
            base.to_string()
        };
        let commit = if tree == head_tree && parent == head {
            head
        } else {
            let mut args = identity_args(worktree).await;
            args.extend(["commit-tree", &tree, "-p", &parent, "-m", message]);
            git(worktree, &args).await?
        };
        let full_ref = format!("refs/heads/{branch}");
        git(worktree, &["update-ref", &full_ref, &commit]).await?;
        git(worktree, &["symbolic-ref", "HEAD", &full_ref]).await?;
        Ok(Snapshot {
            commit: Some(commit),
            diff,
            patch,
        })
    }

    /// Refuse to run git in a worktree whose `.git` pointer was replaced, which
    /// would let an agent choose the configuration our git reads.
    fn check_link(&self, worktree: &Path) -> Result<()> {
        let link = worktree.join(".git");
        let intact = link.symlink_metadata().is_ok_and(|m| m.is_file())
            && std::fs::read_to_string(&link)
                .ok()
                .and_then(|text| {
                    let target = text.strip_prefix("gitdir:")?.trim();
                    worktree.join(target).canonicalize().ok()
                })
                .is_some_and(|dir| dir.starts_with(self.common_dir.join("worktrees")));
        if !intact {
            bail!("the agent altered the worktree's .git file; its changes were not captured");
        }
        Ok(())
    }

    /// Merge `commit` into the checked-out branch with `--no-ff`. A conflicting
    /// merge is aborted, leaving the tree as it was.
    pub async fn merge(&self, commit: &str, message: &str) -> Result<String> {
        self.ensure_clean().await?;
        let mut args = identity_args(&self.root).await;
        args.extend(["merge", "--no-ff", "--no-edit", "-m", message, commit]);
        if let Err(err) = git(&self.root, &args).await {
            if git_ok(&self.root, &["rev-parse", "--verify", "-q", "MERGE_HEAD"]).await {
                git(&self.root, &["merge", "--abort"]).await?;
            }
            return Err(err.context("merge failed; your branch was left unchanged"));
        }
        git(&self.root, &["rev-parse", "HEAD"]).await
    }

    /// Apply the changes between `base` and `commit` to the index and working
    /// tree without committing.
    pub async fn apply(&self, base: &str, commit: &str) -> Result<()> {
        self.ensure_clean().await?;
        let range = format!("{base}..{commit}");
        let patch = git_bytes(
            &self.root,
            &["diff", "--binary", "--no-ext-diff", "--no-textconv", &range],
        )
        .await?;
        let file = self
            .common_dir
            .join(format!("swarm-arena-apply-{}.patch", std::process::id()));
        std::fs::write(&file, patch)?;
        let path = file.to_string_lossy().into_owned();
        let result = async {
            git(&self.root, &["apply", "--check", "--index", &path]).await?;
            git(&self.root, &["apply", "--index", &path]).await
        }
        .await;
        let _ = std::fs::remove_file(&file);
        result.context("patch does not apply; nothing was changed")?;
        Ok(())
    }

    async fn ensure_clean(&self) -> Result<()> {
        let dirty = self.status_porcelain(false).await?;
        if !dirty.is_empty() {
            bail!("working tree has uncommitted changes; commit or stash them first:\n{dirty}");
        }
        Ok(())
    }

    /// Remove a linked worktree and its directory, tolerating partial state.
    pub async fn remove_worktree(&self, path: &Path) -> Result<()> {
        let text = path.to_string_lossy().into_owned();
        let _ = git_raw(&self.root, &["worktree", "remove", "--force", &text]).await?;
        if path.exists() {
            std::fs::remove_dir_all(path)
                .with_context(|| format!("removing {}", path.display()))?;
        }
        git(&self.root, &["worktree", "prune"]).await?;
        Ok(())
    }

    /// Delete an arena branch. Refuses to touch anything outside the prefix.
    pub async fn delete_branch(&self, branch: &str) -> Result<()> {
        if !branch.starts_with(BRANCH_PREFIX) {
            bail!("refusing to delete non-arena branch `{branch}`");
        }
        let full = format!("refs/heads/{branch}");
        if git_ok(&self.root, &["show-ref", "--verify", "--quiet", &full]).await {
            git(&self.root, &["branch", "-D", "--quiet", branch]).await?;
        }
        Ok(())
    }

    pub async fn arena_branches(&self) -> Result<Vec<String>> {
        let out = git(
            &self.root,
            &[
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/heads/arena/",
            ],
        )
        .await?;
        Ok(out.lines().map(str::to_string).collect())
    }

    /// Linked worktrees currently checked out on an arena branch.
    pub async fn arena_worktrees(&self) -> Result<Vec<(PathBuf, String)>> {
        let out = git(&self.root, &["worktree", "list", "--porcelain"]).await?;
        let mut found = Vec::new();
        let mut path = None;
        for line in out.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if let Some(b) = line.strip_prefix("branch refs/heads/")
                && b.starts_with(BRANCH_PREFIX)
                && let Some(p) = path.take()
            {
                found.push((p, b.to_string()));
            }
        }
        Ok(found)
    }
}

fn parse_numstat(text: &str) -> Vec<FileStat> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let added = parts.next()?;
            let removed = parts.next()?;
            let path = parts.next()?;
            Some(FileStat {
                path: path.to_string(),
                added: added.parse().ok(),
                removed: removed.parse().ok(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numstat_handles_text_and_binary() {
        let files = parse_numstat("3\t1\tsrc/a b.rs\n-\t-\timg.png");
        assert_eq!(files[0].path, "src/a b.rs");
        assert_eq!((files[0].added, files[0].removed), (Some(3), Some(1)));
        assert_eq!(files[1].added, None);
    }
}
