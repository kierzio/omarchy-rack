//! Remote input events and their injection into the compositor.
//!
//! Pointer events use the `zwlr_virtual_pointer_v1` Wayland protocol bound to
//! the virtual output. If that is unavailable we fall back to warping the
//! cursor with `hyprctl` and clicking with `ydotool`. Keys go through `wtype`.

use std::collections::BTreeSet;
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_pointer, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::hyprland::Hyprland;

/// An input event from the browser. `x`/`y` are fractions of the display
/// (0.0 = left/top, 1.0 = right/bottom).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum InputEvent {
    PointerMove {
        x: f64,
        y: f64,
    },
    PointerDown {
        x: f64,
        y: f64,
        #[serde(default)]
        button: u8,
    },
    PointerUp {
        x: f64,
        y: f64,
        #[serde(default)]
        button: u8,
    },
    /// Scroll deltas in CSS pixels.
    Wheel {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
    },
    /// `key` is a DOM `KeyboardEvent.key` value.
    Key {
        key: String,
        down: bool,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        alt: bool,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        meta: bool,
    },
}

/// Linux evdev code for a DOM mouse button number.
fn evdev_button(button: u8) -> Option<u32> {
    match button {
        0 => Some(0x110),
        1 => Some(0x112),
        2 => Some(0x111),
        _ => None,
    }
}

/// Maps a DOM key name to an XKB keysym name.
fn keysym(key: &str) -> Option<String> {
    let named = match key {
        "Enter" => "Return",
        "Backspace" => "BackSpace",
        "Tab" => "Tab",
        "Escape" => "Escape",
        "Delete" => "Delete",
        "Insert" => "Insert",
        "Home" => "Home",
        "End" => "End",
        "PageUp" => "Prior",
        "PageDown" => "Next",
        "ArrowLeft" => "Left",
        "ArrowRight" => "Right",
        "ArrowUp" => "Up",
        "ArrowDown" => "Down",
        " " => "space",
        "-" => "minus",
        "=" => "equal",
        "[" => "bracketleft",
        "]" => "bracketright",
        ";" => "semicolon",
        "'" => "apostrophe",
        "," => "comma",
        "." => "period",
        "/" => "slash",
        "\\" => "backslash",
        "`" => "grave",
        _ => {
            if key
                .strip_prefix('F')
                .and_then(|n| n.parse::<u8>().ok())
                .is_some_and(|n| (1..=12).contains(&n))
            {
                return Some(key.to_owned());
            }
            let mut chars = key.chars();
            let c = chars.next()?;
            return (chars.next().is_none() && c.is_ascii_alphanumeric())
                .then(|| c.to_ascii_lowercase().to_string());
        }
    };
    Some(named.to_owned())
}

/// Builds the `wtype` arguments for a key press, or `None` for keys we ignore
/// (bare modifiers, dead keys, unknown names).
pub fn wtype_args(
    key: &str,
    ctrl: bool,
    alt: bool,
    shift: bool,
    meta: bool,
) -> Option<Vec<String>> {
    let mut chars = key.chars();
    let printable = matches!((chars.next(), chars.next()), (Some(c), None) if !c.is_control());
    let mods: Vec<&str> = [(ctrl, "ctrl"), (alt, "alt"), (meta, "logo")]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
    // Plain text: the character already reflects shift and layout.
    if printable && mods.is_empty() {
        return Some(vec!["--".into(), key.to_owned()]);
    }
    let sym = keysym(key)?;
    let held: Vec<&str> = mods.into_iter().chain(shift.then_some("shift")).collect();
    let mut args = Vec::new();
    for m in &held {
        args.extend(["-M".to_owned(), (*m).to_owned()]);
    }
    args.extend(["-k".to_owned(), sym]);
    // Release explicitly: Hyprland can keep a modifier latched after wtype exits.
    for m in held.iter().rev() {
        args.extend(["-m".to_owned(), (*m).to_owned()]);
    }
    Some(args)
}

/// Axis units per wheel notch, and the CSS pixels a browser reports for one.
const NOTCH_UNITS: f64 = 15.0;
const NOTCH_PIXELS: f64 = 100.0;

