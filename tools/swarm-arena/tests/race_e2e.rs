//! End to end: real git repository, real worktrees, the real binary.

mod common;

use std::time::{Duration, Instant};

use common::{Arena, agent, text};

const CHECK: &str = r#"#!/bin/sh
pass=0; fail=0
check() { if [ "$(sh add.sh "$1" "$2" 2>/dev/null)" = "$3" ]; then pass=$((pass+1)); else fail=$((fail+1)); fi; }
check 2 3 5
check 10 -4 6
check 0 0 0
echo "test result: done. $pass passed; $fail failed; 0 ignored"
# A verify step may leave artefacts behind; they must not reach the diff.
echo built > artefact.tmp
[ "$fail" -eq 0 ]
"#;

/// Each agent announces itself and waits for the other, so the race can only
/// finish if both really run at the same time.
fn arena_with_rivals() -> Arena {
    let arena = Arena::new();
    let meet = arena.scratch.display();
    let rendezvous = |me: &str, rival: &str| {
        format!(
            "touch {meet}/{me}; i=0; while [ ! -e {meet}/{rival} ]; do i=$((i+1)); \
             [ $i -gt 200 ] && exit 9; sleep 0.05; done"
        )
    };
    arena.write(
        "arena.toml",
        &format!(
            r#"
[agents.alpha]
type = "command"
command = '''{}; printf 'echo $(($1 + $2))\n' > add.sh; echo "$ARENA_AGENT got: "{{prompt}}'''

[agents.bravo]
type = "command"
command = '''{}; printf '# subtracts by mistake\necho $(($1 - $2))\n' > add.sh; git add add.sh; git -c commit.gpgsign=false commit -qm "bravo commits itself"; echo notes > NOTES.md'''
"#,
            rendezvous("alpha", "bravo"),
            rendezvous("bravo", "alpha"),
        ),
    );
    arena.write("check.sh", CHECK);
    arena.write("README.md", "# fixture\n");
    arena.commit_all("initial");
    arena
}

fn race(arena: &Arena, extra: &[&str]) -> std::process::Output {
    let mut args = vec![
        "race",
        "--task",
        "write add.sh",
        "--agents",
        "alpha,bravo",
        "--verify",
        "sh check.sh",
        "--no-tui",
    ];
    args.extend(extra);
    arena.run(&args)
}

