//! End-to-end tests of the `timewarp` binary.
//!
//! Every tree lives under `CARGO_TARGET_TMPDIR`. No system subvolume is ever
//! modified; the snapshot test creates (and removes) its own subvolume there.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_timewarp");

struct Fixture {
    root: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let project = root.path().join("project");
        fs::create_dir_all(project.join("docs")).unwrap();
        fs::create_dir_all(project.join("empty")).unwrap();
        fs::write(project.join("keep.txt"), "keep\n").unwrap();
        fs::write(project.join("edit.txt"), "alpha\nbeta\n").unwrap();
        fs::write(project.join("docs/delete.txt"), "bye\n").unwrap();
        fs::write(project.join(".hidden"), "secret\n").unwrap();
        fs::write(project.join("name with space"), "x").unwrap();
        symlink("keep.txt", project.join("link")).unwrap();
        Self { root }
    }

    fn project(&self) -> PathBuf {
        self.root.path().join("project")
    }

    fn sandboxes(&self) -> PathBuf {
        self.root.path().join("sandboxes")
    }

    fn leftover_sandboxes(&self) -> usize {
        fs::read_dir(self.sandboxes()).map_or(0, |d| d.count())
    }

    fn command(&self, flags: &[&str], script: &str) -> Command {
        let mut command = Command::new(BIN);
        command
            .arg("run")
            .args(flags)
            .arg("--dir")
            .arg(self.project())
            .args(["--", "sh", "-c", script])
            .env("TIMEWARP_SANDBOX_DIR", self.sandboxes())
            .stdin(Stdio::null());
        command
    }

    fn run(&self, flags: &[&str], script: &str) -> Output {
        self.command(flags, script).output().unwrap()
    }
}

