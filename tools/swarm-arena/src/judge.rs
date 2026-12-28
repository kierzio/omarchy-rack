//! Verification and scoring.

use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::agents::{LogKind, Sink};
use crate::util::{Cancel, run_streaming, sanitize};

/// Lines of verification output kept in the run record.
const TAIL_LINES: usize = 60;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VerifyResult {
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_secs: f64,
    pub tests_passed: Option<u64>,
    pub tests_failed: Option<u64>,
    pub tail: String,
}

/// Run `command` through `sh -c` inside `dir`.
pub async fn verify(
    command: &str,
    dir: &Path,
    agent: &str,
    limit: Duration,
    cancel: Cancel,
    sink: &Sink,
) -> VerifyResult {
    sink.log(LogKind::Info, &format!("verify: {command}"));
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(dir)
        .env("ARENA_AGENT", agent)
        .env("ARENA_WORKDIR", dir);
    let start = Instant::now();
    let mut counter = TestCounter::default();
    let mut tail = std::collections::VecDeque::new();
    let outcome = run_streaming(cmd, None, limit, cancel, |_, line| {
        let line = sanitize(line);
        counter.feed(&line);
        sink.log(LogKind::Output, &line);
        tail.push_back(line);
        if tail.len() > TAIL_LINES {
            tail.pop_front();
        }
    })
    .await;
    let duration_secs = start.elapsed().as_secs_f64();
    let counts = counter.counts();
    let mut result = VerifyResult {
        command: command.to_string(),
        duration_secs,
        tests_passed: counts.map(|c| c.0),
        tests_failed: counts.map(|c| c.1),
        tail: Vec::from(tail).join("\n"),
        ..Default::default()
    };
    match outcome {
        Ok(o) => {
            result.passed = o.success();
            result.exit_code = o.code;
            result.timed_out = o.timed_out;
            sink.log(
                if o.success() {
                    LogKind::Info
                } else {
                    LogKind::Error
                },
                &format!("verify finished: {}", o.describe()),
            );
        }
        Err(e) => {
            result.tail = format!("{e:#}");
            sink.log(LogKind::Error, &result.tail);
        }
    }
    result
}

/// Accumulates pass/fail counts from cargo, pytest, jest, vitest and go output.
#[derive(Default)]
pub struct TestCounter {
    passed: u64,
    failed: u64,
    seen: bool,
}

impl TestCounter {
    pub fn feed(&mut self, line: &str) {
        let line = line.trim();
        if line.starts_with("--- PASS:") {
            self.passed += 1;
            self.seen = true;
        } else if line.starts_with("--- FAIL:") {
            self.failed += 1;
            self.seen = true;
        } else if line.starts_with("test result:")
            || line.starts_with("Tests:")
            || line.starts_with("Tests  ")
            // pytest: "=== 1 failed, 3 passed in 0.12s ==="
            || (line.starts_with('=') && line.contains(" in "))
            || ((line.starts_with(|c: char| c.is_ascii_digit()))
                && (line.contains(" passed in ") || line.contains(" failed in ")))
        {
            let words: Vec<&str> = line
                .split_whitespace()
                .map(|w| w.trim_matches([',', ';', '.', '=']))
                .collect();
            for pair in words.windows(2) {
                let Ok(n) = pair[0].parse::<u64>() else {
                    continue;
                };
                match pair[1] {
                    "passed" => self.passed += n,
                    "failed" => self.failed += n,
                    _ => continue,
                }
                self.seen = true;
            }
        }
    }

    pub fn counts(&self) -> Option<(u64, u64)> {
        self.seen.then_some((self.passed, self.failed))
    }
}

/// What the scorer needs to know about one agent.
#[derive(Debug, Clone, Copy)]
pub struct Candidate<'a> {
    pub completed: bool,
    pub duration_secs: f64,
    pub lines_changed: u64,
    pub has_changes: bool,
    pub verify: Option<&'a VerifyResult>,
}

impl Candidate<'_> {
    fn passed(&self) -> bool {
        self.verify.is_some_and(|v| v.passed)
    }

    /// Whether this result may be declared the winner.
    pub fn eligible(&self) -> bool {
        self.has_changes
            && match self.verify {
                Some(v) => v.passed,
                None => self.completed,
            }
    }
}

