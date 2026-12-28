//! Ephemeral copy-on-write sandboxes: clone a directory with reflinks, run a
//! command in the clone, then either discard it or apply its changes back.

use std::ffi::OsString;
use std::fs;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rayon::prelude::*;
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};

use crate::btrfs;
use crate::diff::{self, Change, ChangeKind, Entry, Kind, Reason, Stats, Tree};
use crate::util::{Palette, display_path};

/// Exit code used when `timewarp` itself fails, as opposed to the command.
pub const EXIT_INTERNAL: u8 = 125;

const MAX_LISTED_CHANGES: usize = 200;

/// What to do with the sandbox's changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Ask on a terminal; discard otherwise.
    Ask,
    Commit,
    Vaporize,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub dir: PathBuf,
    pub decision: Decision,
    pub keep_on_fail: bool,
    /// Use `bwrap` (when usable) to mount the sandbox over the real path.
    pub isolate: bool,
    pub command: Vec<OsString>,
}

/// Owns a session directory and removes it on drop unless told to keep it.
struct Session {
    dir: PathBuf,
    keep: bool,
}

impl Session {
    fn create(parent: &Path) -> Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = parent.join(format!(
            "tw-{}-{stamp}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        // 0700: the clone may contain secrets that were protected by a parent.
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        Ok(Self { dir, keep: false })
    }

    fn work(&self) -> PathBuf {
        self.dir.join("work")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Err(err) = remove_tree(&self.dir) {
            eprintln!(
                "timewarp: warning: could not remove {}: {err}",
                self.dir.display()
            );
        }
        // Only succeeds when empty, so other live sessions are unaffected.
        if let Some(parent) = self.dir.parent()
            && parent.ends_with(".timewarp-sandboxes")
        {
            let _ = fs::remove_dir(parent);
        }
    }
}

/// Make every directory below `root` writable by its owner.
fn make_writable(root: &Path) {
    let Ok(meta) = fs::symlink_metadata(root) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o700 != 0o700 {
        let _ = fs::set_permissions(root, fs::Permissions::from_mode(mode | 0o700));
    }
    if let Ok(children) = fs::read_dir(root) {
        for child in children.flatten() {
            if child.file_type().is_ok_and(|t| t.is_dir()) {
                make_writable(&child.path());
            }
        }
    }
}

fn remove_tree(dir: &Path) -> std::io::Result<()> {
    if fs::remove_dir_all(dir).is_ok() {
        return Ok(());
    }
    make_writable(dir);
    fs::remove_dir_all(dir)
}

fn cp_reflink(source: &Path, destination: &Path) -> Result<()> {
    let status = Command::new("cp")
        .args(["-a", "--reflink=auto", "--"])
        .arg(source)
        .arg(destination)
        .status()
        .context("cannot run cp")?;
    if !status.success() {
        bail!(
            "copying {} to {} failed ({status})",
            source.display(),
            destination.display()
        );
    }
    Ok(())
}

fn device_of(path: &Path) -> Option<u64> {
    path.ancestors()
        .find_map(|p| fs::metadata(p).ok())
        .map(|m| m.dev())
}

fn cache_root() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("timewarp/sandboxes"))
}

/// Resolve symlinks of the longest existing prefix of a path.
fn resolve_existing(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(real) = fs::canonicalize(ancestor) {
            return match path.strip_prefix(ancestor) {
                Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                _ => real,
            };
        }
    }
    path.to_path_buf()
}

