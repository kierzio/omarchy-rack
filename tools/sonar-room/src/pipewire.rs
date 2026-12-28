//! Read-only queries through `pactl`, and the filter-chain configuration.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;

use crate::profile::{home, xdg_config_home};

pub const SINK_NAME: &str = "sonar_room_sink";
const CONF_FILE: &str = "60-sonar-room.conf";

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Port {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Sink {
    pub index: u32,
    pub name: String,
    pub description: String,
    pub active_port: Option<String>,
    pub ports: Vec<Port>,
    pub properties: HashMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SinkInput {
    pub sink: u32,
    pub properties: HashMap<String, serde_json::Value>,
}

fn prop<'a>(p: &'a HashMap<String, serde_json::Value>, key: &str) -> Option<&'a str> {
    p.get(key).and_then(|v| v.as_str())
}

impl Sink {
    pub fn is_hardware(&self) -> bool {
        self.name.starts_with("alsa_output.")
            || self.name.starts_with("bluez_output.")
            || matches!(
                prop(&self.properties, "device.api"),
                Some("alsa" | "bluez5")
            )
    }

    /// Lower-cased text that device rules are matched against.
    pub fn identity(&self) -> String {
        let port = self
            .ports
            .iter()
            .find(|p| Some(&p.name) == self.active_port.as_ref());
        [
            Some(self.description.as_str()),
            Some(self.name.as_str()),
            prop(&self.properties, "device.description"),
            prop(&self.properties, "device.alias"),
            prop(&self.properties, "device.product.name"),
            self.active_port.as_deref(),
            port.map(|p| p.description.as_str()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" | ")
        .to_lowercase()
    }
}

pub struct Graph {
    pub default_sink: String,
    pub sinks: Vec<Sink>,
    pub inputs: Vec<SinkInput>,
}

impl Graph {
    pub fn query() -> Result<Self> {
        let parse = |what: &str| pactl(&["--format=json", "list", what]);
        Ok(Self {
            default_sink: pactl(&["get-default-sink"])?.trim().to_string(),
            sinks: serde_json::from_str(&parse("sinks")?).context("parsing pactl sinks")?,
            inputs: serde_json::from_str(&parse("sink-inputs")?)
                .context("parsing pactl sink-inputs")?,
        })
    }

    pub fn sink(&self, name: &str) -> Option<&Sink> {
        self.sinks.iter().find(|s| s.name == name)
    }

    /// Follow virtual sinks (filter chains, loopbacks) from `name` down to the
    /// hardware sink they play into.
    pub fn hardware_behind(&self, name: &str) -> Option<&Sink> {
        let mut current = self.sink(name)?;
        for _ in 0..8 {
            if current.is_hardware() {
                return Some(current);
            }
            let group = prop(&current.properties, "node.link-group");
            let out_name = format!("{}.out", current.name);
            let next = self.inputs.iter().find(|i| {
                (group.is_some() && prop(&i.properties, "node.link-group") == group)
                    || prop(&i.properties, "node.name") == Some(&out_name)
            })?;
            current = self.sinks.iter().find(|s| s.index == next.sink)?;
        }
        None
    }