/// Score each candidate from 0 to 100.
///
/// With verification: 60 for passing, up to 15 for tests (pass ratio and share
/// of the largest passing count, so deleting tests costs points), up to 15 for
/// speed and 10 for a compact diff, the last two relative to the best agent with
/// the same verdict. A failing result can therefore never outrank a passing one.
/// Without verification: 60 for completing, 20 speed, 20 compactness. Agents
/// that errored or timed out lose 10. No changes scores zero.
pub fn score(candidates: &[Candidate]) -> Vec<f64> {
    let most_tests = candidates
        .iter()
        .filter_map(|c| c.verify.and_then(|v| v.tests_passed))
        .max()
        .unwrap_or(0);
    candidates
        .iter()
        .map(|c| {
            if !c.has_changes {
                return 0.0;
            }
            let peers = || {
                candidates
                    .iter()
                    .filter(|p| p.has_changes && p.passed() == c.passed())
            };
            let fastest = peers()
                .map(|p| p.duration_secs)
                .fold(c.duration_secs, f64::min);
            let smallest = peers()
                .map(|p| p.lines_changed)
                .fold(c.lines_changed, u64::min);
            let speed = fastest.max(0.001) / c.duration_secs.max(0.001);
            let compact = smallest.max(1) as f64 / c.lines_changed.max(1) as f64;

            let mut total = match c.verify {
                Some(v) => {
                    let tests = match (v.tests_passed, v.tests_failed) {
                        (Some(p), Some(f)) if p + f > 0 => {
                            10.0 * p as f64 / (p + f) as f64
                                + 5.0 * p as f64 / most_tests.max(1) as f64
                        }
                        // No parseable counts: trust the exit code.
                        _ if v.passed && most_tests == 0 => 15.0,
                        _ if v.passed => 10.0,
                        _ => 0.0,
                    };
                    let base = if v.passed { 60.0 } else { 0.0 };
                    base + tests + 15.0 * speed + 10.0 * compact
                }
                None => {
                    let base = if c.completed { 60.0 } else { 0.0 };
                    base + 20.0 * speed + 20.0 * compact
                }
            };
            if !c.completed {
                total -= 10.0;
            }
            (total.clamp(0.0, 100.0) * 10.0).round() / 10.0
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(text: &str) -> Option<(u64, u64)> {
        let mut c = TestCounter::default();
        text.lines().for_each(|l| c.feed(l));
        c.counts()
    }

    #[test]
    fn parses_common_runners() {
        assert_eq!(
            count(
                "test result: ok. 3 passed; 0 failed; 1 ignored\n\
                 test result: FAILED. 2 passed; 1 failed; 0 ignored"
            ),
            Some((5, 1))
        );
        assert_eq!(
            count("===== 1 failed, 4 passed in 0.10s ====="),
            Some((4, 1))
        );
        assert_eq!(count("4 passed in 0.10s"), Some((4, 0)));
        assert_eq!(
            count("Tests:       1 failed, 2 passed, 3 total"),
            Some((2, 1))
        );
        assert_eq!(count("--- PASS: TestA\n--- FAIL: TestB"), Some((1, 1)));
        assert_eq!(count("all good"), None);
    }

    #[test]
    fn passing_always_beats_failing() {
        let pass = VerifyResult {
            passed: true,
            tests_passed: Some(1),
            tests_failed: Some(0),
            ..Default::default()
        };
        let fail = VerifyResult {
            passed: false,
            tests_passed: Some(99),
            tests_failed: Some(1),
            ..Default::default()
        };
        let slow_pass = Candidate {
            completed: false,
            duration_secs: 900.0,
            lines_changed: 5000,
            has_changes: true,
            verify: Some(&pass),
        };
        let fast_fail = Candidate {
            completed: true,
            duration_secs: 1.0,
            lines_changed: 1,
            has_changes: true,
            verify: Some(&fail),
        };
        let idle = Candidate {
            has_changes: false,
            ..fast_fail
        };
        let s = score(&[slow_pass, fast_fail, idle]);
        assert!(s[0] > s[1], "{s:?}");
        assert_eq!(s[2], 0.0);
        assert!(slow_pass.eligible() && !fast_fail.eligible());
    }
}