/// Pick a place for the scratch copy of `target` and create the session there.
/// Preference goes to the same device (commits become plain renames), then the
/// same filesystem (reflinks still work), then anything writable.
fn open_session(target: &Path) -> Result<Session> {
    if let Some(explicit) = std::env::var_os("TIMEWARP_SANDBOX_DIR") {
        let explicit = resolve_existing(&std::path::absolute(PathBuf::from(explicit))?);
        if explicit.starts_with(target) {
            bail!("TIMEWARP_SANDBOX_DIR must not be inside the sandboxed directory");
        }
        return Session::create(&explicit);
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    candidates.extend(cache_root());
    if let Some(parent) = target.parent() {
        candidates.push(parent.join(".timewarp-sandboxes"));
    }
    candidates.push(std::env::temp_dir().join(format!(
        "timewarp-{}",
        // SAFETY: getuid has no preconditions and cannot fail.
        unsafe { libc::getuid() }
    )));
    let mut candidates: Vec<PathBuf> = candidates
        .iter()
        .map(|c| resolve_existing(c))
        .filter(|c| !c.starts_with(target))
        .collect();

    let mounts = btrfs::read_mounts().unwrap_or_default();
    let source_of = |p: &Path| btrfs::mount_containing(&mounts, p).map(|m| m.source.clone());
    let target_dev = device_of(target);
    let target_source = source_of(target);
    candidates.sort_by_key(|c| {
        if device_of(c) == target_dev {
            0
        } else if source_of(c) == target_source {
            1
        } else {
            2
        }
    });

    let mut last_error = anyhow!("no location outside {} is available", target.display());
    for candidate in candidates {
        match Session::create(&candidate) {
            Ok(session) => {
                if source_of(&session.dir) != target_source {
                    eprintln!(
                        "timewarp: note: scratch space {} is on a different filesystem; \
                         this is a full copy (set TIMEWARP_SANDBOX_DIR to override)",
                        candidate.display()
                    );
                }
                return Ok(session);
            }
            Err(err) => last_error = err,
        }
    }
    Err(last_error)
}

fn validate_target(dir: &Path) -> Result<PathBuf> {
    let target =
        fs::canonicalize(dir).with_context(|| format!("cannot access {}", dir.display()))?;
    if !target.is_dir() {
        bail!("{} is not a directory", target.display());
    }
    if target == Path::new("/") {
        bail!("refusing to sandbox the entire root filesystem; use `timewarp snap` instead");
    }
    // Applying removals across a mount point could destroy data on another
    // filesystem, so such directories are rejected outright.
    let mounts = btrfs::read_mounts()?;
    if let Some(mount) = mounts
        .iter()
        .find(|m| m.mount_point != target && m.mount_point.starts_with(&target))
    {
        bail!(
            "{} contains the mount point {}; sandbox a directory without mounts",
            target.display(),
            mount.mount_point.display()
        );
    }
    Ok(target)
}

fn bwrap_usable() -> bool {
    Command::new("bwrap")
        .args([
            "--die-with-parent",
            "--unshare-pid",
            "--dev-bind",
            "/",
            "/",
            "--proc",
            "/proc",
            "true",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Signals received while a sandbox is live.
struct Interrupts {
    flags: [(i32, Arc<AtomicBool>); 4],
}

impl Interrupts {
    /// Catch termination signals so the sandbox is always cleaned up. Caught
    /// signals revert to their default disposition in child processes.
    fn install() -> Result<Self> {
        let flags = [SIGINT, SIGTERM, SIGHUP, SIGQUIT].map(|s| (s, Arc::default()));
        for (signal, flag) in &flags {
            signal_hook::flag::register(*signal, Arc::clone(flag))?;
        }
        Ok(Self { flags })
    }

    fn received(&self) -> Option<i32> {
        self.flags
            .iter()
            .find(|(_, f)| f.load(Ordering::SeqCst))
            .map(|(s, _)| *s)
    }
}

fn exit_code(status: ExitStatus) -> u8 {
    match (status.code(), status.signal()) {
        (Some(code), _) => code as u8,
        (None, Some(signal)) => 128u8.saturating_add(signal as u8),
        _ => EXIT_INTERNAL,
    }
}

fn run_command(
    options: &RunOptions,
    target: &Path,
    work: &Path,
    interrupts: &Interrupts,
) -> Result<u8> {
    let (program, args) = options.command.split_first().context("no command given")?;
    let isolated = options.isolate && bwrap_usable();
    if options.isolate && !isolated {
        eprintln!(
            "timewarp: warning: bwrap is unavailable; absolute paths into {} will reach \
             the real files",
            target.display()
        );
    }

    if isolated && !command_exists(program, work) && !command_exists(program, target) {
        eprintln!(
            "timewarp: cannot execute {}: command not found",
            program.to_string_lossy()
        );
        return Ok(127);
    }

    let mut command = if isolated {
        let mut command = Command::new("bwrap");
        command
            .args(["--die-with-parent", "--unshare-pid"])
            .args(["--dev-bind", "/", "/", "--proc", "/proc"])
            .arg("--bind")
            .arg(work)
            .arg(target)
            .arg("--chdir")
            .arg(target)
            .arg("--")
            .arg(program)
            .args(args)
            .env("PWD", target);
        command
    } else {
        let mut command = Command::new(program);
        command.args(args).current_dir(work).env("PWD", work);
        command
    };
    command
        .env_remove("OLDPWD")
        .env("TIMEWARP_SANDBOX", work)
        .env("TIMEWARP_TARGET", target);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            eprintln!(
                "timewarp: cannot execute {}: {err}",
                program.to_string_lossy()
            );
            return Ok(if err.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            });
        }
    };

    let mut forwarded = false;
    loop {
        if let Some(status) = child.try_wait().context("waiting for the command")? {
            return Ok(exit_code(status));
        }
        // SIGINT/SIGQUIT from a terminal already reach the child's process
        // group; the other two are usually aimed at us alone.
        if let Some(signal @ (SIGTERM | SIGHUP)) = interrupts.received()
            && !forwarded
        {
            forwarded = true;
            // SAFETY: the child has not been reaped, so its pid is still ours.
            unsafe { libc::kill(child.id() as libc::pid_t, signal) };
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether `program` can be found the way `execvp` would look for it. `bwrap`
/// reports a missing command as a generic failure, so check up front.
fn command_exists(program: &std::ffi::OsStr, cwd: &Path) -> bool {
    if program.as_encoded_bytes().contains(&b'/') {
        return cwd.join(program).exists();
    }
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    std::env::split_paths(&path).any(|dir| cwd.join(dir).join(program).is_file())
}

/// Fields that change whenever an entry is written, replaced or re-permissioned.
fn untouched(a: &Entry, b: &Entry) -> bool {
    a.kind == b.kind
        && a.ino == b.ino
        && a.mode == b.mode
        && a.size == b.size
        && a.mtime == b.mtime
        && a.ctime == b.ctime
}

fn complete(tree: Tree, what: &str) -> Result<Tree> {
    if let Some(first) = tree.errors.first() {
        bail!(
            "could not read all of {what} ({} errors, first: {first})",
            tree.errors.len()
        );
    }
    Ok(tree)
}

/// Changes the command made in `work`, relative to the state at clone time.
///
/// `original` is the real directory as scanned before cloning and `pristine` is
/// the clone before the command ran.
fn compute_changes(
    target: &Path,
    work: &Path,
    original: &Tree,
    pristine: &Tree,
    after: &Tree,
) -> Result<Vec<Change>> {
    let mut changes: Vec<Change> = pristine
        .entries
        .iter()
        .filter(|(path, _)| !after.entries.contains_key(*path))
        .map(|(path, entry)| Change {
            path: path.clone(),
            kind: ChangeKind::Removed,
            reasons: Vec::new(),
            old: Some(original.entries.get(path).unwrap_or(entry).clone()),
            new: None,
        })
        .collect();

    let rest: Vec<Option<Change>> = after
        .entries
        .par_iter()
        .map(|(path, new)| -> Result<Option<Change>> {
            let Some(before) = pristine.entries.get(path) else {
                return Ok(Some(Change {
                    path: path.clone(),
                    kind: ChangeKind::Added,
                    reasons: Vec::new(),
                    old: None,
                    new: Some(new.clone()),
                }));
            };
            if untouched(before, new) {
                return Ok(None);
            }
            let old = original.entries.get(path).unwrap_or(before);
            let real = target.join(path);
            let stable = Entry::read(&real).is_ok_and(|now| untouched(&now, old));
            let reasons = if stable {
                diff::compare_entries(&real, old, &work.join(path), new, false)?
            } else if new.kind == Kind::Dir && old.kind == Kind::Dir {
                // Directory timestamps move with their children.
                if old.mode != new.mode {
                    vec![Reason::Mode]
                } else {
                    Vec::new()
                }
            } else {
                // The real file changed under us: keep it in the change set so
                // that a commit reports the conflict.
                vec![Reason::Content]
            };
            Ok((!reasons.is_empty()).then(|| Change {
                path: path.clone(),
                kind: ChangeKind::Modified,
                reasons,
                old: Some(old.clone()),
                new: Some(new.clone()),
            }))
        })
        .collect::<Result<_>>()?;

    changes.extend(rest.into_iter().flatten());
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(changes)
}

/// Fail before touching anything if the real directory no longer matches the
/// state the sandbox was cloned from.
fn check_conflicts(target: &Path, changes: &[Change]) -> Result<()> {
    let mut conflicts = Vec::new();
    for change in changes {
        // A concurrently introduced symlink in the parent chain could redirect
        // writes outside the target.
        let redirected = change
            .path
            .ancestors()
            .skip(1)
            .filter(|a| !a.as_os_str().is_empty())
            .any(|ancestor| {
                let replaced_by_us = changes
                    .iter()
                    .any(|c| c.path == ancestor && c.reasons.contains(&Reason::Type));
                !replaced_by_us
                    && fs::symlink_metadata(target.join(ancestor))
                        .is_ok_and(|m| m.file_type().is_symlink())
            });
        let now = Entry::read(&target.join(&change.path)).ok();
        let ok = match (&change.old, &now) {
            (None, None) => true,
            (Some(old), Some(now)) if old.kind == Kind::Dir => {
                now.kind == Kind::Dir && now.ino == old.ino && now.mode == old.mode
            }
            (Some(old), Some(now)) => untouched(old, now),
            _ => false,
        };
        if redirected || !ok {
            conflicts.push(display_path(&change.path));
        }
    }
    if !conflicts.is_empty() {
        conflicts.truncate(10);
        bail!(
            "these paths changed in {} while the sandbox was running: {}",
            target.display(),
            conflicts.join(", ")
        );
    }
    Ok(())
}

/// Reversible filesystem operations performed during a commit.
enum Undo {
    /// Move a newly placed entry back into the sandbox.
    Return {
        placed: PathBuf,
        source: PathBuf,
    },
    Restore {
        backup: PathBuf,
        path: PathBuf,
    },
    RemoveDir(PathBuf),
    CreateDir {
        path: PathBuf,
        mode: u32,
    },
    SetMode {
        path: PathBuf,
        mode: u32,
    },
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("chmod {}", path.display()))
}

/// Move a non-directory, atomically replacing `to`. Across devices or
/// subvolumes the entry is staged next to the destination first.
fn move_entry(from: &Path, to: &Path) -> Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let stage = to
                .parent()
                .context("destination has no parent")?
                .join(format!(
                    ".timewarp-stage-{}-{}",
                    std::process::id(),
                    COUNTER.fetch_add(1, Ordering::Relaxed)
                ));
            let staged = cp_reflink(from, &stage).and_then(|()| {
                fs::rename(&stage, to).with_context(|| format!("replace {}", to.display()))
            });
            if staged.is_err() {
                let _ = fs::remove_file(&stage);
            }
            staged?;
            fs::remove_file(from).with_context(|| format!("remove {}", from.display()))
        }
        Err(err) => {
            Err(err).with_context(|| format!("move {} to {}", from.display(), to.display()))
        }
    }
}

