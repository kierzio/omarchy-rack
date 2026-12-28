//! Embedded and user shaders, naga validation, palette extraction and reload.
//!
//! A shader must provide `vs_main` and `fs_main` and may bind only the uniform
//! block at `@group(0) @binding(0)` (see [`Uniforms`]). Optional
//! `PALETTE_{LOW,MID,HIGH,BEAT}` constants colour the LEDs.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};

use anyhow::{anyhow, bail, Context, Result};
use bytemuck::{Pod, Zeroable};
use notify::{RecursiveMode, Watcher};

/// GPU uniform block, laid out as the WGSL struct.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct Uniforms {
    pub resolution: [f32; 2],
    pub time: f32,
    pub audio_rms: f32,
    pub audio_peak: f32,
    pub stereo_width: f32,
    pub beat: f32,
    pub gpu_temp_norm: f32,
    pub gpu_util: f32,
    pub ai_active: f32,
    /// Keeps the buffer a multiple of 16 bytes.
    pub _pad: [f32; 2],
}

pub struct Builtin {
    pub name: &'static str,
    pub description: &'static str,
    pub wgsl: &'static str,
}

macro_rules! builtin {
    ($name:literal, $desc:literal) => {
        Builtin {
            name: $name,
            description: $desc,
            wgsl: include_str!(concat!("../shaders/", $name, ".wgsl")),
        }
    };
}

pub const BUILTIN: [Builtin; 5] = [
    builtin!("nebula-pulse", "gas clouds that bloom on the beat"),
    builtin!("cyber-grid", "synthwave grid, sun and skyline equaliser"),
    builtin!("audio-aurora", "polar curtains over mountains and a lake"),
    builtin!("thermal-wave", "topographic GPU heat map"),
    builtin!("minimal-horizon", "quiet dusk with a single waveform"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub low: [f32; 3],
    pub mid: [f32; 3],
    pub high: [f32; 3],
    pub beat: [f32; 3],
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            low: [0.10, 0.20, 0.60],
            mid: [0.40, 0.30, 0.90],
            high: [0.20, 0.80, 0.90],
            beat: [1.00, 0.90, 0.80],
        }
    }
}

#[derive(Debug)]
pub struct ShaderInfo {
    pub palette: Palette,
}

/// Parses, type-checks and checks the prism-desk binding contract.
pub fn validate(source: &str) -> Result<ShaderInfo> {
    let module = naga::front::wgsl::parse_str(source)
        .map_err(|e| anyhow!("parse error:\n{}", e.emit_to_string(source)))?;
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .map_err(|e| anyhow!("validation error:\n{}", e.emit_to_string(source)))?;

    for (name, stage) in [
        ("vs_main", naga::ShaderStage::Vertex),
        ("fs_main", naga::ShaderStage::Fragment),
    ] {
        if !module
            .entry_points
            .iter()
            .any(|e| e.name == name && e.stage == stage)
        {
            bail!("missing {stage:?} entry point `{name}`");
        }
    }
    for (_, var) in module.global_variables.iter() {
        let Some(binding) = &var.binding else {
            continue;
        };
        if var.space != naga::AddressSpace::Uniform || binding.group != 0 || binding.binding != 0 {
            bail!("only a uniform at @group(0) @binding(0) is available");
        }
        check_uniform_layout(&module, var.ty)?;
    }
    Ok(ShaderInfo {
        palette: extract_palette(&module),
    })
}

/// Name and offset of every field a shader may declare.
const FIELDS: [(&str, u32); 10] = [
    ("resolution", 0),
    ("time", 8),
    ("audio_rms", 12),
    ("audio_peak", 16),
    ("stereo_width", 20),
    ("beat", 24),
    ("gpu_temp_norm", 28),
    ("gpu_util", 32),
    ("ai_active", 36),
    ("_pad", 40),
];

fn check_uniform_layout(module: &naga::Module, ty: naga::Handle<naga::Type>) -> Result<()> {
    let naga::TypeInner::Struct { members, span } = &module.types[ty].inner else {
        bail!("the uniform at binding 0 must be a struct");
    };
    if *span as usize > std::mem::size_of::<Uniforms>() {
        bail!("uniform struct is {span} bytes, larger than the host's block");
    }
    for m in members {
        let name = m.name.as_deref().unwrap_or("");
        match FIELDS.iter().find(|(n, _)| *n == name) {
            Some((_, offset)) if *offset == m.offset => {}
            _ => bail!(
                "uniform field `{name}` at offset {} does not match the host layout",
                m.offset
            ),
        }
    }
    Ok(())
}

fn extract_palette(module: &naga::Module) -> Palette {
    let mut palette = Palette::default();
    for (_, c) in module.constants.iter() {
        let slot = match c.name.as_deref() {
            Some("PALETTE_LOW") => &mut palette.low,
            Some("PALETTE_MID") => &mut palette.mid,
            Some("PALETTE_HIGH") => &mut palette.high,
            Some("PALETTE_BEAT") => &mut palette.beat,
            _ => continue,
        };
        if let Some(rgb) = const_vec3(module, c.init) {
            *slot = rgb;
        }
    }
    palette
}

