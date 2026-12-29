//! `paired.toml`: devices that get in off the tailnet without asking.
//!
//! The host writes it; host.toml stays hand-edited. It sits beside host.toml, and for the
//! service it is locked to SYSTEM and Administrators like host.toml. A device is added when it
//! passes the Tailscale allow-list (while the host has a `[broker]` table), proves the password,
//! or someone at the host chooses Always allow. It is removed from the tray.
//!
//! A file that exists but cannot be read is never overwritten: the host logs an error and
//! keeps pairings in memory only until someone fixes or deletes it.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use peet_control::{PairedBy, PairedDevice};
use peet_transport::PublicKey;
use serde::{Deserialize, Serialize};

const HEADER: &str = "\
# Devices that may connect to this host off the tailnet without asking.
# Written by peet-host. Remove a device from the tray menu, or delete its entry here
# while the host is stopped.
";

#[derive(Debug, Default, Serialize, Deserialize)]
struct PairedFile {
    #[serde(default, rename = "device")]
    devices: Vec<PairedDevice>,
}

#[derive(Debug)]
pub struct PairedStore {
    /// `None`: in memory only (no folder, or a file we must not overwrite).
    path: Option<PathBuf>,
    /// Lock the file down to SYSTEM and Administrators after each write.
    machine: bool,
    devices: Mutex<Vec<PairedDevice>>,
}

impl PairedStore {
    /// Reads `path`. A missing file is an empty list.
    pub fn load(path: Option<PathBuf>, machine: bool) -> Self {
        let Some(path) = path else {
            return Self::in_memory();
        };
        match read(&path) {
            Ok(devices) => {
                if !devices.is_empty() {
                    tracing::info!(path = %path.display(), devices = devices.len(), "loaded paired devices");
                }
                Self {
                    path: Some(path),
                    machine,
                    devices: Mutex::new(devices),
                }
            }
            Err(err) => {
                tracing::error!(err = %format!("{err:#}"), "paired devices unreadable; pairing works until the host stops, but nothing is saved");
                Self::in_memory()
            }
        }
    }

    pub fn in_memory() -> Self {
        Self {
            path: None,
            machine: false,
            devices: Mutex::default(),
        }
    }

    pub fn list(&self) -> Vec<PairedDevice> {
        self.devices.lock().expect("paired poisoned").clone()
    }

    pub fn get(&self, key: &PublicKey) -> Option<PairedDevice> {
        let key = key.to_string();
        self.devices
            .lock()
            .expect("paired poisoned")
            .iter()
            .find(|d| d.key == key)
            .cloned()
    }

    /// Pairs `key` unless it already is. Returns whether the list changed.
    pub fn add(&self, key: &PublicKey, label: &str, paired_by: PairedBy) -> bool {
        let mut devices = self.devices.lock().expect("paired poisoned");
        let text = key.to_string();
        if devices.iter().any(|d| d.key == text) {
            return false;
        }
        devices.push(PairedDevice {
            key: text,
            label: label.to_string(),
            paired_by,
            paired_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        });
        tracing::info!(device = %key.fingerprint(), %label, how = %paired_by, "device paired");
        self.save(&devices);
        true
    }

    /// Forgets `key`. Returns whether it was paired.
    pub fn remove(&self, key: &str) -> bool {
        let mut devices = self.devices.lock().expect("paired poisoned");
        let before = devices.len();
        devices.retain(|d| !d.key.eq_ignore_ascii_case(key));
        if devices.len() == before {
            return false;
        }
        tracing::info!(device = %key, "device unpaired");
        self.save(&devices);
        true
    }

    /// Writes the list, replacing the file in one step. Failures are logged: the pairing still
    /// holds until the host stops.
    fn save(&self, devices: &[PairedDevice]) {
        let Some(path) = &self.path else { return };
        if let Err(err) = write(path, devices, self.machine) {
            tracing::error!(err = %format!("{err:#}"), "could not save paired devices");
        }
    }
}

fn read(path: &Path) -> Result<Vec<PairedDevice>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let file: PairedFile =
                toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
            Ok(file.devices)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

fn write(path: &Path, devices: &[PairedDevice], machine: bool) -> Result<()> {
    let body = toml::to_string(&PairedFile {
        devices: devices.to_vec(),
    })
    .context("formatting paired devices")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let temp = path.with_extension("toml.tmp");
    crate::config::write_private(&temp, &format!("{HEADER}\n{body}"))
        .with_context(|| format!("writing {}", temp.display()))?;
    std::fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()))?;
    #[cfg(windows)]
    if machine {
        crate::machine::secure_config(path)?;
    }
    #[cfg(not(windows))]
    let _ = machine;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_saves_and_forgets() {
        let dir = std::env::temp_dir().join(format!("peet-paired-{}", std::process::id()));
        let path = dir.join("paired.toml");
        let _ = std::fs::remove_dir_all(&dir);
        let key = peet_transport::DeviceKey::from_seed([3; 32]).public();

        let store = PairedStore::load(Some(path.clone()), false);
        assert_eq!(store.list(), Vec::new());
        assert!(store.add(&key, "a@b.c on laptop", PairedBy::Tailscale));
        assert!(
            !store.add(&key, "someone else", PairedBy::Password),
            "already paired"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# Devices"), "{text}");
        assert!(
            text.contains("[[device]]") && text.contains("paired_by = \"tailscale\""),
            "{text}"
        );

        let again = PairedStore::load(Some(path.clone()), false);
        assert_eq!(again.get(&key).unwrap().label, "a@b.c on laptop");
        assert!(again.remove(&key.to_string().to_uppercase()));
        assert!(!again.remove(&key.to_string()));
        assert_eq!(
            PairedStore::load(Some(path.clone()), false).list(),
            Vec::new()
        );

        // An unreadable file is left alone.
        std::fs::write(&path, "not [toml").unwrap();
        let broken = PairedStore::load(Some(path.clone()), false);
        assert!(broken.add(&key, "x", PairedBy::Accept));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not [toml");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