/// Keep a restorable copy of a non-directory without disturbing the original.
fn back_up(path: &Path, backup: &Path) -> Result<()> {
    if fs::hard_link(path, backup).is_ok() {
        return Ok(());
    }
    cp_reflink(path, backup)
}

struct Commit<'a> {
    target: &'a Path,
    work: &'a Path,
    backups: PathBuf,
    journal: Vec<Undo>,
}

impl Commit<'_> {
    fn next_backup(&self) -> PathBuf {
        self.backups.join(self.journal.len().to_string())
    }

    /// Allow modifications inside a read-only directory until the commit ends.
    fn unlock_parent(&mut self, path: &Path) -> Result<()> {
        let Some(parent) = path.parent() else {
            return Ok(());
        };
        let meta = fs::symlink_metadata(parent)
            .with_context(|| format!("cannot access {}", parent.display()))?;
        let mode = meta.mode() & 0o7777;
        if mode & 0o200 == 0 {
            set_mode(parent, mode | 0o200)?;
            self.journal.push(Undo::SetMode {
                path: parent.to_path_buf(),
                mode,
            });
        }
        Ok(())
    }

    fn remove(&mut self, change: &Change) -> Result<()> {
        let Some(old) = &change.old else {
            return Ok(());
        };
        let path = self.target.join(&change.path);
        self.unlock_parent(&path)?;
        if old.kind == Kind::Dir {
            fs::remove_dir(&path).with_context(|| format!("remove {}", path.display()))?;
            self.journal.push(Undo::CreateDir {
                path,
                mode: old.mode,
            });
        } else {
            let backup = self.next_backup();
            back_up(&path, &backup)?;
            fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
            self.journal.push(Undo::Restore { backup, path });
        }
        Ok(())
    }

    fn place(&mut self, change: &Change) -> Result<()> {
        let Some(new) = &change.new else {
            return Ok(());
        };
        let path = self.target.join(&change.path);
        let source = self.work.join(&change.path);
        if new.kind == Kind::Dir {
            // Mode-only changes are applied after all content is in place.
            if change.kind == ChangeKind::Added || change.reasons.contains(&Reason::Type) {
                self.unlock_parent(&path)?;
                fs::create_dir(&path).with_context(|| format!("create {}", path.display()))?;
                self.journal.push(Undo::RemoveDir(path));
            }
            return Ok(());
        }
        self.unlock_parent(&path)?;
        let replacing =
            change.kind == ChangeKind::Modified && !change.reasons.contains(&Reason::Type);
        if replacing {
            let backup = self.next_backup();
            back_up(&path, &backup)?;
            self.journal.push(Undo::Restore {
                backup,
                path: path.clone(),
            });
        }
        move_entry(&source, &path)?;
        self.journal.push(Undo::Return {
            placed: path,
            source,
        });
        Ok(())
    }

    fn apply(&mut self, changes: &[Change]) -> Result<()> {
        // Deepest first, so directories are empty by the time they are removed.
        for change in changes.iter().rev() {
            if change.kind == ChangeKind::Removed || change.reasons.contains(&Reason::Type) {
                self.remove(change)?;
            }
        }
        // Parents first.
        for change in changes {
            self.place(change)?;
        }
        for change in changes.iter().rev() {
            let Some(new) = change.new.as_ref().filter(|n| n.kind == Kind::Dir) else {
                continue;
            };
            let path = self.target.join(&change.path);
            let previous = fs::symlink_metadata(&path)?.mode() & 0o7777;
            set_mode(&path, new.mode)?;
            self.journal.push(Undo::SetMode {
                path,
                mode: previous,
            });
        }
        Ok(())
    }

    /// Undo everything, returning descriptions of the steps that failed.
    fn roll_back(&mut self) -> Vec<String> {
        let mut failures = Vec::new();
        while let Some(step) = self.journal.pop() {
            let result = match &step {
                Undo::Return { placed, source } => move_entry(placed, source),
                Undo::Restore { backup, path } => move_entry(backup, path),
                Undo::RemoveDir(path) => {
                    fs::remove_dir(path).with_context(|| format!("remove {}", path.display()))
                }
                Undo::CreateDir { path, mode } => fs::create_dir(path)
                    .with_context(|| format!("create {}", path.display()))
                    .and_then(|()| set_mode(path, *mode)),
                Undo::SetMode { path, mode } => set_mode(path, *mode),
            };
            if let Err(err) = result {
                failures.push(format!("{err:#}"));
            }
        }
        failures
    }
}

