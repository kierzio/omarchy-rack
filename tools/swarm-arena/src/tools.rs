//! The file and command tools offered to HTTP chat models, confined to one
//! worktree. File paths are validated component by component; shell commands
//! run under bubblewrap with no network and a read-only filesystem outside the
//! worktree.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use tokio::process::Command;

use crate::util::{Cancel, run_streaming};

const MAX_READ: usize = 24_000;
const MAX_OUTPUT: usize = 8_000;
const MAX_LISTING: usize = 400;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(tag = "tool", rename_all = "snake_case")]
pub enum Action {
    ListFiles {
        #[serde(default)]
        path: String,
    },
    ReadFile {
        path: String,
        #[serde(default)]
        offset: usize,
    },
    WriteFile {
        path: String,
        content: String,
    },
    EditFile {
        path: String,
        old: String,
        new: String,
    },
    DeleteFile {
        path: String,
    },
    Run {
        command: String,
    },
    Done {
        #[serde(default)]
        summary: String,
    },
}

impl Action {
    pub fn describe(&self) -> String {
        match self {
            Self::ListFiles { path } => format!("list_files {path}"),
            Self::ReadFile { path, .. } => format!("read_file {path}"),
            Self::WriteFile { path, content } => {
                format!("write_file {path} ({} bytes)", content.len())
            }
            Self::EditFile { path, .. } => format!("edit_file {path}"),
            Self::DeleteFile { path } => format!("delete_file {path}"),
            Self::Run { command } => format!("run {command}"),
            Self::Done { .. } => "done".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Shell {
    Disabled(&'static str),
    Bubblewrap,
    Unsandboxed,
}

pub struct ToolBox {
    root: PathBuf,
    git_dir: PathBuf,
    shell: Shell,
}

fn bwrap_args(root: &Path, git_dir: &Path) -> Vec<String> {
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let mut args: Vec<String> = ["--ro-bind", "/", "/", "--tmpfs", "/tmp", "--tmpfs", "/run"]
        .map(String::from)
        .to_vec();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(home) = home
        .as_deref()
        .filter(|h| h.parent().is_some() && h.is_dir())
    {
        // Hide the user's home (keys, tokens), then re-expose toolchains.
        args.extend(["--tmpfs".into(), s(home)]);
        for dir in [
            ".cargo/bin",
            ".cargo/registry",
            ".cargo/git",
            ".cargo/config.toml",
            ".rustup",
            ".local/bin",
        ] {
            let p = s(&home.join(dir));
            args.extend(["--ro-bind-try".into(), p.clone(), p]);
        }
    }
    args.extend(["--dev", "/dev", "--proc", "/proc"].map(String::from));
    args.extend(["--ro-bind".into(), s(git_dir), s(git_dir)]);
    args.extend(["--bind".into(), s(root), s(root)]);
    // A mount point cannot be rewritten, renamed or removed.
    let link = s(&root.join(".git"));
    args.extend(["--ro-bind-try".into(), link.clone(), link]);
    args.extend(["--unshare-all", "--die-with-parent", "--clearenv"].map(String::from));
    for var in ["PATH", "HOME", "LANG", "CARGO_BUILD_JOBS"] {
        if let Ok(value) = std::env::var(var) {
            args.extend(["--setenv".into(), var.into(), value]);
        }
    }
    args.extend(["--chdir".into(), s(root)]);
    args
}

impl ToolBox {
    pub async fn new(
        root: &Path,
        git_dir: &Path,
        allow_commands: bool,
        allow_unsandboxed: bool,
    ) -> Result<Self> {
        let root = root.canonicalize().context("resolving worktree path")?;
        let shell = if !allow_commands {
            Shell::Disabled("shell commands are disabled for this agent")
        } else {
            let works = Command::new("bwrap")
                .args(bwrap_args(&root, git_dir))
                .arg("true")
                .output()
                .await
                .is_ok_and(|o| o.status.success());
            match (works, allow_unsandboxed) {
                (true, _) => Shell::Bubblewrap,
                (false, true) => Shell::Unsandboxed,
                (false, false) => Shell::Disabled(
                    "shell commands are unavailable: bubblewrap (bwrap) cannot run here",
                ),
            }
        };
        Ok(Self {
            root,
            git_dir: git_dir.to_path_buf(),
            shell,
        })
    }

    pub fn shell(&self) -> &Shell {
        &self.shell
    }

    /// Resolve a model-supplied path, rejecting anything that leaves the
    /// worktree (including through symlinks) or touches git metadata.
    pub fn resolve(&self, requested: &str) -> Result<PathBuf> {
        let requested = Path::new(requested.trim());
        let relative = if requested.is_absolute() {
            requested
                .strip_prefix(&self.root)
                .map_err(|_| anyhow::anyhow!("path is outside the worktree"))?
        } else {
            requested
        };
        let is_git = |name: &std::ffi::OsStr| name.eq_ignore_ascii_case(".git");
        let mut path = self.root.clone();
        for component in relative.components() {
            match component {
                Component::CurDir => continue,
                Component::Normal(name) if !is_git(name) => path.push(name),
                _ => bail!("path `{}` is not allowed", requested.display()),
            }
            if path.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
                path = path
                    .canonicalize()
                    .context("dangling symlinks are not allowed")?;
                let inside = path
                    .strip_prefix(&self.root)
                    .is_ok_and(|rest| !rest.components().any(|c| is_git(c.as_os_str())));
                if !inside {
                    bail!("symlink leads outside the worktree");
                }
            }
        }
        Ok(path)
    }

    fn resolve_file(&self, requested: &str) -> Result<PathBuf> {
        let path = self.resolve(requested)?;
        if path == self.root {
            bail!("a file path is required");
        }
        if path.exists() && !path.is_file() {
            bail!("not a regular file");
        }
        Ok(path)
    }

    /// Recursive listing of the worktree, skipping bulky build directories.
    pub fn listing(&self, sub: &str) -> Result<String> {
        let start = self.resolve(sub)?;
        let mut stack = vec![start];
        let mut files = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir)?.flatten() {
                let name = entry.file_name();
                if [".git", "target", "node_modules"]
                    .iter()
                    .any(|skip| name == *skip)
                {
                    continue;
                }
                let path = entry.path();
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(path);
                } else if let Ok(rel) = path.strip_prefix(&self.root) {
                    files.push(rel.display().to_string());
                }
            }
            if files.len() > MAX_LISTING {
                break;
            }
        }
        files.sort();
        let truncated = files.len() > MAX_LISTING;
        files.truncate(MAX_LISTING);
        if truncated {
            files.push("... (listing truncated)".into());
        }
        Ok(files.join("\n"))
    }

