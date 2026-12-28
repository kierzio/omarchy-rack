//! Templates for the pacman `PreTransaction` ALPM hook.

pub const HOOK_PATH: &str = "/etc/pacman.d/hooks/05-timewarp.hook";
pub const SCRIPT_PATH: &str = "/usr/local/lib/timewarp/pre-transaction";

/// The alpm-hooks(5) file.
pub fn hook() -> String {
    format!(
        "# {HOOK_PATH}
#
# Takes a read-only Btrfs snapshot of / before every pacman transaction.
# Install (from a shell in which `timewarp` is on PATH):
#   sudo install -Dm755 \"$(command -v timewarp)\" /usr/local/bin/timewarp
#   timewarp hook-template --part script | sudo install -Dm755 /dev/stdin {SCRIPT_PATH}
#   timewarp hook-template --part hook   | sudo install -Dm644 /dev/stdin {HOOK_PATH}

[Trigger]
Operation = Install
Operation = Upgrade
Operation = Remove
Type = Package
Target = *

[Action]
Description = Taking a timewarp snapshot of / ...
When = PreTransaction
Exec = {SCRIPT_PATH}
Depends = btrfs-progs
# Uncomment to cancel the transaction when the snapshot cannot be taken:
# AbortOnFail
"
    )
}

/// The helper script executed by the hook (as root).
pub fn script() -> String {
    "#!/bin/sh
# Helper for the timewarp pacman hook. Runs as root, so it must only call
# root-owned binaries (never one inside a user's home directory).
#
# Environment:
#   TIMEWARP_SKIP=1       skip the snapshot
#   TIMEWARP_MIN_FREE=5   minimum free space on / in percent
#   TIMEWARP_KEEP=10      retention used for the pruning report
set -eu

TIMEWARP=/usr/local/bin/timewarp
MIN_FREE=${TIMEWARP_MIN_FREE:-5}
KEEP=${TIMEWARP_KEEP:-10}

if [ \"${TIMEWARP_SKIP:-0}\" = 1 ]; then
    echo 'timewarp: snapshot skipped (TIMEWARP_SKIP=1)'
    exit 0
fi

if [ ! -x \"$TIMEWARP\" ]; then
    echo \"timewarp: $TIMEWARP is missing\" >&2
    exit 1
fi

used=$(df --output=pcent / | tail -n 1 | tr -dc '0-9')
if [ \"$((100 - used))\" -lt \"$MIN_FREE\" ]; then
    echo \"timewarp: less than ${MIN_FREE}% free on /, not taking a snapshot\" >&2
    exit 1
fi

\"$TIMEWARP\" snap pacman-pre --subvol /

# Report only: timewarp never deletes snapshots on its own.
\"$TIMEWARP\" list --keep \"$KEEP\" || true
"
    .to_string()
}

/// Both templates, clearly delimited.
pub fn combined() -> String {
    format!(
        "{}\n# ----- helper script: {SCRIPT_PATH} (--part script) -----\n\n{}",
        hook(),
        script()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[test]
    fn hook_has_required_alpm_keys() {
        let text = hook();
        let lines: Vec<&str> = text
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        assert_eq!(lines[0], "[Trigger]");
        let action = lines.iter().position(|l| *l == "[Action]").unwrap();
        let (trigger, action) = lines.split_at(action);
        for key in ["Operation = ", "Type = Package", "Target = *"] {
            assert!(trigger.iter().any(|l| l.starts_with(key)), "{key}");
        }
        for key in ["When = PreTransaction", "Exec = /usr/local/lib/"] {
            assert!(action.iter().any(|l| l.starts_with(key)), "{key}");
        }
    }

    #[test]
    fn script_is_valid_shell() {
        let mut child = Command::new("sh")
            .arg("-n")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script().as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }
}