/// Apply `changes` from `work` onto `target` as a transaction: either every
/// change lands or the target is rolled back.
fn commit(target: &Path, session: &mut Session, changes: &[Change]) -> Result<()> {
    check_conflicts(target, changes)?;
    let work = session.work();
    let backups = session.dir.join("backup");
    fs::create_dir(&backups).context("cannot create the backup directory")?;
    // The command may have left read-only directories in the sandbox.
    make_writable(&work);
    let mut transaction = Commit {
        target,
        work: &work,
        backups,
        journal: Vec::new(),
    };
    if let Err(err) = transaction.apply(changes) {
        let failures = transaction.roll_back();
        if failures.is_empty() {
            return Err(err.context("commit failed; the directory was rolled back"));
        }
        // The backups are now the only copy of some originals.
        session.keep = true;
        return Err(err.context(format!(
            "commit failed and rollback was incomplete ({}); originals are in {}",
            failures.join("; "),
            session.dir.join("backup").display()
        )));
    }
    Ok(())
}

fn print_changes(changes: &[Change], palette: Palette) {
    for change in changes.iter().take(MAX_LISTED_CHANGES) {
        eprintln!("  {}", change.render(palette));
    }
    if changes.len() > MAX_LISTED_CHANGES {
        eprintln!("  ... and {} more", changes.len() - MAX_LISTED_CHANGES);
    }
}

