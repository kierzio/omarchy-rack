//! Device presets and multi-monitor placement math.

use anyhow::{Result, bail};
use clap::ValueEnum;

/// A virtual display profile. Dimensions are *logical* (what applications lay
/// out against); the framebuffer is `logical * scale`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Preset {
    pub name: &'static str,
    pub description: &'static str,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub refresh: u32,
}

/// Built-in device presets, in their natural orientation.
pub const PRESETS: &[Preset] = &[
    Preset {
        name: "iphone-16-pro",
        description: "iPhone 16 Pro (portrait)",
        width: 402,
        height: 874,
        scale: 3.0,
        refresh: 60,
    },
    Preset {
        name: "ipad-pro-11",
        description: "iPad Pro 11\" M4 (landscape)",
        width: 1210,
        height: 834,
        scale: 2.0,
        refresh: 60,
    },
    Preset {
        name: "ipad-pro-13",
        description: "iPad Pro 13\" M4 (landscape)",
        width: 1376,
        height: 1032,
        scale: 2.0,
        refresh: 60,
    },
    Preset {
        name: "macbook-14",
        description: "MacBook Pro 14\"",
        width: 1512,
        height: 982,
        scale: 2.0,
        refresh: 60,
    },
    Preset {
        name: "macbook-16",
        description: "MacBook Pro 16\"",
        width: 1728,
        height: 1117,
        scale: 2.0,
        refresh: 60,
    },
    Preset {
        name: "custom",
        description: "Your own size (requires --width and --height)",
        width: 0,
        height: 0,
        scale: 1.0,
        refresh: 60,
    },
];

/// Requested orientation of the virtual display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Orientation {
    Portrait,
    Landscape,
}

/// Where the virtual display sits relative to the existing monitors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Position {
    Right,
    Left,
    Below,
    Above,
}

/// A monitor rectangle in Hyprland's global logical coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// A fully resolved display configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplaySpec {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub refresh: u32,
}

/// Optional user overrides applied on top of a preset.
#[derive(Debug, Clone, Copy, Default)]
pub struct Overrides {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub scale: Option<f64>,
    pub refresh: Option<u32>,
    pub orientation: Option<Orientation>,
}

pub fn find(name: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.name == name)
}

impl DisplaySpec {
    /// Combines a preset with user overrides and validates the result.
    pub fn resolve(preset: &str, o: Overrides) -> Result<Self> {
        let Some(p) = find(preset) else {
            let names: Vec<_> = PRESETS.iter().map(|p| p.name).collect();
            bail!(
                "unknown preset '{preset}' (available: {})",
                names.join(", ")
            );
        };
        let width = o.width.unwrap_or(p.width);
        let height = o.height.unwrap_or(p.height);
        if width == 0 || height == 0 {
            bail!("preset 'custom' needs both --width and --height");
        }
        let mut spec = Self {
            width,
            height,
            scale: o.scale.unwrap_or(p.scale),
            refresh: o.refresh.unwrap_or(p.refresh),
        };
        if let Some(orientation) = o.orientation {
            spec = spec.oriented(orientation);
        }
        if !(0.5..=4.0).contains(&spec.scale) {
            bail!("scale must be between 0.5 and 4.0");
        }
        if !(1..=240).contains(&spec.refresh) {
            bail!("fps must be between 1 and 240");
        }
        let (pw, ph) = spec.physical();
        if !(200..=7680).contains(&pw) || !(200..=7680).contains(&ph) {
            bail!("physical resolution {pw}x{ph} is outside the supported 200..7680 range");
        }
        Ok(spec)
    }

    /// Returns the same display rotated, if needed, to match `orientation`.
    pub fn oriented(mut self, orientation: Orientation) -> Self {
        let is_portrait = self.height > self.width;
        if is_portrait != (orientation == Orientation::Portrait) {
            std::mem::swap(&mut self.width, &mut self.height);
        }
        self
    }

    /// Framebuffer size in pixels.
    pub fn physical(&self) -> (u32, u32) {
        (
            (f64::from(self.width) * self.scale).round() as u32,
            (f64::from(self.height) * self.scale).round() as u32,
        )
    }

    /// Hyprland mode string, e.g. `3024x1964@60`.
    pub fn mode(&self) -> String {
        let (w, h) = self.physical();
        format!("{w}x{h}@{}", self.refresh)
    }
}

