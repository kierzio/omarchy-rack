//! Btrfs introspection (mountinfo, subvolume listings, disk headroom) and the
//! lifecycle of `timewarp` tagged snapshots.

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::Serialize;

use crate::util::shell_quote;

/// Snapshots live in this directory at the root of the subvolume they capture.
pub const SNAPSHOT_DIR: &str = ".timewarp/snapshots";
const NAME_PREFIX: &str = "tw_";
const TIME_FORMAT: &str = "%Y%m%dT%H%M%SZ";
/// Inode number of the root directory of every Btrfs subvolume.
const SUBVOLUME_ROOT_INODE: u64 = 256;

// ---------------------------------------------------------------- mountinfo

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mount {
    /// Path inside the filesystem that is mounted here (`/@` for a subvolume).
    pub root: String,
    pub mount_point: PathBuf,
    pub fstype: String,
    pub source: String,
    pub options: String,
}

/// Decode the `\ooo` octal escapes used by the kernel in mountinfo.
fn unescape(field: &str) -> Vec<u8> {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && let Some(digits) = bytes.get(i + 1..i + 4)
            && digits.iter().all(|d| (b'0'..=b'7').contains(d))
        {
            let value = digits.iter().fold(0u32, |v, d| v * 8 + u32::from(d - b'0'));
            out.push(value as u8);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

fn unescape_string(field: &str) -> String {
    String::from_utf8_lossy(&unescape(field)).into_owned()
}

/// Parse the contents of `/proc/self/mountinfo`; malformed lines are skipped.
pub fn parse_mountinfo(content: &str) -> Vec<Mount> {
    content
        .lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let mut left = left.split(' ').skip(3);
            let root = unescape_string(left.next()?);
            let mount_point = PathBuf::from(OsString::from_vec(unescape(left.next()?)));
            let options = left.next()?;
            let mut right = right.split(' ');
            let fstype = right.next()?.to_string();
            let source = unescape_string(right.next()?);
            let super_options = right.next().unwrap_or_default();
            Some(Mount {
                root,
                mount_point,
                fstype,
                source,
                options: format!("{options},{super_options}"),
            })
        })
        .collect()
}

pub fn read_mounts() -> Result<Vec<Mount>> {
    let content =
        fs::read_to_string("/proc/self/mountinfo").context("cannot read /proc/self/mountinfo")?;
    Ok(parse_mountinfo(&content))
}

/// The mount that serves `path` (longest prefix; later mounts shadow earlier).
pub fn mount_containing<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.mount_point))
        .max_by_key(|m| m.mount_point.as_os_str().len())
}

// --------------------------------------------------------------- subvolumes

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Subvolume {
    pub id: u64,
    pub generation: u64,
    pub top_level: u64,
    /// Path relative to the top level of the filesystem.
    pub path: String,
    /// Creation time, known for snapshots only.
    pub created: Option<String>,
    pub snapshot: bool,
    pub readonly: bool,
}

/// Parse `btrfs subvolume list [-a] [-s]` output.
pub fn parse_subvolume_list(output: &str) -> Vec<Subvolume> {
    output
        .lines()
        .filter_map(|line| {
            let (fields, path) = line.split_once(" path ")?;
            let tokens: Vec<&str> = fields.split_whitespace().collect();
            let value = |key: &str| {
                tokens
                    .windows(2)
                    .find(|w| w[0] == key)
                    .and_then(|w| w[1].parse::<u64>().ok())
            };
            let created = tokens
                .iter()
                .position(|t| *t == "otime")
                .and_then(|i| Some(format!("{} {}", tokens.get(i + 1)?, tokens.get(i + 2)?)));
            Some(Subvolume {
                id: value("ID")?,
                generation: value("gen")?,
                top_level: tokens
                    .windows(3)
                    .find(|w| w[0] == "top" && w[1] == "level")
                    .and_then(|w| w[2].parse().ok())?,
                path: path.strip_prefix("<FS_TREE>/").unwrap_or(path).to_string(),
                snapshot: created.is_some(),
                created,
                readonly: false,
            })
        })
        .collect()
}