/// Block until stdin has a line, returning `false` if a signal arrives first.
/// The signal handlers restart reads, so a plain `read_line` would ignore
/// Ctrl-C.
fn wait_for_input(interrupts: &Interrupts) -> bool {
    let mut stdin = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    while interrupts.received().is_none() {
        // SAFETY: one valid pollfd is passed with a matching count.
        if unsafe { libc::poll(&mut stdin, 1, 100) } > 0 {
            return true;
        }
    }
    false
}

fn ask_to_commit(
    target: &Path,
    work: &Path,
    changes: &[Change],
    palette: Palette,
    interrupts: &Interrupts,
) -> Result<bool> {
    loop {
        eprint!(
            "timewarp: apply these changes to {}? [y/N/d=diff] ",
            target.display()
        );
        std::io::stderr().flush()?;
        if !wait_for_input(interrupts) {
            eprintln!();
            return Ok(false);
        }
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer)? == 0 {
            return Ok(false);
        }
        match answer.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "d" | "diff" => {
                for change in changes {
                    if let Some(lines) = diff::content_diff(target, work, change)? {
                        for line in lines {
                            eprintln!("{}", line.render(palette));
                        }
                    }
                }
            }
            _ => return Ok(false),
        }
    }
}

/// Run a command in a disposable clone of `options.dir` and return the exit
/// code `timewarp` should finish with.
pub fn run(options: &RunOptions) -> Result<u8> {
    let target = validate_target(&options.dir)?;
    let palette = Palette::stderr();
    let interrupts = Interrupts::install()?;
    let mut session = open_session(&target)?;
    let work = session.work();

    let started = Instant::now();
    // Scanned before cloning, so edits made during the clone count as conflicts.
    let original = complete(diff::scan(&target, false)?, "the directory")?;
    cp_reflink(&target.join("."), &work)?;
    let pristine = complete(diff::scan(&work, false)?, "the clone")?;
    eprintln!(
        "timewarp: cloned {} ({} entries) in {:.0?}",
        target.display(),
        pristine.entries.len(),
        started.elapsed()
    );

    if let Some(signal) = interrupts.received() {
        bail!("interrupted by signal {signal} before the command started");
    }
    let code = run_command(options, &target, &work, &interrupts)?;
    let interrupted = interrupts.received();
    let failed = code != 0 || interrupted.is_some();

    let changes = match diff::scan(&work, false)
        .and_then(|tree| complete(tree, "the sandbox"))
        .and_then(|after| compute_changes(&target, &work, &original, &pristine, &after))
    {
        Ok(changes) => changes,
        Err(err) => {
            session.keep = true;
            return Err(err.context(format!("sandbox kept at {}", work.display())));
        }
    };

    let stats = Stats::of(&changes);
    eprintln!("timewarp: command exited {code}; {}", stats.summary());
    print_changes(&changes, palette);

    let apply = if changes.is_empty() {
        false
    } else if failed {
        if options.decision == Decision::Commit {
            eprintln!("timewarp: not committing because the command did not succeed");
        }
        false
    } else {
        match options.decision {
            Decision::Commit => true,
            Decision::Vaporize => false,
            Decision::Ask => {
                std::io::stdin().is_terminal()
                    && std::io::stderr().is_terminal()
                    && ask_to_commit(&target, &work, &changes, palette, &interrupts)?
            }
        }
    };

    if apply {
        if let Err(err) = commit(&target, &mut session, &changes) {
            session.keep = true;
            return Err(err.context(format!("sandbox kept at {}", session.dir.display())));
        }
        eprintln!(
            "timewarp: {} {} change(s) to {}",
            palette.green("committed"),
            changes.len(),
            target.display()
        );
    }

    if failed && options.keep_on_fail {
        session.keep = true;
        eprintln!(
            "timewarp: sandbox kept for inspection at {}",
            work.display()
        );
    } else if !apply {
        eprintln!(
            "timewarp: {} sandbox; {} is untouched",
            palette.cyan("vaporized"),
            target.display()
        );
    }
    Ok(match interrupted {
        Some(signal) if code == 0 => 128u8.saturating_add(signal as u8),
        _ => code,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Target and sandbox trees plus the changes between them.
    fn staged(edit: impl FnOnce(&Path)) -> (TempDir, Session, Vec<Change>) {
        let root = TempDir::new().unwrap();
        let target = root.path().join("target");
        fs::create_dir_all(target.join("dir/sub")).unwrap();
        fs::write(target.join("keep"), "keep").unwrap();
        fs::write(target.join("edit"), "old").unwrap();
        fs::write(target.join("dir/sub/gone"), "gone").unwrap();
        fs::write(target.join("shape"), "file").unwrap();

        let session = Session::create(&root.path().join("sessions")).unwrap();
        let original = diff::scan(&target, false).unwrap();
        cp_reflink(&target.join("."), &session.work()).unwrap();
        let pristine = diff::scan(&session.work(), false).unwrap();
        edit(&session.work());
        let after = diff::scan(&session.work(), false).unwrap();
        let changes =
            compute_changes(&target, &session.work(), &original, &pristine, &after).unwrap();
        (root, session, changes)
    }

    fn standard_edit(work: &Path) {
        fs::write(work.join("edit"), "new").unwrap();
        fs::remove_dir_all(work.join("dir")).unwrap();
        fs::remove_file(work.join("shape")).unwrap();
        fs::create_dir(work.join("shape")).unwrap();
        fs::write(work.join("shape/inner"), "inner").unwrap();
    }

    #[test]
    fn commit_applies_every_kind_of_change() {
        let (root, mut session, changes) = staged(standard_edit);
        let target = root.path().join("target");
        commit(&target, &mut session, &changes).unwrap();
        assert_eq!(fs::read_to_string(target.join("edit")).unwrap(), "new");
        assert_eq!(
            fs::read_to_string(target.join("shape/inner")).unwrap(),
            "inner"
        );
        assert!(!target.join("dir").exists());
        assert!(target.join("keep").exists());
    }

    #[test]
    fn rewriting_identical_content_is_not_a_change() {
        let (_root, _session, changes) = staged(|work| {
            fs::write(work.join("edit"), "old").unwrap();
        });
        assert!(changes.is_empty(), "{changes:?}");
    }

    #[test]
    fn concurrent_edit_blocks_the_whole_commit() {
        let (root, mut session, changes) = staged(standard_edit);
        let target = root.path().join("target");
        fs::write(target.join("edit"), "someone else").unwrap();
        let err = commit(&target, &mut session, &changes).unwrap_err();
        assert!(format!("{err:#}").contains("edit"), "{err:#}");
        assert!(target.join("dir/sub/gone").exists());
        assert_eq!(fs::read_to_string(target.join("shape")).unwrap(), "file");
    }

    #[test]
    fn failed_commit_rolls_back() {
        let (root, mut session, changes) = staged(standard_edit);
        let target = root.path().join("target");
        let before = diff::scan(&target, false).unwrap();
        // Sabotage the last placement so earlier steps have to be undone.
        fs::remove_file(session.work().join("shape/inner")).unwrap();
        let err = commit(&target, &mut session, &changes).unwrap_err();
        assert!(format!("{err:#}").contains("rolled back"), "{err:#}");
        let after = diff::scan(&target, false).unwrap();
        assert_eq!(
            before.entries.keys().collect::<Vec<_>>(),
            after.entries.keys().collect::<Vec<_>>()
        );
        assert_eq!(fs::read_to_string(target.join("edit")).unwrap(), "old");
        assert_eq!(fs::read_to_string(target.join("shape")).unwrap(), "file");
        assert_eq!(
            fs::read_to_string(target.join("dir/sub/gone")).unwrap(),
            "gone"
        );
    }

    #[test]
    fn removes_read_only_trees() {
        let root = TempDir::new().unwrap();
        let dir = root.path().join("ro");
        fs::create_dir_all(dir.join("inner")).unwrap();
        fs::write(dir.join("inner/file"), "x").unwrap();
        set_mode(&dir.join("inner"), 0o500).unwrap();
        set_mode(&dir, 0o500).unwrap();
        remove_tree(&dir).unwrap();
        assert!(!dir.exists());
    }
}
