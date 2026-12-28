//! The strictly typed action allowlist and its executor.
//!
//! [`PhantomAction`] is the only thing that can be executed. Both routers must
//! produce it, and [`PhantomAction::validate`] runs again immediately before
//! execution. No variant carries a command line.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::hypr::{self, Direction, Hypr};
use crate::system::{Config, have, run};

pub const VOLUME_DB_MIN: f64 = -96.0;
pub const VOLUME_DB_MAX: f64 = 0.0;
/// Largest single relative step, so one misheard command cannot jump to full.
pub const VOLUME_DELTA_MAX: f64 = 12.0;
pub const WORKSPACE_MAX: u32 = 99;

const ACTIVE: &str = "active";
const SHORT: Duration = Duration::from_secs(5);
const LONG: Duration = Duration::from_secs(30);

macro_rules! keyword_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $word:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        pub enum $name { $(#[serde(rename = $word)] $variant),+ }

        impl $name {
            pub const WORDS: &'static [&'static str] = &[$($word),+];
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $word),+ }
            }
        }
    };
}

keyword_enum!(Switch { On => "on", Off => "off", Toggle => "toggle" });
keyword_enum!(SnapDirection { Left => "left", Right => "right", Up => "up", Down => "down" });
keyword_enum!(MatrixMode {
    Stereo => "stereo", Mono => "mono", Side => "side", PolarityR => "polarity_r",
    Swap => "swap", SoloL => "solo_l", SoloR => "solo_r",
});
keyword_enum!(GpuProfile { Daily => "daily", Ai => "ai", Rl => "rl", Game => "game" });
keyword_enum!(GlowPattern {
    Idle => "idle", Finished => "finished", Failed => "failed", Best => "best",
    Dictating => "dictating", Transcribing => "transcribing", Cool => "cool",
    Warm => "warm", Hot => "hot", Critical => "critical", Claude => "claude",
    Locked => "locked",
});
keyword_enum!(
    /// `Play` and `Pause` are separate from `PlayPause` so that "pause the
    /// music" can never start a paused player.
    MediaCommand {
        Play => "play", Pause => "pause", PlayPause => "play_pause",
        Next => "next", Prev => "prev", Stop => "stop",
    }
);

