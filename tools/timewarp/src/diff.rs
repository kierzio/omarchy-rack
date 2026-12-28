//! Parallel directory tree diffing based on metadata and BLAKE3 content hashes.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use serde::Serialize;
use similar::{ChangeTag, TextDiff};
use walkdir::WalkDir;

use crate::util::{Palette, display_path, sanitize};

/// Largest file for which a line-by-line diff is rendered.
pub const MAX_TEXT_DIFF_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

/// Metadata of one tree entry. Symlinks are never followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    /// Permission bits including setuid/setgid/sticky.
    pub mode: u32,
    pub size: u64,
    /// Modification time (seconds, nanoseconds).
    pub mtime: (i64, i64),
    /// Status change time; userspace cannot forge it.
    pub ctime: (i64, i64),
    pub ino: u64,
    pub rdev: u64,
    pub target: Option<PathBuf>,
}

impl Entry {
    pub fn read(path: &Path) -> std::io::Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        let file_type = meta.file_type();
        let kind = if file_type.is_symlink() {
            Kind::Symlink
        } else if file_type.is_dir() {
            Kind::Dir
        } else if file_type.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        Ok(Self {
            kind,
            mode: meta.mode() & 0o7777,
            size: meta.size(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
            ino: meta.ino(),
            rdev: meta.rdev(),
            target: match kind {
                Kind::Symlink => Some(fs::read_link(path)?),
                _ => None,
            },
        })
    }
}

/// A scanned directory tree, keyed by path relative to its root.
#[derive(Debug, Default)]
pub struct Tree {
    pub entries: BTreeMap<PathBuf, Entry>,
    /// Entries that could not be read. A non-empty list means the scan is partial.
    pub errors: Vec<String>,
    /// Directories not descended into because they are on another filesystem
    /// (mount points and nested subvolumes).
    pub boundaries: Vec<PathBuf>,
}

/// Scan `root`. With `one_file_system`, mount points and nested Btrfs
/// subvolumes are listed but not entered (matching snapshot semantics).
pub fn scan(root: &Path, one_file_system: bool) -> Result<Tree> {
    let root_meta =
        fs::metadata(root).with_context(|| format!("cannot access {}", root.display()))?;
    let mut tree = Tree::default();
    if !root_meta.is_dir() {
        let resolved = fs::canonicalize(root)?;
        tree.entries.insert(PathBuf::new(), Entry::read(&resolved)?);
        return Ok(tree);
    }
    let walker = WalkDir::new(root)
        .min_depth(1)
        .follow_root_links(true)
        .same_file_system(one_file_system);
    for item in walker {
        let item = match item {
            Ok(item) => item,
            Err(err) => {
                tree.errors.push(err.to_string());
                continue;
            }
        };
        let relative = item
            .path()
            .strip_prefix(root)
            .context("walked outside of the scan root")?
            .to_path_buf();
        match Entry::read(item.path()) {
            Ok(entry) => {
                if one_file_system
                    && entry.kind == Kind::Dir
                    && fs::symlink_metadata(item.path()).is_ok_and(|m| m.dev() != root_meta.dev())
                {
                    tree.boundaries.push(relative.clone());
                }
                tree.entries.insert(relative, entry);
            }
            Err(err) => tree
                .errors
                .push(format!("{}: {err}", item.path().display())),
        }
    }
    Ok(tree)
}

/// Streaming BLAKE3 hash of a file's content.
pub fn hash_file(path: &Path) -> Result<blake3::Hash> {
    let context = || format!("cannot read {}", path.display());
    let mut file = File::open(path).with_context(context)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 128 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buffer[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e).with_context(context),
        }
    }
    Ok(hasher.finalize())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Added,
    Removed,
    Modified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    Type,
    Content,
    Mode,
    Target,
    Mtime,
}

#[derive(Debug, Clone)]
pub struct Change {
    pub path: PathBuf,
    pub kind: ChangeKind,
    pub reasons: Vec<Reason>,
    pub old: Option<Entry>,
    pub new: Option<Entry>,
}

impl Change {
    /// Change in regular file bytes caused by this entry.
    pub fn byte_delta(&self) -> i64 {
        let size = |e: &Option<Entry>| {
            e.as_ref()
                .filter(|e| e.kind == Kind::File)
                .map_or(0, |e| e.size as i64)
        };
        size(&self.new) - size(&self.old)
    }