/// Run `btrfs` and capture stdout, retrying through `sudo -n` when the
/// unprivileged attempt fails. Never prompts for a password.
fn btrfs_query(args: &[&OsStr]) -> Result<String> {
    let attempt = |sudo: bool| -> Result<String> {
        let mut command = if sudo {
            let mut c = Command::new("sudo");
            c.args(["-n", "btrfs"]);
            c
        } else {
            Command::new("btrfs")
        };
        let output = command
            .args(args)
            .env("LC_ALL", "C")
            .output()
            .context("cannot run btrfs (is btrfs-progs installed?)")?;
        if !output.status.success() {
            bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    };
    attempt(false).or_else(|first| {
        attempt(true)
            .map_err(|second| first.context(format!("sudo -n fallback also failed: {second:#}")))
    })
}

/// All subvolumes of the filesystem holding `path`, with snapshot and
/// read-only flags merged in.
pub fn list_subvolumes(path: &Path) -> Result<Vec<Subvolume>> {
    let query = |flags: &[&str]| -> Result<Vec<Subvolume>> {
        let mut args: Vec<&OsStr> = vec!["subvolume".as_ref(), "list".as_ref(), "-a".as_ref()];
        args.extend(flags.iter().map(|f| OsStr::new(*f)));
        args.push(path.as_os_str());
        Ok(parse_subvolume_list(&btrfs_query(&args)?))
    };
    let mut all = query(&[])?;
    let snapshots: BTreeMap<u64, Option<String>> = query(&["-s"])?
        .into_iter()
        .map(|s| (s.id, s.created))
        .collect();
    let readonly: Vec<u64> = query(&["-r"])?.into_iter().map(|s| s.id).collect();
    for subvolume in &mut all {
        if let Some(created) = snapshots.get(&subvolume.id) {
            subvolume.snapshot = true;
            subvolume.created = created.clone();
        }
        subvolume.readonly = readonly.contains(&subvolume.id);
    }
    Ok(all)
}

/// Translate a filesystem-relative subvolume path into a reachable path using
/// the mount that exposes the deepest part of it.
pub fn resolve_subvolume_path(mounts: &[Mount], source: &str, subvolume: &str) -> Option<PathBuf> {
    let full = Path::new("/").join(subvolume);
    mounts
        .iter()
        .filter(|m| m.fstype == "btrfs" && m.source == source)
        .filter_map(|m| {
            let rest = full.strip_prefix(&m.root).ok()?;
            let path = if rest.as_os_str().is_empty() {
                m.mount_point.clone()
            } else {
                m.mount_point.join(rest)
            };
            Some((m.root.len(), path))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, path)| path)
}

// ----------------------------------------------------------------- headroom

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Headroom {
    pub total: u64,
    pub used: u64,
    pub available: u64,
}

impl Headroom {
    pub fn percent_free(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            self.available as f64 * 100.0 / self.total as f64
        }
    }
}

pub fn headroom(path: &Path) -> Result<Headroom> {
    let c_path = CString::new(path.as_os_str().as_bytes()).context("path contains a NUL byte")?;
    // SAFETY: an all-zero statvfs is a valid value for the kernel to overwrite.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c_path is NUL terminated and stat is a valid out pointer.
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("statvfs {}", path.display()));
    }
    let block = stat.f_frsize as u64;
    let total = stat.f_blocks as u64 * block;
    Ok(Headroom {
        total,
        used: total.saturating_sub(stat.f_bfree as u64 * block),
        available: stat.f_bavail as u64 * block,
    })
}

// --------------------------------------------------------- tagged snapshots

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaggedSnapshot {
    pub name: String,
    pub label: String,
    pub created: DateTime<Utc>,
    pub path: PathBuf,
    /// Root of the subvolume this snapshot was taken from.
    pub source: PathBuf,
}

pub fn validate_label(label: &str) -> Result<()> {
    let valid = !label.is_empty()
        && label.len() <= 64
        && label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if !valid {
        bail!("label must be 1-64 characters from A-Z a-z 0-9 - _ .");
    }
    Ok(())
}

