//! `stemwire install-pipewire`: add a filter-chain sink as its own config drop-in.

use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};

const MARKER: &str = "# Installed by stemwire";
pub const FILE_NAME: &str = "60-stemwire.conf";

pub fn plugin_path() -> PathBuf {
    crate::home().join(".local/lib/ladspa/libstemwire_ladspa.so")
}

pub fn config_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| crate::home().join(".config"))
        .join("pipewire/pipewire.conf.d")
        .join(FILE_NAME)
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn render(plugin: &Path, target: Option<&str>) -> String {
    let plugin = quote(&plugin.to_string_lossy());
    let target = target.map_or(String::new(), |t| {
        format!("        target.object = {}\n", quote(t))
    });
    format!(
        r#"{MARKER} (`stemwire install-pipewire`). Delete this file to uninstall.
context.modules = [
  {{ name = libpipewire-module-filter-chain
    args = {{
      node.description = "Stemwire 4-Stem Mixer"
      media.name = "Stemwire 4-Stem Mixer"
      filter.graph = {{
        nodes = [
          {{ type = ladspa name = stemwire plugin = {plugin} label = stemwire }}
        ]
        inputs  = [ "stemwire:In L" "stemwire:In R" ]
        outputs = [ "stemwire:Out L" "stemwire:Out R" ]
      }}
      capture.props = {{
        node.name = "stemwire_sink"
        media.class = "Audio/Sink"
        priority.session = 50
        audio.channels = 2
        audio.position = [ FL FR ]
      }}
      playback.props = {{
        node.name = "stemwire_sink.output"
        node.passive = true
        audio.channels = 2
        audio.position = [ FL FR ]
{target}      }}
    }}
  }}
]
"#
    )
}

/// Write `text` to `dest`, never clobbering a file stemwire did not write.
fn write_config(dest: &Path, text: &str, force: bool) -> Result<()> {
    if let Ok(existing) = std::fs::read_to_string(dest) {
        ensure!(
            force || existing.starts_with(MARKER),
            "{} exists and was not written by stemwire; use --force to replace it",
            dest.display()
        );
    }
    let dir = dest.parent().context("config path has no parent")?;
    std::fs::create_dir_all(dir)?;
    std::fs::write(dest, text).with_context(|| format!("cannot write {}", dest.display()))
}

pub fn install(target: Option<&str>, force: bool, dry_run: bool) -> Result<()> {
    let plugin = plugin_path();
    let text = render(&plugin, target);
    if dry_run {
        print!("{text}");
        return Ok(());
    }
    ensure!(
        plugin.is_file(),
        "plugin not found at {}; copy target/release/libstemwire_ladspa.so there first",
        plugin.display()
    );
    let dest = config_path();
    write_config(&dest, &text, force)?;
    println!("wrote {}", dest.display());
    println!("activate with:  systemctl --user restart pipewire pipewire-pulse wireplumber");
    println!("then route an app (or your default output) to \"Stemwire 4-Stem Mixer\".");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_and_protects_foreign_files() {
        let text = render(Path::new("/x/lib \"q\".so"), Some("alsa_output.test"));
        assert!(text.contains(r#"plugin = "/x/lib \"q\".so""#));
        assert!(text.contains(r#"target.object = "alsa_output.test""#));
        assert_eq!(text.matches('{').count(), text.matches('}').count());

        let dir = std::env::temp_dir().join(format!("stemwire-pw-{}", std::process::id()));
        let dest = dir.join(FILE_NAME);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&dest, "# mine\n").unwrap();
        assert!(write_config(&dest, &text, false).is_err());
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "# mine\n");
        write_config(&dest, &text, true).unwrap();
        write_config(&dest, &text, false).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