fn active() -> String {
    ACTIVE.to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "tool",
    content = "args",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum PhantomAction {
    HyprFocusWindow {
        app: String,
    },
    HyprMoveToMonitor {
        #[serde(default = "active")]
        target: String,
        monitor: String,
    },
    HyprFocusWorkspace {
        workspace: u32,
    },
    HyprMoveToWorkspace {
        #[serde(default = "active")]
        target: String,
        workspace: u32,
    },
    HyprToggleFloat {},
    HyprFullscreen {},
    HyprSnap {
        direction: SnapDirection,
    },
    MonitorVolumeDb {
        db: f64,
    },
    MonitorVolumeDelta {
        delta_db: f64,
    },
    MonitorMute {
        state: Switch,
    },
    MonitorDim {
        state: Switch,
    },
    MonitorMatrix {
        mode: MatrixMode,
    },
    MonitorEq {
        enabled: bool,
    },
    GpuMode {
        mode: GpuProfile,
    },
    StopAi {},
    GlowCue {
        pattern: GlowPattern,
    },
    Media {
        action: MediaCommand,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        player: Option<String>,
    },
    Notify {
        title: String,
        #[serde(default)]
        body: String,
    },
    Caffeinate {
        state: Switch,
    },
}

/// Application names: letters, digits, space and `- _ . +`.
fn check_app(app: &str) -> Result<()> {
    let ok = !app.trim().is_empty()
        && app.len() <= 64
        && !app.starts_with('-')
        && app
            .chars()
            .all(|c| c.is_alphanumeric() || " -_.+".contains(c));
    if !ok {
        bail!("invalid application name {app:?}");
    }
    Ok(())
}

fn check_text(label: &str, text: &str, max: usize) -> Result<()> {
    if text.chars().count() > max || text.chars().any(char::is_control) {
        bail!("{label} must be at most {max} characters with no control characters");
    }
    Ok(())
}

fn check_workspace(id: u32) -> Result<()> {
    if !(1..=WORKSPACE_MAX).contains(&id) {
        bail!("workspace must be between 1 and {WORKSPACE_MAX}");
    }
    Ok(())
}

impl PhantomAction {
    /// Semantic limits that the type system cannot express.
    pub fn validate(&self) -> Result<()> {
        use PhantomAction::*;
        match self {
            HyprFocusWindow { app } => check_app(app),
            HyprMoveToMonitor { target, monitor } => {
                check_app(target)?;
                if !hypr::safe_ident(monitor) {
                    bail!("invalid monitor selector {monitor:?}");
                }
                Ok(())
            }
            HyprFocusWorkspace { workspace } => check_workspace(*workspace),
            HyprMoveToWorkspace { target, workspace } => {
                check_app(target)?;
                check_workspace(*workspace)
            }
            MonitorVolumeDb { db } => {
                if !(VOLUME_DB_MIN..=VOLUME_DB_MAX).contains(db) {
                    bail!("volume {db} dB is outside {VOLUME_DB_MIN}..{VOLUME_DB_MAX} dB");
                }
                Ok(())
            }
            MonitorVolumeDelta { delta_db } => {
                if !(-VOLUME_DELTA_MAX..=VOLUME_DELTA_MAX).contains(delta_db) || *delta_db == 0.0 {
                    bail!("volume step must be non-zero and within ±{VOLUME_DELTA_MAX} dB");
                }
                Ok(())
            }
            Media { player, .. } => match player {
                Some(p) if !hypr::safe_ident(p) => bail!("invalid player name {p:?}"),
                _ => Ok(()),
            },
            Notify { title, body } => {
                if title.trim().is_empty() {
                    bail!("notification title is empty");
                }
                check_text("title", title, 80)?;
                check_text("body", body, 300)
            }
            HyprToggleFloat {}
            | HyprFullscreen {}
            | HyprSnap { .. }
            | MonitorMute { .. }
            | MonitorDim { .. }
            | MonitorMatrix { .. }
            | MonitorEq { .. }
            | GpuMode { .. }
            | StopAi {}
            | GlowCue { .. }
            | Caffeinate { .. } => Ok(()),
        }
    }

    /// The aurora-mon line command for monitor-controller actions.
    pub fn monitor_command(&self) -> Option<Vec<String>> {
        use PhantomAction::*;
        let words: Vec<String> = match self {
            // `vol -3` is relative in aurora-mon; absolute needs `vol set`.
            MonitorVolumeDb { db } => vec!["vol".into(), "set".into(), format!("{db}")],
            MonitorVolumeDelta { delta_db } => vec!["vol".into(), format!("{delta_db:+}")],
            MonitorMute { state } => vec!["mute".into(), state.as_str().into()],
            MonitorDim { state } => vec!["dim".into(), state.as_str().into()],
            MonitorMatrix { mode } => vec!["mode".into(), mode.as_str().into()],
            MonitorEq { enabled } => {
                vec!["eq".into(), if *enabled { "on" } else { "off" }.into()]
            }
            _ => return None,
        };
        Some(words)
    }

    /// Human-readable description of what execution would do. Pure.
    pub fn plan(&self, config: &Config) -> String {
        use PhantomAction::*;
        if let Some(words) = self.monitor_command() {
            return format!(
                "send `{}` to {} (fallback: {})",
                words.join(" "),
                config.aurora_sock.display(),
                config.monctl
            );
        }
        let window = |t: &str| {
            if t == ACTIVE {
                "the focused window".to_string()
            } else {
                format!("the `{t}` window")
            }
        };
        match self {
            HyprFocusWindow { app } => format!("hyprland: focus {}", window(app)),
            HyprMoveToMonitor { target, monitor } => {
                format!("hyprland: move {} to the {monitor} monitor", window(target))
            }
            HyprFocusWorkspace { workspace } => {
                format!("hyprland: switch to workspace {workspace}")
            }
            HyprMoveToWorkspace { target, workspace } => {
                format!("hyprland: move {} to workspace {workspace}", window(target))
            }
            HyprToggleFloat {} => "hyprland: toggle floating".into(),
            HyprFullscreen {} => "hyprland: toggle fullscreen".into(),
            HyprSnap { direction } => {
                format!("hyprland: snap the focused window {}", direction.as_str())
            }
            GpuMode { mode } => format!("run: {} {}", config.gpu_budget, mode.as_str()),
            StopAi {} => format!("run: {} stop", config.aurora_ai),
            GlowCue { pattern } => {
                format!("run: {} show {}", config.aurora_glow, pattern.as_str())
            }
            Media { action, player } => format!(
                "media: {}{} (playerctl, else MPRIS over busctl)",
                action.as_str(),
                player
                    .as_ref()
                    .map(|p| format!(" on {p}"))
                    .unwrap_or_default()
            ),
            Notify { title, body } => format!("notify: {title:?} {body:?}"),
            Caffeinate { state } => format!("idle inhibit: {}", state.as_str()),
            MonitorVolumeDb { .. }
            | MonitorVolumeDelta { .. }
            | MonitorMute { .. }
            | MonitorDim { .. }
            | MonitorMatrix { .. }
            | MonitorEq { .. } => unreachable!("handled by monitor_command"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Planned,
    Done,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionOutcome {
    pub action: PhantomAction,
    pub status: Status,
    pub plan: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    /// JSON Schema of the `args` object.
    pub parameters: Value,
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

pub struct ToolRegistry {
    pub config: Config,
}

impl ToolRegistry {
    pub fn new(config: Config) -> Self {
        Self { config }
    }

    pub fn specs() -> Vec<ToolSpec> {
        let app = json!({"type": "string", "maxLength": 64, "pattern": r"^[\p{L}\p{N} _.+-]+$"});
        let target = json!({"type": "string", "maxLength": 64, "default": ACTIVE,
            "description": "Application name, or `active` for the focused window"});
        let workspace = json!({"type": "integer", "minimum": 1, "maximum": WORKSPACE_MAX});
        let keyword = |words: &[&str]| json!({"type": "string", "enum": words});
        let spec = |name, description, parameters| ToolSpec {
            name,
            description,
            parameters,
        };
        vec![
            spec(
                "hypr_focus_window",
                "Focus an open application window",
                object(json!({"app": app}), &["app"]),
            ),
            spec(
                "hypr_move_to_monitor",
                "Move a window to a monitor",
                object(
                    json!({"target": target, "monitor": {"type": "string",
                        "pattern": "^[A-Za-z0-9_.:-]{1,64}$",
                        "description": "left, right, center, main, portrait, landscape, next, or a connector such as DP-2"}}),
                    &["monitor"],
                ),
            ),
            spec(
                "hypr_focus_workspace",
                "Switch to a workspace",
                object(json!({"workspace": workspace}), &["workspace"]),
            ),
            spec(
                "hypr_move_to_workspace",
                "Move a window to a workspace",
                object(
                    json!({"target": target, "workspace": workspace}),
                    &["workspace"],
                ),
            ),
            spec(
                "hypr_toggle_float",
                "Toggle floating for the focused window",
                object(json!({}), &[]),
            ),
            spec(
                "hypr_fullscreen",
                "Toggle fullscreen for the focused window",
                object(json!({}), &[]),
            ),
            spec(
                "hypr_snap",
                "Snap or move the focused window in a direction",
                object(
                    json!({"direction": keyword(SnapDirection::WORDS)}),
                    &["direction"],
                ),
            ),
            spec(
                "monitor_volume_db",
                "Set studio monitor volume in dB",
                object(
                    json!({"db": {"type": "number", "minimum": VOLUME_DB_MIN, "maximum": VOLUME_DB_MAX}}),
                    &["db"],
                ),
            ),
            spec(
                "monitor_volume_delta",
                "Raise or lower studio monitor volume by a non-zero dB step",
                object(
                    json!({"delta_db": {"type": "number", "minimum": -VOLUME_DELTA_MAX, "maximum": VOLUME_DELTA_MAX}}),
                    &["delta_db"],
                ),
            ),
            spec(
                "monitor_mute",
                "Mute or unmute the studio monitors",
                object(json!({"state": keyword(Switch::WORDS)}), &["state"]),
            ),
            spec(
                "monitor_dim",
                "Dim the studio monitors",
                object(json!({"state": keyword(Switch::WORDS)}), &["state"]),
            ),
            spec(
                "monitor_matrix",
                "Select the monitoring matrix (mono check, solo, side, swap)",
                object(json!({"mode": keyword(MatrixMode::WORDS)}), &["mode"]),
            ),
            spec(
                "monitor_eq",
                "Enable or bypass the room EQ",
                object(json!({"enabled": {"type": "boolean"}}), &["enabled"]),
            ),
            spec(
                "gpu_mode",
                "Switch the GPU budget profile",
                object(json!({"mode": keyword(GpuProfile::WORDS)}), &["mode"]),
            ),
            spec(
                "stop_ai",
                "Stop local AI servers and free VRAM",
                object(json!({}), &[]),
            ),
            spec(
                "glow_cue",
                "Show a case lighting pattern",
                object(
                    json!({"pattern": keyword(GlowPattern::WORDS)}),
                    &["pattern"],
                ),
            ),
            spec(
                "media",
                "Control media playback",
                object(
                    json!({"action": keyword(MediaCommand::WORDS),
                        "player": {"type": "string", "pattern": "^[A-Za-z0-9_.:-]{1,64}$"}}),
                    &["action"],
                ),
            ),
            spec(
                "notify",
                "Show a desktop notification",
                object(
                    json!({"title": {"type": "string", "maxLength": 80},
                        "body": {"type": "string", "maxLength": 300}}),
                    &["title"],
                ),
            ),
            spec(
                "caffeinate",
                "Keep the machine awake, or allow idle again",
                object(json!({"state": keyword(Switch::WORDS)}), &["state"]),
            ),
        ]
    }

    /// The full typed schema printed by `phantom tools --json`.
    pub fn schema() -> Value {
        let variants: Vec<Value> = Self::specs()
            .into_iter()
            .map(|s| {
                json!({
                    "type": "object",
                    "description": s.description,
                    "properties": {"tool": {"const": s.name}, "args": s.parameters},
                    "required": ["tool", "args"],
                    "additionalProperties": false,
                })
            })
            .collect();
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": "PhantomAction",
            "oneOf": variants,
        })
    }

    /// The same tools in OpenAI function-calling form.
    pub fn openai_tools() -> Value {
        Self::specs()
            .into_iter()
            .map(|s| {
                json!({"type": "function", "function": {
                    "name": s.name, "description": s.description, "parameters": s.parameters}})
            })
            .collect()
    }

    /// Strictly decode untrusted `{"tool": .., "args": ..}` input.
    pub fn parse_call(value: &Value) -> Result<PhantomAction> {
        let map = value.as_object().context("tool call must be an object")?;
        if let Some(extra) = map.keys().find(|k| *k != "tool" && *k != "args") {
            bail!("unexpected field {extra:?} in tool call");
        }
        let tool = map
            .get("tool")
            .and_then(Value::as_str)
            .context("tool call has no `tool` name")?;
        if !Self::specs().iter().any(|s| s.name == tool) {
            bail!("unknown tool {tool:?} is not on the allowlist");
        }
        let args = map.get("args").cloned().unwrap_or_else(|| json!({}));
        if !args.is_object() {
            bail!("`args` of {tool} must be an object");
        }
        let action: PhantomAction = serde_json::from_value(json!({"tool": tool, "args": args}))
            .map_err(|e| anyhow!("invalid arguments for {tool}: {e}"))?;
        action.validate()?;
        Ok(action)
    }

    pub fn execute(&self, action: &PhantomAction, dry_run: bool) -> ActionOutcome {
        let plan = action.plan(&self.config);
        let outcome = |status, detail| ActionOutcome {
            action: action.clone(),
            status,
            plan: plan.clone(),
            detail,
        };
        if let Err(e) = action.validate() {
            return outcome(Status::Failed, Some(e.to_string()));
        }
        if dry_run {
            return outcome(Status::Planned, None);
        }
        match self.perform(action) {
            Ok(()) => outcome(Status::Done, None),
            Err(e) => outcome(Status::Failed, Some(format!("{e:#}"))),
        }
    }

    /// Execute in order, stopping at the first failure: later steps may depend
    /// on focus or layout changes made by earlier ones.
    pub fn execute_all(&self, actions: &[PhantomAction], dry_run: bool) -> Vec<ActionOutcome> {
        let mut failed = false;
        actions
            .iter()
            .map(|action| {
                if failed {
                    return ActionOutcome {
                        action: action.clone(),
                        status: Status::Skipped,
                        plan: action.plan(&self.config),
                        detail: Some("skipped after an earlier failure".into()),
                    };
                }
                let outcome = self.execute(action, dry_run);
                failed = outcome.status == Status::Failed;
                outcome
            })
            .collect()
    }

    fn perform(&self, action: &PhantomAction) -> Result<()> {
        use PhantomAction::*;
        let config = &self.config;
        if let Some(words) = action.monitor_command() {
            return self.monitor(&words);
        }
        let hypr = || Hypr::connect(config);
        let window = |h: &Hypr, target: &str| -> Result<hypr::Window> {
            if target == ACTIVE {
                h.active_window()
            } else {
                Ok(hypr::pick_window(&h.windows()?, target)?.clone())
            }
        };
        match action {
            HyprFocusWindow { app } => {
                let h = hypr()?;
                h.focus_window(&window(&h, app)?)
            }
            HyprMoveToMonitor { target, monitor } => {
                let h = hypr()?;
                let w = window(&h, target)?;
                let monitors = h.monitors()?;
                h.move_to_monitor(&w, hypr::pick_monitor(&monitors, monitor)?)
            }
            HyprFocusWorkspace { workspace } => hypr()?.focus_workspace(*workspace),
            HyprMoveToWorkspace { target, workspace } => {
                let h = hypr()?;
                h.move_to_workspace(&window(&h, target)?, *workspace)
            }
            HyprToggleFloat {} => hypr()?.toggle_float(),
            HyprFullscreen {} => hypr()?.toggle_fullscreen(),
            HyprSnap { direction } => hypr()?.snap(match direction {
                SnapDirection::Left => Direction::Left,
                SnapDirection::Right => Direction::Right,
                SnapDirection::Up => Direction::Up,
                SnapDirection::Down => Direction::Down,
            }),
            GpuMode { mode } => run(&config.gpu_budget, &[mode.as_str()], LONG).map(drop),
            StopAi {} => run(&config.aurora_ai, &["stop"], LONG).map(drop),
            GlowCue { pattern } => {
                run(&config.aurora_glow, &["show", pattern.as_str()], SHORT).map(drop)
            }
            Media { action, player } => self.media(*action, player.as_deref()),
            Notify { title, body } => run(
                &config.notify_send,
                &["--app-name=phantom", "--", title, body],
                SHORT,
            )
            .map(drop),
            Caffeinate { state } => self.caffeinate(*state),
            MonitorVolumeDb { .. }
            | MonitorVolumeDelta { .. }
            | MonitorMute { .. }
            | MonitorDim { .. }
            | MonitorMatrix { .. }
            | MonitorEq { .. } => unreachable!("handled by monitor_command"),
        }
    }

    /// Talk to aurora-mond directly; use `monctl` only when the socket cannot be
    /// reached. Once a command has been sent it is never retried, since a
    /// repeated relative step would apply twice.
    fn monitor(&self, words: &[String]) -> Result<()> {
        let line = words.join(" ");
        match UnixStream::connect(&self.config.aurora_sock) {
            Ok(mut stream) => {
                stream.set_read_timeout(Some(Duration::from_millis(500)))?;
                stream.set_write_timeout(Some(Duration::from_millis(500)))?;
                writeln!(stream, "{line}")?;
                let mut reply = String::new();
                BufReader::new(stream.take(1 << 16)).read_line(&mut reply)?;
                let reply: Value =
                    serde_json::from_str(&reply).context("bad reply from monitor controller")?;
                if reply["ok"] != json!(true) {
                    bail!("monitor controller rejected `{line}`: {reply}");
                }
                Ok(())
            }
            Err(socket_error) => {
                let args: Vec<&str> = words.iter().map(String::as_str).collect();
                run(&self.config.monctl, &args, SHORT)
                    .map(drop)
                    .with_context(|| format!("monitor socket unavailable ({socket_error})"))
            }
        }
    }

    fn media(&self, command: MediaCommand, player: Option<&str>) -> Result<()> {
        if have(&self.config.playerctl) {
            let verb = match command {
                MediaCommand::PlayPause => "play-pause",
                MediaCommand::Prev => "previous",
                other => other.as_str(),
            };
            let selector = player.map(|p| format!("--player={p}"));
            let mut args: Vec<&str> = selector.iter().map(String::as_str).collect();
            args.push(verb);
            return run(&self.config.playerctl, &args, SHORT).map(drop);
        }
        self.media_mpris(command, player)
    }

    fn media_mpris(&self, command: MediaCommand, player: Option<&str>) -> Result<()> {
        const PREFIX: &str = "org.mpris.MediaPlayer2.";
        const PATH: &str = "/org/mpris/MediaPlayer2";
        const IFACE: &str = "org.mpris.MediaPlayer2.Player";
        let busctl = &self.config.busctl;
        let listing = run(busctl, &["--user", "--no-legend", "list"], SHORT)?;
        let players: Vec<&str> = listing
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .filter(|n| n.starts_with(PREFIX))
            .filter(|n| player.is_none_or(|p| n[PREFIX.len()..].starts_with(p)))
            .collect();
        if players.is_empty() {
            bail!("no matching media player is running");
        }
        let method = match command {
            MediaCommand::Play => "Play",
            MediaCommand::Pause => "Pause",
            MediaCommand::PlayPause => "PlayPause",
            MediaCommand::Next => "Next",
            MediaCommand::Prev => "Previous",
            MediaCommand::Stop => "Stop",
        };
        // Pause and stop are safe to broadcast; the rest address one player,
        // preferring whichever is currently playing.
        let targets = if matches!(command, MediaCommand::Pause | MediaCommand::Stop) {
            players
        } else {
            let playing = players.iter().find(|name| {
                let args = [
                    "--user",
                    "get-property",
                    name,
                    PATH,
                    IFACE,
                    "PlaybackStatus",
                ];
                run(busctl, &args, SHORT).is_ok_and(|s| s.contains("Playing"))
            });
            vec![*playing.unwrap_or(&players[0])]
        };
        for name in targets {
            run(
                busctl,
                &["--user", "call", name, PATH, IFACE, method],
                SHORT,
            )?;
        }
        Ok(())
    }

    /// Prefer Omarchy's stay-awake switch; elsewhere hold a systemd inhibitor.
    fn caffeinate(&self, state: Switch) -> Result<()> {
        if have(&self.config.idle_toggle) {
            let arg = match state {
                Switch::On => "stay-awake",
                Switch::Off => "allow-idle",
                Switch::Toggle => "toggle",
            };
            return run(&self.config.idle_toggle, &[arg], SHORT).map(drop);
        }
        let pidfile = self.config.runtime_dir.join("phantom-caffeinate.pid");
        // Only trust a recorded PID whose command line is still our inhibitor.
        let holder = fs::read_to_string(&pidfile)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|pid| {
                fs::read(format!("/proc/{pid}/cmdline"))
                    .is_ok_and(|c| String::from_utf8_lossy(&c).contains("--who=phantom"))
            });
        let on = match state {
            Switch::On => true,
            Switch::Off => false,
            Switch::Toggle => holder.is_none(),
        };
        match (on, holder) {
            (true, None) => {
                use std::os::unix::process::CommandExt;
                let child = Command::new(&self.config.systemd_inhibit)
                    .args([
                        "--what=idle:sleep",
                        "--who=phantom",
                        "--why=caffeinate",
                        "sleep",
                        "infinity",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .process_group(0)
                    .spawn()
                    .context("cannot start systemd-inhibit")?;
                fs::write(&pidfile, child.id().to_string())?;
                Ok(())
            }
            (false, Some(pid)) => {
                // A negative PID signals the group: the inhibitor and its `sleep`.
                run("kill", &["--", &format!("-{pid}")], SHORT)?;
                let _ = fs::remove_file(&pidfile);
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::testing::{isolated, temp_dir};
    use std::os::unix::net::UnixListener;
    use std::thread;

    fn call(v: Value) -> Result<PhantomAction> {
        ToolRegistry::parse_call(&v)
    }

    #[test]
    fn rejects_unknown_and_shell_tools() {
        for tool in ["shell", "exec", "run_command", "sh", "HyprFullscreen"] {
            let err = call(json!({"tool": tool, "args": {"cmd": "rm -rf /"}})).unwrap_err();
            assert!(err.to_string().contains("allowlist"), "{err}");
        }
    }

    #[test]
    fn rejects_extra_fields_and_wrong_types() {
        for bad in [
            json!({"tool": "stop_ai", "args": {"cmd": "x"}}),
            json!({"tool": "stop_ai", "args": {}, "shell": "x"}),
            json!({"tool": "stop_ai", "args": "x"}),
            json!({"tool": "gpu_mode", "args": {"mode": "turbo"}}),
            json!({"tool": "hypr_focus_workspace", "args": {"workspace": -1}}),
            json!({"tool": "monitor_volume_db", "args": {"db": "-10"}}),
            json!({"tool": "media", "args": {}}),
            json!("stop_ai"),
        ] {
            assert!(call(bad.clone()).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn rejects_out_of_range_and_injection_values() {
        for bad in [
            json!({"tool": "monitor_volume_db", "args": {"db": 6}}),
            json!({"tool": "monitor_volume_db", "args": {"db": -200}}),
            json!({"tool": "monitor_volume_delta", "args": {"delta_db": 40}}),
            json!({"tool": "monitor_volume_delta", "args": {"delta_db": 0}}),
            json!({"tool": "hypr_focus_window", "args": {"app": "x\" }) os.execute(\"id"}}),
            json!({"tool": "hypr_focus_window", "args": {"app": "--help"}}),
            json!({"tool": "hypr_move_to_monitor", "args": {"monitor": "DP-1\"}"}}),
            json!({"tool": "media", "args": {"action": "pause", "player": "a b;c"}}),
            json!({"tool": "notify", "args": {"title": "a\nb"}}),
        ] {
            assert!(call(bad.clone()).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn non_finite_volume_is_invalid() {
        for db in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(PhantomAction::MonitorVolumeDb { db }.validate().is_err());
            assert!(
                PhantomAction::MonitorVolumeDelta { delta_db: db }
                    .validate()
                    .is_err()
            );
        }
    }

    #[test]
    fn schema_covers_every_tool_with_closed_objects() {
        let schema = ToolRegistry::schema();
        let variants = schema["oneOf"].as_array().unwrap();
        assert_eq!(variants.len(), ToolRegistry::specs().len());
        for v in variants {
            assert_eq!(v["additionalProperties"], json!(false));
            assert_eq!(
                v["properties"]["args"]["additionalProperties"],
                json!(false)
            );
        }
        assert_eq!(
            ToolRegistry::openai_tools().as_array().unwrap().len(),
            variants.len()
        );
    }

    /// Guards against the hand-written schema drifting from the enum.
    #[test]
    fn schema_examples_decode_into_the_enum() {
        for spec in ToolRegistry::specs() {
            let mut args = serde_json::Map::new();
            for (key, prop) in spec.parameters["properties"].as_object().unwrap() {
                let words = prop["enum"].as_array();
                let value = match (words, prop["type"].as_str().unwrap()) {
                    (Some(words), _) => words.last().unwrap().clone(),
                    (None, "integer") => json!(2),
                    (None, "number") => json!(-3.0),
                    (None, "boolean") => json!(true),
                    _ => json!("DP-1"),
                };
                args.insert(key.clone(), value);
            }
            let action = call(json!({"tool": spec.name, "args": args}))
                .unwrap_or_else(|e| panic!("{}: {e}", spec.name));
            assert_eq!(serde_json::to_value(&action).unwrap()["tool"], spec.name);
        }
    }

    #[test]
    fn dry_run_never_touches_anything() {
        let dir = temp_dir("dry");
        let registry = ToolRegistry::new(isolated(&dir));
        let outcomes = registry.execute_all(
            &[
                PhantomAction::StopAi {},
                PhantomAction::MonitorDim { state: Switch::On },
            ],
            true,
        );
        assert!(outcomes.iter().all(|o| o.status == Status::Planned));
        assert!(outcomes[1].plan.contains("dim on"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn failure_skips_the_rest() {
        let registry = ToolRegistry::new(isolated(&temp_dir("skip")));
        let outcomes = registry.execute_all(
            &[PhantomAction::StopAi {}, PhantomAction::HyprFullscreen {}],
            false,
        );
        assert_eq!(outcomes[0].status, Status::Failed);
        assert_eq!(outcomes[1].status, Status::Skipped);
    }

    #[test]
    fn monitor_socket_receives_exact_protocol() {
        let dir = temp_dir("mon");
        let config = isolated(&dir);
        let listener = UnixListener::bind(&config.aurora_sock).unwrap();
        let server = thread::spawn(move || {
            (0..3)
                .map(|_| {
                    let (stream, _) = listener.accept().unwrap();
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    writeln!(reader.get_mut(), "{{\"ok\":true}}").unwrap();
                    line.trim().to_string()
                })
                .collect::<Vec<_>>()
        });
        let registry = ToolRegistry::new(config);
        for action in [
            PhantomAction::MonitorVolumeDb { db: -24.0 },
            PhantomAction::MonitorVolumeDelta { delta_db: 3.0 },
            PhantomAction::MonitorMatrix {
                mode: MatrixMode::SoloL,
            },
        ] {
            assert_eq!(registry.execute(&action, false).status, Status::Done);
        }
        assert_eq!(
            server.join().unwrap(),
            ["vol set -24", "vol +3", "mode solo_l"]
        );
    }

    #[test]
    fn hyprland_move_uses_lua_dispatch() {
        let dir = temp_dir("hypr");
        let config = isolated(&dir);
        let listener = UnixListener::bind(config.hypr_sock.as_ref().unwrap()).unwrap();
        let server = thread::spawn(move || {
            let replies = [
                "configProvider: lua",
                r#"[{"address":"0xabc","class":"firefox","title":"t"}]"#,
                r#"[{"name":"HDMI-A-1","width":1360,"height":768,"x":-768,"y":0,"scale":1,"transform":3}]"#,
                "ok",
            ];
            replies
                .iter()
                .map(|reply| {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut buf = [0u8; 512];
                    let n = stream.read(&mut buf).unwrap();
                    stream.write_all(reply.as_bytes()).unwrap();
                    String::from_utf8_lossy(&buf[..n]).into_owned()
                })
                .collect::<Vec<_>>()
        });
        let outcome = ToolRegistry::new(config).execute(
            &PhantomAction::HyprMoveToMonitor {
                target: "firefox".into(),
                monitor: "portrait".into(),
            },
            false,
        );
        assert_eq!(outcome.status, Status::Done, "{:?}", outcome.detail);
        assert_eq!(
            server.join().unwrap()[3],
            r#"/dispatch hl.dsp.window.move({ monitor = "HDMI-A-1", window = "address:0xabc" })"#
        );
    }
}