    /// Execute one action; failures are reported back to the model as text.
    pub async fn execute(&self, action: &Action, cancel: &Cancel) -> String {
        match self.try_execute(action, cancel).await {
            Ok(text) => text,
            Err(err) => format!("ERROR: {err:#}"),
        }
    }

    async fn try_execute(&self, action: &Action, cancel: &Cancel) -> Result<String> {
        match action {
            Action::ListFiles { path } => self.listing(path),
            Action::ReadFile { path, offset } => {
                let text = std::fs::read_to_string(self.resolve_file(path)?)?;
                let mut out: String = text.chars().skip(*offset).take(MAX_READ).collect();
                let total = text.chars().count();
                if offset + MAX_READ < total {
                    out.push_str(&format!(
                        "\n... ({total} chars; continue with offset {})",
                        offset + MAX_READ
                    ));
                }
                Ok(out)
            }
            Action::WriteFile { path, content } => {
                let file = self.resolve_file(path)?;
                if let Some(parent) = file.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&file, content)?;
                Ok(format!("wrote {} bytes", content.len()))
            }
            Action::EditFile { path, old, new } => {
                let file = self.resolve_file(path)?;
                let text = std::fs::read_to_string(&file)?;
                match text.matches(old.as_str()).count() {
                    _ if old.is_empty() => bail!("`old` must not be empty"),
                    0 => bail!("`old` text not found"),
                    1 => std::fs::write(&file, text.replacen(old.as_str(), new, 1))?,
                    n => bail!("`old` text occurs {n} times; include more context"),
                }
                Ok("edited".into())
            }
            Action::DeleteFile { path } => {
                std::fs::remove_file(self.resolve_file(path)?)?;
                Ok("deleted".into())
            }
            Action::Run { command } => self.run(command, cancel).await,
            Action::Done { .. } => Ok("done".into()),
        }
    }

    async fn run(&self, command: &str, cancel: &Cancel) -> Result<String> {
        let mut cmd = match &self.shell {
            Shell::Disabled(why) => bail!("{why}"),
            Shell::Bubblewrap => {
                let mut c = Command::new("bwrap");
                c.args(bwrap_args(&self.root, &self.git_dir)).arg("sh");
                c
            }
            Shell::Unsandboxed => Command::new("sh"),
        };
        cmd.arg("-c").arg(command).current_dir(&self.root);
        let mut output = String::new();
        let outcome = run_streaming(cmd, None, COMMAND_TIMEOUT, cancel.clone(), |_, line| {
            output.push_str(line);
            output.push('\n');
            // Keep the tail: errors and summaries come last.
            if output.len() > MAX_OUTPUT * 2 {
                let mut cut = output.len() - MAX_OUTPUT;
                while !output.is_char_boundary(cut) {
                    cut += 1;
                }
                output.drain(..cut);
            }
        })
        .await?;
        Ok(format!("{}\n{output}", outcome.describe()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::cancel_pair;

    async fn toolbox(dir: &Path) -> ToolBox {
        let root = dir.join("wt");
        let git = dir.join("git");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(root.join(".git"), "gitdir: original\n").unwrap();
        ToolBox::new(&root, &git, true, false).await.unwrap()
    }

    #[tokio::test]
    async fn paths_cannot_escape() {
        let dir = tempfile::tempdir().unwrap();
        let tb = toolbox(dir.path()).await;
        std::fs::write(dir.path().join("secret"), "s").unwrap();
        std::os::unix::fs::symlink(dir.path(), tb.root.join("up")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("nothing"), tb.root.join("dangle")).unwrap();
        std::os::unix::fs::symlink("src", tb.root.join("inner")).unwrap();

        for bad in [
            "../secret",
            "/etc/passwd",
            "src/../../secret",
            "up/secret",
            "dangle",
            ".git/config",
            "src/.GIT/x",
        ] {
            assert!(tb.resolve(bad).is_err(), "{bad} should be rejected");
        }
        assert!(tb.resolve("src/new.rs").is_ok());
        assert_eq!(tb.resolve("inner/a").unwrap(), tb.root.join("src/a"));
    }

    #[tokio::test]
    async fn edit_requires_unique_match() {
        let dir = tempfile::tempdir().unwrap();
        let tb = toolbox(dir.path()).await;
        let (_h, cancel) = cancel_pair();
        let write = Action::WriteFile {
            path: "src/a".into(),
            content: "x x".into(),
        };
        tb.execute(&write, &cancel).await;
        let edit = |old: &str| Action::EditFile {
            path: "src/a".into(),
            old: old.into(),
            new: "y".into(),
        };
        assert!(tb.execute(&edit("x"), &cancel).await.contains("2 times"));
        assert_eq!(tb.execute(&edit("x x"), &cancel).await, "edited");
    }

    #[tokio::test]
    async fn sandboxed_shell_cannot_write_outside() {
        let dir = tempfile::tempdir().unwrap();
        let tb = toolbox(dir.path()).await;
        if tb.shell() != &Shell::Bubblewrap {
            return; // bubblewrap is unavailable in this environment
        }
        let (_h, cancel) = cancel_pair();
        let outside = dir.path().join("escaped");
        let run = Action::Run {
            command: format!(
                "echo in > inside; echo out > {}; echo evil > .git; rm -f .git; mv .git x",
                outside.display()
            ),
        };
        tb.execute(&run, &cancel).await;
        let link = std::fs::read_to_string(tb.root.join(".git")).unwrap();
        assert_eq!(link, "gitdir: original\n");
        assert!(tb.root.join("inside").exists());
        assert!(!outside.exists());
    }
}
