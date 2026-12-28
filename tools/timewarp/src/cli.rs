//! Command line interface and subcommand handlers.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Utc;
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;

use crate::btrfs::{self, Headroom, Mount, Subvolume, TaggedSnapshot};
use crate::diff::{self, Stats};
use crate::sandbox::{self, Decision, RunOptions};
use crate::util::{Palette, display_path, human_bytes, sanitize};
use crate::{hooks, tui};

#[derive(Debug, Parser)]
#[command(
    name = "timewarp",
    version,
    about = "Btrfs time machine and ephemeral copy-on-write sandboxes"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show Btrfs mounts, subvolumes, snapshots and disk headroom
    Status {
        /// Machine readable output
        #[arg(long)]
        json: bool,
    },
    /// List timewarp snapshots, plan pruning, or print rollback steps
    List(ListArgs),
    /// Take a read-only tagged snapshot of a subvolume
    Snap {
        /// Tag (A-Z a-z 0-9 - _ .)
        label: String,
        /// Root of the subvolume to capture
        #[arg(long, default_value = "/")]
        subvol: PathBuf,
        /// Print the commands without running them
        #[arg(long)]
        dry_run: bool,
    },
    /// Compare two trees or files (exit 0: same, 1: different, 2: incomplete)
    Diff {
        path_a: PathBuf,
        path_b: PathBuf,
        /// Show line diffs for modified text files
        #[arg(long)]
        content: bool,
    },
    /// Run a command in a throwaway copy-on-write clone of a directory
    Run(RunArgs),
    /// Print the pacman pre-transaction hook and its helper script
    HookTemplate {
        #[arg(long, value_enum, default_value = "all")]
        part: HookPart,
    },
    /// Interactive timeline of subvolumes and snapshots
    Ui,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    #[arg(long)]
    pub json: bool,
    /// Also look for snapshots of these subvolumes (mount points are automatic)
    #[arg(long = "subvol", value_name = "PATH")]
    pub subvols: Vec<PathBuf>,
    /// Show a pruning plan keeping the newest N per subvolume (deletes nothing)
    #[arg(long, value_name = "N")]
    pub keep: Option<usize>,
    /// Print rollback instructions for a snapshot
    #[arg(long, value_name = "NAME", conflicts_with = "keep")]
    pub rollback: Option<String>,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Apply the changes to the real directory if the command succeeds
    #[arg(long, conflicts_with = "vaporize")]
    pub commit: bool,
    /// Always discard the changes
    #[arg(long)]
    pub vaporize: bool,
    /// Directory to clone
    #[arg(long, default_value = ".")]
    pub dir: PathBuf,
    /// Keep the sandbox if the command fails
    #[arg(long)]
    pub keep_on_fail: bool,
    /// Do not use bwrap to mount the clone over the real path
    #[arg(long)]
    pub no_isolate: bool,
    /// Command to execute
    #[arg(last = true, required = true)]
    pub cmd: Vec<OsString>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum HookPart {
    All,
    Hook,
    Script,
}

#[derive(Debug, Serialize)]
pub struct FilesystemStatus {
    pub device: String,
    pub mounts: Vec<Mount>,
    pub headroom: Option<Headroom>,
    pub subvolumes: Vec<Subvolume>,
    /// Why the subvolume list is unavailable, if it is.
    pub subvolume_error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub filesystems: Vec<FilesystemStatus>,
    pub timewarp_snapshots: Vec<TaggedSnapshot>,
}