pub fn snapshot_name(label: &str, at: DateTime<Utc>) -> String {
    format!("{NAME_PREFIX}{}_{label}", at.format(TIME_FORMAT))
}

/// Recover the timestamp and label encoded in a snapshot name.
pub fn parse_snapshot_name(name: &str) -> Option<(DateTime<Utc>, String)> {
    let (time, label) = name.strip_prefix(NAME_PREFIX)?.split_once('_')?;
    let time = NaiveDateTime::parse_from_str(time, TIME_FORMAT).ok()?;
    (!label.is_empty()).then(|| (time.and_utc(), label.to_string()))
}

/// Tagged snapshots stored under each of `sources`, oldest first.
pub fn tagged_snapshots(sources: &[PathBuf]) -> Vec<TaggedSnapshot> {
    let mut found = Vec::new();
    for source in sources {
        let Ok(entries) = fs::read_dir(source.join(SNAPSHOT_DIR)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some((created, label)) = parse_snapshot_name(&name) {
                found.push(TaggedSnapshot {
                    name,
                    label,
                    created,
                    path: entry.path(),
                    source: source.clone(),
                });
            }
        }
    }
    found.sort_by(|a, b| (a.created, &a.name).cmp(&(b.created, &b.name)));
    found.dedup_by(|a, b| a.path == b.path);
    found
}

/// Places that can hold tagged snapshots: every Btrfs mount point plus `extra`.
pub fn snapshot_sources(mounts: &[Mount], extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut sources: Vec<PathBuf> = mounts
        .iter()
        .filter(|m| m.fstype == "btrfs")
        .map(|m| m.mount_point.clone())
        .chain(
            extra
                .iter()
                .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone())),
        )
        .collect();
    sources.sort();
    sources.dedup();
    sources
}

/// How snapshot creation would proceed, or did.
#[derive(Debug, Clone)]
pub struct SnapshotPlan {
    pub source: PathBuf,
    pub destination: PathBuf,
}

impl SnapshotPlan {
    pub fn new(subvolume: &Path, label: &str, at: DateTime<Utc>) -> Result<Self> {
        validate_label(label)?;
        let source = fs::canonicalize(subvolume)
            .with_context(|| format!("cannot access {}", subvolume.display()))?;
        let mounts = read_mounts()?;
        let fstype = mount_containing(&mounts, &source).map(|m| m.fstype.as_str());
        if fstype != Some("btrfs") {
            bail!(
                "{} is not on Btrfs ({})",
                source.display(),
                fstype.unwrap_or("unknown filesystem")
            );
        }
        if fs::metadata(&source)?.ino() != SUBVOLUME_ROOT_INODE {
            bail!("{} is not the root of a Btrfs subvolume", source.display());
        }
        let directory = source.join(SNAPSHOT_DIR);
        let base = snapshot_name(label, at);
        let mut destination = directory.join(&base);
        let mut n = 2;
        while destination.exists() {
            destination = directory.join(format!("{base}.{n}"));
            n += 1;
        }
        Ok(Self {
            source,
            destination,
        })
    }

    /// Shell commands equivalent to [`SnapshotPlan::execute`].
    pub fn commands(&self) -> Vec<String> {
        let quote = |p: &Path| shell_quote(&p.to_string_lossy());
        let directory = self.destination.parent().unwrap_or(&self.source);
        vec![
            format!("mkdir -p -m 755 {}", quote(directory)),
            format!(
                "btrfs subvolume snapshot -r {} {}",
                quote(&self.source),
                quote(&self.destination)
            ),
        ]
    }