    pub fn entry_kind(&self) -> Kind {
        self.new
            .as_ref()
            .or(self.old.as_ref())
            .map_or(Kind::Other, |e| e.kind)
    }

    /// One line summary such as `M src/main.rs (content)`.
    pub fn render(&self, palette: Palette) -> String {
        let mut name = if self.path.as_os_str().is_empty() {
            ".".to_string()
        } else {
            display_path(&self.path)
        };
        if self.entry_kind() == Kind::Dir {
            name.push('/');
        }
        match self.kind {
            ChangeKind::Added => palette.green(&format!("A {name}")),
            ChangeKind::Removed => palette.red(&format!("D {name}")),
            ChangeKind::Modified => {
                let why: Vec<String> = self
                    .reasons
                    .iter()
                    .map(|r| format!("{r:?}").to_lowercase())
                    .collect();
                format!(
                    "{} {}",
                    palette.yellow(&format!("M {name}")),
                    palette.dim(&format!("({})", why.join(", ")))
                )
            }
        }
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct Stats {
    pub added: usize,
    pub removed: usize,
    pub modified: usize,
    pub bytes_added: u64,
    pub bytes_removed: u64,
    pub net_bytes: i64,
}

impl Stats {
    pub fn of(changes: &[Change]) -> Self {
        let mut stats = Self::default();
        for change in changes {
            match change.kind {
                ChangeKind::Added => stats.added += 1,
                ChangeKind::Removed => stats.removed += 1,
                ChangeKind::Modified => stats.modified += 1,
            }
            let delta = change.byte_delta();
            if delta >= 0 {
                stats.bytes_added += delta as u64;
            } else {
                stats.bytes_removed += delta.unsigned_abs();
            }
            stats.net_bytes += delta;
        }
        stats
    }

    pub fn summary(&self) -> String {
        format!(
            "{} added, {} modified, {} removed ({} net)",
            self.added,
            self.modified,
            self.removed,
            crate::util::signed_bytes(self.net_bytes)
        )
    }
}

#[derive(Debug, Default)]
pub struct DiffReport {
    pub changes: Vec<Change>,
    pub errors: Vec<String>,
    pub boundaries: Vec<PathBuf>,
}

/// Compare two entries present on both sides. Content is hashed only when the
/// sizes agree, since different sizes already prove a difference.
pub fn compare_entries(
    old_path: &Path,
    old: &Entry,
    new_path: &Path,
    new: &Entry,
    compare_mtime: bool,
) -> Result<Vec<Reason>> {
    let mut reasons = Vec::new();
    if old.kind != new.kind {
        reasons.push(Reason::Type);
        return Ok(reasons);
    }
    match old.kind {
        Kind::File => {
            if old.size != new.size || hash_file(old_path)? != hash_file(new_path)? {
                reasons.push(Reason::Content);
            }
        }
        Kind::Symlink => {
            if old.target != new.target {
                reasons.push(Reason::Target);
            }
        }
        Kind::Other => {
            if old.rdev != new.rdev {
                reasons.push(Reason::Content);
            }
        }
        Kind::Dir => {}
    }
    // Symlink permissions are meaningless on Linux.
    if old.kind != Kind::Symlink && old.mode != new.mode {
        reasons.push(Reason::Mode);
    }
    if compare_mtime && old.kind == Kind::File && old.mtime != new.mtime {
        reasons.push(Reason::Mtime);
    }
    Ok(reasons)
}

fn join(root: &Path, relative: &Path) -> PathBuf {
    // `join("")` would append a trailing slash, which breaks plain files.
    if relative.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    }
}

/// Diff tree `a` (old) against tree `b` (new).
pub fn diff_paths(a: &Path, b: &Path) -> Result<DiffReport> {
    let is_dir = |p: &Path| -> Result<bool> {
        Ok(fs::metadata(p)
            .with_context(|| format!("cannot access {}", p.display()))?
            .is_dir())
    };
    if is_dir(a)? != is_dir(b)? {
        bail!("cannot compare a directory with a non-directory");
    }
    let (left, right) = rayon::join(|| scan(a, true), || scan(b, true));
    let (left, right) = (left?, right?);

    let mut report = DiffReport {
        errors: left.errors.iter().chain(&right.errors).cloned().collect(),
        boundaries: left
            .boundaries
            .iter()
            .chain(&right.boundaries)
            .cloned()
            .collect(),
        ..DiffReport::default()
    };
    report.boundaries.sort();
    report.boundaries.dedup();

    for (path, old) in &left.entries {
        if !right.entries.contains_key(path) {
            report.changes.push(Change {
                path: path.clone(),
                kind: ChangeKind::Removed,
                reasons: Vec::new(),
                old: Some(old.clone()),
                new: None,
            });
        }
    }

    let compared: Vec<Result<Option<Change>>> = right
        .entries
        .par_iter()
        .map(|(path, new)| {
            let Some(old) = left.entries.get(path) else {
                return Ok(Some(Change {
                    path: path.clone(),
                    kind: ChangeKind::Added,
                    reasons: Vec::new(),
                    old: None,
                    new: Some(new.clone()),
                }));
            };
            let reasons = compare_entries(&join(a, path), old, &join(b, path), new, true)?;
            Ok((!reasons.is_empty()).then(|| Change {
                path: path.clone(),
                kind: ChangeKind::Modified,
                reasons,
                old: Some(old.clone()),
                new: Some(new.clone()),
            }))
        })
        .collect();

    for result in compared {
        match result {
            Ok(Some(change)) => report.changes.push(change),
            Ok(None) => {}
            Err(err) => report.errors.push(format!("{err:#}")),
        }
    }
    report.changes.sort_by(|x, y| x.path.cmp(&y.path));
    Ok(report)
}

/// A rendered line of a unified diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffLine {
    Header(String),
    Hunk(String),
    Added(String),
    Removed(String),
    Context(String),
    Note(String),
}

