//! The persistent 256-bit pairing token shared between paired machines.

use anyhow::{bail, Context, Result};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, PartialEq, Eq)]
pub struct Key([u8; 32]);

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Key({})", self.fingerprint())
    }
}

impl Key {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn generate() -> Result<Self> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).context("reading OS randomness")?;
        Ok(Self(bytes))
    }

    pub fn from_hex(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("a pairing token is exactly 64 hex characters");
        }
        let mut bytes = [0u8; 32];
        for (i, out) in bytes.iter_mut().enumerate() {
            *out = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)?;
        }
        Ok(Self(bytes))
    }

    pub fn to_hex(&self) -> String {
        hex(&self.0)
    }

    /// Derives an independent sub-key for one purpose.
    pub fn derive(&self, context: &str) -> [u8; 32] {
        blake3::derive_key(context, &self.0)
    }

    /// Short public identifier that reveals nothing about the token.
    pub fn fingerprint(&self) -> String {
        hex(&self.derive("airbeam 2026 fingerprint v1")[..8])
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `$XDG_CONFIG_HOME/airbeam`, or `~/.config/airbeam`.
pub fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        if dir.is_absolute() {
            return Ok(dir.join("airbeam"));
        }
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".config/airbeam"))
}

pub fn key_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("pairing.key"))
}

/// Atomically writes `contents` to `path` with mode 0600.
pub fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    let tmp = write_temp(path, contents)?;
    fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

fn write_temp(path: &Path, contents: &[u8]) -> Result<PathBuf> {
    let dir = path.parent().context("path has no parent")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let mut suffix = [0u8; 6];
    getrandom::fill(&mut suffix).context("reading OS randomness")?;
    let tmp = path.with_extension(format!("tmp-{}", hex(&suffix)));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(tmp)
}

pub fn save(path: &Path, key: &Key) -> Result<()> {
    write_private(path, format!("{}\n", key.to_hex()).as_bytes())
}

/// Loads a key, repairing permissions if others could read it.
pub fn load(path: &Path) -> Result<Option<Key>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mode = fs::metadata(path)?.permissions().mode();
    if mode & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        eprintln!("warning: tightened permissions on {} to 0600", path.display());
    }
    Key::from_hex(&text)
        .with_context(|| format!("{} is corrupt", path.display()))
        .map(Some)
}

/// Loads the key at `path`, creating it without overwriting a concurrent writer.
pub fn load_or_create_at(path: &Path) -> Result<Key> {
    if let Some(key) = load(path)? {
        return Ok(key);
    }
    let key = Key::generate()?;
    let tmp = write_temp(path, format!("{}\n", key.to_hex()).as_bytes())?;
    let linked = fs::hard_link(&tmp, path);
    fs::remove_file(&tmp).ok();
    match linked {
        Ok(()) => Ok(key),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            load(path)?.context("pairing key disappeared")
        }
        Err(e) => Err(e).context("installing pairing key"),
    }
}

pub fn load_or_create() -> Result<Key> {
    load_or_create_at(&key_path()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).unwrap();
        std::env::temp_dir().join(format!("airbeam-{tag}-{}", hex(&r)))
    }

    #[test]
    fn generated_keys_are_distinct_and_round_trip() {
        let a = Key::generate().unwrap();
        let b = Key::generate().unwrap();
        assert_ne!(a, b);
        assert_eq!(a.to_hex().len(), 64);
        assert_eq!(Key::from_hex(&format!(" {}\n", a.to_hex().to_uppercase())).unwrap(), a);
        assert_ne!(a.derive("x"), a.derive("y"));
        assert!(!format!("{a:?}").contains(&a.to_hex()));
    }

    #[test]
    fn rejects_malformed_tokens() {
        for bad in ["", "abcd", &"g".repeat(64), &"a".repeat(65)] {
            assert!(Key::from_hex(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn persisted_with_private_mode_and_stable() {
        let dir = temp_dir("pair");
        let path = dir.join("pairing.key");
        let first = load_or_create_at(&path).unwrap();
        assert_eq!(load_or_create_at(&path).unwrap(), first);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        load(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temp files left");
        fs::remove_dir_all(dir).unwrap();
    }
}