/// Collect the live state of every mounted Btrfs filesystem.
pub fn gather_status() -> Result<Status> {
    let mounts = btrfs::read_mounts()?;
    let mut devices: Vec<String> = Vec::new();
    for mount in mounts.iter().filter(|m| m.fstype == "btrfs") {
        if !devices.contains(&mount.source) {
            devices.push(mount.source.clone());
        }
    }
    let filesystems = devices
        .into_iter()
        .map(|device| {
            let own: Vec<Mount> = mounts
                .iter()
                .filter(|m| m.fstype == "btrfs" && m.source == device)
                .cloned()
                .collect();
            let first = own[0].mount_point.clone();
            let (subvolumes, subvolume_error) = match btrfs::list_subvolumes(&first) {
                Ok(list) => (list, None),
                Err(err) => (Vec::new(), Some(format!("{err:#}"))),
            };
            FilesystemStatus {
                headroom: btrfs::headroom(&first).ok(),
                device,
                mounts: own,
                subvolumes,
                subvolume_error,
            }
        })
        .collect();
    Ok(Status {
        filesystems,
        timewarp_snapshots: btrfs::tagged_snapshots(&btrfs::snapshot_sources(&mounts, &[])),
    })
}

fn print_status(status: &Status, out: &mut impl Write) -> Result<()> {
    let p = Palette::stdout();
    if status.filesystems.is_empty() {
        writeln!(out, "No Btrfs filesystems are mounted.")?;
    }
    for fs in &status.filesystems {
        writeln!(
            out,
            "{}",
            p.bold(&format!("Btrfs on {}", sanitize(&fs.device)))
        )?;
        if let Some(h) = fs.headroom {
            writeln!(
                out,
                "  space: {} used of {}, {} available ({:.1}% free)",
                human_bytes(h.used),
                human_bytes(h.total),
                human_bytes(h.available),
                h.percent_free()
            )?;
        }
        writeln!(out, "  mounts:")?;
        for mount in &fs.mounts {
            writeln!(
                out,
                "    {:<28} {}",
                display_path(&mount.mount_point),
                p.dim(&sanitize(&mount.root))
            )?;
        }
        if let Some(error) = &fs.subvolume_error {
            writeln!(out, "  subvolumes unavailable: {}", sanitize(error))?;
            continue;
        }
        writeln!(out, "  subvolumes:")?;
        writeln!(out, "    {:>6} {:>6}  {:<12} path", "id", "parent", "type")?;
        for s in &fs.subvolumes {
            let kind = match (s.snapshot, s.readonly) {
                (true, true) => "snapshot ro",
                (true, false) => "snapshot",
                (false, true) => "subvol ro",
                (false, false) => "subvol",
            };
            writeln!(
                out,
                "    {:>6} {:>6}  {:<12} {}",
                s.id,
                s.top_level,
                kind,
                sanitize(&s.path)
            )?;
        }
    }
    writeln!(out, "{}", p.bold("timewarp snapshots:"))?;
    print_snapshots(&status.timewarp_snapshots, out)
}

fn print_snapshots(snapshots: &[TaggedSnapshot], out: &mut impl Write) -> Result<()> {
    if snapshots.is_empty() {
        writeln!(out, "  (none yet; create one with `timewarp snap <label>`)")?;
    }
    for s in snapshots {
        writeln!(
            out,
            "  {}  {:<20} {}",
            s.created.format("%Y-%m-%d %H:%M:%S UTC"),
            sanitize(&s.label),
            display_path(&s.path)
        )?;
    }
    Ok(())
}

fn list(args: &ListArgs, out: &mut impl Write) -> Result<()> {
    let mounts = btrfs::read_mounts()?;
    let snapshots = btrfs::tagged_snapshots(&btrfs::snapshot_sources(&mounts, &args.subvols));

    if let Some(name) = &args.rollback {
        let matches: Vec<&TaggedSnapshot> = snapshots.iter().filter(|s| &s.name == name).collect();
        let snapshot = matches
            .first()
            .with_context(|| format!("no snapshot named {name} (see `timewarp list`)"))?;
        anyhow::ensure!(
            matches.len() == 1,
            "{name} exists under several subvolumes; narrow it down with --subvol"
        );
        let subvolumes = btrfs::list_subvolumes(&snapshot.source).unwrap_or_else(|err| {
            eprintln!("timewarp: warning: nested subvolumes unknown: {err:#}");
            Vec::new()
        });
        write!(
            out,
            "{}",
            btrfs::rollback_instructions(snapshot, &mounts, &subvolumes)?
        )?;
    } else if let Some(keep) = args.keep {
        let plan = btrfs::plan_prune(&snapshots, keep);
        if args.json {
            writeln!(out, "{}", serde_json::to_string_pretty(&plan)?)?;
            return Ok(());
        }
        writeln!(
            out,
            "Retention plan: keep {}, delete {} (nothing has been deleted)",
            plan.keep.len(),
            plan.delete.len()
        )?;
        for command in plan.commands() {
            writeln!(out, "{command}")?;
        }
    } else if args.json {
        writeln!(out, "{}", serde_json::to_string_pretty(&snapshots)?)?;
    } else {
        print_snapshots(&snapshots, out)?;
    }
    Ok(())
}