    /// Create the read-only snapshot, escalating with `sudo -n` only if the
    /// unprivileged attempt is refused. Returns whether sudo was needed.
    pub fn execute(&self) -> Result<bool> {
        let directory = self
            .destination
            .parent()
            .context("snapshot destination has no parent")?;
        let mut used_sudo = false;
        if let Err(err) = fs::create_dir_all(directory) {
            if err.kind() != std::io::ErrorKind::PermissionDenied {
                return Err(err).with_context(|| format!("create {}", directory.display()));
            }
            sudo(&[
                "install".as_ref(),
                "-d".as_ref(),
                "-m".as_ref(),
                "755".as_ref(),
                directory.parent().unwrap_or(directory).as_os_str(),
                directory.as_os_str(),
            ])?;
            used_sudo = true;
        }
        let args: [&OsStr; 5] = [
            "subvolume".as_ref(),
            "snapshot".as_ref(),
            "-r".as_ref(),
            self.source.as_os_str(),
            self.destination.as_os_str(),
        ];
        let output = Command::new("btrfs")
            .args(args)
            .env("LC_ALL", "C")
            .output()
            .context("cannot run btrfs")?;
        if !output.status.success() {
            let message = String::from_utf8_lossy(&output.stderr);
            if !(message.contains("not permitted") || message.contains("ermission denied")) {
                bail!("btrfs snapshot failed: {}", message.trim());
            }
            let mut with_btrfs: Vec<&OsStr> = vec!["btrfs".as_ref()];
            with_btrfs.extend(args);
            sudo(&with_btrfs)?;
            used_sudo = true;
        }
        Ok(used_sudo)
    }
}