impl DiffLine {
    pub fn render(&self, palette: Palette) -> String {
        match self {
            Self::Header(t) => palette.bold(t),
            Self::Hunk(t) => palette.cyan(t),
            Self::Added(t) => palette.green(&format!("+{t}")),
            Self::Removed(t) => palette.red(&format!("-{t}")),
            Self::Context(t) => format!(" {t}"),
            Self::Note(t) => palette.dim(t),
        }
    }
}

enum Text {
    Utf8(String),
    Skipped(&'static str),
}

fn load_text(path: &Path) -> Result<Text> {
    let meta = fs::metadata(path).with_context(|| format!("cannot access {}", path.display()))?;
    if !meta.is_file() {
        return Ok(Text::Skipped("not a regular file"));
    }
    if meta.len() > MAX_TEXT_DIFF_BYTES {
        return Ok(Text::Skipped("file too large for a line diff"));
    }
    let bytes = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    if bytes.contains(&0) {
        return Ok(Text::Skipped("binary file"));
    }
    Ok(match String::from_utf8(bytes) {
        Ok(text) => Text::Utf8(text),
        Err(_) => Text::Skipped("not valid UTF-8"),
    })
}

/// Unified line diff (3 lines of context) between two text files.
pub fn unified_diff(old: &Path, new: &Path, label: &str) -> Result<Vec<DiffLine>> {
    let label = sanitize(label);
    let (old_text, new_text) = match (load_text(old)?, load_text(new)?) {
        (Text::Utf8(a), Text::Utf8(b)) => (a, b),
        (Text::Skipped(why), _) | (_, Text::Skipped(why)) => {
            return Ok(vec![DiffLine::Note(format!("{label}: {why}"))]);
        }
    };
    let diff = TextDiff::from_lines(&old_text, &new_text);
    let mut lines = vec![
        DiffLine::Header(format!("--- a/{label}")),
        DiffLine::Header(format!("+++ b/{label}")),
    ];
    for hunk in diff.unified_diff().context_radius(3).iter_hunks() {
        lines.push(DiffLine::Hunk(hunk.header().to_string()));
        for change in hunk.iter_changes() {
            let text = sanitize(change.value().trim_end_matches(['\n', '\r']));
            lines.push(match change.tag() {
                ChangeTag::Insert => DiffLine::Added(text),
                ChangeTag::Delete => DiffLine::Removed(text),
                ChangeTag::Equal => DiffLine::Context(text),
            });
        }
    }
    Ok(lines)
}

/// Line diff for a modified file in a report rooted at `a` and `b`.
pub fn content_diff(a: &Path, b: &Path, change: &Change) -> Result<Option<Vec<DiffLine>>> {
    if change.kind != ChangeKind::Modified || !change.reasons.contains(&Reason::Content) {
        return Ok(None);
    }
    if change.entry_kind() != Kind::File {
        return Ok(None);
    }
    let label = if change.path.as_os_str().is_empty() {
        b.to_string_lossy().into_owned()
    } else {
        change.path.to_string_lossy().into_owned()
    };
    unified_diff(&join(a, &change.path), &join(b, &change.path), &label).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tempfile::TempDir;

    fn kinds(report: &DiffReport) -> Vec<(String, ChangeKind)> {
        report
            .changes
            .iter()
            .map(|c| (c.path.display().to_string(), c.kind))
            .collect()
    }

    fn write_both(a: &TempDir, b: &TempDir, name: &str, x: &str, y: &str) {
        fs::write(a.path().join(name), x).unwrap();
        fs::write(b.path().join(name), y).unwrap();
        let time = fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH);
        for dir in [a, b] {
            File::options()
                .write(true)
                .open(dir.path().join(name))
                .unwrap()
                .set_times(time)
                .unwrap();
        }
    }