/// Path -> (mode, content or link target) for a whole tree.
fn snapshot_of(root: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    fn visit(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let content = if meta.is_symlink() {
                fs::read_link(&path)
                    .unwrap()
                    .into_os_string()
                    .into_encoded_bytes()
            } else if meta.is_file() {
                fs::read(&path).unwrap()
            } else {
                Vec::new()
            };
            out.insert(
                path.strip_prefix(root).unwrap().to_path_buf(),
                (meta.permissions().mode(), content),
            );
            if meta.is_dir() {
                visit(root, &path, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    visit(root, root, &mut out);
    out
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn change_lines(output: &Output) -> Vec<String> {
    stderr(output)
        .lines()
        .filter(|l| ["  A ", "  M ", "  D "].iter().any(|p| l.starts_with(p)))
        .map(|l| l.trim().to_string())
        .collect()
}

const MUTATE: &str = "\
    printf 'alpha\\nBETA\\n' > edit.txt &&
    rm docs/delete.txt &&
    rmdir empty &&
    mkdir -p new/deep && echo fresh > new/deep/file &&
    ln -sfn edit.txt link &&
    chmod 600 .hidden &&
    touch keep.txt &&
    echo done";

const EXPECTED: [&str; 8] = [
    "M .hidden (mode)",
    "D docs/delete.txt",
    "M edit.txt (content)",
    "D empty/",
    "M link (target)",
    "A new/",
    "A new/deep/",
    "A new/deep/file",
];

#[test]
fn vaporize_reports_changes_and_leaves_original_untouched() {
    let fx = Fixture::new();
    let before = snapshot_of(&fx.project());
    let output = fx.run(&["--vaporize"], MUTATE);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        output.stdout, b"done\n",
        "only the command may write stdout"
    );
    assert_eq!(change_lines(&output), EXPECTED, "{}", stderr(&output));
    assert!(stderr(&output).contains("3 added, 3 modified, 2 removed"));
    assert_eq!(snapshot_of(&fx.project()), before);
    assert_eq!(fx.leftover_sandboxes(), 0);
}

#[test]
fn commit_applies_every_change() {
    let fx = Fixture::new();
    let output = fx.run(&["--commit"], MUTATE);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(change_lines(&output), EXPECTED);

    let p = fx.project();
    assert_eq!(
        fs::read_to_string(p.join("edit.txt")).unwrap(),
        "alpha\nBETA\n"
    );
    assert!(!p.join("docs/delete.txt").exists());
    assert!(p.join("docs").is_dir());
    assert!(!p.join("empty").exists());
    assert_eq!(
        fs::read_to_string(p.join("new/deep/file")).unwrap(),
        "fresh\n"
    );
    assert_eq!(
        fs::read_link(p.join("link")).unwrap(),
        Path::new("edit.txt")
    );
    let mode = fs::metadata(p.join(".hidden"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(fx.leftover_sandboxes(), 0);
}

#[test]
fn commit_handles_type_changes_and_read_only_directories() {
    let fx = Fixture::new();
    let output = fx.run(
        &["--commit"],
        "rm -r docs && echo file > docs && rm keep.txt && mkdir keep.txt && echo y > keep.txt/y \
         && mkdir ro && echo z > ro/z && chmod 500 ro",
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let p = fx.project();
    assert_eq!(fs::read_to_string(p.join("docs")).unwrap(), "file\n");
    assert_eq!(fs::read_to_string(p.join("keep.txt/y")).unwrap(), "y\n");
    assert_eq!(fs::read_to_string(p.join("ro/z")).unwrap(), "z\n");
    let ro = p.join("ro");
    assert_eq!(
        fs::metadata(&ro).unwrap().permissions().mode() & 0o777,
        0o500
    );
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(fx.leftover_sandboxes(), 0);
}

#[test]
fn non_interactive_default_discards() {
    let fx = Fixture::new();
    let before = snapshot_of(&fx.project());
    let output = fx.run(&[], "rm -rf ./* ./.hidden");
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(snapshot_of(&fx.project()), before);
}

#[test]
fn absolute_paths_are_contained_when_bwrap_works() {
    let usable = Command::new("bwrap")
        .args([
            "--unshare-pid",
            "--dev-bind",
            "/",
            "/",
            "--proc",
            "/proc",
            "true",
        ])
        .status()
        .is_ok_and(|s| s.success());
    if !usable {
        eprintln!("skipping: bwrap is not usable here");
        return;
    }
    let fx = Fixture::new();
    let before = snapshot_of(&fx.project());
    let script = format!("echo clobbered > '{}/keep.txt'", fx.project().display());
    let output = fx.run(&["--vaporize"], &script);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(change_lines(&output), ["M keep.txt (content)"]);
    assert_eq!(snapshot_of(&fx.project()), before);
}

#[test]
fn failures_preserve_exit_code_and_are_never_committed() {
    let fx = Fixture::new();
    let before = snapshot_of(&fx.project());
    let output = fx.run(&["--commit"], "echo partial > edit.txt; exit 7");
    assert_eq!(output.status.code(), Some(7));
    assert!(stderr(&output).contains("not committing"));
    assert_eq!(snapshot_of(&fx.project()), before);
    assert_eq!(fx.leftover_sandboxes(), 0);

    let output = fx.run(
        &["--keep-on-fail"],
        "echo partial > edit.txt; kill -TERM $$",
    );
    assert_eq!(output.status.code(), Some(128 + 15), "{}", stderr(&output));
    assert_eq!(fx.leftover_sandboxes(), 1);
    let kept = fs::read_dir(fx.sandboxes())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let edited = kept.path().join("work/edit.txt");
    assert_eq!(fs::read_to_string(edited).unwrap(), "partial\n");
}

#[test]
fn concurrent_modification_aborts_the_commit() {
    let fx = Fixture::new();
    // Without isolation the command can play the part of another process.
    let output = fx.run(
        &["--commit", "--no-isolate"],
        "echo mine > edit.txt; echo new > added; echo theirs > \"$TIMEWARP_TARGET/edit.txt\"",
    );
    assert_eq!(output.status.code(), Some(125), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("changed in"),
        "{}",
        stderr(&output)
    );
    let p = fx.project();
    assert_eq!(fs::read_to_string(p.join("edit.txt")).unwrap(), "theirs\n");
    assert!(!p.join("added").exists());
    assert_eq!(fx.leftover_sandboxes(), 1, "the work must not be lost");
}

#[test]
fn sigterm_cleans_up_the_sandbox() {
    let fx = Fixture::new();
    let marker = fx.root.path().join("started");
    let script = format!(
        "echo x > edit.txt; touch '{}'; exec sleep 30",
        marker.display()
    );
    let mut child = fx
        .command(&["--commit"], &script)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !marker.exists() {
        assert!(Instant::now() < deadline, "command never started");
        std::thread::sleep(Duration::from_millis(10));
    }
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = child.wait().unwrap();
    assert!(!status.success());
    assert!(Instant::now() < deadline);
    assert_eq!(fx.leftover_sandboxes(), 0);
    assert_eq!(
        fs::read_to_string(fx.project().join("edit.txt")).unwrap(),
        "alpha\nbeta\n"
    );
}

#[test]
fn diff_compares_trees() {
    let fx = Fixture::new();
    let copy = fx.root.path().join("copy");
    let status = Command::new("cp")
        .args(["-a", "--reflink=auto"])
        .arg(fx.project())
        .arg(&copy)
        .status()
        .unwrap();
    assert!(status.success());
    let diff = || {
        Command::new(BIN)
            .arg("diff")
            .arg(fx.project())
            .arg(&copy)
            .arg("--content")
            .output()
            .unwrap()
    };
    assert_eq!(diff().status.code(), Some(0));

    fs::write(copy.join("edit.txt"), "alpha\ngamma\n").unwrap();
    fs::remove_file(copy.join(".hidden")).unwrap();
    fs::write(copy.join("added.bin"), [0u8, 1, 2]).unwrap();
    let output = diff();
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    for expected in [
        "D .hidden",
        "A added.bin",
        "M edit.txt (content",
        "-beta",
        "+gamma",
        "1 added, 1 modified, 1 removed",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
    }
}

#[test]
fn status_emits_json_and_hook_template_splits_parts() {
    let status = Command::new(BIN)
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{}", stderr(&status));
    let json: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert!(json["filesystems"].is_array());

    let part = |name: &str| {
        let out = Command::new(BIN)
            .args(["hook-template", "--part", name])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(part("hook").contains("When = PreTransaction"));
    assert!(!part("hook").contains("#!/bin/sh"));
    assert!(part("script").starts_with("#!/bin/sh"));
}

fn timewarp(args: &[&str], path: &Path) -> Output {
    Command::new(BIN).args(args).arg(path).output().unwrap()
}

#[test]
fn snapshot_of_a_scratch_subvolume() {
    let root = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let volume = root.path().join("volume");
    let created = Command::new("btrfs")
        .args(["subvolume", "create"])
        .arg(&volume)
        .output()
        .is_ok_and(|o| o.status.success());
    if !created {
        eprintln!("skipping: cannot create a Btrfs subvolume here");
        return;
    }
    fs::write(volume.join("data"), "v1").unwrap();

    let dry = timewarp(&["snap", "t1", "--dry-run", "--subvol"], &volume);
    assert!(String::from_utf8_lossy(&dry.stdout).contains("subvolume snapshot -r"));
    assert!(!volume.join(".timewarp").exists(), "dry run must not write");

    let snap = timewarp(&["snap", "t1", "--subvol"], &volume);
    assert!(snap.status.success(), "{}", stderr(&snap));
    let store = volume.join(".timewarp/snapshots");
    let snapshot = fs::read_dir(&store)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(volume.join("data"), "v2").unwrap();
    assert_eq!(fs::read_to_string(snapshot.join("data")).unwrap(), "v1");
    assert!(fs::write(snapshot.join("data"), "no").is_err(), "read-only");

    let listed = timewarp(&["list", "--json", "--subvol"], &volume);
    let json: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert!(json.as_array().unwrap().iter().any(|s| s["label"] == "t1"));

    let plan = timewarp(&["list", "--keep", "0", "--subvol"], &volume);
    assert!(String::from_utf8_lossy(&plan.stdout).contains("btrfs subvolume delete"));
    assert!(snapshot.exists(), "planning must not delete");

    let diff = Command::new(BIN)
        .arg("diff")
        .arg(&snapshot)
        .arg(&volume)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&diff.stdout).contains("M data"));

    // Clean up: an owner may clear the read-only flag and then remove.
    let writable = Command::new("btrfs")
        .args(["property", "set", "-f"])
        .arg(&snapshot)
        .args(["ro", "false"])
        .status()
        .unwrap();
    assert!(writable.success());
    fs::remove_dir_all(&snapshot).unwrap();
    fs::remove_dir_all(&volume).unwrap();
}

#[test]
fn snap_rejects_bad_input() {
    let dir = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let not_subvolume = timewarp(&["snap", "x", "--subvol"], dir.path());
    assert!(!not_subvolume.status.success());
    let bad_label = timewarp(&["snap", "../escape", "--subvol"], dir.path());
    assert!(stderr(&bad_label).contains("label must be"));
    assert!(!dir.path().join(".timewarp").exists());
}

#[test]
fn missing_command_exits_127() {
    let fx = Fixture::new();
    for flags in [&[][..], &["--no-isolate"]] {
        let status = Command::new(BIN)
            .arg("run")
            .args(flags)
            .arg("--dir")
            .arg(fx.project())
            .args(["--", "timewarp-no-such-command"])
            .env("TIMEWARP_SANDBOX_DIR", fx.sandboxes())
            .output()
            .unwrap();
        assert_eq!(status.status.code(), Some(127), "{}", stderr(&status));
    }
}

#[test]
fn interactive_prompt_commits_on_yes_and_honours_ctrl_c() {
    // `script` provides the pseudo terminal that the prompt requires.
    let answer = |input: &[u8]| {
        use std::io::{Read, Write};
        let fx = Fixture::new();
        let line = format!(
            "'{BIN}' run --dir '{}' -- sh -c 'echo new > edit.txt'",
            fx.project().display()
        );
        let mut child = Command::new("script")
            .args(["-qec", &line, "/dev/null"])
            .env("TIMEWARP_SANDBOX_DIR", fx.sandboxes())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut seen = Vec::new();
        let mut buffer = [0u8; 256];
        while !String::from_utf8_lossy(&seen).contains("[y/N/d=diff]") {
            let n = stdout.read(&mut buffer).unwrap();
            assert!(n > 0, "no prompt: {}", String::from_utf8_lossy(&seen));
            seen.extend_from_slice(&buffer[..n]);
        }
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input).unwrap();
        stdout.read_to_end(&mut seen).unwrap();
        child.wait().unwrap();
        assert_eq!(fx.leftover_sandboxes(), 0);
        fs::read_to_string(fx.project().join("edit.txt")).unwrap()
    };
    assert_eq!(answer(b"y\n"), "new\n");
    assert_eq!(answer(b"\n"), "alpha\nbeta\n");
    assert_eq!(answer(b"\x03"), "alpha\nbeta\n");
}
