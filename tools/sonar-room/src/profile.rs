//! Profile storage, compilation to FIR taps and activation.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sonar_room_ladspa::shm::{self, Mix, Shm};
use sonar_room_ladspa::MAX_TAPS;

use crate::autoeq::{self, ParametricEq, BUILTINS};
use crate::fir::{self, SAMPLE_RATE};

/// `$XDG_CONFIG_HOME/sonar-room` or `~/.config/sonar-room`.
pub fn config_dir() -> Result<PathBuf> {
    Ok(xdg_config_home()?.join("sonar-room"))
}

pub fn xdg_config_home() -> Result<PathBuf> {
    match std::env::var_os("XDG_CONFIG_HOME") {
        Some(p) if Path::new(&p).is_absolute() => Ok(p.into()),
        _ => Ok(home()?.join(".config")),
    }
}

pub fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

/// Write via a temporary file so readers never see a partial file.
fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent")?;
    fs::create_dir_all(dir)?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

pub fn validate_name(name: &str) -> Result<()> {
    let ok = (1..=63).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c));
    ensure!(
        ok,
        "invalid profile name {name:?}: use 1-63 of a-z 0-9 . _ - starting with a letter or digit"
    );
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Source {
    Parametric(ParametricEq),
    /// Ready-made taps (measured corrections), preamp already applied.
    Fir {
        sample_rate: u32,
        preamp_db: f64,
        left: Vec<f32>,
        right: Vec<f32>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub description: String,
    pub provenance: String,
    pub source: Source,
}

pub struct Compiled {
    pub left: Vec<f32>,
    pub right: Vec<f32>,
    /// Headroom included in the taps, so the filter never clips full scale.
    pub preamp_db: f64,
}

impl Profile {
    pub fn compile(&self) -> Result<Compiled> {
        match &self.source {
            Source::Parametric(eq) if eq.filters.is_empty() => {
                let preamp_db = eq.preamp_db.unwrap_or(0.0).min(0.0);
                let h = vec![fir::db_to_gain(preamp_db) as f32];
                Ok(Compiled {
                    left: h.clone(),
                    right: h,
                    preamp_db,
                })
            }
            Source::Parametric(eq) => {
                let mut h = fir::design(eq.response_db(), MAX_TAPS);
                let preamp_db = eq.preamp_db.unwrap_or(0.0).min(-fir::peak_db(&h).max(0.0));
                let gain = fir::db_to_gain(preamp_db) as f32;
                h.iter_mut().for_each(|v| *v *= gain);
                Ok(Compiled {
                    left: h.clone(),
                    right: h,
                    preamp_db,
                })
            }
            Source::Fir {
                sample_rate,
                preamp_db,
                left,
                right,
            } => {
                ensure!(
                    *sample_rate == SAMPLE_RATE,
                    "profile {} was made for {sample_rate} Hz",
                    self.name
                );
                ensure!(
                    !left.is_empty() && left.len() == right.len() && left.len() <= MAX_TAPS,
                    "profile {} has an invalid filter length",
                    self.name
                );
                Ok(Compiled {
                    left: left.clone(),
                    right: right.clone(),
                    preamp_db: *preamp_db,
                })
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct State {
    pub profile: String,
    pub wet: f32,
    pub bypass: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            profile: "flat".into(),
            wet: 1.0,
            bypass: false,
        }
    }
}

impl State {
    pub fn mix(&self) -> Mix {
        let wet = self.wet.clamp(0.0, 1.0);
        Mix {
            wet,
            dry: 1.0 - wet,
            bypass: self.bypass,
        }
    }
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn open() -> Result<Self> {
        Ok(Self { dir: config_dir()? })
    }

    #[cfg(test)]
    pub fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn profile_path(&self, name: &str) -> PathBuf {
        self.dir.join("profiles").join(format!("{name}.json"))
    }

    pub fn get(&self, name: &str) -> Result<Profile> {
        if let Some(b) = autoeq::builtin(name) {
            return Ok(Profile {
                name: b.name.into(),
                description: b.description.into(),
                provenance: b.provenance.into(),
                source: Source::Parametric(b.eq()),
            });
        }
        validate_name(name)?;
        let path = self.profile_path(name);
        if !path.exists() {
            bail!("unknown profile {name:?} (see `sonar-room profile list`)");
        }
        let text = fs::read_to_string(&path)?;
        let mut p: Profile = serde_json::from_str(&text)
            .with_context(|| format!("corrupt profile {}", path.display()))?;
        p.name = name.into();
        Ok(p)
    }

    pub fn names(&self) -> Vec<String> {
        let mut user: Vec<String> = fs::read_dir(self.dir.join("profiles"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let name = name.strip_suffix(".json")?;
                (validate_name(name).is_ok() && autoeq::builtin(name).is_none())
                    .then(|| name.to_string())
            })
            .collect();
        user.sort();
        BUILTINS
            .iter()
            .map(|b| b.name.to_string())
            .chain(user)
            .collect()
    }

    pub fn save(&self, profile: &Profile, overwrite: bool) -> Result<PathBuf> {
        validate_name(&profile.name)?;
        ensure!(
            autoeq::builtin(&profile.name).is_none(),
            "{:?} is a built-in profile; choose another name",
            profile.name
        );
        let path = self.profile_path(&profile.name);
        ensure!(
            overwrite || !path.exists(),
            "profile {:?} already exists (use --force to replace it)",
            profile.name
        );
        write_atomic(&path, &serde_json::to_vec(profile)?)?;
        Ok(path)
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        ensure!(
            autoeq::builtin(name).is_none(),
            "built-in profiles cannot be removed"
        );
        validate_name(name)?;
        fs::remove_file(self.profile_path(name))
            .with_context(|| format!("removing profile {name:?}"))
    }

    pub fn state(&self) -> Result<State> {
        let path = self.dir.join("state.json");
        match fs::read_to_string(&path) {
            Ok(t) => serde_json::from_str(&t)
                .with_context(|| format!("corrupt state file {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save_state(&self, state: &State) -> Result<()> {
        write_atomic(
            &self.dir.join("state.json"),
            &serde_json::to_vec_pretty(state)?,
        )
    }

    /// Compile a profile, publish it to the plugin and remember it.
    pub fn activate(&self, name: &str) -> Result<Compiled> {
        let compiled = self.get(name)?.compile()?;
        let mut state = self.state()?;
        state.profile = name.into();
        let shm = open_shm()?;
        shm.set_mix(state.mix())?;
        shm.publish(name, SAMPLE_RATE, &compiled.left, &compiled.right)?;
        self.save_state(&state)?;
        Ok(compiled)
    }
}

pub fn open_shm() -> Result<Shm> {
    let path = shm::default_path();
    Shm::open(&path).with_context(|| format!("opening shared memory {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_compile_without_clipping() {
        let store = Store::at(PathBuf::from("/nonexistent"));
        for b in BUILTINS {
            let c = store.get(b.name).unwrap().compile().unwrap();
            assert!(c.left.len() <= MAX_TAPS);
            assert!(fir::peak_db(&c.left) <= 1e-3, "{} clips", b.name);
            assert!(c.preamp_db <= 0.0);
        }
    }

    #[test]
    fn save_load_and_name_rules() {
        let dir = std::env::temp_dir().join(format!("sonar-room-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::at(dir.clone());
        let p = Profile {
            name: "desk".into(),
            description: "d".into(),
            provenance: "test".into(),
            source: Source::Parametric(ParametricEq::parse("Preamp: -3 dB").unwrap()),
        };
        store.save(&p, false).unwrap();
        assert!(store.save(&p, false).is_err());
        store.save(&p, true).unwrap();
        assert!((store.get("desk").unwrap().compile().unwrap().preamp_db + 3.0).abs() < 1e-9);
        assert!(store.names().contains(&"desk".to_string()));
        store.remove("desk").unwrap();
        for bad in ["../x", "", "A", ".hidden", "a/b"] {
            assert!(store.get(bad).is_err(), "{bad:?}");
        }
        assert!(store.remove("flat").is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