    #[test]
    fn detects_added_removed_modified() {
        let (a, b) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        write_both(&a, &b, "same", "x", "x");
        write_both(&a, &b, "same-size", "aaaa", "bbbb");
        fs::write(a.path().join("gone"), "1").unwrap();
        fs::create_dir(b.path().join("new")).unwrap();
        fs::write(b.path().join("new/file"), "22").unwrap();

        let report = diff_paths(a.path(), b.path()).unwrap();
        assert!(report.errors.is_empty());
        assert_eq!(
            kinds(&report),
            vec![
                ("gone".into(), ChangeKind::Removed),
                ("new".into(), ChangeKind::Added),
                ("new/file".into(), ChangeKind::Added),
                ("same-size".into(), ChangeKind::Modified),
            ]
        );
        let stats = Stats::of(&report.changes);
        assert_eq!((stats.bytes_added, stats.bytes_removed), (2, 1));
    }

    #[test]
    fn detects_mode_symlink_and_type_changes() {
        let (a, b) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        write_both(&a, &b, "mode", "x", "x");
        fs::set_permissions(b.path().join("mode"), fs::Permissions::from_mode(0o700)).unwrap();
        symlink("one", a.path().join("link")).unwrap();
        symlink("two", b.path().join("link")).unwrap();
        fs::write(a.path().join("shape"), "x").unwrap();
        fs::create_dir(b.path().join("shape")).unwrap();

        let report = diff_paths(a.path(), b.path()).unwrap();
        let reasons: Vec<_> = report.changes.iter().map(|c| c.reasons.clone()).collect();
        assert_eq!(
            reasons,
            vec![vec![Reason::Target], vec![Reason::Mode], vec![Reason::Type]]
        );
    }

    #[test]
    fn compares_two_single_files() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("a"), "one\ntwo\n").unwrap();
        fs::write(dir.path().join("b"), "one\nTWO\n").unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        let report = diff_paths(&a, &b).unwrap();
        assert_eq!(report.changes.len(), 1);
        let lines = content_diff(&a, &b, &report.changes[0]).unwrap().unwrap();
        assert!(lines.contains(&DiffLine::Removed("two".into())));
        assert!(lines.contains(&DiffLine::Added("TWO".into())));
    }

    #[test]
    fn binary_files_are_not_line_diffed() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("a"), [0u8, 1]).unwrap();
        fs::write(dir.path().join("b"), [0u8, 2]).unwrap();
        let lines = unified_diff(&dir.path().join("a"), &dir.path().join("b"), "bin").unwrap();
        assert_eq!(lines, vec![DiffLine::Note("bin: binary file".into())]);
    }

    #[test]
    fn hashes_match_blake3() {
        let dir = TempDir::new().unwrap();
        let data = vec![7u8; 300_000];
        fs::write(dir.path().join("f"), &data).unwrap();
        assert_eq!(
            hash_file(&dir.path().join("f")).unwrap(),
            blake3::hash(&data)
        );
    }
}