#[derive(Debug, PartialEq)]
enum Scroll {
    Notches(i32),
    Smooth(f64),
}

fn scroll_amount(pixels: f64) -> Option<Scroll> {
    if !pixels.is_finite() || pixels == 0.0 {
        None
    } else if pixels.abs() >= NOTCH_PIXELS / 2.0 {
        let notches = (pixels / NOTCH_PIXELS).round().clamp(-10.0, 10.0);
        Some(Scroll::Notches(notches as i32))
    } else {
        Some(Scroll::Smooth(pixels * NOTCH_UNITS / NOTCH_PIXELS))
    }
}

/// Where the virtual display sits, for global-coordinate fallbacks.
#[derive(Debug, Clone, Copy)]
pub struct Target {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Target {
    /// Converts fractions to a point inside the display, rejecting NaN.
    pub fn point(&self, fx: f64, fy: f64) -> Option<(u32, u32)> {
        if !fx.is_finite() || !fy.is_finite() {
            return None;
        }
        let scale =
            |f: f64, size: i32| (f.clamp(0.0, 1.0) * f64::from((size - 1).max(0))).round() as u32;
        Some((scale(fx, self.width), scale(fy, self.height)))
    }
}

struct State;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[derive(Default)]
struct Outputs(Vec<(wl_output::WlOutput, String)>);

impl Dispatch<wl_output::WlOutput, ()> for Outputs {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.0.push((output.clone(), name));
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Outputs {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ignore ZwlrVirtualPointerV1);
delegate_noop!(Outputs: ignore ZwlrVirtualPointerManagerV1);

/// A virtual pointer mapped to one output.
struct VirtualPointer {
    conn: Connection,
    queue: EventQueue<State>,
    pointer: ZwlrVirtualPointerV1,
    started: Instant,
}

impl VirtualPointer {
    fn new(output_name: &str) -> Result<Self> {
        let conn = Connection::connect_to_env().context("cannot connect to Wayland")?;

        // First pass: find the wl_output carrying our name.
        let (globals, mut queue) = registry_queue_init::<Outputs>(&conn)?;
        let qh = queue.handle();
        for g in globals.contents().clone_list() {
            if g.interface == "wl_output" && g.version >= 4 {
                globals
                    .registry()
                    .bind::<wl_output::WlOutput, _, _>(g.name, 4, &qh, ());
            }
        }
        let mut outputs = Outputs::default();
        queue.roundtrip(&mut outputs)?;
        let output = outputs
            .0
            .into_iter()
            .find(|(_, n)| n == output_name)
            .map(|(o, _)| o)
            .ok_or_else(|| anyhow!("output {output_name} not advertised"))?;

        let (globals, queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let manager: ZwlrVirtualPointerManagerV1 = globals
            .bind(&qh, 2..=2, ())
            .context("compositor lacks zwlr_virtual_pointer_manager_v1")?;
        let pointer = manager.create_virtual_pointer_with_output(None, Some(&output), &qh, ());
        conn.flush()?;
        Ok(Self {
            conn,
            queue,
            pointer,
            started: Instant::now(),
        })
    }

    fn time(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    fn motion(&mut self, (x, y): (u32, u32), target: Target) -> Result<()> {
        self.pointer.motion_absolute(
            self.time(),
            x,
            y,
            target.width.max(1) as u32,
            target.height.max(1) as u32,
        );
        self.pointer.frame();
        self.flush()
    }

    fn button(&mut self, code: u32, pressed: bool) -> Result<()> {
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        self.pointer.button(self.time(), code, state);
        self.pointer.frame();
        self.flush()
    }

    /// Deltas are CSS pixels. Large ones come from a mouse wheel and are sent
    /// as notches; small ones (touch, trackpad) as smooth scrolling.
    fn scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
        for (axis, delta) in [
            (wl_pointer::Axis::HorizontalScroll, dx),
            (wl_pointer::Axis::VerticalScroll, dy),
        ] {
            match scroll_amount(delta) {
                Some(Scroll::Notches(n)) => {
                    self.pointer.axis_source(wl_pointer::AxisSource::Wheel);
                    let value = f64::from(n) * NOTCH_UNITS;
                    self.pointer.axis_discrete(self.time(), axis, value, n);
                }
                Some(Scroll::Smooth(value)) => {
                    self.pointer.axis_source(wl_pointer::AxisSource::Continuous);
                    self.pointer.axis(self.time(), axis, value);
                }
                None => continue,
            }
            self.pointer.frame();
        }
        self.flush()
    }

    fn flush(&mut self) -> Result<()> {
        self.queue.dispatch_pending(&mut State)?;
        self.conn.flush()?;
        Ok(())
    }
}

impl Drop for VirtualPointer {
    fn drop(&mut self) {
        self.pointer.destroy();
        let _ = self.conn.flush();
    }
}

fn run_quiet(program: &str, args: &[String]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .with_context(|| format!("failed to run {program}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(anyhow!("{program} exited with {status}"))
    }
}

/// Applies input events to the compositor.
pub struct Injector {
    pointer: Option<VirtualPointer>,
    hypr: Hyprland,
    target: Target,
    held: BTreeSet<u8>,
}

impl Injector {
    /// Returns the injector and, if the virtual pointer is unavailable, why.
    pub fn new(hypr: Hyprland, output: &str, target: Target) -> (Self, Option<String>) {
        let (pointer, warning) = match VirtualPointer::new(output) {
            Ok(p) => (Some(p), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        let injector = Self {
            pointer,
            hypr,
            target,
            held: BTreeSet::new(),
        };
        (injector, warning)
    }

    fn move_to(&mut self, x: f64, y: f64) -> Result<bool> {
        let Some(p) = self.target.point(x, y) else {
            return Ok(false);
        };
        match &mut self.pointer {
            Some(vp) => vp.motion(p, self.target)?,
            None => self
                .hypr
                .move_cursor(self.target.x + p.0 as i32, self.target.y + p.1 as i32)?,
        }
        Ok(true)
    }

    fn button(&mut self, button: u8, pressed: bool) -> Result<()> {
        let Some(code) = evdev_button(button) else {
            return Ok(());
        };
        // Track state so nothing stays stuck when a client vanishes.
        let changed = if pressed {
            self.held.insert(button)
        } else {
            self.held.remove(&button)
        };
        if !changed {
            return Ok(());
        }
        match &mut self.pointer {
            Some(vp) => vp.button(code, pressed),
            None => {
                // ydotool: 0x40 = down, 0x80 = up; low nibble selects button.
                let id = match button {
                    0 => 0,
                    2 => 1,
                    _ => 2,
                };
                let op = if pressed { 0x40 } else { 0x80 } | id;
                run_quiet("ydotool", &["click".into(), format!("0x{op:02X}")])
            }
        }
    }

    pub fn apply(&mut self, event: &InputEvent) -> Result<()> {
        match event {
            InputEvent::PointerMove { x, y } => {
                self.move_to(*x, *y)?;
            }
            InputEvent::PointerDown { x, y, button } => {
                if self.move_to(*x, *y)? {
                    self.button(*button, true)?;
                }
            }
            InputEvent::PointerUp { x, y, button } => {
                self.move_to(*x, *y)?;
                self.button(*button, false)?;
            }
            InputEvent::Wheel { x, y, dx, dy } => {
                if self.move_to(*x, *y)? {
                    match &mut self.pointer {
                        Some(vp) => vp.scroll(*dx, *dy)?,
                        None => return Err(anyhow!("scrolling needs the virtual pointer")),
                    }
                }
            }
            InputEvent::Key {
                key,
                down,
                ctrl,
                alt,
                shift,
                meta,
            } => {
                if *down && let Some(args) = wtype_args(key, *ctrl, *alt, *shift, *meta) {
                    run_quiet("wtype", &args)?;
                }
            }
        }
        Ok(())
    }

    pub fn release_all(&mut self) {
        for button in self.held.clone() {
            if let Err(e) = self.button(button, false) {
                eprintln!("input: could not release button {button}: {e:#}");
            }
        }
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// Messages for the input thread.
#[derive(Debug, PartialEq)]
pub enum InputCommand {
    Event(InputEvent),
    /// A client disconnected; release anything it was holding.
    ReleaseAll,
    /// Release everything and stop the thread.
    Shutdown,
}

/// Runs the injector on its own thread so events stay ordered and blocking
/// helpers never stall the async runtime.
pub fn spawn(
    mut injector: Injector,
    mut rx: mpsc::Receiver<InputCommand>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut last_error = String::new();
        while let Some(cmd) = rx.blocking_recv() {
            match cmd {
                InputCommand::Event(e) => {
                    if let Err(err) = injector.apply(&e) {
                        let msg = format!("{err:#}");
                        if msg != last_error {
                            eprintln!("input: {msg}");
                            last_error = msg;
                        }
                    }
                }
                InputCommand::ReleaseAll => injector.release_all(),
                InputCommand::Shutdown => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_events_round_trip_through_json() {
        let events = [
            InputEvent::PointerMove { x: 0.25, y: 0.5 },
            InputEvent::PointerDown {
                x: 0.0,
                y: 1.0,
                button: 2,
            },
            InputEvent::PointerUp {
                x: 1.0,
                y: 0.0,
                button: 0,
            },
            InputEvent::Wheel {
                x: 0.5,
                y: 0.5,
                dx: -3.0,
                dy: 120.0,
            },
            InputEvent::Key {
                key: "é".into(),
                down: true,
                ctrl: true,
                alt: false,
                shift: true,
                meta: false,
            },
        ];
        for e in events {
            let json = serde_json::to_string(&e).unwrap();
            assert_eq!(serde_json::from_str::<InputEvent>(&json).unwrap(), e);
        }
        assert_eq!(
            serde_json::from_str::<InputEvent>(r#"{"type":"PointerDown","x":0,"y":0}"#).unwrap(),
            InputEvent::PointerDown {
                x: 0.0,
                y: 0.0,
                button: 0
            }
        );
        assert!(serde_json::from_str::<InputEvent>(r#"{"type":"Exec","cmd":"x"}"#).is_err());
    }

    #[test]
    fn builds_wtype_arguments() {
        let args = |k, c, a, s, m| wtype_args(k, c, a, s, m).map(|v| v.join(" "));
        assert_eq!(args("a", false, false, false, false).unwrap(), "-- a");
        // Leading dashes must not be read as options.
        assert_eq!(args("-", false, false, false, false).unwrap(), "-- -");
        assert_eq!(
            args("C", true, false, true, false).unwrap(),
            "-M ctrl -M shift -k c -m shift -m ctrl"
        );
        assert_eq!(
            args("Enter", false, false, false, false).unwrap(),
            "-k Return"
        );
        assert_eq!(args("F5", false, false, false, false).unwrap(), "-k F5");
        assert_eq!(
            args(" ", false, false, false, true).unwrap(),
            "-M logo -k space -m logo"
        );
        assert_eq!(args("Shift", false, false, true, false), None);
        assert_eq!(args("F99", false, false, false, false), None);
        assert_eq!(args("\n", false, false, false, false), None);
    }

    #[test]
    fn classifies_scrolling() {
        assert_eq!(scroll_amount(100.0), Some(Scroll::Notches(1)));
        assert_eq!(scroll_amount(-240.0), Some(Scroll::Notches(-2)));
        assert_eq!(scroll_amount(1e9), Some(Scroll::Notches(10)));
        assert_eq!(scroll_amount(10.0), Some(Scroll::Smooth(1.5)));
        assert_eq!(scroll_amount(0.0), None);
        assert_eq!(scroll_amount(f64::NAN), None);
    }

    #[test]
    fn clamps_points_to_the_display() {
        let t = Target {
            x: 100,
            y: 0,
            width: 200,
            height: 100,
        };
        assert_eq!(t.point(-1.0, 2.0), Some((0, 99)));
        assert_eq!(t.point(1.0, 0.0), Some((199, 0)));
        assert_eq!(t.point(f64::NAN, 0.0), None);
    }
}