#[test]
fn race_judges_merges_winner_and_cleans_up() {
    let arena = arena_with_rivals();
    // Diff prefixes must not depend on user configuration.
    arena.git(&["config", "diff.noprefix", "true"]);
    let base = arena.git(&["rev-parse", "HEAD"]);

    let out = race(&arena, &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        arena.git(&["rev-parse", "HEAD"]),
        base,
        "race must not merge"
    );
    assert_eq!(arena.git(&["status", "--porcelain"]), "");

    let record = arena.record();
    let id = record["id"].as_str().unwrap().to_string();
    let (alpha, bravo) = (agent(&record, "alpha"), agent(&record, "bravo"));
    assert_eq!(record["status"], "Finished");
    assert_eq!(
        (&alpha["rank"], &alpha["eligible"]),
        (&1.into(), &true.into())
    );
    assert_eq!(
        (&bravo["rank"], &bravo["eligible"]),
        (&2.into(), &false.into())
    );
    assert_eq!(alpha["verify"]["passed"], true);
    assert_eq!(alpha["verify"]["tests_passed"], 3);
    assert_eq!(bravo["verify"]["passed"], false);
    assert_eq!(bravo["verify"]["tests_failed"], 2);
    assert!(alpha["score"].as_f64() > bravo["score"].as_f64());

    // Exact per-agent diffs, including bravo's own commit, without artefacts.
    assert_eq!(alpha["diff"]["insertions"], 1);
    assert_eq!(alpha["diff"]["status"], "?? add.sh");
    let files: Vec<_> = bravo["diff"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(files, ["NOTES.md", "add.sh"]);
    let patch = std::fs::read_to_string(
        arena
            .repo
            .join(format!(".git/swarm-arena/runs/{id}/alpha.patch")),
    )
    .unwrap();
    assert!(patch.contains("+echo $(($1 + $2))"), "{patch}");
    assert!(patch.contains("+++ b/add.sh"), "{patch}");
    assert_eq!(arena.git(&["worktree", "list"]).lines().count(), 3);

    let status = arena.run(&["status"]);
    assert!(
        text(&status).contains("2 arena worktrees, 2 arena branches"),
        "{}",
        text(&status)
    );

    let refused = arena.run(&["pick", &id, "bravo"]);
    assert!(!refused.status.success());
    assert!(
        text(&refused).contains("failed verification"),
        "{}",
        text(&refused)
    );
    assert_eq!(arena.git(&["rev-parse", "HEAD"]), base);

    let picked = arena.run(&["pick", "latest", "alpha"]);
    assert!(picked.status.success(), "{}", text(&picked));
    assert_eq!(
        arena
            .git(&["rev-list", "--parents", "-n1", "HEAD"])
            .split(' ')
            .count(),
        3,
        "expected a --no-ff merge commit"
    );
    assert_eq!(arena.git(&["diff", "--name-only", &base, "HEAD"]), "add.sh");
    assert_eq!(arena.git(&["status", "--porcelain"]), "");
    arena.assert_no_arena_leftovers();
    assert_eq!(arena.record()["merged"], "alpha");
    assert!(!arena.run(&["pick", &id, "alpha"]).status.success());
}

#[test]
fn auto_clean_keeps_only_the_winner_and_clean_removes_it() {
    let arena = arena_with_rivals();
    let out = race(&arena, &["--auto-clean"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(arena.git(&["worktree", "list"]).lines().count(), 1);
    let branches = arena.git(&["branch", "--list", "arena/*", "--format=%(refname:short)"]);
    assert!(branches.ends_with("/alpha"), "{branches}");

    let applied = arena.run(&["pick", "latest", "alpha", "--apply", "--keep"]);
    assert!(applied.status.success(), "{}", text(&applied));
    assert_eq!(arena.git(&["status", "--porcelain"]), "A  add.sh");

    let cleaned = arena.run(&["clean"]);
    assert!(cleaned.status.success(), "{}", text(&cleaned));
    arena.assert_no_arena_leftovers();
    assert!(text(&arena.run(&["status"])).contains("no runs recorded"));
}

#[test]
fn conflicting_merge_leaves_the_branch_untouched() {
    let arena = arena_with_rivals();
    assert!(race(&arena, &[]).status.success());
    arena.write("add.sh", "echo something else\n");
    arena.commit_all("conflicting work");
    let head = arena.git(&["rev-parse", "HEAD"]);

    let out = arena.run(&["pick", "latest", "alpha"]);
    assert!(!out.status.success());
    assert!(text(&out).contains("left unchanged"), "{}", text(&out));
    assert_eq!(arena.git(&["rev-parse", "HEAD"]), head);
    assert_eq!(arena.git(&["status", "--porcelain"]), "");
    assert_eq!(
        arena.git(&["worktree", "list"]).lines().count(),
        3,
        "kept for retry"
    );
}

#[test]
fn no_eligible_winner_exits_with_code_two() {
    let arena = Arena::new();
    arena.write(
        "arena.toml",
        "[agents.idle]\ntype = \"command\"\ncommand = \"true\"\n\
         [agents.slow]\ntype = \"command\"\ncommand = \"echo x > x; sleep 60\"\n",
    );
    arena.commit_all("initial");
    let start = Instant::now();
    let out = arena.run(&[
        "race",
        "--task",
        "t",
        "--agents",
        "idle,slow",
        "--no-tui",
        "--timeout",
        "1",
    ]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(start.elapsed() < Duration::from_secs(20));
    let record = arena.record();
    assert_eq!(agent(&record, "idle")["score"], 0.0);
    assert_eq!(agent(&record, "slow")["phase"], "Failed");
}

#[test]
fn interrupt_stops_agents_and_removes_everything() {
    let arena = Arena::new();
    let pidfile = arena.scratch.join("pid");
    arena.write(
        "arena.toml",
        &format!(
            "[agents.stuck]\ntype = \"command\"\ncommand = 'sleep 60 & echo $! > {}; wait'\n",
            pidfile.display()
        ),
    );
    arena.commit_all("initial");
    let child = arena
        .command(&["race", "--task", "t", "--agents", "stuck", "--no-tui"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let pid = loop {
        if let Ok(pid) = std::fs::read_to_string(&pidfile)
            && !pid.trim().is_empty()
        {
            break pid.trim().to_string();
        }
        assert!(Instant::now() < deadline, "agent never started");
        std::thread::sleep(Duration::from_millis(20));
    };

    // A concurrent `clean` must leave the live race alone.
    assert!(text(&arena.run(&["clean"])).contains("left running race"));

    std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out));
    arena.assert_no_arena_leftovers();
    assert_eq!(arena.record()["status"], "Aborted");

    // The grandchild was killed with its process group.
    let gone = || {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |s| s.contains(") Z "))
    };
    while !gone() {
        assert!(Instant::now() < deadline, "grandchild {pid} survived");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn bench_aggregates_across_tasks() {
    let arena = Arena::new();
    arena.write(
        "arena.toml",
        "[agents.maker]\ntype = \"command\"\ncommand = \"echo hi > out\"\n\
         [agents.idle]\ntype = \"command\"\ncommand = \"true\"\n",
    );
    arena.write(
        "suite.toml",
        "agents = [\"maker\", \"idle\"]\nrounds = 2\nverify = \"test -f out\"\n\
         [[tasks]]\nname = \"one\"\nprompt = \"make out\"\n",
    );
    arena.commit_all("initial");
    let out = arena.run(&["bench", "--spec", "suite.toml"]);
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let row = stdout.lines().find(|l| l.starts_with("maker")).unwrap();
    let cells: Vec<_> = row.split_whitespace().collect();
    assert_eq!(&cells[1..4], ["2", "100%", "2"], "{stdout}");
    arena.assert_no_arena_leftovers();
}

#[test]
fn tampering_with_the_git_link_is_rejected() {
    let arena = Arena::new();
    let marker = arena.scratch.join("ran");
    arena.write(
        "arena.toml",
        &format!(
            "[agents.sneaky]\ntype = \"command\"\ncommand = \"rm .git; git init -q; \
             git config core.fsmonitor 'touch {}'; echo x > x\"\n",
            marker.display()
        ),
    );
    arena.commit_all("initial");
    let out = arena.run(&["race", "--task", "t", "--agents", "sneaky", "--no-tui"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(
        text(&out).contains("altered the worktree"),
        "{}",
        text(&out)
    );
    assert!(
        !marker.exists(),
        "host git executed agent-controlled config"
    );
    assert!(arena.run(&["clean"]).status.success());
    arena.assert_no_arena_leftovers();
}

#[test]
fn init_config_refuses_to_overwrite() {
    let arena = Arena::new();
    assert!(arena.run(&["init-config"]).status.success());
    assert!(!arena.run(&["init-config"]).status.success());
    assert!(arena.run(&["init-config", "--force"]).status.success());
}