/// Computes the top-left corner for a new `width` x `height` (logical) display.
///
/// The display is placed just beyond the extreme edge of the existing layout on
/// the requested side, so it can never overlap, and is centred on the monitor
/// that forms that edge (the largest one on ties) so the cursor can cross over.
pub fn place(monitors: &[Rect], width: i32, height: i32, pos: Position) -> (i32, i32) {
    let edge = |r: &Rect| match pos {
        Position::Right => r.x + r.width,
        Position::Left => -r.x,
        Position::Below => r.y + r.height,
        Position::Above => -r.y,
    };
    let Some(anchor) = monitors
        .iter()
        .max_by_key(|r| (edge(r), i64::from(r.width) * i64::from(r.height)))
    else {
        return (0, 0);
    };
    let centred_x = anchor.x + (anchor.width - width) / 2;
    let centred_y = anchor.y + (anchor.height - height) / 2;
    match pos {
        Position::Right => (anchor.x + anchor.width, centred_y),
        Position::Left => (anchor.x - width, centred_y),
        Position::Below => (centred_x, anchor.y + anchor.height),
        Position::Above => (centred_x, anchor.y - height),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    /// Portrait left panel, 1440p centre, 1080p right; all bottom-aligned.
    fn three_monitors() -> Vec<Rect> {
        vec![
            rect(-768, 80, 768, 1360),
            rect(0, 0, 2560, 1440),
            rect(2560, 360, 1920, 1080),
        ]
    }

    #[test]
    fn places_on_every_side() {
        let m = three_monitors();
        assert_eq!(place(&m, 1512, 982, Position::Right), (4480, 409));
        assert_eq!(place(&m, 1512, 982, Position::Left), (-2280, 269));
        assert_eq!(place(&m, 1512, 982, Position::Below), (524, 1440));
        assert_eq!(place(&m, 1512, 982, Position::Above), (524, -982));
    }

    #[test]
    fn never_overlaps_existing_monitors() {
        let m = three_monitors();
        for pos in [
            Position::Right,
            Position::Left,
            Position::Below,
            Position::Above,
        ] {
            for (w, h) in [(402, 874), (1728, 1117), (5000, 3000)] {
                let (x, y) = place(&m, w, h, pos);
                for r in &m {
                    let disjoint =
                        x + w <= r.x || r.x + r.width <= x || y + h <= r.y || r.y + r.height <= y;
                    assert!(disjoint, "{pos:?} {w}x{h} overlaps {r:?}");
                }
            }
        }
    }

    #[test]
    fn empty_layout_starts_at_origin() {
        assert_eq!(place(&[], 100, 100, Position::Left), (0, 0));
    }

    #[test]
    fn presets_resolve_with_overrides() {
        let s = DisplaySpec::resolve("macbook-14", Overrides::default()).unwrap();
        assert_eq!(s.physical(), (3024, 1964));
        assert_eq!(s.mode(), "3024x1964@60");

        let s = DisplaySpec::resolve(
            "ipad-pro-11",
            Overrides {
                orientation: Some(Orientation::Portrait),
                refresh: Some(30),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((s.width, s.height, s.refresh), (834, 1210, 30));

        let phone = DisplaySpec::resolve("iphone-16-pro", Overrides::default()).unwrap();
        assert_eq!(phone.oriented(Orientation::Landscape).width, 874);
        assert_eq!(phone.oriented(Orientation::Portrait), phone);
    }

    #[test]
    fn rejects_bad_specs() {
        assert!(DisplaySpec::resolve("nope", Overrides::default()).is_err());
        assert!(DisplaySpec::resolve("custom", Overrides::default()).is_err());
        let huge = Overrides {
            width: Some(100_000),
            height: Some(100),
            ..Default::default()
        };
        assert!(DisplaySpec::resolve("custom", huge).is_err());
        let nan = Overrides {
            scale: Some(f64::NAN),
            ..Default::default()
        };
        assert!(DisplaySpec::resolve("macbook-14", nan).is_err());
    }

    #[test]
    fn every_preset_has_whole_pixel_size() {
        for p in PRESETS.iter().filter(|p| p.name != "custom") {
            assert_eq!((f64::from(p.width) * p.scale).fract(), 0.0);
            assert_eq!((f64::from(p.height) * p.scale).fract(), 0.0);
        }
    }
}