fn sudo(args: &[&OsStr]) -> Result<()> {
    let output = Command::new("sudo")
        .arg("-n")
        .args(args)
        .output()
        .context("cannot run sudo")?;
    if !output.status.success() {
        bail!(
            "root privileges are required and `sudo -n` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------- retention

#[derive(Debug, Serialize)]
pub struct PrunePlan {
    pub keep: Vec<TaggedSnapshot>,
    pub delete: Vec<TaggedSnapshot>,
}

/// Keep the newest `keep` snapshots of each source. Planning only: nothing is
/// deleted.
pub fn plan_prune(snapshots: &[TaggedSnapshot], keep: usize) -> PrunePlan {
    let mut by_source: BTreeMap<&Path, Vec<&TaggedSnapshot>> = BTreeMap::new();
    for snapshot in snapshots {
        by_source
            .entry(&snapshot.source)
            .or_default()
            .push(snapshot);
    }
    let mut plan = PrunePlan {
        keep: Vec::new(),
        delete: Vec::new(),
    };
    for mut group in by_source.into_values() {
        group.sort_by(|a, b| (b.created, &b.name).cmp(&(a.created, &a.name)));
        for (i, snapshot) in group.into_iter().enumerate() {
            if i < keep {
                plan.keep.push(snapshot.clone());
            } else {
                plan.delete.push(snapshot.clone());
            }
        }
    }
    plan
}

impl PrunePlan {
    pub fn commands(&self) -> Vec<String> {
        self.delete
            .iter()
            .map(|s| {
                format!(
                    "sudo btrfs subvolume delete {}",
                    shell_quote(&s.path.to_string_lossy())
                )
            })
            .collect()
    }
}

// ----------------------------------------------------------------- rollback

/// Step-by-step, copy-pasteable rollback guide. `timewarp` never performs a
/// rollback itself.
pub fn rollback_instructions(
    snapshot: &TaggedSnapshot,
    mounts: &[Mount],
    subvolumes: &[Subvolume],
) -> Result<String> {
    let mount = mounts
        .iter()
        .rev()
        .find(|m| m.mount_point == snapshot.source && m.fstype == "btrfs");
    let quoted = |p: &str| shell_quote(p);
    let snapshot_path = quoted(&snapshot.path.to_string_lossy());
    let source = snapshot.source.to_string_lossy();

    // A subvolume that is not a named mount (or is the top level itself) cannot
    // be swapped by renaming; copy files back instead.
    let Some(mount) = mount.filter(|m| m.root != "/") else {
        return Ok(format!(
            "# Restore files from snapshot {name}\n\
             # Preview first (dry run, nothing is written):\n\
             timewarp diff {snapshot_path} {source}\n\
             sudo rsync -aHAXxn --delete --exclude=/.timewarp {from} {to}\n\
             # Then repeat without -n to apply.\n",
            name = snapshot.name,
            from = quoted(&format!("{}/", snapshot.path.display())),
            to = quoted(&format!("{}/", source.trim_end_matches('/'))),
            source = quoted(&source),
        ));
    };

    let subvol = mount.root.trim_start_matches('/');
    let top = "/mnt/timewarp-top";
    let live = quoted(&format!("{top}/{subvol}"));
    let old = format!("{top}/{subvol}.before-{}", Utc::now().format(TIME_FORMAT));
    let relative = snapshot
        .path
        .strip_prefix(&snapshot.source)
        .context("snapshot is not inside its source subvolume")?;
    let mut text = format!(
        "# Roll {source} back to snapshot {name}\n\
         # Review what will change:  timewarp diff {snapshot_path} {quoted_source}\n\
         sudo mkdir -p {top}\n\
         sudo mount -o subvolid=5 {device} {top}\n\
         sudo mv {live} {old_q}\n\
         sudo btrfs subvolume snapshot {from} {live}\n",
        name = snapshot.name,
        quoted_source = quoted(&source),
        device = quoted(&mount.source),
        old_q = quoted(&old),
        from = quoted(&format!("{old}/{}", relative.display())),
    );

    // Snapshots do not include nested subvolumes, so carry them across.
    let prefix = format!("{subvol}/");
    let mut nested: Vec<&str> = subvolumes
        .iter()
        .filter_map(|s| s.path.strip_prefix(&prefix))
        .filter(|p| !p.starts_with(".timewarp/"))
        .collect();
    nested.sort_unstable();
    let mut moved: Vec<&str> = Vec::new();
    for path in nested {
        // Moving a parent subvolume carries its children with it.
        if moved.iter().any(|m| Path::new(path).starts_with(m)) {
            continue;
        }
        moved.push(path);
        let destination = quoted(&format!("{top}/{subvol}/{path}"));
        text.push_str(&format!(
            "# nested subvolume {path}\n\
             sudo rmdir {destination} 2>/dev/null\n\
             sudo mv -T {from} {destination}\n",
            from = quoted(&format!("{old}/{path}")),
        ));
    }
    text.push_str(&format!(
        "sudo umount {top}\n\
         sudo reboot\n\
         \n\
         # Notes\n\
         # - The previous state is preserved in {old_name} (including older\n\
         #   timewarp snapshots). Delete it only once you are satisfied.\n\
         # - If /etc/fstab or the kernel command line selects this subvolume by\n\
         #   subvolid=, change it to subvol=/{subvol} before rebooting.\n\
         # - A separate /boot or ESP is not rolled back; make sure its kernel\n\
         #   matches the modules in the restored snapshot.\n",
        old_name = old.trim_start_matches(&format!("{top}/")),
    ));
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const MOUNTINFO: &str = "\
34 2 0:31 /@ / rw,noatime shared:1 - btrfs /dev/mapper/root rw,compress=zstd:1,subvolid=256,subvol=/@
60 34 0:31 /@home /home rw,noatime shared:152 - btrfs /dev/mapper/root rw,subvolid=257,subvol=/@home
246 31 0:31 / /run/omarchy-boot/top rw,relatime shared:596 - btrfs /dev/mapper/root rw,subvolid=5,subvol=/
99 34 0:40 / /mnt/My\\040Disk rw - ext4 /dev/sda1 rw
garbage line
";

    const LIST: &str = "\
ID 256 gen 732 top level 5 path <FS_TREE>/@
ID 260 gen 55 top level 256 path @/.snapshots
ID 263 gen 55 top level 260 path <FS_TREE>/@/.snapshots/1/snapshot
not a subvolume
";

    fn tagged(source: &str, label: &str, day: u32) -> TaggedSnapshot {
        let created = Utc.with_ymd_and_hms(2026, 1, day, 12, 0, 0).unwrap();
        let name = snapshot_name(label, created);
        TaggedSnapshot {
            path: Path::new(source).join(SNAPSHOT_DIR).join(&name),
            source: source.into(),
            name,
            label: label.into(),
            created,
        }
    }

    #[test]
    fn parses_mountinfo() {
        let mounts = parse_mountinfo(MOUNTINFO);
        assert_eq!(mounts.len(), 4);
        assert_eq!(mounts[0].root, "/@");
        assert_eq!(mounts[0].source, "/dev/mapper/root");
        assert!(mounts[0].options.contains("subvolid=256"));
        assert_eq!(mounts[3].mount_point, Path::new("/mnt/My Disk"));
        let home = mount_containing(&mounts, Path::new("/home/u/x")).unwrap();
        assert_eq!(home.root, "/@home");
    }

    #[test]
    fn parses_subvolume_lists() {
        let list = parse_subvolume_list(LIST);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].path, "@");
        assert_eq!((list[1].id, list[1].top_level), (260, 256));
        assert_eq!(list[2].path, "@/.snapshots/1/snapshot");

        let snaps = parse_subvolume_list(
            "ID 262 gen 17 cgen 17 top level 5 otime 2026-12-13 17:27:42 path <FS_TREE>/@factory\n",
        );
        assert!(snaps[0].snapshot);
        assert_eq!(snaps[0].created.as_deref(), Some("2026-12-13 17:27:42"));
        assert_eq!(snaps[0].top_level, 5);
    }

    #[test]
    fn resolves_subvolume_paths_through_mounts() {
        let mounts = parse_mountinfo(MOUNTINFO);
        let resolve = |p: &str| resolve_subvolume_path(&mounts, "/dev/mapper/root", p);
        assert_eq!(resolve("@"), Some("/".into()));
        assert_eq!(
            resolve("@/.snapshots/1/snapshot"),
            Some("/.snapshots/1/snapshot".into())
        );
        assert_eq!(
            resolve("@factory"),
            Some("/run/omarchy-boot/top/@factory".into())
        );
    }

    #[test]
    fn snapshot_names_round_trip() {
        let at = Utc.with_ymd_and_hms(2026, 3, 4, 5, 6, 7).unwrap();
        let name = snapshot_name("pre_upgrade", at);
        assert_eq!(name, "tw_20260304T050607Z_pre_upgrade");
        assert_eq!(parse_snapshot_name(&name), Some((at, "pre_upgrade".into())));
        assert_eq!(parse_snapshot_name("tw_nonsense"), None);
        assert!(validate_label("ok-1.2_x").is_ok());
        for bad in ["", "a/b", "a b", "$(x)"] {
            assert!(validate_label(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn prune_keeps_newest_per_source() {
        let all = vec![
            tagged("/", "a", 1),
            tagged("/", "b", 2),
            tagged("/", "c", 3),
            tagged("/home", "d", 1),
        ];
        let plan = plan_prune(&all, 2);
        let deleted: Vec<_> = plan.delete.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(deleted, ["a"]);
        assert_eq!(plan.keep.len(), 3);
        assert!(plan.commands()[0].starts_with("sudo btrfs subvolume delete /.timewarp/"));
    }

    #[test]
    fn rollback_moves_nested_subvolumes() {
        let mounts = parse_mountinfo(MOUNTINFO);
        let subvolumes = parse_subvolume_list(LIST);
        let text = rollback_instructions(&tagged("/", "x", 1), &mounts, &subvolumes).unwrap();
        assert!(text.contains("subvolid=5 /dev/mapper/root"));
        assert!(text.contains("sudo mv /mnt/timewarp-top/@ /mnt/timewarp-top/@.before-"));
        assert!(text.contains("/@/.snapshots\n"));
        assert!(!text.contains("# nested subvolume .snapshots/1"));
    }

    #[test]
    fn rollback_of_unmounted_subvolume_uses_rsync() {
        let text = rollback_instructions(&tagged("/srv/data", "x", 1), &[], &[]).unwrap();
        assert!(text.contains("rsync"));
        assert!(!text.contains("reboot"));
    }

    #[test]
    fn headroom_is_consistent() {
        let h = headroom(Path::new("/")).unwrap();
        assert!(h.total >= h.available && h.total >= h.used);
    }
}