    /// The device whose profile should be loaded: where the sonar-room chain
    /// plays if it is running, otherwise whatever the default sink leads to.
    pub fn corrected_device(&self) -> Option<&Sink> {
        self.hardware_behind(SINK_NAME)
            .or_else(|| self.hardware_behind(&self.default_sink))
            .or_else(|| self.sink(&self.default_sink))
    }
}

pub fn pactl(args: &[&str]) -> Result<String> {
    let out = Command::new("pactl")
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .context("running pactl (is it installed?)")?;
    ensure!(
        out.status.success(),
        "pactl {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn config_path() -> Result<PathBuf> {
    Ok(xdg_config_home()?
        .join("pipewire/pipewire.conf.d")
        .join(CONF_FILE))
}

pub fn default_plugin_path() -> Result<PathBuf> {
    Ok(home()?.join(".local/lib/ladspa/libsonar_room_ladspa.so"))
}

fn quoted(s: &str) -> Result<String> {
    if s.chars().any(|c| c == '"' || c == '\\' || c.is_control()) {
        bail!("unsupported characters in {s:?}");
    }
    Ok(format!("\"{s}\""))
}

/// The filter-chain drop-in. Without a `target` the chain follows the session
/// manager's routing.
pub fn render_config(plugin: &Path, target: Option<&str>) -> Result<String> {
    let plugin = quoted(plugin.to_str().context("plugin path is not UTF-8")?)?;
    let target = match target {
        Some(t) => format!("\n        target.object = {}", quoted(t)?),
        None => String::new(),
    };
    Ok(format!(
        r#"# Generated by `sonar-room install-pipewire`. Delete this file to remove.
context.modules = [
  {{ name = libpipewire-module-filter-chain
    # nofail: a problem here must never stop PipeWire itself from starting.
    flags = [ nofail ]
    args = {{
      node.description = "Sonar Room Correction"
      media.name = "Sonar Room Correction"
      audio.rate = 48000
      audio.channels = 2
      audio.position = [ FL FR ]
      filter.graph = {{
        nodes = [
          {{
            type = ladspa
            name = sonar_room
            plugin = {plugin}
            label = sonar_room_stereo
          }}
        ]
        inputs  = [ "sonar_room:In L" "sonar_room:In R" ]
        outputs = [ "sonar_room:Out L" "sonar_room:Out R" ]
      }}
      capture.props = {{
        node.name = "{SINK_NAME}"
        media.class = "Audio/Sink"
      }}
      playback.props = {{
        node.name = "{SINK_NAME}.out"
        node.passive = true{target}
      }}
    }}
  }}
]
"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph() -> Graph {
        let sinks = r#"[
          {"index":1,"name":"virtual","description":"Aurora","properties":{"node.link-group":"fc-1"}},
          {"index":2,"name":"alsa_output.usb","description":"MiniFuse 1","active_port":"[Out] Line1",
           "ports":[{"name":"[Out] Line1","description":"Main Output"}],"properties":{}},
          {"index":3,"name":"sonar_room_sink","description":"Sonar","properties":{"node.link-group":"fc-2"}},
          {"index":4,"name":"bluez_output.AA","description":"AirPods Pro","properties":{}}
        ]"#;
        let inputs =
            r#"[{"sink":2,"properties":{"node.name":"virtual.out","node.link-group":"fc-1"}}]"#;
        Graph {
            default_sink: "virtual".into(),
            sinks: serde_json::from_str(sinks).unwrap(),
            inputs: serde_json::from_str(inputs).unwrap(),
        }
    }

    #[test]
    fn follows_virtual_chains_to_hardware() {
        let mut g = graph();
        let d = g.corrected_device().unwrap();
        assert_eq!(d.name, "alsa_output.usb");
        assert!(d.identity().contains("main output"));
        // Once sonar-room plays somewhere, that device wins over the default.
        g.inputs.push(
            serde_json::from_str(r#"{"sink":4,"properties":{"node.link-group":"fc-2"}}"#).unwrap(),
        );
        assert_eq!(g.corrected_device().unwrap().name, "bluez_output.AA");
    }

    #[test]
    fn config_is_safe_and_quoted() {
        let c = render_config(Path::new("/a b/lib.so"), Some("alsa_output.x")).unwrap();
        assert!(c.contains("plugin = \"/a b/lib.so\""));
        assert!(c.contains("target.object = \"alsa_output.x\""));
        assert!(c.contains("nofail"));
        assert_eq!(c.matches('{').count(), c.matches('}').count());
        assert!(!render_config(Path::new("/x.so"), None)
            .unwrap()
            .contains("target.object"));
        assert!(render_config(Path::new("/x\".so"), None).is_err());
    }
}
