//! Hyprland IPC via `hyprctl`, supporting both the Lua and legacy config
//! parsers, plus RAII cleanup of headless outputs.

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

use crate::presets::{DisplaySpec, Rect};

/// Prefix of every output this program creates; the suffix is the owner's PID.
pub const OUTPUT_PREFIX: &str = "ghost-";

/// Runs `hyprctl` with the given arguments and returns its stdout.
pub type Runner = Arc<dyn Fn(&[&str]) -> Result<String> + Send + Sync>;

#[derive(Clone)]
pub struct Hyprland {
    runner: Runner,
}

/// The subset of `hyprctl monitors -j` that we need.
#[derive(Debug, Clone, Deserialize)]
pub struct Monitor {
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    #[serde(default)]
    pub transform: i32,
}

impl Monitor {
    /// Footprint in the global logical coordinate space, honouring scale and
    /// 90/270 degree rotation.
    pub fn rect(&self) -> Rect {
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        let mut w = (f64::from(self.width) / scale).round() as i32;
        let mut h = (f64::from(self.height) / scale).round() as i32;
        if self.transform % 2 != 0 {
            std::mem::swap(&mut w, &mut h);
        }
        Rect {
            x: self.x,
            y: self.y,
            width: w,
            height: h,
        }
    }
}

pub fn parse_monitors(json: &str) -> Result<Vec<Monitor>> {
    serde_json::from_str(json).context("unexpected output from `hyprctl monitors -j`")
}

/// Extracts the owner PID from a `ghost-<pid>` output name.
pub fn owner_pid(name: &str) -> Option<u32> {
    name.strip_prefix(OUTPUT_PREFIX)?.parse().ok()
}