fn const_vec3(module: &naga::Module, expr: naga::Handle<naga::Expression>) -> Option<[f32; 3]> {
    let scalar = |h: naga::Handle<naga::Expression>| match module.global_expressions[h] {
        naga::Expression::Literal(naga::Literal::F32(v)) => Some(v),
        naga::Expression::Literal(naga::Literal::AbstractFloat(v)) => Some(v as f32),
        _ => None,
    };
    match &module.global_expressions[expr] {
        naga::Expression::Compose { components, .. } if components.len() == 3 => Some([
            scalar(components[0])?,
            scalar(components[1])?,
            scalar(components[2])?,
        ]),
        naga::Expression::Splat { value, .. } => scalar(*value).map(|v| [v; 3]),
        _ => None,
    }
}

pub fn custom_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        });
    base.join("prism-desk/shaders")
}

pub fn custom_shaders() -> Vec<(String, PathBuf)> {
    custom_shaders_in(&custom_dir())
}

fn custom_shaders_in(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "wgsl"))
        .filter_map(|p| Some((p.file_stem()?.to_str()?.to_string(), p)))
        .collect();
    out.sort();
    out
}

pub struct Source {
    pub wgsl: String,
}

/// A custom file overrides the built-in of the same name.
pub fn load(name: &str) -> Result<Source> {
    load_from(&custom_dir(), name)
}

fn load_from(dir: &Path, name: &str) -> Result<Source> {
    if let Some((_, path)) = custom_shaders_in(dir).into_iter().find(|(n, _)| n == name) {
        let wgsl = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        return Ok(Source { wgsl });
    }
    BUILTIN
        .iter()
        .find(|b| b.name == name)
        .map(|b| Source {
            wgsl: b.wgsl.to_string(),
        })
        .ok_or_else(|| anyhow!("unknown shader `{name}` (see `prism-desk shaders`)"))
}

/// Watches the custom shader directory.
pub struct HotReload {
    _watcher: notify::RecommendedWatcher,
    events: Receiver<()>,
}

impl HotReload {
    pub fn watch(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let (tx, events) = channel();
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                // Ignore access events, or reading the file would retrigger us.
                if res.is_ok_and(|e| !e.kind.is_access()) {
                    let _ = tx.send(());
                }
            })?;
        watcher.watch(dir, RecursiveMode::NonRecursive)?;
        Ok(Self {
            _watcher: watcher,
            events,
        })
    }

    /// True once per burst of changes.
    pub fn changed(&self) -> bool {
        self.events.try_iter().count() > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_builtin_shaders_validate() {
        let mut palettes = Vec::new();
        for b in &BUILTIN {
            let info = validate(b.wgsl).unwrap_or_else(|e| panic!("{}: {e:#}", b.name));
            assert_ne!(
                info.palette,
                Palette::default(),
                "{}: palette not extracted",
                b.name
            );
            assert!(
                !palettes.contains(&info.palette),
                "{}: duplicate palette",
                b.name
            );
            palettes.push(info.palette);
        }
    }

    #[test]
    fn palette_values_are_exact() {
        let p = validate(BUILTIN[0].wgsl).unwrap().palette;
        assert_eq!(p.low, [0.10, 0.05, 0.32]);
        assert_eq!(p.beat, [1.00, 0.45, 0.85]);
    }

    #[test]
    fn uniform_layout_matches_wgsl() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<Uniforms>(), 48);
        macro_rules! check {
            ($($f:ident),*) => {$(
                let want = FIELDS.iter().find(|(n, _)| *n == stringify!($f)).unwrap().1;
                assert_eq!(offset_of!(Uniforms, $f) as u32, want, stringify!($f));
            )*};
        }
        check!(
            resolution,
            time,
            audio_rms,
            audio_peak,
            stereo_width,
            beat,
            gpu_temp_norm,
            gpu_util,
            ai_active,
            _pad
        );
    }

    #[test]
    fn bad_shaders_are_rejected() {
        assert!(validate("this is not wgsl").is_err());
        let base = BUILTIN[4].wgsl;
        assert!(validate(&base.replace("fn fs_main", "fn other")).is_err());
        assert!(validate(&base.replace("@binding(0)", "@binding(1)")).is_err());
        // Reordered fields would silently read the wrong signals.
        let swapped = base.replace(
            "audio_rms: f32,\n    audio_peak: f32,",
            "audio_peak: f32,\n    audio_rms: f32,",
        );
        assert!(validate(&swapped).is_err());
        let type_error = base.replace("return vec4<f32>(col, 1.0);", "return col;");
        assert!(validate(&type_error).is_err());
    }

    #[test]
    fn custom_overrides_builtin_and_reloads() {
        let dir = std::env::temp_dir().join(format!("prism-desk-test-{}", std::process::id()));
        let watch = HotReload::watch(&dir).unwrap();
        assert!(!watch.changed());
        std::fs::write(dir.join("cyber-grid.wgsl"), "// mine").unwrap();
        let start = std::time::Instant::now();
        while !watch.changed() {
            assert!(start.elapsed().as_secs() < 5, "no change event");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(load_from(&dir, "cyber-grid").unwrap().wgsl, "// mine");
        assert!(load_from(&dir, "nope").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
