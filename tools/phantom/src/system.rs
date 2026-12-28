//! Environment-driven configuration and shell-free process execution.
//!
//! Every external program is started with an argument vector. Nothing here (or
//! anywhere else in the crate) passes a string to a shell.

use std::env;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

/// Paths of the IPC sockets and helper programs. Each is overridable through a
/// `PHANTOM_*` environment variable.
#[derive(Debug, Clone)]
pub struct Config {
    pub runtime_dir: PathBuf,
    pub state_dir: PathBuf,
    pub hypr_sock: Option<PathBuf>,
    /// `lua`, `legacy` or `auto`.
    pub hypr_dialect: String,
    pub aurora_sock: PathBuf,
    pub monctl: String,
    pub gpu_budget: String,
    pub aurora_ai: String,
    pub aurora_glow: String,
    pub playerctl: String,
    pub busctl: String,
    pub superwhisper: String,
    pub notify_send: String,
    pub idle_toggle: String,
    pub systemd_inhibit: String,
    pub journalctl: String,
}

fn var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

fn program(name: &str, default: &str) -> String {
    var(name).unwrap_or_else(|| default.to_string())
}

impl Config {
    pub fn from_env() -> Self {
        let home = PathBuf::from(var("HOME").unwrap_or_else(|| "/".into()));
        let state_dir = var("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state"))
            .join("phantom");
        // Without XDG_RUNTIME_DIR fall back to the private state directory, never
        // to a world-writable /tmp where another user could plant triggers.
        let runtime_dir = var("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| state_dir.join("run"));
        let hypr_sock = var("PHANTOM_HYPR_SOCK").map(PathBuf::from).or_else(|| {
            var("HYPRLAND_INSTANCE_SIGNATURE")
                .map(|sig| runtime_dir.join("hypr").join(sig).join(".socket.sock"))
        });
        let aurora_sock = var("PHANTOM_AURORA_SOCK")
            .map(PathBuf::from)
            .unwrap_or_else(|| runtime_dir.join("aurora-mon.sock"));

        Self {
            hypr_sock,
            hypr_dialect: program("PHANTOM_HYPR_DIALECT", "auto"),
            aurora_sock,
            monctl: program("PHANTOM_MONCTL", "monctl"),
            gpu_budget: program("PHANTOM_GPU_BUDGET", "gpu-budget"),
            aurora_ai: program("PHANTOM_AURORA_AI", "aurora-ai"),
            aurora_glow: program("PHANTOM_AURORA_GLOW", "aurora-glow"),
            playerctl: program("PHANTOM_PLAYERCTL", "playerctl"),
            busctl: program("PHANTOM_BUSCTL", "busctl"),
            superwhisper: program("PHANTOM_SUPERWHISPER", "superwhisper"),
            notify_send: program("PHANTOM_NOTIFY_SEND", "notify-send"),
            idle_toggle: program("PHANTOM_IDLE_TOGGLE", "omarchy-toggle-idle"),
            systemd_inhibit: program("PHANTOM_SYSTEMD_INHIBIT", "systemd-inhibit"),
            journalctl: program("PHANTOM_JOURNALCTL", "journalctl"),
            runtime_dir,
            state_dir,
        }
    }
}

/// True when `program` resolves to an executable file.
pub fn have(program: &str) -> bool {
    let executable = |p: &PathBuf| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        return executable(&PathBuf::from(program));
    }
    env::var_os("PATH")
        .is_some_and(|path| env::split_paths(&path).any(|d| executable(&d.join(program))))
}

fn drain(source: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(source) = source {
            // Helper output is small; the cap guards against a runaway child.
            let _ = source.take(1 << 20).read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    rx
}

/// Run a program with a fixed argument vector and a deadline, returning stdout.
pub fn run(program: &str, args: &[&str], timeout: Duration) -> Result<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot start `{program}`"))?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("`{program}` timed out after {}s", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(5));
    };
    // A helper may leave a background grandchild holding the pipe open, so the
    // collection is bounded too.
    let collect = |rx: mpsc::Receiver<Vec<u8>>| {
        String::from_utf8_lossy(
            &rx.recv_timeout(Duration::from_millis(500))
                .unwrap_or_default(),
        )
        .into_owned()
    };
    let out = collect(stdout);
    if status.success() {
        Ok(out)
    } else {
        let err = collect(stderr);
        let message = if err.trim().is_empty() { &out } else { &err };
        Err(anyhow!("`{program}` failed ({status}): {}", message.trim()))
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;

    /// A configuration that cannot reach any real socket or helper.
    pub fn isolated(dir: &std::path::Path) -> Config {
        let none = "/nonexistent/phantom-test".to_string();
        Config {
            runtime_dir: dir.to_path_buf(),
            state_dir: dir.to_path_buf(),
            hypr_sock: Some(dir.join("hypr.sock")),
            hypr_dialect: "auto".into(),
            aurora_sock: dir.join("aurora-mon.sock"),
            monctl: none.clone(),
            gpu_budget: none.clone(),
            aurora_ai: none.clone(),
            aurora_glow: none.clone(),
            playerctl: none.clone(),
            busctl: none.clone(),
            superwhisper: none.clone(),
            notify_send: none.clone(),
            idle_toggle: none.clone(),
            systemd_inhibit: none.clone(),
            journalctl: none,
        }
    }

    pub fn temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = env::temp_dir().join(format!(
            "ph-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_passes_shell_metacharacters_literally() {
        let out = run("echo", &["$(id); rm -rf x | y"], Duration::from_secs(5)).unwrap();
        assert_eq!(out.trim(), "$(id); rm -rf x | y");
    }

    #[test]
    fn run_enforces_timeout() {
        let err = run("sleep", &["5"], Duration::from_millis(100)).unwrap_err();
        assert!(err.to_string().contains("timed out"));
    }
}