fn run_hyprctl(args: &[&str]) -> Result<String> {
    let out = Command::new("hyprctl")
        .args(args)
        .output()
        .context("failed to run hyprctl (is Hyprland installed?)")?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        bail!(
            "hyprctl {} failed: {}{}",
            args.join(" "),
            stdout.trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(stdout)
}

impl Default for Hyprland {
    fn default() -> Self {
        Self::new()
    }
}

impl Hyprland {
    pub fn new() -> Self {
        Self::with_runner(Arc::new(run_hyprctl))
    }

    pub fn with_runner(runner: Runner) -> Self {
        Self { runner }
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        (self.runner)(args)
    }

    /// Runs a command that must answer `ok`. hyprctl exits 0 for many errors,
    /// so the reply text is what counts.
    fn run_ok(&self, args: &[&str]) -> Result<()> {
        let reply = self.run(args)?;
        if reply.trim() == "ok" {
            Ok(())
        } else {
            Err(anyhow!("hyprctl {}: {}", args.join(" "), reply.trim()))
        }
    }

    pub fn monitors(&self) -> Result<Vec<Monitor>> {
        parse_monitors(&self.run(&["monitors", "-j"])?)
    }

    fn all_monitors(&self) -> Result<Vec<Monitor>> {
        parse_monitors(&self.run(&["monitors", "all", "-j"])?)
    }

    /// Applies mode, position and scale to an output.
    pub fn configure_output(&self, name: &str, spec: &DisplaySpec, x: i32, y: i32) -> Result<()> {
        validate_name(name)?;
        let lua = format!(
            "hl.monitor({{ output = \"{name}\", mode = \"{}\", position = \"{x}x{y}\", scale = {} }})",
            spec.mode(),
            spec.scale
        );
        let Err(lua_err) = self.run_ok(&["eval", &lua]) else {
            return Ok(());
        };
        let rule = format!("{name},{},{x}x{y},{}", spec.mode(), spec.scale);
        self.run_ok(&["keyword", "monitor", &rule])
            .map_err(|legacy| anyhow!("could not configure {name}: {lua_err}; {legacy}"))
    }

    /// Warps the cursor to global logical coordinates.
    pub fn move_cursor(&self, x: i32, y: i32) -> Result<()> {
        let lua = format!("hl.dsp.cursor.move({{ x = {x}, y = {y} }})");
        if self.run_ok(&["dispatch", &lua]).is_ok() {
            return Ok(());
        }
        self.run_ok(&["dispatch", "movecursor", &x.to_string(), &y.to_string()])
    }

    fn remove_output(&self, name: &str) -> Result<()> {
        self.run_ok(&["output", "remove", name])
    }

    /// Removes `ghost-<pid>` outputs whose owner is no longer alive (e.g. after
    /// `kill -9`). Returns the names removed.
    pub fn reap_stale(&self, alive: impl Fn(u32) -> bool) -> Result<Vec<String>> {
        let mut removed = Vec::new();
        for m in self.all_monitors()? {
            if let Some(pid) = owner_pid(&m.name)
                && !alive(pid)
            {
                self.remove_output(&m.name)?;
                removed.push(m.name);
            }
        }
        Ok(removed)
    }

    /// Creates a headless output that is removed when the guard is dropped.
    pub fn create_headless(&self, name: &str) -> Result<HeadlessGuard> {
        validate_name(name)?;
        if self.all_monitors()?.iter().any(|m| m.name == name) {
            bail!("output {name} already exists");
        }
        self.run_ok(&["output", "create", "headless", name])?;
        // From here on the guard owns cleanup, including on the error paths.
        let guard = HeadlessGuard {
            hypr: self.clone(),
            name: name.to_owned(),
        };
        for _ in 0..40 {
            if self.monitors()?.iter().any(|m| m.name == name) {
                return Ok(guard);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        bail!("headless output {name} did not appear")
    }
}

/// Output names are interpolated into Lua source, so restrict the alphabet.
fn validate_name(name: &str) -> Result<()> {
    if !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Ok(())
    } else {
        bail!("invalid output name {name:?}")
    }
}

/// Owns a headless output; dropping it removes the output.
pub struct HeadlessGuard {
    hypr: Hyprland,
    name: String,
}

impl HeadlessGuard {
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for HeadlessGuard {
    fn drop(&mut self) {
        let mut result = self.hypr.remove_output(&self.name);
        if result.is_err() {
            std::thread::sleep(Duration::from_millis(200));
            result = self.hypr.remove_output(&self.name);
        }
        if let Err(e) = result {
            use std::io::Write;
            // The terminal may already be gone, so never panic here.
            let _ = writeln!(
                std::io::stderr(),
                "ghost-display: failed to remove {}: {e}\nrun: hyprctl output remove {}",
                self.name,
                self.name
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Fake compositor that records every call.
    fn fake(lua: bool) -> (Hyprland, Arc<Mutex<Vec<String>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let outputs = Arc::new(Mutex::new(vec!["DP-1".to_owned(), "ghost-7".to_owned()]));
        let log = calls.clone();
        let hypr = Hyprland::with_runner(Arc::new(move |args| {
            log.lock().unwrap().push(args.join(" "));
            let mut outputs = outputs.lock().unwrap();
            Ok(match args {
                ["monitors", ..] => serde_json::to_string(
                    &outputs
                        .iter()
                        .map(|n| {
                            serde_json::json!({"name": n, "width": 1920, "height": 1080,
                                "x": 0, "y": 0, "scale": 1.0, "transform": 0})
                        })
                        .collect::<Vec<_>>(),
                )?,
                ["output", "create", "headless", n] => {
                    outputs.push((*n).to_owned());
                    "ok".into()
                }
                ["output", "remove", n] => {
                    outputs.retain(|o| o != n);
                    "ok".into()
                }
                ["eval", _] if !lua => "unknown request".into(),
                _ => "ok".into(),
            })
        }));
        (hypr, calls)
    }

    fn removed(calls: &Mutex<Vec<String>>, name: &str) -> bool {
        let needle = format!("output remove {name}");
        calls.lock().unwrap().contains(&needle)
    }

    #[test]
    fn guard_removes_output_on_drop() {
        let (hypr, calls) = fake(true);
        let guard = hypr.create_headless("ghost-42").unwrap();
        assert!(!removed(&calls, "ghost-42"));
        drop(guard);
        assert!(removed(&calls, "ghost-42"));
    }

    #[test]
    fn guard_removes_output_during_panic() {
        let (hypr, calls) = fake(true);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = hypr.create_headless("ghost-43").unwrap();
            panic!("boom");
        }));
        assert!(result.is_err());
        assert!(removed(&calls, "ghost-43"));
    }

    #[test]
    fn configures_with_lua_then_legacy_fallback() {
        let spec = DisplaySpec {
            width: 1512,
            height: 982,
            scale: 2.0,
            refresh: 60,
        };
        let (hypr, calls) = fake(true);
        hypr.configure_output("ghost-1", &spec, -10, 20).unwrap();
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "eval hl.monitor({ output = \"ghost-1\", mode = \"3024x1964@60\", position = \"-10x20\", scale = 2 })"
            ]
        );
        let (hypr, calls) = fake(false);
        hypr.configure_output("ghost-1", &spec, 0, 0).unwrap();
        assert_eq!(
            calls.lock().unwrap()[1],
            "keyword monitor ghost-1,3024x1964@60,0x0,2"
        );
    }

    #[test]
    fn rejects_injection_in_names() {
        let (hypr, calls) = fake(true);
        assert!(hypr.create_headless("x\" }) os.execute(\"").is_err());
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn reaps_only_dead_owners() {
        let (hypr, calls) = fake(true);
        assert!(hypr.reap_stale(|_| true).unwrap().is_empty());
        assert_eq!(hypr.reap_stale(|_| false).unwrap(), ["ghost-7"]);
        assert!(!removed(&calls, "DP-1"));
    }

    #[test]
    fn logical_rect_honours_scale_and_rotation() {
        let m = &parse_monitors(
            r#"[{"name":"a","width":1360,"height":768,"x":-768,"y":80,"scale":1,"transform":3},
                {"name":"b","width":3840,"height":2160,"x":0,"y":0,"scale":1.5,"transform":0}]"#,
        )
        .unwrap();
        assert_eq!((m[0].rect().width, m[0].rect().height), (768, 1360));
        assert_eq!((m[1].rect().width, m[1].rect().height), (2560, 1440));
    }
}