fn snap(label: &str, subvol: &Path, dry_run: bool, out: &mut impl Write) -> Result<()> {
    let plan = btrfs::SnapshotPlan::new(subvol, label, Utc::now())?;
    if dry_run {
        for command in plan.commands() {
            writeln!(out, "{command}")?;
        }
        return Ok(());
    }
    let used_sudo = plan.execute()?;
    writeln!(
        out,
        "created read-only snapshot {}{}",
        display_path(&plan.destination),
        if used_sudo { " (via sudo)" } else { "" }
    )?;
    Ok(())
}

fn compare(a: &Path, b: &Path, content: bool, out: &mut impl Write) -> Result<u8> {
    let palette = Palette::stdout();
    let report = diff::diff_paths(a, b)?;
    for change in &report.changes {
        writeln!(out, "{}", change.render(palette))?;
        if content && let Some(lines) = diff::content_diff(a, b, change)? {
            for line in lines {
                writeln!(out, "{}", line.render(palette))?;
            }
        }
    }
    writeln!(out, "{}", Stats::of(&report.changes).summary())?;
    if !report.boundaries.is_empty() {
        eprintln!(
            "timewarp: note: {} mount points or nested subvolumes were not entered",
            report.boundaries.len()
        );
    }
    for error in report.errors.iter().take(5) {
        eprintln!("timewarp: {}", sanitize(error));
    }
    if !report.errors.is_empty() {
        eprintln!(
            "timewarp: comparison is incomplete ({} errors)",
            report.errors.len()
        );
        return Ok(2);
    }
    Ok(u8::from(!report.changes.is_empty()))
}

/// Execute a parsed command line and return the process exit code.
pub fn execute(cli: Cli) -> Result<u8> {
    // Die quietly when piped into `head`. `run` is excluded because it must
    // survive long enough to clean up its sandbox.
    if !matches!(cli.command, Command::Run(_)) {
        // SAFETY: restoring the default disposition of SIGPIPE at startup.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    let mut out = std::io::stdout();
    match cli.command {
        Command::Status { json } => {
            let status = gather_status()?;
            if json {
                writeln!(out, "{}", serde_json::to_string_pretty(&status)?)?;
            } else {
                print_status(&status, &mut out)?;
            }
        }
        Command::List(args) => list(&args, &mut out)?,
        Command::Snap {
            label,
            subvol,
            dry_run,
        } => snap(&label, &subvol, dry_run, &mut out)?,
        Command::Diff {
            path_a,
            path_b,
            content,
        } => return compare(&path_a, &path_b, content, &mut out),
        Command::Run(args) => {
            let decision = match (args.commit, args.vaporize) {
                (true, _) => Decision::Commit,
                (_, true) => Decision::Vaporize,
                _ => Decision::Ask,
            };
            return sandbox::run(&RunOptions {
                dir: args.dir,
                decision,
                keep_on_fail: args.keep_on_fail,
                isolate: !args.no_isolate,
                command: args.cmd,
            });
        }
        Command::HookTemplate { part } => {
            let text = match part {
                HookPart::All => hooks::combined(),
                HookPart::Hook => hooks::hook(),
                HookPart::Script => hooks::script(),
            };
            write!(out, "{text}")?;
        }
        Command::Ui => tui::run()?,
    }
    Ok(0)
}
