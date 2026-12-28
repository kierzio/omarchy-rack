//! Process supervision, cancellation and text helpers shared by every module.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout};

/// Longest single output line kept in memory.
const MAX_LINE: usize = 4 * 1024 * 1024;

/// Cooperative cancellation signal; cheap to clone.
#[derive(Clone)]
pub struct Cancel(watch::Receiver<bool>);

/// The sending half of [`Cancel`].
#[derive(Clone)]
pub struct CancelHandle(std::sync::Arc<watch::Sender<bool>>);

pub fn cancel_pair() -> (CancelHandle, Cancel) {
    let (tx, rx) = watch::channel(false);
    (CancelHandle(std::sync::Arc::new(tx)), Cancel(rx))
}

impl CancelHandle {
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }
}

impl Cancel {
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once cancellation is requested; pends forever otherwise.
    pub async fn cancelled(&mut self) {
        if self.0.wait_for(|c| *c).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Kills a whole process group when dropped, so no agent leaves orphans behind.
struct GroupGuard(Option<i32>);

impl GroupGuard {
    fn kill(&mut self) {
        if let Some(pgid) = self.0.take() {
            // SAFETY: kill(2) with a negative pid only signals that process group.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pipe {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Copy)]
pub struct ProcOutcome {
    pub code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
}

impl ProcOutcome {
    pub fn success(&self) -> bool {
        !self.timed_out && !self.cancelled && self.code == Some(0)
    }

    pub fn describe(&self) -> String {
        match (self.cancelled, self.timed_out, self.code) {
            (true, _, _) => "cancelled".into(),
            (_, true, _) => "timed out".into(),
            (_, _, Some(c)) => format!("exit code {c}"),
            _ => "killed by signal".into(),
        }
    }
}

async fn pump<R: AsyncRead + Unpin>(reader: R, pipe: Pipe, tx: mpsc::Sender<(Pipe, String)>) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        let chunk = match reader.fill_buf().await {
            Ok(c) if !c.is_empty() => c,
            _ => break,
        };
        let newline = chunk.iter().position(|&b| b == b'\n');
        let take = newline.map_or(chunk.len(), |i| i + 1);
        let room = MAX_LINE.saturating_sub(buf.len());
        buf.extend_from_slice(&chunk[..take.min(room)]);
        reader.consume(take);
        if newline.is_some() {
            let line = String::from_utf8_lossy(&buf)
                .trim_end_matches(['\n', '\r'])
                .to_string();
            buf.clear();
            if tx.send((pipe, line)).await.is_err() {
                return;
            }
        }
    }
    if !buf.is_empty() {
        let _ = tx
            .send((pipe, String::from_utf8_lossy(&buf).into_owned()))
            .await;
    }
}

/// Run `cmd` in its own process group, delivering output line by line, and
/// enforce the time limit and cancellation on the whole group.
pub async fn run_streaming(
    mut cmd: Command,
    stdin: Option<String>,
    limit: Duration,
    mut cancel: Cancel,
    mut on_line: impl FnMut(Pipe, &str),
) -> Result<ProcOutcome> {
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .process_group(0)
    .kill_on_drop(true);
    scrub_env(&mut cmd);

    let program = cmd.as_std().get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to start `{program}`"))?;
    let mut guard = GroupGuard(child.id().map(|p| p as i32));

    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        tokio::spawn(async move {
            // A child that never reads its stdin is not an error.
            let _ = pipe.write_all(text.as_bytes()).await;
            let _ = pipe.shutdown().await;
        });
    }

    let (tx, mut rx) = mpsc::channel(256);
    if let Some(out) = child.stdout.take() {
        tokio::spawn(pump(out, Pipe::Stdout, tx.clone()));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(pump(err, Pipe::Stderr, tx.clone()));
    }
    drop(tx);

    let deadline = Instant::now() + limit;
    let mut outcome = ProcOutcome {
        code: None,
        timed_out: false,
        cancelled: false,
    };
    let mut open = true;
    loop {
        tokio::select! {
            line = rx.recv(), if open => match line {
                Some((pipe, line)) => on_line(pipe, &line),
                None => open = false,
            },
            status = child.wait() => {
                outcome.code = status.context("waiting for child process")?.code();
                break;
            }
            () = cancel.cancelled() => { outcome.cancelled = true; break; }
            () = sleep_until(deadline) => { outcome.timed_out = true; break; }
        }
    }
    guard.kill();
    let _ = child.wait().await;
    // Drain what is buffered; a daemon that escaped the group may hold the pipe.
    let _ = timeout(Duration::from_secs(2), async {
        while let Some((pipe, line)) = rx.recv().await {
            on_line(pipe, &line);
        }
    })
    .await;
    Ok(outcome)
}

/// Remove variables that would redirect child git commands or make a nested
/// Claude Code session think it is running inside its parent.
pub fn scrub_env(cmd: &mut Command) {
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
    ] {
        cmd.env_remove(var);
    }
}

/// Strip ANSI escapes and control characters so untrusted agent output cannot
/// drive the user's terminal.
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => {
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(n) = chars.next() {
                        if n == '\x07' || (n == '\x1b' && chars.next() == Some('\\')) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            // Bidirectional overrides can visually reorder a diff.
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c => out.push(c),
        }
    }
    out
}

/// Truncate to at most `max` characters, appending an ellipsis when cut.
pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut s: String = text.chars().take(max.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

pub fn fmt_duration(secs: f64) -> String {
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let s = secs.round() as u64;
        format!("{}m{:02}s", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_terminal_control() {
        assert_eq!(sanitize("\x1b[31mred\x1b[0m\r\x07"), "red");
        assert_eq!(sanitize("\x1b]0;title\x07ok\ta"), "ok    a");
        assert_eq!(sanitize("a\u{202e}b"), "ab");
    }

    #[tokio::test]
    async fn streaming_kills_process_group_on_timeout() {
        let (_h, cancel) = cancel_pair();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo hi; sleep 30 & sleep 30"]);
        let start = std::time::Instant::now();
        let mut lines = Vec::new();
        let out = run_streaming(cmd, None, Duration::from_millis(300), cancel, |_, l| {
            lines.push(l.to_string())
        })
        .await
        .unwrap();
        assert!(out.timed_out && !out.success());
        assert_eq!(lines, ["hi"]);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn streaming_honours_cancel() {
        let (handle, cancel) = cancel_pair();
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            handle.cancel();
        });
        let out = run_streaming(cmd, None, Duration::from_secs(20), cancel, |_, _| {})
            .await
            .unwrap();
        assert!(out.cancelled);
    }
}
