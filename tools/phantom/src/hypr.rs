//! Hyprland IPC: window/monitor resolution and dispatcher construction for both
//! the Lua config provider and the legacy hyprlang syntax.
//!
//! Dispatch strings are built only from integers, fixed keywords, and
//! identifiers that pass [`safe_ident`], so no spoken text can reach the Lua
//! evaluator.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

use crate::system::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Lua,
    Legacy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    fn letter(self) -> char {
        match self {
            Direction::Left => 'l',
            Direction::Right => 'r',
            Direction::Up => 'u',
            Direction::Down => 'd',
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Monitor {
    pub name: String,
    pub width: i64,
    pub height: i64,
    pub x: i64,
    pub y: i64,
    pub scale: f64,
    pub transform: u8,
    #[serde(default)]
    pub focused: bool,
    /// Left, top, right, bottom space taken by bars.
    #[serde(default)]
    pub reserved: [i64; 4],
}

impl Monitor {
    /// Size in layout coordinates: scaled, and swapped when rotated.
    pub fn logical_size(&self) -> (i64, i64) {
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        let w = (self.width as f64 / scale).round() as i64;
        let h = (self.height as f64 / scale).round() as i64;
        if self.transform % 2 == 1 {
            (h, w)
        } else {
            (w, h)
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Window {
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub floating: bool,
    #[serde(default)]
    pub monitor: i64,
    #[serde(default, rename = "focusHistoryID")]
    pub focus_history: i64,
}

pub fn safe_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

/// Resolve a spoken monitor selector against the live layout.
pub fn pick_monitor<'a>(monitors: &'a [Monitor], selector: &str) -> Result<&'a Monitor> {
    let mut by_x: Vec<&Monitor> = monitors.iter().collect();
    by_x.sort_by_key(|m| (m.x, m.y));
    if by_x.is_empty() {
        bail!("Hyprland reports no monitors");
    }
    let area = |m: &Monitor| m.logical_size().0 * m.logical_size().1;
    let found = match selector {
        "left" => by_x.first().copied(),
        "right" => by_x.last().copied(),
        "center" if by_x.len() >= 3 => Some(by_x[by_x.len() / 2]),
        "portrait" => by_x
            .iter()
            .copied()
            .find(|m| m.logical_size().1 > m.logical_size().0),
        "landscape" => by_x
            .iter()
            .copied()
            .filter(|m| m.logical_size().0 >= m.logical_size().1)
            .max_by_key(|m| area(m)),
        "main" => by_x.iter().copied().max_by_key(|m| area(m)),
        "next" => by_x
            .iter()
            .position(|m| m.focused)
            .map(|i| by_x[(i + 1) % by_x.len()]),
        name => by_x
            .iter()
            .copied()
            .find(|m| m.name.eq_ignore_ascii_case(name)),
    };
    found.ok_or_else(|| {
        let names: Vec<&str> = by_x.iter().map(|m| m.name.as_str()).collect();
        anyhow!("no `{selector}` monitor (connected: {})", names.join(", "))
    })
}

fn aliases(app: &str) -> Vec<&str> {
    match app {
        "terminal" => vec!["foot", "alacritty", "kitty", "ghostty", "wezterm"],
        "browser" => vec!["firefox", "zen", "chromium", "chrome", "brave"],
        "chrome" | "google chrome" => vec!["google-chrome", "chrome", "chromium"],
        "vs code" | "vscode" | "visual studio code" => vec!["code", "code-oss", "codium"],
        "files" | "file manager" => vec!["nautilus", "thunar", "dolphin"],
        other => vec![other],
    }
}

/// Best window for a spoken app name: class matches beat title matches, then the
/// most recently focused window wins.
pub fn pick_window<'a>(windows: &'a [Window], app: &str) -> Result<&'a Window> {
    let app = app.to_lowercase();
    let wanted = aliases(&app);
    let squash = |s: &str| s.to_lowercase().replace([' ', '-', '_'], "");
    let rank = |w: &Window| -> Option<u8> {
        let class = w.class.to_lowercase();
        // Reverse-DNS classes such as `org.mozilla.firefox`.
        let tail = class.rsplit('.').next().unwrap_or("");
        if wanted.iter().any(|a| class == *a || tail == *a) {
            Some(0)
        } else if wanted.iter().any(|a| squash(&class).contains(&squash(a))) {
            Some(1)
        } else if w.title.to_lowercase().contains(&app) {
            Some(2)
        } else {
            None
        }
    };
    windows
        .iter()
        .filter_map(|w| rank(w).map(|r| (r, w.focus_history, w)))
        .min_by_key(|(r, f, _)| (*r, *f))
        .map(|(_, _, w)| w)
        .ok_or_else(|| anyhow!("no open window matches `{app}`"))
}

pub struct Hypr {
    sock: PathBuf,
    dialect: Dialect,
}

fn request(sock: &PathBuf, message: &str) -> Result<String> {
    let mut stream = UnixStream::connect(sock)
        .with_context(|| format!("cannot reach Hyprland at {}", sock.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(message.as_bytes())?;
    let mut reply = String::new();
    stream.take(1 << 22).read_to_string(&mut reply)?;
    Ok(reply)
}

impl Hypr {
    pub fn connect(config: &Config) -> Result<Self> {
        let sock = config
            .hypr_sock
            .clone()
            .context("not in a Hyprland session (HYPRLAND_INSTANCE_SIGNATURE is unset)")?;
        let dialect = match config.hypr_dialect.as_str() {
            "lua" => Dialect::Lua,
            "legacy" => Dialect::Legacy,
            _ if request(&sock, "/systeminfo")?.contains("configProvider: lua") => Dialect::Lua,
            _ => Dialect::Legacy,
        };
        Ok(Self { sock, dialect })
    }

    fn query<T: serde::de::DeserializeOwned>(&self, what: &str) -> Result<T> {
        let reply = request(&self.sock, &format!("j/{what}"))?;
        serde_json::from_str(&reply).with_context(|| format!("bad Hyprland `{what}` reply"))
    }

    pub fn monitors(&self) -> Result<Vec<Monitor>> {
        self.query("monitors")
    }

    pub fn windows(&self) -> Result<Vec<Window>> {
        self.query("clients")
    }

    pub fn active_window(&self) -> Result<Window> {
        let window: Window = self.query("activewindow")?;
        if window.address.is_empty() {
            bail!("no window is focused");
        }
        Ok(window)
    }

    fn dispatch(&self, command: &str) -> Result<()> {
        let reply = request(&self.sock, &format!("/dispatch {command}"))?;
        if reply.trim() == "ok" {
            Ok(())
        } else {
            bail!("Hyprland rejected `{command}`: {}", reply.trim())
        }
    }

    fn selector(window: &Window) -> Result<String> {
        if !safe_ident(&window.address) {
            bail!("Hyprland returned a malformed window address");
        }
        Ok(format!("address:{}", window.address))
    }

    pub fn focus_window(&self, window: &Window) -> Result<()> {
        let w = Self::selector(window)?;
        self.dispatch(&match self.dialect {
            Dialect::Lua => format!("hl.dsp.focus({{ window = \"{w}\" }})"),
            Dialect::Legacy => format!("focuswindow {w}"),
        })
    }

    pub fn move_to_monitor(&self, window: &Window, monitor: &Monitor) -> Result<()> {
        let w = Self::selector(window)?;
        let name = &monitor.name;
        if !safe_ident(name) {
            bail!("Hyprland returned a malformed monitor name");
        }
        match self.dialect {
            Dialect::Lua => self.dispatch(&format!(
                "hl.dsp.window.move({{ monitor = \"{name}\", window = \"{w}\" }})"
            )),
            // The legacy dispatcher only moves the focused window.
            Dialect::Legacy => {
                self.focus_window(window)?;
                self.dispatch(&format!("movewindow mon:{name}"))
            }
        }
    }

    pub fn focus_workspace(&self, id: u32) -> Result<()> {
        self.dispatch(&match self.dialect {
            Dialect::Lua => format!("hl.dsp.focus({{ workspace = \"{id}\" }})"),
            Dialect::Legacy => format!("workspace {id}"),
        })
    }

    pub fn move_to_workspace(&self, window: &Window, id: u32) -> Result<()> {
        let w = Self::selector(window)?;
        self.dispatch(&match self.dialect {
            Dialect::Lua => {
                format!("hl.dsp.window.move({{ workspace = \"{id}\", window = \"{w}\" }})")
            }
            Dialect::Legacy => format!("movetoworkspace {id},{w}"),
        })
    }

    pub fn toggle_float(&self) -> Result<()> {
        self.dispatch(match self.dialect {
            Dialect::Lua => "hl.dsp.window.float({ action = \"toggle\" })",
            Dialect::Legacy => "togglefloating",
        })
    }

    pub fn toggle_fullscreen(&self) -> Result<()> {
        self.dispatch(match self.dialect {
            Dialect::Lua => "hl.dsp.window.fullscreen({ mode = \"fullscreen\" })",
            Dialect::Legacy => "fullscreen 0",
        })
    }

    /// Floating windows are sized to half of their monitor; tiled windows are
    /// moved within the layout.
    pub fn snap(&self, direction: Direction) -> Result<()> {
        let window = self.active_window()?;
        if !window.floating {
            let d = direction.letter();
            return self.dispatch(&match self.dialect {
                Dialect::Lua => format!("hl.dsp.window.move({{ direction = \"{d}\" }})"),
                Dialect::Legacy => format!("movewindow {d}"),
            });
        }
        #[derive(Deserialize)]
        struct Indexed {
            id: i64,
            #[serde(flatten)]
            monitor: Monitor,
        }
        let monitor = self
            .query::<Vec<Indexed>>("monitors")?
            .into_iter()
            .find(|m| m.id == window.monitor)
            .context("the focused window's monitor was not found")?
            .monitor;
        let (x, y, w, h) = snap_geometry(&monitor, direction);
        match self.dialect {
            Dialect::Lua => {
                self.dispatch(&format!(
                    "hl.dsp.window.resize({{ x = {w}, y = {h}, relative = false }})"
                ))?;
                self.dispatch(&format!(
                    "hl.dsp.window.move({{ x = {x}, y = {y}, relative = false }})"
                ))
            }
            Dialect::Legacy => {
                self.dispatch(&format!("resizeactive exact {w} {h}"))?;
                self.dispatch(&format!("moveactive exact {x} {y}"))
            }
        }
    }
}

/// Half of the usable area of `monitor` on the given side, as `(x, y, w, h)`.
pub fn snap_geometry(monitor: &Monitor, direction: Direction) -> (i64, i64, i64, i64) {
    let (mw, mh) = monitor.logical_size();
    let [left, top, right, bottom] = monitor.reserved;
    let (x, y) = (monitor.x + left, monitor.y + top);
    let (w, h) = (mw - left - right, mh - top - bottom);
    match direction {
        Direction::Left => (x, y, w / 2, h),
        Direction::Right => (x + w / 2, y, w - w / 2, h),
        Direction::Up => (x, y, w, h / 2),
        Direction::Down => (x, y + h / 2, w, h - h / 2),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn monitor(name: &str, w: i64, h: i64, x: i64, scale: f64, transform: u8) -> Monitor {
        Monitor {
            name: name.into(),
            width: w,
            height: h,
            x,
            y: 0,
            scale,
            transform,
            focused: false,
            reserved: [0; 4],
        }
    }

    fn rig() -> Vec<Monitor> {
        vec![
            monitor("DP-2", 3840, 2160, 0, 1.5, 0),
            monitor("DP-3", 1920, 1080, 2560, 1.0, 0),
            monitor("HDMI-A-1", 1360, 768, -768, 1.0, 3),
        ]
    }

    #[test]
    fn selectors_follow_physical_layout() {
        let rig = rig();
        let name = |s| pick_monitor(&rig, s).unwrap().name.clone();
        assert_eq!(name("left"), "HDMI-A-1");
        assert_eq!(name("portrait"), "HDMI-A-1");
        assert_eq!(name("center"), "DP-2");
        assert_eq!(name("main"), "DP-2");
        assert_eq!(name("right"), "DP-3");
        assert_eq!(name("dp-3"), "DP-3");
        assert!(pick_monitor(&rig[..2], "portrait").is_err());
    }

    #[test]
    fn window_match_prefers_class_then_recency() {
        let w = |class: &str, title: &str, f| Window {
            address: format!("0x{f}"),
            class: class.into(),
            title: title.into(),
            focus_history: f,
            ..Window::default()
        };
        let windows = [
            w("foot", "firefox docs", 0),
            w("org.mozilla.firefox", "a", 2),
            w("firefox", "b", 1),
        ];
        assert_eq!(pick_window(&windows, "firefox").unwrap().focus_history, 1);
        assert_eq!(pick_window(&windows, "terminal").unwrap().class, "foot");
        assert!(pick_window(&windows, "gimp").is_err());
    }

    #[test]
    fn snap_respects_reserved_space_and_rotation() {
        let mut m = monitor("HDMI-A-1", 1360, 768, -768, 1.0, 3);
        m.reserved = [0, 28, 0, 0];
        assert_eq!(snap_geometry(&m, Direction::Down), (-768, 694, 768, 666));
    }
}
